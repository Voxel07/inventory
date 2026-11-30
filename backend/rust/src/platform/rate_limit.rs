//! Per-caller sliding-window API budget, in process memory or shared through Redis.
//!
//! `API_RATE_LIMIT_BACKEND=memory` (default) gives every process its own quota, reset on restart.
//! `redis` shares one quota across replicas with the Quarkus sliding-window script; while Redis is
//! unreachable the process falls back to its own memory window, as Quarkus does.

use std::{
    collections::{HashMap, VecDeque},
    env,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const DEFAULT_REQUESTS: u32 = 300;
const DEFAULT_WINDOW_SECONDS: u32 = 60;
/// Idle callers are dropped at most this often (or once per window, when it is shorter).
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// A slower Redis answer counts as unavailable, so a stalled server cannot stall the API.
const REDIS_TIMEOUT: Duration = Duration::from_secs(1);
/// The script Quarkus runs (`DistributedRateLimiterService`); both backends can share a Redis.
const SLIDING_WINDOW_SCRIPT: &str = r"
local key = KEYS[1]
local now = tonumber(ARGV[1])
local window = tonumber(ARGV[2])
local limit = tonumber(ARGV[3])
redis.call('ZREMRANGEBYSCORE', key, '-inf', now - window)
local count = redis.call('ZCARD', key)
if count >= limit then
  local oldest = redis.call('ZRANGE', key, 0, 0, 'WITHSCORES')
  local retry = math.max(1, math.ceil((tonumber(oldest[2]) + window - now) / 1000))
  return {0, retry}
end
redis.call('ZADD', key, now, ARGV[4])
redis.call('PEXPIRE', key, window)
return {1, 0}
";

/// A refused request: the caller may retry after this many seconds (at least one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Denied {
    pub(crate) retry_after_seconds: u64,
}

/// The request budget shared by every transport (REST, SSE and MCP) of one process.
#[derive(Clone)]
pub(crate) struct ApiBudget(Arc<Limiter>);

struct Limiter {
    limit: usize,
    window: Duration,
    state: Mutex<State>,
    redis: Option<Shared>,
}

struct State {
    /// Admission times of each caller's requests inside the window, oldest first.
    callers: HashMap<String, VecDeque<Instant>>,
    swept: Instant,
}

/// The Redis window; `unavailable` makes the fallback and the recovery log once each.
struct Shared {
    client: redis::Client,
    connection: tokio::sync::Mutex<Option<redis::aio::MultiplexedConnection>>,
    unavailable: AtomicBool,
}

impl ApiBudget {
    #[cfg(test)]
    pub(crate) fn new(limit: u32, window: Duration) -> Self {
        Self::with_redis(limit, window, None)
    }

    fn with_redis(limit: u32, window: Duration, client: Option<redis::Client>) -> Self {
        assert!(
            limit > 0 && !window.is_zero(),
            "the API budget needs a positive limit and window"
        );
        Self(Arc::new(Limiter {
            limit: limit as usize,
            window,
            state: Mutex::new(State {
                callers: HashMap::new(),
                swept: Instant::now(),
            }),
            redis: client.map(|client| Shared {
                client,
                connection: tokio::sync::Mutex::new(None),
                unavailable: AtomicBool::new(false),
            }),
        }))
    }

    /// `API_RATE_LIMIT_REQUESTS` per caller in `API_RATE_LIMIT_WINDOW_SECONDS` (300 per 60 seconds by
    /// default; values below 1 count as 1, as in Quarkus), held by `API_RATE_LIMIT_BACKEND`.
    pub(crate) fn from_env() -> Result<Self, String> {
        let limit = at_least_one("API_RATE_LIMIT_REQUESTS", DEFAULT_REQUESTS)?;
        let window = at_least_one("API_RATE_LIMIT_WINDOW_SECONDS", DEFAULT_WINDOW_SECONDS)?;
        let backend = env::var("API_RATE_LIMIT_BACKEND").unwrap_or_default();
        let client = if backend.trim().eq_ignore_ascii_case("redis") {
            let url = env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());
            match redis::Client::open(url.trim()) {
                Ok(client) => Some(client),
                Err(error) => {
                    tracing::warn!(kind = ?error.kind(), "API_RATE_LIMIT_BACKEND=redis but REDIS_URL is invalid; using the in-memory limiter");
                    None
                }
            }
        } else {
            None
        };
        Ok(Self::with_redis(
            limit,
            Duration::from_secs(u64::from(window)),
            client,
        ))
    }

    pub(crate) fn limit(&self) -> u32 {
        self.0.limit as u32
    }

    pub(crate) fn window(&self) -> Duration {
        self.0.window
    }

    pub(crate) fn backend(&self) -> &'static str {
        if self.0.redis.is_some() {
            "redis"
        } else {
            "memory"
        }
    }

    /// Charges one request to `caller`. A refused request leaves the caller's window unchanged.
    pub(crate) async fn acquire(&self, caller: &str) -> Result<(), Denied> {
        if let Some(shared) = &self.0.redis {
            match tokio::time::timeout(REDIS_TIMEOUT, self.acquire_shared(shared, caller)).await {
                Ok(Ok(result)) => {
                    if shared.unavailable.swap(false, Ordering::Relaxed) {
                        tracing::info!("Redis rate limiter recovered");
                    }
                    return result;
                }
                outcome => {
                    if !shared.unavailable.swap(true, Ordering::Relaxed) {
                        let reason = match outcome {
                            Ok(Err(error)) => format!("{:?}", error.kind()),
                            _ => "timeout".into(),
                        };
                        tracing::warn!(%reason, "Redis rate limiter failed, using in-memory limiter");
                    }
                }
            }
        }
        self.acquire_at(caller, Instant::now())
    }

    async fn acquire_shared(
        &self,
        shared: &Shared,
        caller: &str,
    ) -> Result<Result<(), Denied>, redis::RedisError> {
        let mut cached = shared.connection.lock().await;
        // Keep the connection only after a successful call; a failed or timed-out one reconnects.
        let mut connection = match cached.take() {
            Some(connection) => connection,
            None => shared.client.get_multiplexed_async_connection().await?,
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let (admitted, retry): (i64, i64) = redis::cmd("EVAL")
            .arg(SLIDING_WINDOW_SCRIPT)
            .arg(1)
            .arg(format!("ratelimit:{caller}"))
            .arg(now)
            .arg(self.0.window.as_millis() as u64)
            .arg(self.0.limit)
            .arg(uuid::Uuid::new_v4().to_string())
            .query_async(&mut connection)
            .await?;
        *cached = Some(connection);
        Ok(if admitted == 1 {
            Ok(())
        } else {
            Err(Denied {
                retry_after_seconds: retry.max(1) as u64,
            })
        })
    }

    fn acquire_at(&self, caller: &str, now: Instant) -> Result<(), Denied> {
        let limiter = &*self.0;
        let window = limiter.window;
        let mut state = limiter.state.lock().unwrap_or_else(PoisonError::into_inner);
        if now.saturating_duration_since(state.swept) >= window.min(SWEEP_INTERVAL) {
            state.swept = now;
            state.callers.retain(|_, admitted| {
                admitted
                    .back()
                    .is_some_and(|last| now.saturating_duration_since(*last) < window)
            });
        }
        if !state.callers.contains_key(caller) {
            state.callers.insert(caller.to_owned(), VecDeque::new());
        }
        let admitted = state
            .callers
            .get_mut(caller)
            .expect("the caller was just tracked");
        while admitted
            .front()
            .is_some_and(|first| now.saturating_duration_since(*first) >= window)
        {
            admitted.pop_front();
        }
        if admitted.len() < limiter.limit {
            admitted.push_back(now);
            return Ok(());
        }
        let oldest = *admitted.front().expect("a full window holds requests");
        let wait = window.saturating_sub(now.saturating_duration_since(oldest));
        Err(Denied {
            retry_after_seconds: wait.as_millis().div_ceil(1000).max(1) as u64,
        })
    }

    #[cfg(test)]
    fn tracked_callers(&self) -> usize {
        self.0
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .callers
            .len()
    }
}

fn at_least_one(name: &str, default: u32) -> Result<u32, String> {
    match env::var(name) {
        Err(env::VarError::NotPresent) => Ok(default),
        Ok(value) => value
            .trim()
            .parse::<i64>()
            .map(|value| value.clamp(1, i64::from(u32::MAX)) as u32)
            .map_err(|_| format!("{name} must be an integer")),
        Err(env::VarError::NotUnicode(_)) => Err(format!("{name} must be an integer")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(10);

    #[test]
    fn exhaustion_is_refused_with_the_remaining_wait() {
        let budget = ApiBudget::new(3, WINDOW);
        let start = Instant::now();
        for offset in 0..3 {
            assert_eq!(
                budget.acquire_at("a", start + Duration::from_secs(offset)),
                Ok(())
            );
        }
        // The oldest request (at 0 s) leaves the window at 10 s.
        assert_eq!(
            budget.acquire_at("a", start + Duration::from_millis(3_500)),
            Err(Denied {
                retry_after_seconds: 7
            })
        );
        // Less than a second left still asks for one second.
        assert_eq!(
            budget.acquire_at("a", start + Duration::from_millis(9_999)),
            Err(Denied {
                retry_after_seconds: 1
            })
        );
    }

    #[test]
    fn callers_have_separate_quotas() {
        let budget = ApiBudget::new(1, WINDOW);
        let now = Instant::now();
        assert_eq!(budget.acquire_at("subject:a", now), Ok(()));
        assert!(budget.acquire_at("subject:a", now).is_err());
        assert_eq!(budget.acquire_at("subject:b", now), Ok(()));
        assert_eq!(budget.acquire_at("network:127.0.0.1", now), Ok(()));
    }

    #[test]
    fn requests_expire_with_the_window() {
        let budget = ApiBudget::new(2, WINDOW);
        let start = Instant::now();
        assert_eq!(budget.acquire_at("a", start), Ok(()));
        assert_eq!(
            budget.acquire_at("a", start + Duration::from_secs(4)),
            Ok(())
        );
        assert!(
            budget
                .acquire_at("a", start + Duration::from_secs(9))
                .is_err()
        );
        // Only the first request has expired at 10 s: one slot opens.
        assert_eq!(budget.acquire_at("a", start + WINDOW), Ok(()));
        assert!(budget.acquire_at("a", start + WINDOW).is_err());
        assert_eq!(
            budget.acquire_at("a", start + Duration::from_secs(14)),
            Ok(())
        );
    }

    #[test]
    fn refused_attempts_do_not_extend_the_window() {
        let budget = ApiBudget::new(1, WINDOW);
        let start = Instant::now();
        assert_eq!(budget.acquire_at("a", start), Ok(()));
        for second in 1..10 {
            assert_eq!(
                budget.acquire_at("a", start + Duration::from_secs(second)),
                Err(Denied {
                    retry_after_seconds: 10 - second
                })
            );
        }
        assert_eq!(budget.acquire_at("a", start + WINDOW), Ok(()));
    }

    #[test]
    fn concurrent_callers_never_exceed_the_limit() {
        let budget = ApiBudget::new(25, Duration::from_secs(3600));
        let admitted = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        if budget.acquire_at("shared", Instant::now()).is_ok() {
                            admitted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert_eq!(admitted.into_inner(), 25);
    }

    #[test]
    fn idle_callers_are_dropped() {
        let budget = ApiBudget::new(5, WINDOW);
        let start = Instant::now();
        assert_eq!(budget.acquire_at("idle", start), Ok(()));
        assert_eq!(budget.acquire_at("active", start + WINDOW), Ok(()));
        assert_eq!(budget.tracked_callers(), 1);
    }
}
