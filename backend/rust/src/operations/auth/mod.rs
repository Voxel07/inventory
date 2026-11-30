mod oidc;
pub(crate) mod preview;

use std::{
    env,
    error::Error,
    net::SocketAddr,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::operations::contracts::{Account, Role};
use axum::{
    Json, Router,
    extract::{ConnectInfo, MatchedPath, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Transaction, types::Json as SqlJson};
use uuid::{Uuid, uuid};

use crate::operations::kernel::{Actor, Ctx, Failure, timestamp};
use crate::platform::api::{ApiBudget, Denied};
use oidc::{Claims, Provider};

/// The warehouse operator `dev-seed.sql` creates; development sign-ins act as it.
pub(crate) const SEED_OPERATOR: Uuid = uuid!("00000000-0000-4000-8000-000000000001");
const LOCAL_ADMIN: Uuid = uuid!("00000000-0000-4000-8000-000000000002");

#[derive(Clone)]
pub(crate) struct Auth {
    provider: Option<Arc<Provider>>,
    #[cfg(test)]
    test_actor: Option<Uuid>,
}

impl Auth {
    #[cfg(test)]
    pub(crate) fn development() -> Self {
        Self::test_as(SEED_OPERATOR)
    }

    #[cfg(test)]
    pub(crate) fn test_as(actor: Uuid) -> Self {
        Self {
            provider: None,
            test_actor: Some(actor),
        }
    }

    /// Development header sign-in, without an identity provider.
    pub(crate) fn development_sign_in(&self) -> bool {
        self.provider.is_none()
    }

    pub(crate) async fn configured() -> Result<Self, Box<dyn Error>> {
        if env::var("RUST_DEV_AUTH").as_deref() == Ok("true") {
            if env::var("OIDC_ENABLED").as_deref() == Ok("true") {
                return Err("RUST_DEV_AUTH and OIDC_ENABLED cannot both be enabled".into());
            }
            return Ok(Self {
                provider: None,
                #[cfg(test)]
                test_actor: None,
            });
        }
        Ok(Self {
            provider: Some(Arc::new(Provider::load().await?)),
            #[cfg(test)]
            test_actor: None,
        })
    }
}

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .route("/api/auth/me", axum::routing::get(me))
        .route(
            "/api/auth/me/mobile-navigation",
            axum::routing::put(update_mobile).delete(reset_mobile),
        )
}

pub(crate) fn public_routes(pool: PgPool, auth: Auth, budget: ApiBudget) -> Router {
    Router::new()
        .route("/api/auth/dev-login", post(dev_login))
        .route("/api/auth/logout", post(logout))
        .route_layer(axum::middleware::from_fn_with_state(
            budget,
            admit_anonymous,
        ))
        .with_state((pool, auth))
}

pub(crate) async fn no_store(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The API budget of the caller a request was resolved to. Authentication attaches it to every
/// authenticated request, so other transports on the same route (MCP) charge the same budget.
#[derive(Clone)]
pub(crate) struct Caller {
    key: Arc<str>,
    budget: ApiBudget,
}

impl Caller {
    fn new(budget: &ApiBudget, key: String) -> Self {
        Self {
            key: key.into(),
            budget: budget.clone(),
        }
    }

    /// Charges one request to this caller.
    pub(crate) async fn charge(&self) -> Result<(), Denied> {
        self.budget.acquire(&self.key).await
    }
}

/// Whether a request costs budget: every `/api/*` request except CORS preflights (the CORS layer
/// answers them before routing; this guards a reordering).
fn charged(request: &Request) -> bool {
    request.method() != Method::OPTIONS && request.uri().path().starts_with("/api/")
}

/// Charges a request to its caller; the 429 response when the budget is exhausted. Takes no request
/// reference: request bodies are not `Sync`, so one must not live across the await.
async fn charge(charged: bool, caller: &Caller) -> Option<Response> {
    if !charged {
        return None;
    }
    let Denied {
        retry_after_seconds,
    } = caller.charge().await.err()?;
    Some(
        (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, retry_after_seconds.to_string())],
            Json(
                json!({"error":"API rate limit exceeded","retryAfterSeconds":retry_after_seconds}),
            ),
        )
            .into_response(),
    )
}

/// Charges anonymous sign-in routes to the client address. Forwarding headers count only from trusted
/// proxies (`platform::forwarding`); otherwise they are spoofable and the socket peer is used.
async fn admit_anonymous(
    State(budget): State<ApiBudget>,
    request: Request,
    next: Next,
) -> Response {
    let client = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(
            || "unknown".into(),
            |info| {
                crate::platform::api::forwarding::client(info.0.ip(), request.headers()).to_string()
            },
        );
    let caller = Caller::new(&budget, format!("network:{client}"));
    if let Some(limited) = charge(charged(&request), &caller).await {
        return limited;
    }
    next.run(request).await
}

/// How the caller proved its identity; the account is resolved after the request was charged.
enum Identity<'a> {
    Oidc {
        provider: &'a Provider,
        token: &'a str,
        claims: Claims,
    },
    LocalAdmin,
    Development,
}

pub(crate) async fn authenticate(
    State((pool, auth, budget)): State<(PgPool, Auth, ApiBudget)>,
    request: Request,
    next: Next,
) -> Result<Response, Failure> {
    let token = bearer(request.headers())?;
    #[cfg(test)]
    if let Some(id) = auth.test_actor {
        let caller = Caller::new(&budget, format!("actor:{id}"));
        if let Some(limited) = charge(charged(&request), &caller).await {
            return Ok(limited);
        }
        let actor = Actor {
            account: load_account(&pool, id).await?,
            development: true,
            impersonator: None,
        };
        let actor = impersonate(&pool, actor, request.headers()).await?;
        authorize(&actor, &request)?;
        let mut request = request;
        request.extensions_mut().insert(caller);
        request.extensions_mut().insert(Ctx::new(actor));
        return Ok(next.run(request).await);
    }
    let (key, identity) = match (&auth.provider, token) {
        (Some(provider), Some(token)) => {
            let claims = provider.access_claims(token).await?;
            (
                format!("subject:{}", claims.sub),
                Identity::Oidc {
                    provider: provider.as_ref(),
                    token,
                    claims,
                },
            )
        }
        (Some(_), None) => return Err(Failure::Unauthorized("Sign in to inventory")),
        (None, Some("dev:admin@localhost")) => {
            ("actor:admin@localhost".to_owned(), Identity::LocalAdmin)
        }
        (None, None) if request.headers().contains_key("x-actor-id") => (
            format!("actor:{}", development_subject(request.headers())),
            Identity::Development,
        ),
        (None, _) => {
            return Err(Failure::Unauthorized(
                "Sign in using the local development account",
            ));
        }
    };
    let caller = Caller::new(&budget, key);
    if let Some(limited) = charge(charged(&request), &caller).await {
        return Ok(limited);
    }
    let actor = match identity {
        Identity::Oidc {
            provider,
            token,
            claims,
        } => {
            ensure_not_revoked(&pool, token).await?;
            Actor {
                account: provision(&pool, provider, claims).await?,
                development: false,
                impersonator: None,
            }
        }
        Identity::LocalAdmin => Actor {
            account: load_account(&pool, LOCAL_ADMIN).await?,
            development: true,
            impersonator: None,
        },
        Identity::Development => Actor {
            account: provision_development(&pool, request.headers()).await?,
            development: false,
            impersonator: None,
        },
    };
    let development = auth.provider.is_none();
    let actor = impersonate(&pool, actor, request.headers()).await?;
    let previewed = preview::project(&pool, &actor, request.headers(), development).await?;
    let actor = previewed.clone().unwrap_or(actor);
    authorize(&actor, &request)?;
    let (account, role) = (actor.account.id, actor.account.role);
    if previewed.is_some() {
        // A fresh request: the outer route's path parameters must not reach the preview router.
        let peer = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .cloned();
        let (parts, body) = request.into_parts();
        let mut fresh = Request::new(body);
        *fresh.method_mut() = parts.method;
        *fresh.uri_mut() = parts.uri;
        *fresh.version_mut() = parts.version;
        *fresh.headers_mut() = parts.headers;
        fresh.extensions_mut().insert(caller);
        fresh.extensions_mut().insert(Ctx::new(actor));
        if let Some(peer) = peer {
            fresh.extensions_mut().insert(peer);
        }
        return Ok(preview::dispatch(fresh, account, role).await);
    }
    let mut request = request;
    request.extensions_mut().insert(caller);
    request.extensions_mut().insert(Ctx::new(actor));
    Ok(next.run(request).await)
}

pub(crate) fn impersonation_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED
        .get_or_init(|| env::var("IMPERSONATION_ENABLED").is_ok_and(|value| value.trim() == "true"))
}

/// `X-Impersonate-User`: with `IMPERSONATION_ENABLED=true` an administrator acts as another active
/// account, which then authorizes everything; domain events also record the administrator, and the
/// rate limit still charges the signed-in caller. Same checks and order as the Quarkus `ActorService`.
/// A development role preview (`X-Preview-Role`, see `preview`) excludes impersonation.
async fn impersonate(
    pool: &PgPool,
    signed_in: Actor,
    headers: &HeaderMap,
) -> Result<Actor, Failure> {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.trim().is_empty())
    };
    let target = header("x-impersonate-user");
    if header("x-preview-role").is_some() {
        if target.is_some() {
            return Err(Failure::Invalid(
                "Choose account impersonation or role preview".into(),
            ));
        }
        // A role preview replaces impersonation (`preview::project`).
        return Ok(signed_in);
    }
    let Some(target) = target else {
        return Ok(signed_in);
    };
    if !impersonation_enabled() {
        return Err(Failure::Invalid("Impersonation is disabled".into()));
    }
    if signed_in.account.role < Role::Admin {
        return Err(Failure::Forbidden(
            "Only administrators may impersonate accounts",
        ));
    }
    let id: Uuid = target
        .trim()
        .parse()
        .map_err(|_| Failure::Invalid("Invalid impersonation target".into()))?;
    let sql = format!("SELECT {ACCOUNT_COLUMNS} FROM app_users WHERE id=$1");
    let row = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or(Failure::NotFound)?;
    let account = account(row)?;
    if !account.active {
        return Err(Failure::Conflict(
            "Deactivated accounts cannot be impersonated",
        ));
    }
    tracing::info!(administrator = %signed_in.account.id, account = %account.id, "Impersonation");
    Ok(Actor {
        account,
        development: false,
        impersonator: Some(signed_in.account.id),
    })
}

fn authorize(actor: &Actor, request: &Request) -> Result<(), Failure> {
    if actor.development && actor.account.id == SEED_OPERATOR {
        return Ok(());
    }
    let path = request
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
        .unwrap_or_default();
    let family = path.split('/').nth(2).unwrap_or_default();
    let safe = request.method().is_safe();
    if path == "/api/events/stream" || path == "/mcp" {
        return Ok(());
    }
    match family {
        "auth" | "users" | "access" | "items" | "assemblies" | "storage-locations" | "codes"
        | "sync" | "notifications" | "action-inbox" | "member" | "media" => Ok(()),
        "event-types" | "custody-balances" if safe => Ok(()),
        "inventory-summary" | "item-categories" | "item-names" if safe => {
            actor.require(Role::ReadOnly)
        }
        "inventory-positions"
        | "inventory-assets"
        | "inventory-lots"
        | "assets"
        | "transactions"
            if safe =>
        {
            Ok(())
        }
        "inventory-lots" | "transactions" => Ok(()),
        "events" | "event-types" | "event-people" | "factions" => {
            actor.require(if safe { Role::ReadOnly } else { Role::Admin })
        }
        "orders" if path.ends_with("/return") => actor.require(Role::WarehouseCrew),
        "handovers" if safe => actor.require(Role::ReadOnly),
        "order-copies" => actor.require(Role::FactionLeader),
        "orders" => actor.require(if safe {
            Role::ReadOnly
        } else {
            Role::FactionLeader
        }),
        "inventory-counts" => Ok(()),
        "returns" => Ok(()),
        // Everyone who creates inventory may import; the worker authorizes each row (Quarkus).
        "csv-imports" => Ok(()),
        "maintenance-schedules" | "category-maintenance" if safe => Ok(()),
        "serialized-items" => Ok(()),
        _ => actor.require(Role::WarehouseCrew),
    }
}

pub(crate) const USER_JSON: &str = "jsonb_strip_nulls(jsonb_build_object(
    'id',id,'name',name,'email',email,'role',role,'roles',roles,'faction',factions,'revision',access_revision,
    'active',active,'created',(created_at),'updated',(updated_at)))";

pub(crate) async fn user_view(
    connection: &mut sqlx::PgConnection,
    id: Uuid,
    own: bool,
) -> Result<Value, Failure> {
    let sql = format!("SELECT {USER_JSON} || CASE WHEN $2 AND mobile_navigation IS NOT NULL
        THEN jsonb_build_object('mobileNavigation',mobile_navigation) ELSE '{{}}'::jsonb END FROM app_users WHERE id=$1");
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(own)
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)
}

/// The signed-in account. During a role preview it shows the projected role and factions, as Quarkus does.
pub(crate) async fn me(ctx: Ctx, State(pool): State<PgPool>) -> Result<Json<Value>, Failure> {
    let mut view = user_view(&mut *pool.acquire().await?, ctx.actor_id(), true).await?;
    let account = &ctx.actor.account;
    view["role"] = json!(account.role);
    view["roles"] = json!(account.roles);
    view["faction"] = json!(account.factions);
    Ok(Json(view))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct MobileNavigation {
    bottom: Vec<String>,
    top: Vec<String>,
    hidden: Vec<String>,
    inbox_in_profile: bool,
}

pub(crate) async fn update_mobile(
    ctx: Ctx,
    State(pool): State<PgPool>,
    crate::operations::kernel::http::Body(layout): crate::operations::kernel::http::Body<
        MobileNavigation,
    >,
) -> Result<Json<Value>, Failure> {
    let mut used = std::collections::BTreeSet::new();
    if layout.bottom.len() > 4
        || layout.top.len() > 2
        || layout.hidden.len() > 50
        || layout
            .bottom
            .iter()
            .chain(&layout.top)
            .chain(&layout.hidden)
            .any(|key| {
                let valid = matches!(key.as_str(), "tasks" | "scanner")
                    || (key.starts_with('/')
                        && key.len() <= 64
                        && key.bytes().all(|c| {
                            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'/' | b'-')
                        }));
                !valid || !used.insert(key)
            })
    {
        return Err(Failure::Invalid(
            "Invalid mobile navigation destinations".into(),
        ));
    }
    save_mobile(&ctx, &pool, Some(json!({"bottom":layout.bottom,"top":layout.top,"hidden":layout.hidden,"inboxInProfile":layout.inbox_in_profile}))).await
}

pub(crate) async fn reset_mobile(
    ctx: Ctx,
    State(pool): State<PgPool>,
) -> Result<Json<Value>, Failure> {
    save_mobile(&ctx, &pool, None).await
}

async fn save_mobile(
    ctx: &Ctx,
    pool: &PgPool,
    value: Option<Value>,
) -> Result<Json<Value>, Failure> {
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE app_users SET mobile_navigation=$2 WHERE id=$1")
        .bind(ctx.actor_id())
        .bind(value)
        .execute(&mut *tx)
        .await?;
    let result = user_view(&mut tx, ctx.actor_id(), true).await?;
    tx.commit().await?;
    Ok(Json(result))
}

#[derive(Deserialize)]
struct DevLogin {
    email: String,
}

async fn dev_login(
    State((pool, auth)): State<(PgPool, Auth)>,
    crate::operations::kernel::http::Body(input): crate::operations::kernel::http::Body<DevLogin>,
) -> Result<Json<Value>, Failure> {
    if auth.provider.is_some() {
        return Err(Failure::NotFound);
    }
    if !input.email.trim().eq_ignore_ascii_case("admin@localhost") {
        return Err(Failure::Unauthorized("Use the local development account"));
    }
    let account = load_account(&pool, LOCAL_ADMIN).await?;
    let user = user_view(&mut *pool.acquire().await?, account.id, true).await?;
    Ok(Json(json!({"token":"dev:admin@localhost","user":user})))
}

pub(crate) const ACCOUNT_COLUMNS: &str = "id,name,email,active,role,roles,factions,access_revision";
type AccountRow = (
    Uuid,
    String,
    Option<String>,
    bool,
    String,
    SqlJson<Vec<Role>>,
    SqlJson<Vec<String>>,
    i64,
);

pub(crate) fn account(
    (id, name, email, active, role, roles, factions, access_revision): AccountRow,
) -> Result<Account, Failure> {
    let role = Role::ALL
        .into_iter()
        .find(|value| value.as_str() == role)
        .ok_or(Failure::Forbidden(
            "This account has an invalid inventory role",
        ))?;
    Ok(Account {
        id,
        name,
        email,
        active,
        role,
        roles: roles.0,
        factions: factions.0,
        access_revision,
    })
}

async fn load_account(pool: &PgPool, id: Uuid) -> Result<Account, Failure> {
    let sql = format!("SELECT {ACCOUNT_COLUMNS} FROM app_users WHERE id=$1 AND active");
    account(
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(pool)
            .await?
            .ok_or(Failure::Forbidden("This inventory account is deactivated"))?,
    )
}

async fn provision(pool: &PgPool, provider: &Provider, claims: Claims) -> Result<Account, Failure> {
    let name = claims
        .name
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(claims.preferred_username.as_deref())
        .unwrap_or(&claims.sub);
    let email = claims.email.as_deref();
    if [Some(name), email]
        .into_iter()
        .flatten()
        .any(|s| s.len() > 255 || s.contains('\0'))
    {
        return Err(Failure::Unauthorized(
            "Authentik identity fields are invalid or too long",
        ));
    }
    let bootstrap_candidate = email.is_some_and(|email| {
        provider
            .bootstrap_admins
            .contains(&email.trim().to_ascii_lowercase())
    });
    let current_sql =
        format!("SELECT {ACCOUNT_COLUMNS} FROM app_users WHERE issuer=$1 AND external_subject=$2");
    let lookup = || {
        sqlx::query_as(sqlx::AssertSqlSafe(current_sql.clone()))
            .bind(provider.issuer())
            .bind(&claims.sub)
    };
    let unchanged = |current: &Account| {
        current.name == name && email.is_none_or(|email| current.email.as_deref() == Some(email))
    };
    if let Some(row) = lookup().fetch_optional(pool).await? {
        let current = active_account(row)?;
        if unchanged(&current) && (!bootstrap_candidate || has_admin(pool, None).await?) {
            return Ok(current);
        }
    }
    let mut tx = pool.begin().await?;
    lock_accounts(&mut tx).await?;
    let previous = lookup()
        .fetch_optional(&mut *tx)
        .await?
        .map(active_account)
        .transpose()?;
    let bootstrap = bootstrap_candidate && !has_admin(&mut *tx, None).await?;
    if let Some(current) = previous
        .as_ref()
        .filter(|current| !bootstrap && unchanged(current))
    {
        let current = current.clone();
        tx.commit().await?;
        return Ok(current);
    }
    let now = timestamp(&mut tx).await?;
    let (id, sql) = if let Some(previous) = &previous {
        (
            previous.id,
            format!(
                "UPDATE app_users SET name=$4,email=coalesce($5,email),
          role=CASE WHEN $6 THEN 'admin' ELSE role END,
          roles=CASE WHEN $6 THEN roles || '[\"admin\"]'::jsonb ELSE roles END,
          access_revision=access_revision+CASE WHEN $6 THEN 1 ELSE 0 END,updated_at=$7
          WHERE id=$1 AND issuer=$2 AND external_subject=$3 AND active RETURNING {ACCOUNT_COLUMNS}"
            ),
        )
    } else {
        (Uuid::new_v4(), format!("INSERT INTO app_users
          (id,issuer,external_subject,name,email,role,roles,factions,created_at,updated_at)
          VALUES ($1,$2,$3,$4,$5,CASE WHEN $6 THEN 'admin' ELSE 'read_only' END,
                  CASE WHEN $6 THEN '[\"admin\"]'::jsonb ELSE '[\"read_only\"]'::jsonb END,'[]',$7,$7)
          RETURNING {ACCOUNT_COLUMNS}"))
    };
    let user = account(
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(id)
            .bind(provider.issuer())
            .bind(&claims.sub)
            .bind(name)
            .bind(email)
            .bind(bootstrap)
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::Forbidden("This inventory account is deactivated"))?,
    )?;
    if previous.is_none() {
        record_created(&mut tx, &user, now).await?;
    }
    tx.commit().await?;
    Ok(user)
}

fn active_account(row: AccountRow) -> Result<Account, Failure> {
    let account = account(row)?;
    if !account.active {
        return Err(Failure::Forbidden("This inventory account is deactivated"));
    }
    Ok(account)
}

pub(crate) async fn lock_accounts(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('rust_inventory_accounts',0))")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(crate) async fn has_admin<'a>(
    executor: impl sqlx::PgExecutor<'a>,
    except: Option<Uuid>,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM app_users WHERE active AND role='admin' AND id IS DISTINCT FROM $1)")
        .bind(except).fetch_one(executor).await
}

fn bearer(headers: &HeaderMap) -> Result<Option<&str>, Failure> {
    let Some(value) = headers.get(header::AUTHORIZATION) else {
        return Ok(None);
    };
    let (scheme, token) = value
        .to_str()
        .ok()
        .and_then(|s| s.split_once(' '))
        .ok_or(Failure::Unauthorized("Invalid Authorization header"))?;
    if !scheme.eq_ignore_ascii_case("Bearer") || token.is_empty() {
        return Err(Failure::Unauthorized("A bearer token is required"));
    }
    Ok(Some(token))
}

pub(super) fn fingerprint(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_secs() as i64
}

async fn ensure_not_revoked(pool: &PgPool, token: &str) -> Result<(), Failure> {
    let revoked: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM revoked_sessions WHERE token_hash=$1 AND expires_at>$2)",
    )
    .bind(fingerprint(token))
    .bind(epoch() * 1000)
    .fetch_one(pool)
    .await?;
    if revoked {
        return Err(Failure::Unauthorized("Session revoked"));
    }
    Ok(())
}

async fn logout(
    State((pool, auth)): State<(PgPool, Auth)>,
    headers: HeaderMap,
) -> Result<StatusCode, Failure> {
    let Some(provider) = &auth.provider else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let token = bearer(&headers)?.ok_or(Failure::Unauthorized("Sign in to inventory"))?;
    let claims = provider.access_claims(token).await?;
    sqlx::query("INSERT INTO revoked_sessions (token_hash,user_id,expires_at)
        SELECT $1,id,$4 FROM app_users WHERE issuer=$2 AND external_subject=$3 ON CONFLICT DO NOTHING")
        .bind(fingerprint(token)).bind(provider.issuer()).bind(claims.sub).bind(claims.exp * 1000)
        .execute(&pool).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) fn launch(pool: PgPool) {
    tokio::spawn(async move {
        loop {
            if let Err(error) = sqlx::query("DELETE FROM revoked_sessions WHERE expires_at<=$1")
                .bind(epoch() * 1000)
                .execute(&pool)
                .await
            {
                tracing::error!(%error, "Session cleanup failed");
            }
            tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
        }
    });
}

/// Development identities from `X-Actor-Id`, `X-Actor-Name`, `X-Actor-Role` and `X-Actor-Factions`, as in
/// the Quarkus development profile. Roles and factions initialize new identities only; stored assignments
/// stay authoritative. Only reachable while no identity provider is configured.
async fn provision_development(pool: &PgPool, headers: &HeaderMap) -> Result<Account, Failure> {
    let header = |name: &str| development_header(headers, name);
    let subject = development_subject(headers);
    let name = header("x-actor-name").unwrap_or("Development Admin");
    let email = if subject.contains('@') {
        subject
    } else {
        "dev@localhost"
    };
    if [subject, name]
        .iter()
        .any(|value| value.len() > 255 || value.contains('\0'))
    {
        return Err(Failure::Unauthorized(
            "Identity fields are invalid or too long",
        ));
    }
    let mut roles = Vec::new();
    for value in header("x-actor-role")
        .unwrap_or("admin")
        .split(',')
        .map(str::trim)
    {
        let role = Role::ALL
            .into_iter()
            .find(|role| role.as_str() == value)
            .ok_or(Failure::Forbidden("Unknown inventory role"))?;
        if !roles.contains(&role) {
            roles.push(role);
        }
    }
    roles.sort();
    let role = *roles
        .last()
        .ok_or(Failure::Forbidden("Unknown inventory role"))?;
    let factions: Vec<String> = header("x-actor-factions").map_or_else(Vec::new, |value| {
        value
            .split(',')
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .collect()
    });
    if factions
        .iter()
        .any(|key| key.len() > 255 || !key.contains(':'))
    {
        return Err(Failure::Forbidden("Factions use EVENT:slug keys"));
    }
    // An unchanged account is read without a write: an upsert would advance report source revisions on every request.
    let current_sql = format!(
        "SELECT {ACCOUNT_COLUMNS} FROM app_users WHERE issuer='dev' AND external_subject=$1 AND name=$2 AND email IS NOT DISTINCT FROM $3"
    );
    if let Some(row) = sqlx::query_as(sqlx::AssertSqlSafe(current_sql))
        .bind(subject)
        .bind(name)
        .bind(email)
        .fetch_optional(pool)
        .await?
    {
        let current = account(row)?;
        if !current.active {
            return Err(Failure::Forbidden("This inventory account is deactivated"));
        }
        return Ok(current);
    }
    let mut tx = pool.begin().await?;
    lock_accounts(&mut tx).await?;
    let now = timestamp(&mut tx).await?;
    let previous: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM app_users WHERE issuer='dev' AND external_subject=$1")
            .bind(subject)
            .fetch_optional(&mut *tx)
            .await?;
    let sql = format!("INSERT INTO app_users (id,issuer,external_subject,name,email,role,roles,factions,created_at,updated_at)
        VALUES ($1,'dev',$2,$3,$4,$5,$6,$7,$8,$8)
        ON CONFLICT (issuer,external_subject) DO UPDATE SET name=EXCLUDED.name,email=EXCLUDED.email
        WHERE app_users.active RETURNING {ACCOUNT_COLUMNS}");
    let account = account(
        sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(Uuid::new_v4())
            .bind(subject)
            .bind(name)
            .bind(email)
            .bind(role.as_str())
            .bind(SqlJson(&roles))
            .bind(SqlJson(&factions))
            .bind(now)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::Forbidden("This inventory account is deactivated"))?,
    )?;
    if previous.is_none() {
        record_created(&mut tx, &account, now).await?;
    }
    tx.commit().await?;
    Ok(account)
}

/// First contact of an identity: the account provisions itself, so it is its own actor (Quarkus payload).
async fn record_created(
    tx: &mut Transaction<'_, Postgres>,
    account: &Account,
    now: i64,
) -> Result<(), sqlx::Error> {
    crate::integration::api::record(
        tx,
        crate::integration::api::Event {
            aggregate_type: "user",
            aggregate_id: account.id,
            event_type: "user.created",
            actor: account.id,
            impersonator: None,
            command: None,
            payload: serde_json::json!({"roles": account.roles, "factions": account.factions}),
            occurred_at: now,
        },
    )
    .await
}

fn development_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// The development identity `X-Actor-Id` names.
fn development_subject(headers: &HeaderMap) -> &str {
    development_header(headers, "x-actor-id").unwrap_or("dev-admin")
}
