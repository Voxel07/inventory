//! Development role preview (`X-Preview-Role`, `X-Preview-Factions`), with the Quarkus rules: an
//! active development administrator acts with a projected role and factions, and the stored account
//! never changes.
//!
//! Rust checks permissions on the projected `Ctx`, but the SQL visibility helpers read the role from
//! `app_users`. A preview request therefore runs on a small pool of its own whose connections carry
//! `inventory.preview = <account>|<role>`. `rust_role` in the baseline schema applies that setting to
//! the previewing account only, and connections of other requests never carry it. The authentication
//! middleware validates the preview, attaches the projected `Ctx` and hands the request to the API
//! router built on that pool. Its `previewed` layer accepts nothing else.

use std::{
    collections::{BTreeSet, HashMap},
    sync::{Mutex, OnceLock, PoisonError},
    time::Duration,
};

use axum::{
    Router,
    extract::Request,
    http::HeaderMap,
    middleware::Next,
    response::{IntoResponse, Response},
};
use sqlx::{PgPool, postgres::PgPoolOptions};

use crate::operations::contracts::{Account, Role};
use crate::operations::kernel::{Actor, Failure};

/// Preview pools kept at once; a new preview beyond this closes the others (development only).
const CACHED: usize = 16;

/// Marks a request the authentication middleware already authenticated, charged and projected.
#[derive(Clone)]
pub(crate) struct Previewed;

struct Previews {
    base: PgPool,
    build: OnceLock<fn(PgPool) -> Router>,
    pools: Mutex<HashMap<String, (PgPool, Option<Router>)>>,
}

static PREVIEWS: OnceLock<Previews> = OnceLock::new();

/// Makes previews available on development backends; `build` creates the API router for a pool.
pub(crate) fn enable(base: &PgPool, build: Option<fn(PgPool) -> Router>) {
    let previews = PREVIEWS.get_or_init(|| Previews {
        base: base.clone(),
        build: OnceLock::new(),
        pools: Mutex::new(HashMap::new()),
    });
    if let Some(build) = build {
        let _ = previews.build.set(build);
    }
}

fn setting(account: uuid::Uuid, role: Role) -> String {
    format!("{account}|{}", role.as_str())
}

/// The pool whose connections preview `role` for `account`, and the API router on it when routers can be built.
fn entry(account: uuid::Uuid, role: Role, with_router: bool) -> Option<(PgPool, Option<Router>)> {
    let previews = PREVIEWS.get()?;
    let key = setting(account, role);
    let mut pools = previews
        .pools
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if !pools.contains_key(&key) {
        if pools.len() >= CACHED {
            for (_, (pool, _)) in pools.drain() {
                tokio::spawn(async move { pool.close().await });
            }
        }
        let value = key.clone();
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .min_connections(0)
            .idle_timeout(Duration::from_secs(60))
            .after_connect(move |connection, _| {
                let value = value.clone();
                Box::pin(async move {
                    sqlx::query("SELECT set_config('inventory.preview', $1, false)")
                        .bind(value)
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect_lazy_with((*previews.base.connect_options()).clone());
        pools.insert(key.clone(), (pool, None));
    }
    let (pool, router) = pools
        .get_mut(&key)
        .expect("the preview pool was just added");
    if with_router && router.is_none() {
        *router = Some((previews.build.get()?)(pool.clone()));
    }
    Some((pool.clone(), router.clone()))
}

/// The preview pool for a background job submitted under a preview (CSV imports).
pub(crate) fn pool(account: uuid::Uuid, role: Role) -> Option<PgPool> {
    entry(account, role, false).map(|(pool, _)| pool)
}

/// Runs an authenticated, projected preview request on its preview router.
pub(crate) async fn dispatch(mut request: Request, account: uuid::Uuid, role: Role) -> Response {
    let Some((_, Some(router))) = entry(account, role, true) else {
        return Failure::Unavailable("Role preview is unavailable").into_response();
    };
    request.extensions_mut().insert(Previewed);
    match tower::ServiceExt::oneshot(router, request).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// The preview router's only layer: authentication already happened in the dispatching middleware.
pub(crate) async fn previewed(request: Request, next: Next) -> Response {
    if request.extensions().get::<Previewed>().is_none() {
        return Failure::Forbidden("Role preview requests are dispatched internally")
            .into_response();
    }
    next.run(request).await
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.trim().is_empty())
}

/// The projected actor of a valid `X-Preview-Role` request; `None` without the header. Same checks,
/// order and messages as the Quarkus `ActorService.previewRole`.
pub(crate) async fn project(
    pool: &PgPool,
    signed_in: &Actor,
    headers: &HeaderMap,
    development: bool,
) -> Result<Option<Actor>, Failure> {
    let Some(value) = header(headers, "x-preview-role") else {
        return Ok(None);
    };
    if !development {
        return Err(Failure::Forbidden(
            "Role preview requires development authentication",
        ));
    }
    let admin = &signed_in.account;
    if !admin.active || admin.role != Role::Admin {
        return Err(Failure::Forbidden(
            "Only active administrators may preview roles",
        ));
    }
    let wanted = value.trim().to_ascii_lowercase();
    let role = Role::ALL
        .into_iter()
        .find(|role| role.as_str() == wanted)
        .ok_or_else(|| Failure::Invalid("Unknown preview role".into()))?;
    let mut factions = BTreeSet::new();
    if let Some(requested) = header(headers, "x-preview-factions") {
        for key in requested.split(',') {
            let Some((event_type, slug)) = key
                .split_once(':')
                .filter(|(event_type, slug)| !event_type.is_empty() && !slug.is_empty())
            else {
                return Err(Failure::Invalid(
                    "Preview factions must be EVENT:slug keys".into(),
                ));
            };
            let event_type = event_type.trim().to_uppercase();
            let slug = slug.trim().to_lowercase();
            let known: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM factions WHERE event_type=$1 AND slug=$2)",
            )
            .bind(&event_type)
            .bind(&slug)
            .fetch_one(pool)
            .await?;
            if !known {
                return Err(Failure::Invalid("Unknown preview faction".into()));
            }
            factions.insert(format!("{event_type}:{slug}"));
        }
    }
    Ok(Some(Actor {
        account: Account {
            role,
            roles: vec![role],
            factions: factions.into_iter().collect(),
            ..admin.clone()
        },
        development: signed_in.development,
        impersonator: None,
    }))
}
