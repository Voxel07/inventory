pub(crate) mod csv_import;

use axum::Router;
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    csv_import::routes()
}
