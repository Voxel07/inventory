use crate::operations::contracts::Role;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{AssertSqlSafe, PgPool, Postgres, Transaction};
use uuid::Uuid;

use crate::operations::kernel::Ctx;
use crate::operations::{
    access::sharing,
    auth::{self},
    kernel::Failure,
    kernel::timestamp,
    kernel::validated_text,
    stock::custody,
};

const RESOURCES:&str="SELECT 'items' AS kind,i.id,i.name,p.id AS policy FROM items i
      JOIN inventory_access_policies p ON p.id=i.access_policy_id WHERE p.owner_user_id=$1
    UNION ALL SELECT 'storage-locations',l.id,l.name,p.id FROM storage_locations l
      JOIN inventory_access_policies p ON p.id=l.access_policy_id WHERE p.owner_user_id=$1
    UNION ALL SELECT 'assemblies',a.id,a.name,p.id FROM assemblies a
      JOIN inventory_access_policies p ON p.id=a.access_policy_id WHERE p.owner_user_id=$1
    UNION ALL SELECT 'groups',g.id,g.name,g.id FROM inventory_access_groups g WHERE g.owner_user_id=$1";

pub(crate) async fn overview(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<Value, Failure> {
    ctx.actor.require(Role::Admin)?;
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let (active, revision, deactivated_at, keepers): (bool, i64, Option<i64>, i64) =
        sqlx::query_as(
            "SELECT u.active,u.access_revision,
        (u.deactivated_at),(SELECT count(*) FROM storage_locations l WHERE l.keeper_user_id=u.id)
        FROM app_users u WHERE u.id=$1",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Failure::NotFound)?;
    let sql = format!(
        "SELECT jsonb_build_object('kind',kind,'id',id,'name',name,'policyId',policy)
        FROM ({RESOURCES}) resources ORDER BY kind,id LIMIT 201"
    );
    let mut resources: Vec<Value> = sqlx::query_scalar(AssertSqlSafe(sql))
        .bind(id)
        .fetch_all(&mut *tx)
        .await?;
    let more = resources.len() > 200;
    resources.truncate(200);
    let custody = custody::balances(ctx, &mut tx, Some(id)).await?;
    tx.commit().await?;
    Ok(
        json!({"active":active,"revision":revision,"deactivatedAt":deactivated_at,
        "keeperAssignments":keepers,"custody":custody,"resources":resources,"moreResources":more}),
    )
}

#[derive(Deserialize)]
pub(crate) struct Status {
    active: bool,
    revision: i64,
    reason: String,
}

pub(crate) async fn status(
    ctx: &Ctx,
    pool: &PgPool,
    id: Uuid,
    input: Status,
) -> Result<(), Failure> {
    if !input.active && id == ctx.actor_id() {
        return Err(Failure::Invalid(
            "Another administrator must deactivate this account".into(),
        ));
    }
    let reason = validated_text(&input.reason, 1000, "Reason")?;
    let mut tx = pool.begin().await?;
    set_status(ctx, &mut tx, id, input.active, input.revision, &reason).await?;
    tx.commit().await?;
    Ok(())
}

/// Activates or deactivates an account inside the caller's transaction (admin only).
pub(crate) async fn set_status(
    ctx: &Ctx,
    tx: &mut Transaction<'_, Postgres>,
    id: Uuid,
    active: bool,
    revision: i64,
    reason: &str,
) -> Result<(), Failure> {
    if !active && id == ctx.actor_id() {
        return Err(Failure::Invalid(
            "Another administrator must deactivate this account".into(),
        ));
    }
    admin_lock(ctx, tx).await?;
    let sql = format!(
        "SELECT {} FROM app_users WHERE id=$1 FOR UPDATE",
        auth::ACCOUNT_COLUMNS
    );
    let before = auth::account(
        sqlx::query_as(AssertSqlSafe(sql))
            .bind(id)
            .fetch_optional(&mut **tx)
            .await?
            .ok_or(Failure::NotFound)?,
    )?;
    if before.access_revision != revision {
        return Err(Failure::Conflict(
            "Account access changed. Reload and retry.",
        ));
    }
    if !active
        && before.active
        && before.role == Role::Admin
        && !auth::has_admin(&mut **tx, Some(id)).await?
    {
        return Err(Failure::Conflict(
            "Keep at least one active inventory administrator",
        ));
    }
    let now = timestamp(tx).await?;
    let sql=format!("UPDATE app_users SET active=$2,updated_at=$3,deactivated_at=case when $2 then null else $3 end,
        offboarding_reason=$4,access_revision=access_revision+1 WHERE id=$1 RETURNING {}",auth::ACCOUNT_COLUMNS);
    let after = auth::account(
        sqlx::query_as(AssertSqlSafe(sql))
            .bind(id)
            .bind(active)
            .bind(now)
            .bind(reason)
            .fetch_one(&mut **tx)
            .await?,
    )?;
    sharing::audit(
        ctx,
        tx,
        "user.changed",
        "user",
        id,
        json!({"before":sharing::access_state(&before),"after":sharing::access_state(&after),"reason":reason}),
        now,
    )
    .await?;
    Ok(())
}

async fn admin_lock(ctx: &Ctx, tx: &mut Transaction<'_, Postgres>) -> Result<(), Failure> {
    ctx.actor.require(Role::Admin)?;
    sharing::lock_changes(tx).await?;
    auth::lock_accounts(tx).await?;
    let admin: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM app_users WHERE id=$1 AND active AND role='admin')",
    )
    .bind(ctx.actor_id())
    .fetch_one(&mut **tx)
    .await?;
    if !admin {
        return Err(Failure::Forbidden("An active administrator is required"));
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Transfer {
    successor_id: Uuid,
    policy_ids: Vec<Uuid>,
    reason: String,
}

pub(crate) async fn transfer(
    ctx: &Ctx,
    pool: &PgPool,
    owner: Uuid,
    input: Transfer,
) -> Result<Value, Failure> {
    if input.policy_ids.is_empty() {
        return Err(Failure::Validation(
            "transfer.input.policyIds: must not be empty".into(),
        ));
    }
    if input.policy_ids.len() > 200 {
        return Err(Failure::Validation(
            "transfer.input.policyIds: size must be between 0 and 200".into(),
        ));
    }
    if owner == input.successor_id {
        return Err(Failure::Invalid("Select another active owner".into()));
    }
    let reason = validated_text(&input.reason, 1000, "Reason")?;
    let mut transferred = Vec::new();
    let mut blocked = std::collections::BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    for policy in input.policy_ids.into_iter().filter(|id| seen.insert(*id)) {
        match transfer_one(ctx, pool, owner, input.successor_id, policy, &reason).await {
            Ok(()) => transferred.push(policy),
            Err(error @ (Failure::Conflict(_) | Failure::NotFound)) => {
                let (_, message) = error.response_parts();
                blocked.insert(policy, message);
            }
            Err(error) => return Err(error),
        }
    }
    Ok(json!({"transferred":transferred,"blocked":blocked}))
}

async fn transfer_one(
    ctx: &Ctx,
    pool: &PgPool,
    owner: Uuid,
    successor: Uuid,
    policy: Uuid,
    reason: &str,
) -> Result<(), Failure> {
    let mut tx = pool.begin().await?;
    admin_lock(ctx, &mut tx).await?;
    sharing::require_active_person(&mut tx, successor).await?;
    let sql = format!("SELECT kind,id FROM ({RESOURCES}) owned WHERE policy=$2");
    let (kind, id): (String, Uuid) = sqlx::query_as(AssertSqlSafe(sql))
        .bind(owner)
        .bind(policy)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(Failure::NotFound)?;
    let now = timestamp(&mut tx).await?;
    if kind == "groups" {
        sqlx::query("UPDATE inventory_access_groups SET owner_user_id=$2,revision=revision+1,updated_at=$3 WHERE id=$1")
            .bind(policy).bind(successor).bind(now).execute(&mut *tx).await.map_err(|error|
                if error.as_database_error().is_some_and(|db|db.is_unique_violation()){
                    Failure::Conflict("The successor already owns a group with this name")
                }else{error.into()})?;
    } else {
        let table = if kind == "storage-locations" {
            "storage_locations"
        } else {
            kind.as_str()
        };
        sharing::require_transferable(&mut tx, table, id).await?;
        let before = sharing::policy_snapshot(ctx, &mut tx, policy).await?;
        sqlx::query("UPDATE inventory_access_policies SET owner_user_id=$2,revision=revision+1,updated_at=$3 WHERE id=$1")
            .bind(policy).bind(successor).bind(now).execute(&mut *tx).await?;
        if kind == "items" {
            sqlx::query("UPDATE items SET owner_name=(SELECT name FROM app_users WHERE id=$2),updated_at=$3 WHERE id=$1")
                .bind(id).bind(successor).bind(now).execute(&mut *tx).await?;
        }
        // Quarkus records the sharing change and then the transfer itself.
        let after = sharing::policy_snapshot(ctx, &mut tx, policy).await?;
        sharing::audit(
            ctx,
            &mut tx,
            "access.changed",
            &kind,
            id,
            json!({"before":before,"after":after}),
            now,
        )
        .await?;
    }
    let (event, aggregate) = if kind == "groups" {
        ("access.changed", "access_group")
    } else {
        ("access.owner_transferred", kind.as_str())
    };
    sharing::audit(
        ctx,
        &mut tx,
        event,
        aggregate,
        id,
        json!({"oldOwner":owner,"owner":successor,"reason":reason}),
        now,
    )
    .await?;
    tx.commit().await?;
    Ok(())
}
