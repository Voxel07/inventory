pub(crate) mod events;
pub(crate) mod logistics;

use axum::Router;
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .merge(events::routes())
        .merge(logistics::routes())
}
