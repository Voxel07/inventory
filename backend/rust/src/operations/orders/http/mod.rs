pub(crate) mod coordination;
pub(crate) mod item_requests;
pub(crate) mod management;
pub(crate) mod return_review;

use axum::Router;
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .merge(coordination::routes())
        .merge(item_requests::routes())
        .merge(management::routes())
        .merge(return_review::routes())
}
