use std::{
    collections::HashMap,
    env,
    error::Error,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use reqwest::{Client, Url};
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::operations::kernel::Failure;

pub(super) struct Provider {
    http: Client,
    metadata: Discovery,
    keys: Mutex<(Instant, JwkSet)>,
    introspection: Option<Introspection>,
    pub(super) client_id: String,
    access_group: String,
    pub(super) bootstrap_admins: Vec<String>,
}

#[derive(Deserialize)]
struct Discovery {
    issuer: String,
    jwks_uri: String,
    introspection_endpoint: Option<String>,
}

/// Remote token verification, as Quarkus does for opaque tokens and, with
/// `OIDC_REQUIRE_INTROSPECTION=true`, for every token. Results are cached by token fingerprint
/// (`OIDC_TOKEN_CACHE_SIZE` entries, default 1000, for `OIDC_TOKEN_CACHE_TTL`, default 60S).
struct Introspection {
    endpoint: String,
    secret: Option<String>,
    required: bool,
    cache: Mutex<HashMap<String, (Instant, Claims)>>,
    cache_size: usize,
    cache_ttl: Duration,
}

/// An introspection answer: the token claims plus `active`; `aud` may be one value or a list.
#[derive(Deserialize)]
struct Introspected {
    #[serde(default)]
    active: bool,
    iss: Option<String>,
    aud: Option<serde_json::Value>,
    #[serde(flatten)]
    claims: serde_json::Value,
}

#[derive(Clone, Deserialize)]
pub(super) struct Claims {
    pub(super) sub: String,
    pub(super) exp: i64,
    pub(super) azp: Option<String>,
    uid: Option<String>,
    pub(super) name: Option<String>,
    pub(super) preferred_username: Option<String>,
    pub(super) email: Option<String>,
    #[serde(default)]
    groups: Vec<String>,
}

fn https(value: &str) -> Result<Url, Box<dyn Error>> {
    let url = Url::parse(value)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("Authentik URLs must use HTTPS and contain no credentials or fragment".into());
    }
    Ok(url)
}

impl Provider {
    pub(super) async fn load() -> Result<Self, Box<dyn Error>> {
        let issuer = env::var("OIDC_AUTH_SERVER_URL")?;
        let issuer_url = https(&issuer)?;
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .build()?;
        let discovery_url = format!(
            "{}/.well-known/openid-configuration",
            issuer.trim_end_matches('/')
        );
        let metadata: Discovery = http
            .get(discovery_url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if metadata.issuer != issuer {
            return Err("Authentik discovery issuer does not match OIDC_AUTH_SERVER_URL".into());
        }
        if https(&metadata.jwks_uri)?.origin() != issuer_url.origin() {
            return Err("Authentik signing keys must use the configured issuer origin".into());
        }
        let keys = http
            .get(&metadata.jwks_uri)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let client_id = env::var("OIDC_CLIENT_ID")?;
        let required =
            env::var("OIDC_REQUIRE_INTROSPECTION").is_ok_and(|value| value.trim() == "true");
        let introspection = match &metadata.introspection_endpoint {
            Some(endpoint) => {
                if https(endpoint)?.origin() != issuer_url.origin() {
                    return Err(
                        "Authentik introspection must use the configured issuer origin".into(),
                    );
                }
                let cache_size =
                    crate::platform::api::settings::positive("OIDC_TOKEN_CACHE_SIZE", 1000)?;
                Some(Introspection {
                    endpoint: endpoint.clone(),
                    secret: env::var("OIDC_CLIENT_SECRET")
                        .ok()
                        .filter(|secret| !secret.trim().is_empty()),
                    required,
                    cache: Mutex::new(HashMap::new()),
                    cache_size: usize::try_from(cache_size).unwrap_or(usize::MAX),
                    cache_ttl: crate::platform::api::settings::duration(
                        "OIDC_TOKEN_CACHE_TTL",
                        Duration::from_secs(60),
                    )?,
                })
            }
            None if required => {
                return Err("OIDC_REQUIRE_INTROSPECTION needs an introspection endpoint in the discovery document".into());
            }
            None => None,
        };
        let access_group = env::var("INVENTORY_ACCESS_GROUP")
            .unwrap_or_else(|_| "inventory".into())
            .trim()
            .to_owned();
        if client_id.trim().is_empty()
            || access_group.is_empty()
            || issuer.len() > 255
            || issuer_url.query().is_some()
        {
            return Err("Configure a valid issuer, client ID and inventory access group".into());
        }
        Ok(Self {
            http,
            metadata,
            keys: Mutex::new((Instant::now(), keys)),
            introspection,
            client_id,
            access_group,
            bootstrap_admins: env::var("INVENTORY_BOOTSTRAP_ADMINS")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
        })
    }

    pub(super) async fn access_claims(&self, token: &str) -> Result<Claims, Failure> {
        let claims = self.claims(token).await?;
        // Authentik adds azp and uid to the access token, independently of scope mappings.
        if claims.azp.as_deref() != Some(self.client_id.as_str())
            || claims.uid.as_deref().is_none_or(str::is_empty)
        {
            return Err(Failure::Unauthorized(
                "An Authentik access token is required",
            ));
        }
        if !claims.groups.contains(&self.access_group) {
            return Err(Failure::Forbidden(
                "This account is outside the inventory access group",
            ));
        }
        Ok(claims)
    }

    pub(super) async fn claims(&self, token: &str) -> Result<Claims, Failure> {
        let invalid = || Failure::Unauthorized("Invalid or expired Authentik token");
        if token.len() > 32 * 1024 {
            return Err(invalid());
        }
        let header = decode_header(token);
        if let Some(introspection) = &self.introspection
            && (introspection.required || header.is_err())
        {
            return self.introspect(introspection, token).await;
        }
        let header = header.map_err(|_| invalid())?;
        if header.alg != Algorithm::RS256 {
            return Err(invalid());
        }
        let key_id = header.kid.ok_or_else(invalid)?;
        let key = {
            let mut cache = self.keys.lock().await;
            let age = cache.0.elapsed();
            if age >= Duration::from_secs(300)
                || (cache.1.find(&key_id).is_none() && age >= Duration::from_secs(15))
            {
                let keys = self
                    .http
                    .get(&self.metadata.jwks_uri)
                    .send()
                    .await
                    .map_err(provider_error)?
                    .error_for_status()
                    .map_err(provider_error)?
                    .json()
                    .await
                    .map_err(provider_error)?;
                *cache = (Instant::now(), keys);
            }
            let jwk = cache.1.find(&key_id).ok_or_else(invalid)?;
            DecodingKey::from_jwk(jwk).map_err(|_| invalid())?
        };
        let mut validation = Validation::new(Algorithm::RS256);
        validation.set_issuer(&[&self.metadata.issuer]);
        validation.set_audience(&[&self.client_id]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.leeway = 0;
        validation.validate_nbf = true;
        let claims = decode::<Claims>(token, &key, &validation)
            .map_err(|_| invalid())?
            .claims;
        if claims.sub.trim().is_empty() || claims.sub.len() > 255 || claims.sub.contains('\0') {
            return Err(invalid());
        }
        Ok(claims)
    }

    async fn introspect(
        &self,
        introspection: &Introspection,
        token: &str,
    ) -> Result<Claims, Failure> {
        let invalid = || Failure::Unauthorized("Invalid or expired Authentik token");
        let key = super::fingerprint(token);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        {
            let mut cache = introspection.cache.lock().await;
            if let Some((stored, claims)) = cache.get(&key) {
                if stored.elapsed() < introspection.cache_ttl && claims.exp > now {
                    return Ok(claims.clone());
                }
                cache.remove(&key);
            }
        }
        let mut request = self.http.post(&introspection.endpoint).header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        );
        request = match &introspection.secret {
            Some(secret) => request
                .basic_auth(&self.client_id, Some(secret))
                .body(format!("token={}", form_value(token))),
            None => request.body(format!(
                "token={}&client_id={}",
                form_value(token),
                form_value(&self.client_id)
            )),
        };
        let response = request.send().await.map_err(provider_error)?;
        if response.status().is_server_error() {
            return Err(Failure::Unavailable("Authentik is temporarily unavailable"));
        }
        let answer: Introspected = response
            .error_for_status()
            .map_err(|_| invalid())?
            .json()
            .await
            .map_err(|_| invalid())?;
        let audience_matches = match &answer.aud {
            None => true,
            Some(serde_json::Value::String(aud)) => aud == &self.client_id,
            Some(serde_json::Value::Array(list)) => {
                list.iter().any(|aud| aud == self.client_id.as_str())
            }
            Some(_) => false,
        };
        if !answer.active
            || answer
                .iss
                .as_deref()
                .is_some_and(|iss| iss != self.metadata.issuer)
            || !audience_matches
        {
            return Err(invalid());
        }
        let claims: Claims = serde_json::from_value(answer.claims).map_err(|_| invalid())?;
        if claims.exp <= now
            || claims.sub.trim().is_empty()
            || claims.sub.len() > 255
            || claims.sub.contains('\0')
        {
            return Err(invalid());
        }
        let mut cache = introspection.cache.lock().await;
        if cache.len() >= introspection.cache_size {
            cache.retain(|_, (stored, entry)| {
                stored.elapsed() < introspection.cache_ttl && entry.exp > now
            });
            if cache.len() >= introspection.cache_size
                && let Some(oldest) = cache
                    .iter()
                    .min_by_key(|(_, (stored, _))| *stored)
                    .map(|(key, _)| key.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(key, (Instant::now(), claims.clone()));
        Ok(claims)
    }

    pub(super) fn issuer(&self) -> &str {
        &self.metadata.issuer
    }
}

/// `application/x-www-form-urlencoded` value encoding.
fn form_value(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'*' => {
                (byte as char).to_string()
            }
            b' ' => "+".into(),
            other => format!("%{other:02X}"),
        })
        .collect()
}

fn provider_error(_: reqwest::Error) -> Failure {
    Failure::Unavailable("Authentik is temporarily unavailable")
}
