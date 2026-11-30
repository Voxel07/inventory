pub(crate) mod planning;
pub(crate) mod purchase_orders;
pub(crate) mod sources;
pub(crate) mod vendors;

use axum::Router;
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .merge(planning::routes())
        .merge(purchase_orders::routes())
        .merge(sources::routes())
        .merge(vendors::routes())
}
