pub(crate) mod lifecycle;
pub(crate) mod privacy;

use axum::Router;
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .merge(lifecycle::routes())
        .merge(privacy::routes())
}
