use crate::operations::access::sharing;
use crate::operations::contracts::Role;
use crate::operations::kernel::Ctx;
use crate::operations::kernel::Failure;
use crate::operations::kernel::Page;
use crate::operations::kernel::catalog_changed;
use crate::operations::kernel::like_pattern;
use crate::operations::kernel::timestamp;
use crate::operations::kernel::validated_text;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use sqlx::AssertSqlSafe;
use sqlx::PgConnection;
use sqlx::PgPool;
use sqlx::Postgres;
use sqlx::Transaction;
use uuid::Uuid;

pub(crate) async fn lock_active(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<String, Failure> {
    sqlx::query_scalar(
        "SELECT full_code FROM storage_locations
         WHERE id = $1 AND active AND access_policy_id IS NULL FOR SHARE",
    )
    .bind(id)
    .fetch_optional(&mut **transaction)
    .await?
    .ok_or(Failure::NotFound)
}

/// Locks a location an item or stock command refers to. `private` commands (on private inventory) may
/// use private locations they can edit and, as in Quarkus, any organization location they can see;
/// organization commands need edit rights on an organization location.
pub(crate) async fn lock_for_catalog(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    private: bool,
) -> Result<String, Failure> {
    lock_location(ctx, tx, id, private, private).await
}

/// Locks the parent of a location being created or moved: creating a location needs edit rights on its parent.
async fn lock_parent(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<String, Failure> {
    lock_location(ctx, tx, id, true, false).await
}

async fn lock_location(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    allow_private: bool,
    organization_by_view: bool,
) -> Result<String, Failure> {
    let (code, editable): (String, bool) = sqlx::query_as(
        "SELECT full_code,CASE WHEN access_policy_id IS NULL AND $4 THEN rust_policy_visible(NULL,$2,false)
            ELSE rust_policy_visible(access_policy_id,$2,true) END
        FROM storage_locations WHERE id=$1 AND active
        AND ($3 OR access_policy_id IS NULL) AND rust_policy_visible(access_policy_id,$2,false) FOR SHARE")
        .bind(id).bind(ctx.actor_id()).bind(allow_private).bind(organization_by_view)
        .fetch_optional(&mut **tx).await?.ok_or(Failure::NotFound)?;
    if !editable {
        return Err(Failure::Forbidden(
            "You cannot edit stock or resources in this location",
        ));
    }
    Ok(code)
}

pub(crate) async fn lock_hierarchy(
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('storage_location_hierarchy', 0))")
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

pub(crate) async fn retire(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<(), Failure> {
    let mut transaction = pool.begin().await?;
    sharing::lock_changes(&mut transaction).await?;
    lock_hierarchy(&mut transaction).await?;
    let row: Option<(bool, bool)> = sqlx::query_as(
        "SELECT active,rust_policy_visible(access_policy_id,$2,true) FROM storage_locations
         WHERE id=$1 AND rust_policy_visible(access_policy_id,$2,false) FOR UPDATE",
    )
    .bind(id)
    .bind(ctx.actor_id())
    .fetch_optional(&mut *transaction)
    .await?;
    let (active, editable) = row.ok_or(Failure::NotFound)?;
    if !editable {
        return Err(Failure::Forbidden("You cannot edit this location"));
    }
    if !active {
        return Ok(());
    }
    require_retirable(&mut transaction, id).await?;
    let now = timestamp(&mut transaction).await?;
    sqlx::query("UPDATE storage_locations SET active = false, updated_at = $2 WHERE id = $1")
        .bind(id)
        .bind(now)
        .execute(&mut *transaction)
        .await?;
    catalog_changed(
        ctx,
        &mut transaction,
        "storage-locations",
        id,
        "deleted",
        now,
    )
    .await?;
    transaction.commit().await?;
    Ok(())
}
pub(crate) async fn require_retirable(
    transaction: &mut Transaction<'_, Postgres>,
    id: Uuid,
) -> Result<(), Failure> {
    let has_children: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM storage_locations WHERE parent_location_id = $1 AND active)",
    )
    .bind(id)
    .fetch_one(&mut **transaction)
    .await?;
    if has_children {
        return Err(Failure::Conflict("Retire active child locations first"));
    }
    let open_transfer: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM inventory_transfers
         WHERE (source_location_id = $1 OR destination_location_id = $1)
           AND status NOT IN ('received', 'cancelled'))",
    )
    .bind(id)
    .fetch_one(&mut **transaction)
    .await?;
    if open_transfer {
        return Err(Failure::Conflict(
            "Complete or cancel open transfers before retiring the location",
        ));
    }
    let open_reservation: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM stock_reservations
         WHERE location_id = $1 AND status IN ('active', 'partially_released'))",
    )
    .bind(id)
    .fetch_one(&mut **transaction)
    .await?;
    if open_reservation {
        return Err(Failure::Conflict(
            "Release stock reservations before retiring this location",
        ));
    }
    Ok(())
}

pub(crate) const VIEW:&str="jsonb_build_object(
    'id',l.id,'created',(l.created_at),'updated',(l.updated_at),
    'name',l.name,'code',l.code,'fullCode',case when tree.visible then l.full_code else l.code end,
    'depth',case when tree.visible then tree.depth end,'description',l.description,'active',l.active,
    'parentLocationId',case when parent.id is not null and rust_policy_visible(parent.access_policy_id,$1,false) then parent.id end,
    'rootLocationId',case when tree.visible then tree.root_id end,
    'rootLocationName',case when tree.visible then tree.root_name end,
    'hierarchyPath',case when tree.visible then tree.label else l.name end,
    'latitude',map.latitude,'longitude',map.longitude,'mapZoom',map.map_zoom,
    'mapOverlay',map.map_overlay_url,'overlayBounds',map.overlay_bounds,'mapSourceId',map.id,'mapOutline',l.map_outline,
    'keeperUserId',l.keeper_user_id,'keeperUserName',(select name from app_users where id=l.keeper_user_id),
    'access',rust_inventory_access(l.access_policy_id,$1))";

pub(crate) const RELATIONS:&str="left join storage_locations parent on parent.id=l.parent_location_id
    cross join lateral (
      with recursive branch as (
        select p.id,p.parent_location_id,p.name,p.access_policy_id,p.latitude,p.longitude,p.map_zoom,p.map_overlay_url,p.overlay_bounds,0 as distance
        from storage_locations p where p.id=l.id
        union all select p.id,p.parent_location_id,p.name,p.access_policy_id,p.latitude,p.longitude,p.map_zoom,p.map_overlay_url,p.overlay_bounds,b.distance+1
        from storage_locations p join branch b on p.id=b.parent_location_id where b.distance<16
      )
      select bool_and(rust_policy_visible(access_policy_id,$1,false)) as visible,max(distance) as depth,
        (array_agg(id order by distance desc))[1] as root_id,
        (array_agg(name order by distance desc))[1] as root_name,
        string_agg(name,' / ' order by distance desc) as label,
        (array_agg(id order by distance) filter(where latitude is not null and longitude is not null
          and rust_policy_visible(access_policy_id,$1,false)))[1] as map_id
      from branch
    ) tree cross join lateral (select m.* from storage_locations m
      where m.id=coalesce((select x.id from storage_locations x where x.id=tree.map_id and (tree.visible or x.id=l.id)),l.id)) map";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocationQuery {
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
    #[serde(default)]
    search: String,
    #[serde(default)]
    include_inactive: bool,
    subtree_id: Option<Uuid>,
}

pub(crate) async fn list(
    ctx: &Ctx,
    pool: &PgPool,
    query: LocationQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    let page = Page::new(query.page, query.size);
    let (limit, offset) = page.bounds()?;
    if query.search.chars().count() > 400 {
        return Err(Failure::Invalid("Location search is too long".into()));
    }
    // An inaccessible ancestor only masks the path. Its descendants still have their own access checks.
    let sql=format!("WITH RECURSIVE hidden AS MATERIALIZED (
        SELECT l.id FROM storage_locations l JOIN app_users a ON a.id=$1 AND a.active
        WHERE CASE WHEN l.access_policy_id IS NULL THEN rust_role(a.id,a.role)='tenant'
                   ELSE NOT rust_policy_visible(l.access_policy_id,$1,false) END
    ), hidden_path AS (
        SELECT id FROM hidden
        UNION SELECT l.id FROM storage_locations l JOIN hidden_path h ON h.id=l.parent_location_id
    ), subtree AS (
        SELECT id FROM storage_locations root WHERE id=$4 AND rust_policy_visible(root.access_policy_id,$1,false)
        UNION SELECT l.id FROM storage_locations l JOIN subtree t ON t.id=l.parent_location_id
    ), selected AS MATERIALIZED (
        SELECT l.* FROM storage_locations l
        LEFT JOIN hidden h ON h.id=l.id
        LEFT JOIN hidden_path hp ON hp.id=l.id
        WHERE ($2 OR l.active) AND h.id IS NULL
          AND EXISTS(SELECT 1 FROM app_users WHERE id=$1 AND active)
          AND ($4::uuid IS NULL OR EXISTS(SELECT 1 FROM subtree t WHERE t.id=l.id))
          AND ($3='' OR l.name ILIKE '%'||$3||'%' OR l.code ILIKE '%'||$3||'%'
            OR coalesce(l.description,'') ILIKE '%'||$3||'%')
        ORDER BY CASE WHEN hp.id IS NULL THEN l.full_code ELSE l.code END,l.id
        LIMIT $5 OFFSET $6
    ) SELECT {VIEW} FROM selected l {RELATIONS}
      ORDER BY CASE WHEN tree.visible THEN l.full_code ELSE l.code END,l.id");
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(query.include_inactive)
        .bind(like_pattern(query.search.trim()))
        .bind(query.subtree_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

pub(crate) async fn read(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    view(ctx, &mut *pool.acquire().await?, id).await
}

pub(crate) async fn view(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<Value, Failure> {
    let sql = format!(
        "SELECT {VIEW} FROM storage_locations l {RELATIONS}
        WHERE l.id=$2 AND rust_policy_visible(l.access_policy_id,$1,false)"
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
) -> Result<std::collections::HashMap<Uuid, Value>, Failure> {
    if ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let sql = format!(
        "SELECT l.id,{VIEW} FROM storage_locations l {RELATIONS}
        WHERE l.id=ANY($2) AND rust_policy_visible(l.access_policy_id,$1,false)"
    );
    let rows: Vec<(Uuid, Value)> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(ids)
        .fetch_all(connection)
        .await?;
    Ok(rows.into_iter().collect())
}

pub(crate) async fn names(
    ctx: &Ctx,
    pool: &PgPool,
    ids: &[Uuid],
) -> Result<std::collections::HashMap<Uuid, String>, Failure> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id,name FROM storage_locations WHERE id=ANY($2) AND rust_policy_visible(access_policy_id,$1,false)",
    )
    .bind(ctx.actor_id())
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().collect())
}

/// The fields used to resolve CSV references against visible active locations.
#[derive(Clone, sqlx::FromRow)]
pub(crate) struct LocationReference {
    pub(crate) id: Uuid,
    pub(crate) name: String,
    pub(crate) full_code: String,
    pub(crate) hierarchy_path: String,
}

pub(crate) async fn import_references(
    ctx: &Ctx,
    pool: &PgPool,
) -> Result<Vec<LocationReference>, Failure> {
    let sql = format!(
        "SELECT l.id,l.name,case when tree.visible then l.full_code else l.code end AS full_code,
                case when tree.visible then tree.label else l.name end AS hierarchy_path
         FROM storage_locations l {RELATIONS}
         WHERE l.active AND rust_policy_visible(l.access_policy_id,$1,false)
         ORDER BY full_code,l.id"
    );
    Ok(sqlx::query_as(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .fetch_all(pool)
        .await?)
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MapInput {
    latitude: Option<f64>,
    longitude: Option<f64>,
    map_zoom: Option<i32>,
    map_outline: Option<Vec<[f64; 2]>>,
}

impl MapInput {
    fn validate(&self) -> Result<(), Failure> {
        if self
            .latitude
            .is_some_and(|lat| !(-90.0..=90.0).contains(&lat))
            || self
                .longitude
                .is_some_and(|lon| !(-180.0..=180.0).contains(&lon))
            || self.map_zoom.is_some_and(|zoom| !(0..=22).contains(&zoom))
            || self.map_outline.as_ref().is_some_and(|outline| {
                !(3..=200).contains(&outline.len())
                    || outline.iter().any(|[lat, lon]| {
                        !(-90.0..=90.0).contains(lat) || !(-180.0..=180.0).contains(lon)
                    })
            })
        {
            return Err(Failure::Invalid(
                "Invalid map coordinates, outline or zoom".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocationInput {
    name: String,
    code: Option<String>,
    description: Option<String>,
    #[serde(flatten)]
    map: MapInput,
    #[serde(default, deserialize_with = "nullable_overlay")]
    map_overlay: Option<Option<String>>,
    overlay_bounds: Option<[[f64; 2]; 2]>,
    parent_location_id: Option<Uuid>,
    active: Option<bool>,
    private_resource: Option<bool>,
    #[serde(default)]
    keep_parent: bool,
}

fn nullable_overlay<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(d).map(Some)
}

pub(crate) async fn create(
    ctx: &Ctx,
    pool: &PgPool,
    input: LocationInput,
) -> Result<Value, Failure> {
    save(ctx, pool, None, input).await
}

pub(crate) async fn update(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: LocationInput,
) -> Result<Value, Failure> {
    save(ctx, pool, Some(id), input).await
}

async fn save(
    ctx: &Ctx,
    pool: &PgPool,
    id: Option<Uuid>,
    input: LocationInput,
) -> Result<Value, Failure> {
    let overlay = match input
        .map_overlay
        .as_ref()
        .and_then(|key| key.as_deref())
        .map(str::trim)
        .filter(|key| !key.is_empty())
    {
        Some(key) => {
            Some(crate::operations::media::prepare_attachment(ctx, pool, key, "locations").await?)
        }
        None => None,
    };
    let mut tx = pool.begin().await?;
    lock_tree(&mut tx).await?;
    let id = save_in(ctx, &mut tx, id, input, false, overlay, true).await?;
    let result = view(ctx, &mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

async fn lock_tree(tx: &mut Transaction<'_, Postgres>) -> Result<(), Failure> {
    sharing::lock_changes(tx).await?;
    lock_hierarchy(tx).await?;
    Ok(())
}

/// Saves one location. `announce` records its own `catalog.changed`; a structure save announces only
/// its root once, as Quarkus does.
async fn save_in(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    target: Option<Uuid>,
    input: LocationInput,
    keep_map: bool,
    prepared_overlay: Option<crate::operations::media::Attachment>,
    announce: bool,
) -> Result<Uuid, Failure> {
    let name = validated_text(&input.name, 255, "Location name")?;
    let description = crate::operations::kernel::optional_note(
        input.description.as_deref().unwrap_or_default(),
        255,
        "Location description",
    )?;
    input.map.validate()?;
    if input.overlay_bounds.as_ref().is_some_and(|bounds| {
        bounds
            .iter()
            .any(|[lat, lon]| !(-90.0..=90.0).contains(lat) || !(-180.0..=180.0).contains(lon))
    }) {
        return Err(Failure::Invalid("Invalid overlay bounds".into()));
    }
    let id = target.unwrap_or_else(Uuid::new_v4);
    let existing = if target.is_some() {
        let row:(Option<Uuid>,String,Option<Uuid>,bool,Option<String>,bool)=sqlx::query_as("SELECT access_policy_id,code,
            parent_location_id,active,map_overlay_url,rust_policy_visible(access_policy_id,$2,true)
            FROM storage_locations WHERE id=$1 AND rust_policy_visible(access_policy_id,$2,false) FOR UPDATE")
            .bind(id).bind(ctx.actor_id()).fetch_optional(&mut **tx).await?.ok_or(Failure::NotFound)?;
        if !row.5 {
            return Err(Failure::Forbidden("You cannot edit this location"));
        }
        Some(row)
    } else {
        None
    };
    let previous_parent = existing.as_ref().and_then(|r| r.2);
    let parent = if input.keep_parent {
        previous_parent
    } else {
        input.parent_location_id
    };
    let parent_private = if let Some(parent) = parent {
        if Some(parent) == previous_parent {
            false
        } else {
            let excluded:bool=sqlx::query_scalar("WITH RECURSIVE descendants AS (
              SELECT $1::uuid id UNION SELECT c.id FROM storage_locations c JOIN descendants d ON c.parent_location_id=d.id
            ) SELECT EXISTS (SELECT 1 FROM descendants WHERE id=$2)").bind(id).bind(parent).fetch_one(&mut **tx).await?;
            if excluded {
                return Err(Failure::Conflict("A location cannot be its own ancestor"));
            }
            lock_parent(ctx, tx, parent).await?;
            sqlx::query_scalar(
                "SELECT access_policy_id IS NOT NULL FROM storage_locations WHERE id=$1",
            )
            .bind(parent)
            .fetch_one(&mut **tx)
            .await?
        }
    } else {
        false
    };
    let private = match &existing {
        Some(row) => {
            let private = row.0.is_some();
            if input.private_resource.is_some_and(|v| v != private) || (!private && parent_private)
            {
                return Err(Failure::Invalid(
                    "Private branches require private locations".into(),
                ));
            }
            private
        }
        None => {
            input
                .private_resource
                .unwrap_or(ctx.actor.account.role < Role::WarehouseCrew)
                || parent_private
        }
    };
    let code = sibling_unique_code(
        ctx,
        tx,
        id,
        parent,
        input.code.as_deref(),
        existing.as_ref().map(|row| row.1.as_str()),
        &name,
    )
    .await?;
    let full_code = if let Some(parent) = parent {
        let prefix: String =
            sqlx::query_scalar("SELECT full_code FROM storage_locations WHERE id=$1")
                .bind(parent)
                .fetch_one(&mut **tx)
                .await?;
        format!("{prefix}-{code}")
    } else {
        code.clone()
    };
    if full_code.len() > 400 || full_code.split('-').count() > 16 {
        return Err(Failure::Invalid(
            "Storage hierarchy exceeds its code length or depth limit".into(),
        ));
    }
    let now = timestamp(tx).await?;
    let policy = match &existing {
        Some(row) => row.0,
        None => sharing::creation_policy(ctx, tx, private, parent, now).await?,
    };
    let active = input
        .active
        .unwrap_or(existing.as_ref().is_none_or(|r| r.3));
    if !active && existing.as_ref().is_some_and(|r| r.3) {
        require_retirable(tx, id).await?;
    }
    if let Some(parent) = parent.filter(|_| active) {
        let parent_active: bool =
            sqlx::query_scalar("SELECT active FROM storage_locations WHERE id=$1")
                .bind(parent)
                .fetch_one(&mut **tx)
                .await?;
        if !parent_active {
            return Err(Failure::Conflict("Restore the parent location first"));
        }
    }
    let known_overlay = existing.as_ref().and_then(|r| r.4.clone());
    // A sent overlay is attached (a staged upload moves under the location); an omitted one is kept.
    let overlay = match prepared_overlay {
        Some(attachment) => Some(
            crate::operations::media::attach_to_record(ctx, tx, &attachment, "locations", id)
                .await?,
        ),
        None if input.map_overlay.is_some() => None,
        None => known_overlay.clone(),
    };
    if let Some(previous) = known_overlay.filter(|previous| Some(previous) != overlay.as_ref()) {
        crate::operations::media::discard(tx, &previous).await?;
    }
    let map = json!({"latitude":input.map.latitude,"longitude":input.map.longitude,
        "zoom":input.map.map_zoom,"outline":input.map.map_outline,"overlay":overlay,"bounds":input.overlay_bounds});
    let result=sqlx::query("INSERT INTO storage_locations (id,name,code,full_code,description,parent_location_id,
            active,access_policy_id,created_at,updated_at,latitude,longitude,map_zoom,map_outline,map_overlay_url,overlay_bounds)
        VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$9,($10->>'latitude')::double precision,($10->>'longitude')::double precision,
            coalesce(($10->>'zoom')::int,16),nullif($10->'outline','null'),$10->>'overlay',nullif($10->'bounds','null'))
        ON CONFLICT (id) DO UPDATE SET name=excluded.name,code=excluded.code,full_code=excluded.full_code,
            description=excluded.description,parent_location_id=excluded.parent_location_id,active=excluded.active,
            updated_at=excluded.updated_at,
            latitude=case when $11 then storage_locations.latitude else excluded.latitude end,
            longitude=case when $11 then storage_locations.longitude else excluded.longitude end,
            map_zoom=case when $11 then storage_locations.map_zoom else excluded.map_zoom end,
            map_outline=case when $11 then storage_locations.map_outline else excluded.map_outline end,
            map_overlay_url=excluded.map_overlay_url,
            overlay_bounds=case when $11 then storage_locations.overlay_bounds else excluded.overlay_bounds end")
        .bind(id).bind(name).bind(code).bind(full_code).bind(description).bind(parent).bind(active)
        .bind(policy).bind(now).bind(map).bind(keep_map).execute(&mut **tx).await;
    if let Err(error) = result {
        if error
            .as_database_error()
            .is_some_and(|e| e.is_unique_violation())
        {
            return Err(Failure::Conflict(
                "This location code is already in use in this branch",
            ));
        }
        return Err(error.into());
    }
    if target.is_some() {
        refresh_descendants(tx, id, previous_parent != parent, now).await?;
    }
    if announce {
        let action = if target.is_some() {
            "updated"
        } else {
            "created"
        };
        catalog_changed(ctx, tx, "storage-locations", id, action, now).await?;
    }
    Ok(id)
}

async fn refresh_descendants(
    tx: &mut Transaction<'_, Postgres>,
    root: Uuid,
    reparented: bool,
    now: i64,
) -> Result<(), Failure> {
    let too_long:bool=sqlx::query_scalar("WITH RECURSIVE subtree AS (
        SELECT id,full_code::text AS path FROM storage_locations WHERE id=$1
        UNION ALL SELECT l.id,t.path||'-'||l.code FROM storage_locations l JOIN subtree t ON l.parent_location_id=t.id
    ) SELECT EXISTS (SELECT 1 FROM subtree WHERE length(path)>400 OR cardinality(string_to_array(path,'-'))>16)")
        .bind(root).fetch_one(&mut **tx).await?;
    if too_long {
        return Err(Failure::Invalid(
            "Storage hierarchy exceeds its code length or depth limit".into(),
        ));
    }
    sqlx::query("WITH RECURSIVE subtree AS (
        SELECT id,full_code::text AS path FROM storage_locations WHERE id=$1
        UNION ALL SELECT l.id,t.path||'-'||l.code FROM storage_locations l JOIN subtree t ON l.parent_location_id=t.id
    ) UPDATE storage_locations l SET full_code=t.path,updated_at=$2 FROM subtree t WHERE l.id=t.id AND l.full_code<>t.path")
        .bind(root).bind(now).execute(&mut **tx).await?;
    if !reparented {
        return Ok(());
    }
    let rows:Vec<(Uuid,Option<Uuid>)>=sqlx::query_as("WITH RECURSIVE subtree AS (
        SELECT id,parent_location_id,access_policy_id FROM storage_locations WHERE id=$1
        UNION ALL SELECT l.id,l.parent_location_id,l.access_policy_id FROM storage_locations l JOIN subtree t ON l.parent_location_id=t.id
    ) SELECT access_policy_id,parent_location_id FROM subtree WHERE access_policy_id IS NOT NULL
      UNION ALL SELECT i.access_policy_id,i.storage_location_id FROM items i JOIN subtree t ON t.id=i.storage_location_id
      WHERE i.access_policy_id IS NOT NULL").bind(root).fetch_all(&mut **tx).await?;
    for (policy, parent) in rows {
        sharing::inherit_location(tx, policy, parent, now).await?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StructureInput {
    id: Option<Uuid>,
    name: String,
    code: Option<String>,
    description: Option<String>,
    private_resource: Option<bool>,
    map: Option<MapInput>,
    #[serde(default)]
    sections: Vec<Child>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Child {
    id: Option<Uuid>,
    name: String,
    code: Option<String>,
    description: Option<String>,
    map: Option<MapInput>,
    #[serde(default)]
    children: Vec<Child>,
}

pub(crate) async fn structure(
    ctx: &Ctx,
    pool: &PgPool,
    input: StructureInput,
) -> Result<Value, Failure> {
    let mut tx = pool.begin().await?;
    lock_tree(&mut tx).await?;
    let keep_map = input.map.is_none();
    let location = LocationInput {
        name: input.name,
        code: input.code,
        description: input.description,
        map: input.map.unwrap_or_default(),
        map_overlay: None,
        overlay_bounds: None,
        parent_location_id: None,
        active: None,
        private_resource: input.private_resource,
        keep_parent: false,
    };
    let root = save_in(ctx, &mut tx, input.id, location, keep_map, None, false).await?;
    let root_private: bool = sqlx::query_scalar(
        "SELECT access_policy_id IS NOT NULL FROM storage_locations WHERE id=$1",
    )
    .bind(root)
    .fetch_one(&mut *tx)
    .await?;
    let mut work = input
        .sections
        .into_iter()
        .rev()
        .map(|node| (root, node))
        .collect::<Vec<_>>();
    let mut visited = std::collections::BTreeSet::from([root]);
    let mut count = 0;
    while let Some((parent, node)) = work.pop() {
        count += 1;
        if count > 999 || node.id.is_some_and(|id| !visited.insert(id)) {
            return Err(Failure::Invalid(
                "Use up to 999 distinct locations per structure".into(),
            ));
        }
        if let Some(id) = node.id {
            let current: Option<Uuid> =
                sqlx::query_scalar("SELECT parent_location_id FROM storage_locations WHERE id=$1")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or(Failure::NotFound)?;
            if current != Some(parent) {
                return Err(Failure::Invalid(
                    "Existing locations must belong to the edited branch".into(),
                ));
            }
        }
        let keep_map = node.map.is_none();
        let id = save_in(
            ctx,
            &mut tx,
            node.id,
            LocationInput {
                name: node.name,
                code: node.code,
                description: node.description,
                map: node.map.unwrap_or_default(),
                map_overlay: None,
                overlay_bounds: None,
                parent_location_id: Some(parent),
                active: None,
                private_resource: node.id.is_none().then_some(root_private),
                keep_parent: false,
            },
            keep_map,
            None,
            false,
        )
        .await?;
        work.extend(node.children.into_iter().rev().map(|child| (id, child)));
    }
    let now = crate::operations::kernel::timestamp(&mut tx).await?;
    catalog_changed(ctx, &mut tx, "storage-locations", root, "updated", now).await?;
    let sql = format!(
        "WITH RECURSIVE subtree AS (
        SELECT id FROM storage_locations WHERE id=$2 UNION
        SELECT c.id FROM storage_locations c JOIN subtree p ON p.id=c.parent_location_id
    ) SELECT {VIEW} FROM storage_locations l JOIN subtree st ON st.id=l.id {RELATIONS}
      WHERE rust_policy_visible(l.access_policy_id,$1,false) ORDER BY l.full_code,l.id"
    );
    let result = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(ctx.actor_id())
        .bind(root)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Value::Array(result))
}

/// Java `LocationHierarchyService.deriveCode`: umlauts transliterated, one word gives its first four letters,
/// several words give their initials, and digits are appended.
fn derive_code(name: &str) -> String {
    let ascii: String = name
        .replace('ä', "ae")
        .replace('ö', "oe")
        .replace('ü', "ue")
        .replace('Ä', "Ae")
        .replace('Ö', "Oe")
        .replace('Ü', "Ue")
        .replace('ß', "ss")
        .chars()
        .map(|c| match c {
            'à'..='å' | 'ā' => 'a',
            'À'..='Å' => 'A',
            'è'..='ë' => 'e',
            'È'..='Ë' => 'E',
            'ì'..='ï' => 'i',
            'Ì'..='Ï' => 'I',
            'ò'..='ö' => 'o',
            'Ò'..='Ö' => 'O',
            'ù'..='ü' => 'u',
            'Ù'..='Ü' => 'U',
            'ç' => 'c',
            'Ç' => 'C',
            'ñ' => 'n',
            'Ñ' => 'N',
            c if c.is_ascii() => c,
            _ => ' ',
        })
        .collect();
    let words: Vec<&str> = ascii
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let letters: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| !w.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    let digits: String = words
        .iter()
        .copied()
        .filter(|w| w.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    let head: String = if letters.len() == 1 && digits.is_empty() {
        letters[0].chars().take(4).collect()
    } else {
        letters.iter().filter_map(|w| w.chars().next()).collect()
    };
    let mut code = format!("{head}{digits}").to_ascii_uppercase();
    if code.is_empty() {
        code = "LOC".into();
    }
    code.chars().take(32).collect()
}

/// An explicit code must be free among the visible siblings; a derived code is numbered until it is.
async fn sibling_unique_code(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    parent: Option<Uuid>,
    requested: Option<&str>,
    current: Option<&str>,
    name: &str,
) -> Result<String, Failure> {
    let explicit = requested.map(str::trim).filter(|code| !code.is_empty());
    let base = explicit.map_or_else(|| derive_code(name), str::to_ascii_uppercase);
    if base.is_empty()
        || base.len() > 32
        || !base
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.'))
    {
        return Err(Failure::Invalid(
            "Location code may only contain A-Z, 0-9, '_' and '.' (max. 32 characters)".into(),
        ));
    }
    let taken: std::collections::HashSet<String> = sqlx::query_scalar(
        "SELECT upper(code) FROM storage_locations WHERE parent_location_id IS NOT DISTINCT FROM $1 AND id<>$2
           AND code IS NOT NULL AND rust_policy_visible(access_policy_id,$3,false)",
    )
    .bind(parent)
    .bind(id)
    .bind(ctx.actor_id())
    .fetch_all(&mut **tx)
    .await?
    .into_iter()
    .collect();
    if explicit.is_none()
        && let Some(current) = current.filter(|code| !taken.contains(&code.to_ascii_uppercase()))
    {
        return Ok(current.to_owned());
    }
    if !taken.contains(&base) {
        return Ok(base);
    }
    if explicit.is_some() {
        return Err(Failure::Conflict(
            "Location code is already used on this level",
        ));
    }
    Ok((2..)
        .map(|n| format!("{base}_{n}"))
        .find(|code| !taken.contains(code))
        .expect("free suffix"))
}

/// Location view of `id_sql` for embedding in other projections (`$1` is the actor).
pub(crate) fn view_of(id_sql: &str) -> String {
    format!("(SELECT {VIEW} FROM storage_locations l {RELATIONS} WHERE l.id={id_sql})")
}
