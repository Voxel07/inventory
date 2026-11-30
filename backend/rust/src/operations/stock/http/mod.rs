pub(crate) mod counts;
pub(crate) mod custody;
pub(crate) mod damage;
pub(crate) mod levels;
pub(crate) mod lots;
pub(crate) mod movements;
pub(crate) mod repairs;

use axum::Router;
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .merge(counts::routes())
        .merge(custody::routes())
        .merge(damage::routes())
        .merge(levels::routes())
        .merge(lots::routes())
        .merge(movements::routes())
        .merge(repairs::routes())
}
