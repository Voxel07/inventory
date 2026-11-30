mod blobs;
mod integration;
mod notification;
mod operations;
mod platform;
mod reporting;

use std::{env, error::Error, net::Ipv4Addr, time::Duration};

use sqlx::postgres::{PgConnectOptions, PgConnection, PgPoolOptions};
use sqlx::{Connection, PgPool};

const PORT: u16 = 8090;
/// The API serves short queries; five connections suit the default deployment.
const DEFAULT_CONNECTIONS: u32 = 5;
const BASELINE: &str = include_str!("../../src/main/resources/db/migration/V1.0.0__init.sql");
const SEED: &str = include_str!("../dev-seed.sql");

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    tracing_subscriber::fmt()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let options: PgConnectOptions = env::var("DATABASE_URL")
        .map_err(|_| "DATABASE_URL must name the inventory database")?
        .parse()?;
    let connections = match env::var("DATABASE_MAX_CONNECTIONS") {
        Ok(value) => value.parse()?,
        Err(_) => DEFAULT_CONNECTIONS,
    };
    let acquire_timeout =
        env::var("DATABASE_ACQUIRE_TIMEOUT_MS").map_or(Ok(30_000), |value| value.parse())?;
    let role = env::var("INVENTORY_PROCESS_ROLE").unwrap_or_else(|_| "all".into());
    if !matches!(role.as_str(), "all" | "api" | "worker") {
        return Err("INVENTORY_PROCESS_ROLE must be all, api or worker".into());
    }
    // Validated in every role, as Quarkus does, so a typo fails before the process is split up.
    platform::settings::validate()?;
    let init = match env::args().nth(1).as_deref() {
        Some("init-db") => true,
        None => false,
        Some(_) => return Err("Usage: inventory-backend [init-db]".into()),
    };
    if init {
        create_database(&options).await?;
    }
    let pool = PgPoolOptions::new()
        .max_connections(connections)
        .acquire_timeout(Duration::from_millis(acquire_timeout))
        // The API serves short PostgreSQL queries. JIT compilation dominated catalog latency.
        .connect_with(
            options
                .application_name(&format!("inventory-rust-{role}"))
                .options([("jit", "off"), ("inventory.backend", "rust")]),
        )
        .await?;
    if init {
        initialize_database(&pool, env::var("RUST_DEV_AUTH").as_deref() == Ok("true")).await?;
    } else {
        let address =
            env::var("RUST_BIND_ADDRESS").unwrap_or_else(|_| Ipv4Addr::LOCALHOST.to_string());
        let address: std::net::IpAddr = address.parse()?;
        let port: u16 = env::var("RUST_PORT").map_or(Ok(PORT), |value| value.parse())?;
        let development = env::var("RUST_DEV_AUTH").as_deref() == Ok("true");
        if development && !address.is_loopback() {
            return Err("Development authentication requires a loopback bind address".into());
        }
        let listener = tokio::net::TcpListener::bind((address, port)).await?;
        tracing::info!(%address, port, role = %role, connections, development, "inventory backend listening");
        let mut router = operations::health(pool.clone());
        if role != "worker" {
            // In memory each process has its own quota; API_RATE_LIMIT_BACKEND=redis shares it.
            let budget = platform::api::ApiBudget::from_env()?;
            platform::forwarding::configure()?;
            tracing::info!(
                requests = budget.limit(),
                window_seconds = budget.window().as_secs(),
                backend = budget.backend(),
                "API rate limit per caller"
            );
            router = router.merge(operations::router(
                pool.clone(),
                operations::Auth::configured().await?,
                budget,
            ));
        }
        if role != "api" {
            let jobs = env::var("INVENTORY_WORKER_JOBS").ok();
            operations::start_workers(&pool, jobs.as_deref())?;
        }
        let router = router
            // `API_MAX_BODY_SIZE` like Quarkus; the media upload route sets its own, larger limit.
            .layer(axum::extract::DefaultBodyLimit::max(
                platform::settings::max_body_size()?,
            ))
            .layer(axum::middleware::from_fn_with_state(
                pool,
                operations::observe_request,
            ))
            .layer(operations::cors()?);
        // The peer address identifies anonymous callers for the rate limit.
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await?;
    }
    Ok(())
}

/// Creates the configured database through the server's `postgres` database when it does not exist yet.
async fn create_database(options: &PgConnectOptions) -> Result<(), sqlx::Error> {
    let Some(name) = options.get_database() else {
        return Ok(());
    };
    let mut admin = PgConnection::connect_with(&options.clone().database("postgres")).await?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
            .bind(name)
            .fetch_one(&mut admin)
            .await?;
    if !exists {
        let quoted = name.replace('"', "\"\"");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{quoted}\"")))
            .execute(&mut admin)
            .await?;
        tracing::info!(database = name, "created database");
    }
    admin.close().await
}

#[cfg(test)]
async fn initialize(pool: &PgPool) -> Result<(), sqlx::Error> {
    initialize_database(pool, true).await
}

/// Applies the baseline (and the development seed) to an empty database; an initialized one is left as is.
async fn initialize_database(pool: &PgPool, seed: bool) -> Result<(), sqlx::Error> {
    let initialized: bool =
        sqlx::query_scalar("SELECT to_regclass('public.app_users') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    if initialized {
        tracing::info!("database already initialized");
        return Ok(());
    }
    let mut transaction = pool.begin().await?;
    sqlx::raw_sql(BASELINE).execute(&mut *transaction).await?;
    if seed {
        sqlx::raw_sql(SEED).execute(&mut *transaction).await?;
    }
    transaction.commit().await
}

#[cfg(test)]
mod tests;
