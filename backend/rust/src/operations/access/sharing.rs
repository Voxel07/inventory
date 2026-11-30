use std::collections::BTreeSet;

use crate::operations::contracts::{
    GroupDeletion, GroupInput, Person, Role, Sharing, SharingGroup, SharingInput,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres, Transaction, types::Json as SqlJson};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::{
    auth::{self},
    kernel::Failure,
    kernel::Page,
    kernel::timestamp,
    kernel::validated_text,
};

pub(crate) async fn lock_changes(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('rust_inventory_sharing',0))")
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Keeps authorization and the storage hierarchy stable during a single-item addition.
pub(crate) async fn guard_changes(tx: &mut Transaction<'_, Postgres>) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('rust_inventory_sharing',0))",
    )
    .execute(&mut **tx)
    .await?;
    Ok(())
}

pub(crate) async fn creation_policy(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    private: bool,
    parent: Option<Uuid>,
    now: i64,
) -> Result<Option<Uuid>, Failure> {
    let actor = ctx.actor.clone();
    if !private {
        actor.require(Role::WarehouseCrew)?;
        return Ok(None);
    }
    if !actor.creates_inventory() {
        return Err(Failure::Forbidden(
            "Read-only accounts cannot create private inventory",
        ));
    }
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO inventory_access_policies(id,created_at,updated_at,owner_user_id,revision)
        VALUES ($1,$2,$2,$3,0)",
    )
    .bind(id)
    .bind(now)
    .bind(actor.account.id)
    .execute(&mut **tx)
    .await?;
    inherit_location(tx, id, parent, now).await?;
    Ok(Some(id))
}

pub(crate) async fn inherit_location(
    tx: &mut Transaction<'_, Postgres>,
    policy: Uuid,
    location: Option<Uuid>,
    now: i64,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM inventory_access_links WHERE policy_id=$1")
        .bind(policy)
        .execute(&mut **tx)
        .await?;
    if let Some(location) = location {
        sqlx::query("WITH RECURSIVE locations AS (
            SELECT id,parent_location_id,access_policy_id FROM storage_locations WHERE id=$2
            UNION
            SELECT p.id,p.parent_location_id,p.access_policy_id FROM storage_locations p
            JOIN locations l ON l.parent_location_id=p.id
        ) INSERT INTO inventory_access_links (id,created_at,updated_at,policy_id,ancestor_policy_id)
          SELECT gen_random_uuid(),$3,$3,$1,access_policy_id FROM locations WHERE access_policy_id IS NOT NULL
          ON CONFLICT (policy_id,ancestor_policy_id) DO NOTHING")
            .bind(policy).bind(location).bind(now).execute(&mut **tx).await?;
    }
    Ok(())
}

pub(crate) fn location_visible(id: &str, actor: &str) -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM storage_locations gate WHERE gate.id={id}
        AND NOT rust_policy_visible(gate.access_policy_id,{actor},false))"
    )
}

pub(crate) async fn people(pool: &PgPool) -> Result<Vec<Person>, Failure> {
    let rows: Vec<(Uuid, String, bool)> =
        sqlx::query_as("SELECT id,name,active FROM app_users WHERE active ORDER BY lower(name),id")
            .fetch_all(pool)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(id, name, active)| Person { id, name, active })
        .collect())
}

const GROUP_COLUMNS: &str = "g.id,g.name,g.revision,g.owner_user_id,(select name from app_users where id=g.owner_user_id),
    ($2 OR g.owner_user_id IS NOT DISTINCT FROM $1) AS can_manage,
    CASE WHEN $2 OR g.owner_user_id IS NOT DISTINCT FROM $1 OR EXISTS (
        SELECT 1 FROM inventory_access_group_members m WHERE m.group_id=g.id AND m.user_id=$1
    ) THEN (SELECT coalesce(jsonb_agg(jsonb_build_object('id',u.id,'name',u.name,'active',u.active)
        ORDER BY lower(u.name),u.id),'[]') FROM inventory_access_group_members m JOIN app_users u ON u.id=m.user_id
        WHERE m.group_id=g.id) ELSE '[]'::jsonb END";
const GROUP_VISIBLE: &str = "($2 OR g.owner_user_id IS NULL OR g.owner_user_id=$1 OR EXISTS (
    SELECT 1 FROM inventory_access_group_members m WHERE m.group_id=g.id AND m.user_id=$1))";
type GroupRow = (
    Uuid,
    String,
    i64,
    Option<Uuid>,
    Option<String>,
    bool,
    SqlJson<Vec<Person>>,
);

async fn read_groups(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Option<Uuid>,
) -> Result<Vec<SharingGroup>, Failure> {
    let actor = ctx.actor.clone();
    let sql = format!(
        "SELECT {GROUP_COLUMNS} FROM inventory_access_groups g
        WHERE {GROUP_VISIBLE} AND ($3::uuid IS NULL OR g.id=$3) ORDER BY lower(g.name),g.id"
    );
    let rows: Vec<GroupRow> = sqlx::query_as(AssertSqlSafe(sql))
        .bind(actor.account.id)
        .bind(actor.account.role == Role::Admin)
        .bind(id)
        .fetch_all(connection)
        .await?;
    Ok(rows
        .into_iter()
        .map(
            |(id, name, revision, owner_id, owner_name, can_manage, members)| SharingGroup {
                id,
                name,
                revision,
                owner_id,
                owner_name,
                can_manage,
                member_ids: members.0.iter().map(|member| member.id).collect(),
                members: members.0,
            },
        )
        .collect())
}

async fn group(
    ctx: &Ctx,
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<SharingGroup, Failure> {
    read_groups(ctx, connection, Some(id))
        .await?
        .pop()
        .ok_or(Failure::NotFound)
}

pub(crate) async fn groups(ctx: &Ctx, pool: &PgPool) -> Result<Vec<SharingGroup>, Failure> {
    read_groups(ctx, &mut *pool.acquire().await?, None).await
}

pub(crate) async fn create_group(
    ctx: &Ctx,
    pool: &PgPool,
    input: GroupInput,
) -> Result<SharingGroup, Failure> {
    save_group(ctx, pool, None, input).await
}

pub(crate) async fn update_group(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: GroupInput,
) -> Result<SharingGroup, Failure> {
    save_group(ctx, pool, Some(id), input).await
}

async fn save_group(
    ctx: &Ctx,
    pool: &PgPool,
    id: Option<Uuid>,
    input: GroupInput,
) -> Result<SharingGroup, Failure> {
    let name = validated_text(&input.name, 255, "Group name")?;
    let reason = validated_text(&input.reason, 1000, "Reason")?;
    if input.member_ids.len() > 200 {
        return Err(Failure::Invalid(
            "A group can contain up to 200 people".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    lock_changes(&mut tx).await?;
    let actor = ctx.actor.clone();
    let existing = if let Some(id) = id {
        Some(group(ctx, &mut tx, id).await?)
    } else {
        None
    };
    if let Some(existing) = &existing {
        if !existing.can_manage {
            return Err(Failure::Forbidden(
                "Only the owner or an admin can edit this group",
            ));
        }
        if existing.revision != input.revision {
            return Err(Failure::Conflict("Group changed. Reload and retry."));
        }
        if input
            .admin_managed
            .is_some_and(|flag| flag != existing.owner_id.is_none())
        {
            return Err(Failure::Invalid("The group type is set at creation".into()));
        }
    } else {
        if !actor.creates_inventory() {
            return Err(Failure::Forbidden(
                "Read-only accounts cannot create sharing groups",
            ));
        }
        if input.admin_managed == Some(true) {
            actor.require(Role::Admin)?;
        }
        if input.revision != 0 {
            return Err(Failure::Conflict("New groups start at revision zero"));
        }
    }
    let owner = match &existing {
        Some(g) => g.owner_id,
        None if input.admin_managed == Some(true) => None,
        None => Some(actor.account.id),
    };
    let id = id.unwrap_or_else(Uuid::new_v4);
    let before = existing
        .as_ref()
        .map_or_else(Vec::new, |g| g.members.iter().map(|p| p.id).collect());
    let before_name = existing.as_ref().map_or("", |g| g.name.as_str()).to_owned();
    let members = input
        .member_ids
        .into_iter()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    for &member in &members {
        if !before.contains(&member) {
            require_active_person(&mut tx, member).await?;
        }
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query("INSERT INTO inventory_access_groups (id,name,owner_user_id,revision,created_at,updated_at)
        VALUES ($1,$2,$3,1,$4,$4) ON CONFLICT(id) DO UPDATE
        SET name=EXCLUDED.name,revision=inventory_access_groups.revision+1,updated_at=EXCLUDED.updated_at")
        .bind(id).bind(&name).bind(owner).bind(now).execute(&mut *tx).await
        .map_err(|error| if error.as_database_error().is_some_and(|e| e.is_unique_violation()) {
            Failure::Conflict("Group name already exists")
        } else { error.into() })?;
    sqlx::query("DELETE FROM inventory_access_group_members WHERE group_id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO inventory_access_group_members (group_id,user_id) SELECT $1, member FROM unnest($2::uuid[]) AS member")
        .bind(id).bind(&members).execute(&mut *tx).await?;
    audit(
        ctx,
        &mut tx,
        "access.changed",
        "access_group",
        id,
        json!({"beforeName":before_name,"name":name,"beforeMembers":before,"members":members,"reason":reason}),
        now,
    )
    .await?;
    let result = group(ctx, &mut tx, id).await?;
    tx.commit().await?;
    Ok(result)
}

pub(crate) async fn delete_group(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: GroupDeletion,
) -> Result<(), Failure> {
    let reason = validated_text(&input.reason, 1000, "Reason")?;
    let mut tx = pool.begin().await?;
    lock_changes(&mut tx).await?;
    let existing = group(ctx, &mut tx, id).await?;
    if !existing.can_manage {
        return Err(Failure::Forbidden(
            "Only the owner or an admin can delete this group",
        ));
    }
    if existing.revision != input.revision {
        return Err(Failure::Conflict("Group changed. Reload and retry."));
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query(
        "UPDATE inventory_access_policies SET revision=revision+1,updated_at=$2
        WHERE id IN (SELECT policy_id FROM inventory_access_grants WHERE group_id=$1)",
    )
    .bind(id)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM inventory_access_grants WHERE group_id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM inventory_access_group_members WHERE group_id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM inventory_access_groups WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    audit(
        ctx,
        &mut tx,
        "access.changed",
        "access_group",
        id,
        json!({"beforeName":existing.name,"beforeMembers":existing.member_ids,"deleted":true,"reason":reason}),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

fn table(kind: &str) -> Result<&'static str, Failure> {
    match kind {
        "items" => Ok("items"),
        "assemblies" => Ok("assemblies"),
        "storage-locations" => Ok("storage_locations"),
        _ => Err(Failure::NotFound),
    }
}

pub(crate) async fn get_policy(
    ctx: &Ctx,
    pool: &PgPool,
    (kind, id): (String, Uuid),
) -> Result<Sharing, Failure> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let policy = policy_id(ctx, &mut tx, table(&kind)?, id).await?;
    let view = read_policy(ctx, &mut tx, policy).await?;
    tx.commit().await?;
    Ok(view)
}

async fn policy_id(
    ctx: &Ctx,
    connection: &mut PgConnection,
    table: &str,
    id: Uuid,
) -> Result<Option<Uuid>, Failure> {
    let components = if table == "assemblies" {
        "AND NOT EXISTS (SELECT 1 FROM assembly_items c JOIN items i ON i.id=c.item_id
          WHERE c.assembly_id=r.id AND (NOT i.active OR NOT rust_policy_visible(i.access_policy_id,$2,false)))"
    } else {
        ""
    };
    let sql = format!("SELECT r.access_policy_id FROM {table} r
        WHERE r.id=$1 AND r.active AND rust_policy_visible(r.access_policy_id,$2,false) {components}");
    sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(id)
        .bind(ctx.actor_id())
        .fetch_optional(connection)
        .await?
        .ok_or(Failure::NotFound)
}

/// The sharing view of `policy` as `access.changed` records it before and after a change.
pub(crate) async fn policy_snapshot(
    ctx: &Ctx,
    connection: &mut PgConnection,
    policy: Uuid,
) -> Result<serde_json::Value, Failure> {
    Ok(json!(read_policy(ctx, connection, Some(policy)).await?))
}

async fn read_policy(
    ctx: &Ctx,
    connection: &mut PgConnection,
    policy: Option<Uuid>,
) -> Result<Sharing, Failure> {
    let result: SqlJson<Sharing> = sqlx::query_scalar("SELECT rust_inventory_access($1,$2)")
        .bind(policy)
        .bind(ctx.actor_id())
        .fetch_one(connection)
        .await?;
    Ok(result.0)
}

pub(crate) async fn set_public_use(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
    policy: Uuid,
    public_use: bool,
    now: i64,
) -> Result<(), Failure> {
    let (before, manage): (bool, bool) = sqlx::query_as(
        "SELECT p.public_use,p.owner_user_id=$2 OR EXISTS (
        SELECT 1 FROM app_users WHERE id=$2 AND active AND role='admin')
        FROM inventory_access_policies p WHERE p.id=$1 FOR UPDATE",
    )
    .bind(policy)
    .bind(ctx.actor_id())
    .fetch_one(&mut **tx)
    .await?;
    if public_use == before {
        return Ok(());
    }
    if !manage {
        return Err(Failure::Forbidden(
            "Only the owner or an admin can change public availability",
        ));
    }
    if !public_use {
        ensure_offer_withdrawable(tx, item).await?;
    }
    sqlx::query("UPDATE inventory_access_policies SET public_use=$2,revision=revision+1,updated_at=$3 WHERE id=$1")
        .bind(policy).bind(public_use).bind(now).execute(&mut **tx).await?;
    audit(
        ctx,
        tx,
        "access.changed",
        "items",
        item,
        json!({"beforePublicUse":before,"publicUse":public_use}),
        now,
    )
    .await?;
    Ok(())
}

async fn ensure_offer_withdrawable(
    tx: &mut Transaction<'_, Postgres>,
    item: Uuid,
) -> Result<(), Failure> {
    let open: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM order_lines l JOIN orders o ON o.id=l.order_id
        WHERE l.item_id=$1 AND l.requested_quantity>0 AND o.status NOT IN ('closed','cancelled'))",
    )
    .bind(item)
    .fetch_one(&mut **tx)
    .await?;
    if open {
        return Err(Failure::Conflict(
            "Close or cancel open orders before withdrawing this item",
        ));
    }
    Ok(())
}

pub(crate) async fn update_policy(
    ctx: &Ctx,
    pool: &PgPool,
    (kind, id): (String, Uuid),
    input: SharingInput,
) -> Result<Sharing, Failure> {
    let table = table(&kind)?;
    if input.grants.len() > 200 || (table != "items" && input.public_use.is_some()) {
        return Err(Failure::Invalid(
            "Use up to 200 shares. Public availability applies to items.".into(),
        ));
    }
    let mut tx = pool.begin().await?;
    lock_changes(&mut tx).await?;
    let policy = policy_id(ctx, &mut tx, table, id)
        .await?
        .ok_or(Failure::Invalid(
            "Create a private resource to manage sharing".into(),
        ))?;
    let before = read_policy(ctx, &mut tx, Some(policy)).await?;
    if !before.can_manage {
        return Err(Failure::Forbidden(
            "Only the owner or an admin can manage sharing",
        ));
    }
    if before.revision != input.revision {
        return Err(Failure::Conflict("Sharing changed. Reload and retry."));
    }
    if let Some(owner) = input
        .owner_id
        .filter(|owner| Some(*owner) != before.owner_id)
    {
        ctx.actor.require(Role::Admin)?;
        require_active_person(&mut tx, owner).await?;
        require_transferable(&mut tx, table, id).await?;
    }
    if before.public_use && input.public_use == Some(false) {
        ensure_offer_withdrawable(&mut tx, id).await?;
    }
    let mut seen = BTreeSet::new();
    for share in &input.grants {
        let principal = (share.user_id, share.group_id);
        if share.user_id.is_some() == share.group_id.is_some() || !seen.insert(principal) {
            return Err(Failure::Invalid(
                "Each share needs a distinct person or group".into(),
            ));
        }
        if before
            .grants
            .iter()
            .any(|old| (old.user_id, old.group_id) == principal)
        {
            continue;
        }
        if let Some(user) = share.user_id {
            require_active_person(&mut tx, user).await?;
        }
        if let Some(group_id) = share.group_id {
            group(ctx, &mut tx, group_id).await?;
        }
    }
    let now = timestamp(&mut tx).await?;
    sqlx::query("DELETE FROM inventory_access_grants WHERE policy_id=$1")
        .bind(policy)
        .execute(&mut *tx)
        .await?;
    for share in input.grants {
        sqlx::query("INSERT INTO inventory_access_grants (id,created_at,updated_at,policy_id,user_id,group_id,can_edit)
            VALUES (gen_random_uuid(),$1,$1,$2,$3,$4,$5)")
            .bind(now).bind(policy).bind(share.user_id).bind(share.group_id).bind(share.can_edit).execute(&mut *tx).await?;
    }
    sqlx::query(
        "UPDATE inventory_access_policies SET revision=revision+1,updated_at=$2,
        owner_user_id=coalesce($3,owner_user_id),public_use=coalesce($4,public_use) WHERE id=$1",
    )
    .bind(policy)
    .bind(now)
    .bind(input.owner_id)
    .bind(input.public_use)
    .execute(&mut *tx)
    .await?;
    if table == "items"
        && input
            .owner_id
            .is_some_and(|owner| Some(owner) != before.owner_id)
    {
        sqlx::query("UPDATE items i SET owner_name=u.name,updated_at=$3 FROM app_users u WHERE i.id=$1 AND u.id=$2")
            .bind(id).bind(input.owner_id).bind(now).execute(&mut *tx).await?;
    }
    let after = read_policy(ctx, &mut tx, Some(policy)).await?;
    audit(
        ctx,
        &mut tx,
        "access.changed",
        &kind,
        id,
        json!({"before":before,"after":after}),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(after)
}

pub(crate) async fn require_transferable(
    tx: &mut Transaction<'_, Postgres>,
    table: &str,
    id: Uuid,
) -> Result<(), Failure> {
    let occupied: bool = match table {
            "items" => sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM stock_reservations WHERE item_id=$1 AND status IN ('active','partially_released','converted_to_custody'))
                OR EXISTS (SELECT 1 FROM inventory_positions WHERE item_id=$1 AND quantity_in_transit>0)
                OR EXISTS (SELECT 1 FROM order_lines l JOIN orders o ON o.id=l.order_id
                    WHERE l.item_id=$1 AND o.status NOT IN ('closed','cancelled')
                    AND l.handed_over_quantity>l.returned_quantity+l.consumed_quantity)
                OR EXISTS (SELECT 1 FROM asset_instances WHERE item_id=$1 AND (current_custodian_id IS NOT NULL OR availability_status IN ('in_custody','in_transit','reserved','staged','in_field','returned_pending_check')))")
                .bind(id).fetch_one(&mut **tx).await?,
            "storage_locations" => sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM inventory_positions WHERE location_id=$1 AND
                    (quantity_on_hand<>0 OR quantity_in_transit<>0 OR quantity_damaged<>0 OR quantity_quarantined<>0))
                OR EXISTS (SELECT 1 FROM items WHERE storage_location_id=$1 AND active)
                OR EXISTS (SELECT 1 FROM storage_locations WHERE parent_location_id=$1 AND active)
                OR EXISTS (SELECT 1 FROM asset_instances WHERE current_location_id=$1 AND active)")
                .bind(id).fetch_one(&mut **tx).await?,
            _ => false,
        };
    if occupied {
        return Err(Failure::Conflict(
            "Resolve stock or custody obligations before transferring ownership",
        ));
    }
    Ok(())
}

pub(crate) async fn require_active_person(
    connection: &mut PgConnection,
    id: Uuid,
) -> Result<(), Failure> {
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM app_users WHERE id=$1 AND active)",
    )
    .bind(id)
    .fetch_one(connection)
    .await?
    {
        Ok(())
    } else {
        Err(Failure::Invalid("Active person not found".into()))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserQuery {
    #[serde(default)]
    page: u32,
    #[serde(default = "crate::operations::kernel::page_size")]
    size: u32,
    #[serde(default)]
    search: String,
    role: Option<Role>,
    active: Option<bool>,
    min_role: Option<Role>,
}

pub(crate) async fn accounts(
    ctx: &Ctx,
    pool: &PgPool,
    query: UserQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    ctx.actor.require(Role::Admin)?;
    if query.search.len() > 255 {
        return Err(Failure::Invalid("Search is too long".into()));
    }
    let page = Page::new(query.page, query.size);
    let (limit, offset) = page.bounds()?;
    let sql = format!(
        "SELECT {} FROM app_users WHERE (name ILIKE $1 OR email ILIKE $1)
        AND ($2::text IS NULL OR roles ? $2) AND ($3::bool IS NULL OR active=$3)
        ORDER BY lower(name),id LIMIT $4 OFFSET $5",
        auth::USER_JSON
    );
    let rows = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(format!(
            "%{}%",
            crate::operations::kernel::like_pattern(query.search.trim())
        ))
        .bind(query.role.map(Role::as_str))
        .bind(query.active)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok(page.paged(rows))
}

pub(crate) async fn assignable(
    ctx: &Ctx,
    pool: &PgPool,
    query: UserQuery,
) -> Result<crate::operations::kernel::Paged, Failure> {
    ctx.actor.require(Role::Ash)?;
    if query.search.len() > 255 {
        return Err(Failure::Invalid("Search is too long".into()));
    }
    let page = Page::new(query.page, query.size);
    let (limit, offset) = page.bounds()?;
    let roles = Role::ALL
        .into_iter()
        .filter(|r| query.min_role.is_none_or(|requested| *r >= requested))
        .map(Role::as_str)
        .collect::<Vec<_>>();
    let rows = sqlx::query_scalar(
        "SELECT jsonb_build_object('id',id,'name',name) FROM app_users WHERE active
        AND name ILIKE $1 AND role=ANY($2::text[]) ORDER BY lower(name),id LIMIT $3 OFFSET $4",
    )
    .bind(format!(
        "%{}%",
        crate::operations::kernel::like_pattern(query.search.trim())
    ))
    .bind(roles)
    .bind(limit)
    .bind(offset)
    .fetch_all(pool)
    .await?;
    Ok(page.paged(rows))
}

pub(crate) async fn history(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    page: Page,
) -> Result<crate::operations::kernel::Paged, Failure> {
    ctx.actor.require(Role::Admin)?;
    let (limit, offset) = page.bounds()?;
    let rows = api::user_audit(pool, id, limit, offset).await?;
    let actor_ids = rows
        .iter()
        .filter_map(|(_, actor, _, _)| *actor)
        .collect::<Vec<_>>();
    let names: std::collections::HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id,name FROM app_users WHERE id=ANY($1)")
            .bind(actor_ids)
            .fetch_all(pool)
            .await?
            .into_iter()
            .collect();
    let response = rows
        .into_iter()
        .map(|(id, actor, occurred_at, payload)| {
            let state = |field: &str| {
                payload.get(field).map(|account| json!({
            "roles":account["roles"],"factions":account["factions"],"active":account["active"]
        }))
            };
            let changed_by =
                actor.and_then(|id| names.get(&id).map(|name| json!({"id":id,"name":name})));
            json!({"id":id,"occurredAt":occurred_at,"changedBy":changed_by,
            "before":state("before"),"after":state("after"),"reason":payload.get("reason")})
        })
        .collect();
    Ok(page.paged(response))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UserAccess {
    revision: i64,
    roles: Vec<Role>,
    factions: Vec<String>,
    reason: String,
}

pub(crate) async fn update_account(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    mut input: UserAccess,
) -> Result<Value, Failure> {
    ctx.actor.require(Role::Admin)?;
    let reason = validated_text(&input.reason, 1000, "Reason")?;
    input.roles.sort_unstable();
    input.roles.dedup();
    input.factions.sort_unstable();
    input.factions.dedup();
    let role = *input
        .roles
        .last()
        .ok_or(Failure::Invalid("Select at least one role".into()))?;
    if input.factions.len() > 200
        || input
            .factions
            .iter()
            .any(|f| f.len() > 255 || f.contains('\0'))
    {
        return Err(Failure::Invalid("Too many or invalid faction keys".into()));
    }
    let mut tx = pool.begin().await?;
    lock_changes(&mut tx).await?;
    auth::lock_accounts(&mut tx).await?;
    let caller: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM app_users WHERE id=$1 AND active AND role='admin')",
    )
    .bind(ctx.actor_id())
    .fetch_one(&mut *tx)
    .await?;
    if !caller {
        return Err(Failure::Forbidden("Inventory administrator required"));
    }
    let sql = format!(
        "SELECT {} FROM app_users WHERE id=$1 FOR UPDATE",
        auth::ACCOUNT_COLUMNS
    );
    let before = auth::account(
        sqlx::query_as(AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(Failure::NotFound)?,
    )?;
    if before.access_revision != input.revision {
        return Err(Failure::Conflict(
            "Account access changed. Reload and retry.",
        ));
    }
    if before.active
        && before.role == Role::Admin
        && role != Role::Admin
        && !auth::has_admin(&mut *tx, Some(id)).await?
    {
        return Err(Failure::Conflict(
            "Keep at least one active inventory administrator",
        ));
    }
    let known: i64 = sqlx::query_scalar(
        "SELECT count(DISTINCT upper(event_type)||':'||lower(slug)) FROM factions
        WHERE (upper(event_type)||':'||lower(slug))=ANY($1)",
    )
    .bind(&input.factions)
    .fetch_one(&mut *tx)
    .await?;
    if known != input.factions.len() as i64 {
        return Err(Failure::Invalid("Unknown faction".into()));
    }
    let now = timestamp(&mut tx).await?;
    let sql = format!(
        "UPDATE app_users SET role=$2,roles=$3,factions=$4,updated_at=$5,
        access_revision=access_revision+1 WHERE id=$1 RETURNING {}",
        auth::ACCOUNT_COLUMNS
    );
    let after = auth::account(
        sqlx::query_as(AssertSqlSafe(sql))
            .bind(id)
            .bind(role.as_str())
            .bind(SqlJson(input.roles))
            .bind(SqlJson(input.factions))
            .bind(now)
            .fetch_one(&mut *tx)
            .await?,
    )?;
    let view = auth::user_view(&mut tx, id, false).await?;
    audit(
        ctx,
        &mut tx,
        "user.changed",
        "user",
        id,
        json!({"before":access_state(&before),"after":access_state(&after),"reason":reason}),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(view)
}

/// The audited access state of `user.changed` (role and faction edits, (de)activation), as in Quarkus.
pub(crate) fn access_state(account: &crate::operations::contracts::Account) -> serde_json::Value {
    json!({"roles":account.roles,"factions":account.factions,"active":account.active})
}

/// Records an access or account change: `access.changed` and `access.owner_transferred` for groups and
/// shared resources (aggregate `access_group`, `items`, `storage-locations`, `assemblies`), and
/// `user.changed` for accounts. Same events and payloads as Quarkus.
pub(crate) async fn audit(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    event_type: &str,
    aggregate_type: &str,
    id: Uuid,
    payload: serde_json::Value,
    now: i64,
) -> Result<(), sqlx::Error> {
    api::record(
        tx,
        api::Event {
            aggregate_type,
            aggregate_id: id,
            event_type,
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload,
            occurred_at: now,
        },
    )
    .await
}
