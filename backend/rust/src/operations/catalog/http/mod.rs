pub(crate) mod assemblies;
pub(crate) mod assets;
pub(crate) mod item_assets;
pub(crate) mod items;

use axum::Router;
use sqlx::PgPool;

pub(crate) fn routes() -> Router<PgPool> {
    Router::new()
        .merge(assemblies::routes())
        .merge(assets::routes())
        .merge(item_assets::routes())
        .merge(items::routes())
}
