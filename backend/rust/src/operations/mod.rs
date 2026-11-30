mod access;
mod accounts;
mod auth;
mod catalog;
pub(crate) mod contracts;
mod data_exchange;
mod events;
mod feeds;
mod kernel;
mod lending;
mod maintenance;
mod mcp;
mod media;
mod members;
mod notifications;
mod offline_sync;
mod orders;
mod purchasing;
mod reports;
mod stock;
mod storage;

use std::time::Duration;

use axum::{Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::get};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

pub(crate) use auth::Auth;

use crate::integration::api;
use crate::platform::api::ApiBudget;

const CORS_ALLOWED_HEADERS: [&str; 15] = [
    "authorization",
    "content-type",
    "idempotency-key",
    "x-actor-id",
    "x-actor-name",
    "x-actor-role",
    "x-impersonate-user",
    "x-preview-role",
    "x-preview-factions",
    "if-none-match",
    "mcp-session-id",
    "mcp-protocol-version",
    "last-event-id",
    "traceparent",
    "tracestate",
];
const CORS_EXPOSED_HEADERS: [&str; 7] = [
    "www-authenticate",
    "retry-after",
    "etag",
    "mcp-session-id",
    "x-private-inventory",
    "x-has-more",
    "x-trace-id",
];

/// Browser access for the frontend origins in `CORS_ORIGINS` (comma separated), with the Quarkus CORS policy.
pub(crate) fn cors() -> Result<tower_http::cors::CorsLayer, String> {
    use axum::http::{HeaderName, HeaderValue, Method};
    let origins = std::env::var("CORS_ORIGINS")
        .unwrap_or_else(|_| "http://localhost:5173,http://localhost:3333".into());
    let origins = origins
        .split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(|origin| {
            HeaderValue::from_str(origin.trim_end_matches('/'))
                .map_err(|_| format!("CORS_ORIGINS contains an invalid origin: {origin}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(tower_http::cors::CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers(CORS_ALLOWED_HEADERS.map(HeaderName::from_static))
        .expose_headers(CORS_EXPOSED_HEADERS.map(HeaderName::from_static))
        .allow_credentials(true))
}

pub(crate) async fn observe_request(
    State(pool): State<PgPool>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .cloned();
    let method = request.method().clone();
    let started = std::time::Instant::now();
    let response = next.run(request).await;
    tracing::debug!(
        route = route.as_ref().map_or("<unmatched>", |route| route.as_str()),
        %method,
        status = response.status().as_u16(),
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0,
        pool_size = pool.size(),
        pool_idle = pool.num_idle(),
        "Inventory HTTP request"
    );
    response
}

/// Repeats `job` every `every` (the first run immediately); failures are logged and retried next time.
fn every<F, Fut, E>(pool: &PgPool, every: Duration, name: &'static str, job: F)
where
    F: Fn(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<(), E>> + Send,
    E: std::fmt::Display,
{
    let pool = pool.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if let Err(error) = job(pool.clone()).await {
                tracing::error!(%error, job = name, "Background job failed");
            }
        }
    });
}

/// Starts the selected `INVENTORY_WORKER_JOBS` (the Quarkus job names). Settings are read here, so
/// a malformed value stops startup instead of failing a job later.
pub(crate) fn start_workers(pool: &PgPool, jobs: Option<&str>) -> Result<(), String> {
    use crate::platform::api::settings;
    let jobs = settings::worker_jobs(jobs)?;
    // Imports submitted under a development role preview run on a preview pool.
    if std::env::var("RUST_DEV_AUTH").as_deref() == Ok("true") {
        auth::preview::enable(pool, None);
    }
    let enabled = |name: &str| jobs.contains(&name);
    let dispatch_every = settings::duration("EVENT_OUTBOX_DISPATCH_EVERY", Duration::from_secs(5))?;
    let retention = settings::duration("EVENT_OUTBOX_RETENTION", Duration::from_secs(30 * 86_400))?;
    let staged_max_age =
        settings::duration("MEDIA_STAGED_MAX_AGE", Duration::from_secs(24 * 3600))?;
    let admin_feed = notifications::admin_feed::configure()?;
    let retention_limits = accounts::retention::configure()?;
    if enabled("reports") {
        reports::launch(pool.clone());
    }
    if enabled("imports") {
        data_exchange::csv_import::launch(pool.clone());
    }
    if enabled("sessions") {
        auth::launch(pool.clone());
    }
    if enabled("outbox") {
        api::outbox::launch(pool.clone(), dispatch_every, retention);
    }
    if enabled("media") {
        let pool = pool.clone();
        tokio::spawn(async move {
            // Superseded and copied-away objects go within a minute; abandoned uploads hourly.
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            let mut minutes = 0u32;
            loop {
                tick.tick().await;
                if minutes.is_multiple_of(60)
                    && let Err(error) = media::purge_staged(&pool, staged_max_age).await
                {
                    tracing::error!(%error, "Purging abandoned media uploads failed");
                }
                minutes = minutes.wrapping_add(1);
                if let Err(error) = media::cleanup(&pool).await {
                    tracing::error!(%error, "Media cleanup failed");
                }
            }
        });
    }
    // Personal webhooks need no deployment configuration, so delivery always runs on notification workers.
    if enabled("notifications") {
        every(
            pool,
            Duration::from_secs(30),
            "notifications",
            |pool| async move { notifications::deliver_notifications(&pool).await },
        );
        notifications::admin_feed::launch(pool.clone(), admin_feed);
    }
    if enabled("reminders") {
        every(
            pool,
            Duration::from_secs(60),
            "reminders",
            |pool| async move { notifications::deliver_reminders(&pool).await },
        );
    }
    if enabled("digests") {
        every(
            pool,
            Duration::from_secs(3600),
            "digests",
            |pool| async move { notifications::deliver_digests(&pool).await },
        );
    }
    if enabled("retention") {
        let limits = std::sync::Arc::new(retention_limits);
        every(
            pool,
            Duration::from_secs(24 * 3600),
            "retention",
            move |pool| {
                let limits = limits.clone();
                async move { accounts::retention::purge(&pool, &limits).await }
            },
        );
    }
    if enabled("stock-history") {
        every(
            pool,
            Duration::from_secs(60),
            "stock-history",
            |pool| async move { stock::history::observe_clock_changes(&pool).await },
        );
    }
    Ok(())
}

pub(crate) fn health(pool: PgPool) -> Router {
    Router::new()
        .route(
            "/q/health/live",
            get(|| async { Json(json!({"status":"UP"})) }),
        )
        .route("/q/health/ready", get(ready))
        .with_state(pool)
}

async fn ready(State(pool): State<PgPool>) -> impl IntoResponse {
    let ready = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM rust_dataset").fetch_one(&pool),
    )
    .await
    .is_ok_and(|result| result.is_ok());
    let (status, label) = if ready {
        (StatusCode::OK, "UP")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, "DOWN")
    };
    (
        status,
        Json(
            json!({"status":label,"checks":[{"name":"Database connections health check","status":label,"data":{"<default>":label}}]}),
        ),
    )
}

/// The API routes. Every `/api/*` request is charged once to its caller's `budget` before authorization.
fn api_routes() -> Router<PgPool> {
    Router::new()
        .merge(auth::routes())
        .merge(access::http::routes())
        .merge(accounts::http::routes())
        .merge(catalog::http::routes())
        .merge(data_exchange::http::routes())
        .merge(events::http::routes())
        .merge(feeds::routes())
        .merge(lending::http::routes())
        .merge(maintenance::http::routes())
        .merge(mcp::routes())
        .merge(media::http::routes())
        .merge(members::http::routes())
        .merge(notifications::http::routes())
        .merge(offline_sync::http::routes())
        .merge(orders::http::routes())
        .merge(purchasing::http::routes())
        .merge(reports::http::routes())
        .merge(stock::http::routes())
        .merge(storage::http::routes())
}

/// The API on a role-preview pool. The dispatching authentication middleware already authenticated,
/// charged and projected each request (`auth::preview`).
fn preview_router(pool: PgPool) -> Router {
    api_routes()
        .route_layer(axum::middleware::from_fn(auth::preview::previewed))
        .with_state(pool)
}

pub(crate) fn router(pool: PgPool, auth: Auth, budget: ApiBudget) -> Router {
    if auth.development_sign_in() {
        auth::preview::enable(&pool, Some(preview_router));
    }
    api_routes()
        .route_layer(axum::middleware::from_fn_with_state(
            (pool.clone(), auth.clone(), budget.clone()),
            auth::authenticate,
        ))
        .with_state(pool.clone())
        .merge(auth::public_routes(pool, auth, budget))
        .layer(axum::middleware::from_fn(auth::no_store))
}
