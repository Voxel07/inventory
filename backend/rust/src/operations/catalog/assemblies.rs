use crate::operations::access::sharing;
use crate::operations::contracts::Assembly;
use crate::operations::contracts::AssemblyInput;
use crate::operations::contracts::AssemblyLine;
use crate::operations::contracts::ItemQuantity;
use crate::operations::contracts::Role;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::kernel::Page;
use crate::operations::kernel::catalog_changed;
use crate::operations::kernel::commands;
use crate::operations::kernel::like_pattern;
use crate::operations::kernel::optional_note;
use crate::operations::kernel::timestamp;
use crate::operations::kernel::validated_text;
use serde::Deserialize;
use serde_json::Value;
use sqlx::AssertSqlSafe;
use sqlx::PgConnection;
use sqlx::PgPool;
use std::collections::BTreeMap;
use uuid::Uuid;

const COLUMNS: &str = "a.id, a.name, a.category, a.description,
    (SELECT COALESCE(jsonb_agg(jsonb_build_object('itemId', i.id, 'sku', i.sku,
        'name', i.name, 'quantity', line.quantity) ORDER BY lower(i.name), i.id), '[]')
     FROM assembly_items line JOIN items i ON i.id = line.item_id
     WHERE line.assembly_id = a.id) AS lines";

type AssemblyRow = (
    Uuid,
    String,
    Option<String>,
    Option<String>,
    sqlx::types::Json<Vec<AssemblyLine>>,
    bool,
);

fn from_row((id, name, category, description, lines, can_edit): AssemblyRow) -> Assembly {
    Assembly {
        can_edit,
        id,
        name,
        category,
        description,
        lines: lines.0,
    }
}

pub(crate) fn accessible(actor: &str) -> String {
    let items = format!("rust_policy_visible(i.access_policy_id,{actor},false)");
    format!(
        "a.active AND rust_policy_visible(a.access_policy_id,{actor},false)
         AND NOT EXISTS (SELECT 1 FROM assembly_items line WHERE line.assembly_id = a.id
             AND NOT EXISTS (SELECT 1 FROM items i WHERE i.id = line.item_id AND i.active AND {items}))"
    )
}

async fn load(ctx: &Ctx, connection: &mut PgConnection, id: Uuid) -> Result<Assembly, Failure> {
    let sql = format!(
        "SELECT {COLUMNS},rust_policy_visible(a.access_policy_id,$2,true) FROM assemblies a WHERE a.id = $1 AND {}",
        accessible("$2")
    );
    let row: AssemblyRow = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)?;
    Ok(from_row(row))
}

pub(crate) async fn save_in(
    ctx: &Ctx,
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Option<Uuid>,
    input: AssemblyInput,
) -> Result<Assembly, Failure> {
    let name = validated_text(&input.name, 255, "Assembly name")?;
    let category = optional_text(input.category, "Category")?;
    let description = optional_text(input.description, "Description")?;
    if !(1..=1000).contains(&input.lines.len()) {
        return Err(Failure::Invalid(
            "An assembly needs between 1 and 1000 components".into(),
        ));
    }
    let mut recipe = BTreeMap::new();
    for line in input.lines {
        if line.quantity < 1 || recipe.insert(line.item_id, line.quantity).is_some() {
            return Err(Failure::Invalid(
                "Use a positive quantity and one line per item".into(),
            ));
        }
    }
    let (ids, quantities): (Vec<Uuid>, Vec<i32>) = recipe.into_iter().unzip();

    sharing::lock_changes(transaction).await?;
    let target = id.unwrap_or_else(Uuid::new_v4);
    let now = timestamp(transaction).await?;
    let policy = if id.is_some() {
        lock_editable(ctx, transaction, target).await?
    } else {
        sharing::creation_policy(ctx, transaction, input.private_resource, None, now).await?
    };
    // Public assemblies must use public components. Private recipes require component visibility.
    let items = "rust_policy_visible(i.access_policy_id,$2,false)";
    let lock_components = format!(
        "SELECT i.id FROM items i WHERE i.id=ANY($1) AND i.active AND {items}
         AND ($3 OR i.access_policy_id IS NULL) ORDER BY i.id FOR SHARE"
    );
    let available: Vec<Uuid> = sqlx::query_scalar(sqlx::AssertSqlSafe(lock_components))
        .bind(&ids)
        .bind(ctx.actor_id())
        .bind(policy.is_some())
        .fetch_all(&mut **transaction)
        .await?;
    if available.len() != ids.len() {
        let known: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM items i WHERE i.id=ANY($1) AND rust_policy_visible(i.access_policy_id,$2,false)",
        )
        .bind(&ids)
        .bind(ctx.actor_id())
        .fetch_one(&mut **transaction)
        .await?;
        if known < ids.len() as i64 {
            return Err(Failure::NotFound);
        }
        return Err(Failure::Conflict(
            "Every component must be an active item available in the catalog",
        ));
    }

    let action = if id.is_some() {
        sqlx::query(
            "UPDATE assemblies SET name = $2, category = $3, description = $4, updated_at = $5 WHERE id = $1",
        )
        .bind(target).bind(name).bind(category).bind(description).bind(now)
        .execute(&mut **transaction).await?;
        sqlx::query("DELETE FROM assembly_items WHERE assembly_id = $1")
            .bind(target)
            .execute(&mut **transaction)
            .await?;
        "updated"
    } else {
        sqlx::query(
            "INSERT INTO assemblies (id, name, category, description, created_at, updated_at, active, event_tags, access_policy_id)
             VALUES ($1, $2, $3, $4, $5, $5, true, '[]', $6)",
        )
        .bind(target).bind(name).bind(category).bind(description).bind(now).bind(policy)
        .execute(&mut **transaction).await?;
        "created"
    };

    sqlx::query(
        "INSERT INTO assembly_items (assembly_id, item_id, quantity)
         SELECT $1, item_id, quantity FROM unnest($2::uuid[], $3::integer[]) AS recipe(item_id, quantity)",
    )
    .bind(target).bind(ids).bind(quantities).execute(&mut **transaction).await?;
    let assembly = load(ctx, transaction, target).await?;
    catalog_changed(ctx, transaction, "assemblies", target, action, now).await?;
    Ok(assembly)
}

async fn lock_editable(
    ctx: &Ctx,
    transaction: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> Result<Option<Uuid>, Failure> {
    let scope = accessible("$2");
    let sql = format!(
        "SELECT a.access_policy_id,rust_policy_visible(a.access_policy_id,$2,true)
        FROM assemblies a WHERE a.id=$1 AND {scope} FOR UPDATE OF a"
    );
    let row: Option<(Option<Uuid>, bool)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_optional(&mut **transaction)
        .await?;
    let (policy, editable) = row.ok_or(Failure::NotFound)?;
    if !editable {
        return Err(Failure::Forbidden("You cannot edit this assembly"));
    }
    Ok(policy)
}

pub(crate) async fn retire(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<(), Failure> {
    let mut transaction = pool.begin().await?;
    sharing::lock_changes(&mut transaction).await?;
    lock_editable(ctx, &mut transaction, id).await?;
    let now = timestamp(&mut transaction).await?;
    let result = sqlx::query(
        "UPDATE assemblies SET active = false, updated_at = $2
         WHERE id = $1 AND active",
    )
    .bind(id)
    .bind(now)
    .execute(&mut *transaction)
    .await?;
    if result.rows_affected() == 0 {
        return Err(Failure::NotFound);
    }
    catalog_changed(ctx, &mut transaction, "assemblies", id, "deleted", now).await?;
    transaction.commit().await?;
    Ok(())
}

fn optional_text(value: Option<String>, label: &str) -> Result<Option<String>, Failure> {
    value
        .filter(|value| !value.trim().is_empty())
        .map(|value| validated_text(&value, 255, label))
        .transpose()
}

const VIEW:&str="jsonb_build_object('id',a.id,'created',(a.created_at),'updated',(a.updated_at),
    'name',a.name,'category',a.category,'subcategory',a.subcategory,'description',a.description,'hint',a.hint,
    'image',a.image_object_key,'eventTypes',a.event_tags,'itemIds',recipe.ids,'itemQuantities',recipe.quantities,
    'access',rust_inventory_access(a.access_policy_id,$1))";
const RECIPE: &str = "cross join lateral (
  select coalesce(jsonb_agg(c.item_id order by c.item_id),'[]') ids,
         coalesce(jsonb_object_agg(c.item_id,c.quantity),'{}') quantities
  from assembly_items c where c.assembly_id=a.id
) recipe";

/// Assembly view with the visible component items (`expand.itemIds`), as in the Quarkus contract.
fn view_sql() -> String {
    let item = crate::operations::catalog::items::item_columns_without_stock();
    let joins = crate::operations::catalog::items::ITEM_JOINS;
    format!("{VIEW} || jsonb_build_object('expand',jsonb_build_object('itemIds',coalesce((
        select jsonb_agg({item} order by c.item_id) from assembly_items c join items i on i.id=c.item_id {joins}
        where c.assembly_id=a.id and i.active and rust_policy_visible(i.access_policy_id,$1,false)),'[]')))")
}

#[derive(Deserialize)]
pub(crate) struct AssemblyQuery {
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
    #[serde(default)]
    search: String,
    #[serde(default)]
    mine: bool,
}

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    query: AssemblyQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let page = Page::new(query.page, query.size);
    let (limit, offset) = page.bounds()?;
    if query.search.chars().count() > 255 {
        return Err(Failure::Invalid("Assembly search is too long".into()));
    }
    let visible = accessible("$1");
    let sql=format!("WITH page AS MATERIALIZED (
        SELECT a.* FROM assemblies a WHERE {visible}
          AND (not $2 OR EXISTS(SELECT 1 FROM inventory_access_policies p WHERE p.id=a.access_policy_id AND p.owner_user_id=$1))
          AND ($3='' OR a.name ILIKE '%'||$3||'%' OR a.category ILIKE '%'||$3||'%')
        ORDER BY a.created_at DESC,a.id LIMIT $4 OFFSET $5
    ) SELECT {VIEW} || jsonb_build_object('expand',jsonb_build_object('itemIds','[]'::jsonb))
      FROM page a {RECIPE} ORDER BY a.created_at DESC,a.id");
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(query.mine)
        .bind(like_pattern(query.search.trim()))
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

pub(crate) async fn view(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Value, Failure> {
    let scope = accessible("$1");
    let sql = format!(
        "SELECT {view} FROM assemblies a {RECIPE} WHERE a.id=$2 AND {scope}",
        view = view_sql()
    );
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(id)
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)
}

pub(crate) async fn views(
    ctx: &Ctx,
    connection: &mut PgConnection,
    ids: &[Uuid],
) -> Result<Vec<Value>, Failure> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let scope = accessible("$1");
    let sql = format!(
        "SELECT {view} FROM unnest($2::uuid[]) WITH ORDINALITY AS requested(id,ordinal)
        JOIN assemblies a ON a.id=requested.id {RECIPE} WHERE {scope} ORDER BY requested.ordinal",
        view = view_sql()
    );
    Ok(sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(ids)
        .fetch_all(connection)
        .await?)
}

pub(crate) async fn read(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    view(ctx, &mut *pool.acquire().await?, id).await
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Input {
    name: String,
    category: Option<String>,
    subcategory: Option<String>,
    description: Option<String>,
    hint: Option<String>,
    event_types: Option<Vec<String>>,
    item_quantities: std::collections::BTreeMap<Uuid, i32>,
    image: Option<String>,
    #[serde(default)]
    remove_image: bool,
    private_resource: Option<bool>,
}

pub(crate) async fn create(ctx: &Ctx, pool: &PgPool, input: Input) -> Result<Value, Failure> {
    save(ctx, pool, None, input, None).await
}

pub(crate) async fn create_command(
    ctx: &Ctx,
    pool: &PgPool,
    input: Input,
    command: Uuid,
) -> Result<Value, Failure> {
    save(ctx, pool, None, input, Some(command)).await
}

pub(crate) async fn update(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Input,
) -> Result<Value, Failure> {
    save(ctx, pool, Some(id), input, None).await
}

async fn save(
    ctx: &Ctx,
    pool: &PgPool,
    id: Option<Uuid>,
    input: Input,
    command: Option<Uuid>,
) -> Result<Value, Failure> {
    // Bean-validation constraints of the Quarkus `AssemblyInput`.
    if input.item_quantities.is_empty() {
        return Err(Failure::Validation(
            "itemQuantities: must not be empty".into(),
        ));
    }
    if input.item_quantities.values().any(|quantity| *quantity < 1) {
        return Err(Failure::Validation(
            "itemQuantities: quantities must be positive".into(),
        ));
    }
    let attachment = match input
        .image
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        Some(key) => crate::operations::media::prepare_attachment(ctx, pool, key, "assemblies")
            .await
            .map(Some),
        None => Ok(None),
    };
    let mut tx = pool.begin().await?;
    if let Some(key) = command {
        commands::lock(&mut tx, key).await?;
        if let Some(id) = commands::result(ctx, &mut tx, key, "csv.assembly", &Value::Null).await? {
            return view(ctx, &mut tx, id).await;
        }
    }
    crate::operations::access::sharing::lock_changes(&mut tx).await?;
    let previous = if let Some(id) = id {
        Some(sqlx::query_as::<_,(bool,Option<String>)>("SELECT access_policy_id IS NOT NULL,image_object_key
            FROM assemblies WHERE id=$1 AND active AND rust_policy_visible(access_policy_id,$2,false)").bind(id).bind(ctx.actor_id())
            .fetch_optional(&mut *tx).await?.ok_or(Failure::NotFound)?)
    } else {
        None
    };
    let private = previous.as_ref().map(|p| p.0).unwrap_or_else(|| {
        input
            .private_resource
            .unwrap_or(ctx.actor.account.role < Role::WarehouseCrew)
    });
    if input.private_resource.is_some_and(|flag| flag != private) {
        return Err(Failure::Invalid(
            "Assembly ownership is set at creation".into(),
        ));
    }
    let previous_image = previous.and_then(|p| p.1);
    let requested_image = attachment?;
    let remove_image = input.remove_image;
    let tags = input.event_types.unwrap_or_default();
    if tags.len() > 100
        || tags
            .iter()
            .any(|s| s.trim().is_empty() || s.len() > 255 || s.contains('\0'))
    {
        return Err(Failure::Invalid("Invalid assembly event types".into()));
    }
    let subcategory = optional_note(
        input.subcategory.as_deref().unwrap_or_default(),
        255,
        "Subcategory",
    )?;
    let hint = optional_note(input.hint.as_deref().unwrap_or_default(), 255, "Hint")?;
    let assembly = save_in(
        ctx,
        &mut tx,
        id,
        AssemblyInput {
            private_resource: private,
            name: input.name,
            category: input.category,
            description: input.description,
            lines: input
                .item_quantities
                .into_iter()
                .map(|(item_id, quantity)| ItemQuantity { item_id, quantity })
                .collect(),
        },
    )
    .await?;
    let image = match requested_image {
        Some(key) => Some(
            crate::operations::media::attach_to_record(
                ctx,
                &mut tx,
                &key,
                "assemblies",
                assembly.id,
            )
            .await?,
        ),
        None if remove_image => None,
        None => previous_image.clone(),
    };
    if let Some(previous) = previous_image.filter(|previous| Some(previous) != image.as_ref()) {
        crate::operations::media::discard(&mut tx, &previous).await?;
    }
    sqlx::query("UPDATE assemblies SET subcategory=$2,hint=$3,event_tags=$4,image_object_key=$5 WHERE id=$1")
        .bind(assembly.id).bind(subcategory).bind(hint).bind(sqlx::types::Json(tags)).bind(image).execute(&mut *tx).await?;
    let result = view(ctx, &mut tx, assembly.id).await?;
    if let Some(key) = command {
        let now = timestamp(&mut tx).await?;
        commands::record(
            ctx,
            &mut tx,
            key,
            "csv.assembly",
            Value::Null,
            &assembly.id,
            now,
        )
        .await?;
    }
    tx.commit().await?;
    Ok(result)
}
