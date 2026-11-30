//! Suppliers derived from item purchase links. A manual scan groups every organization item link by shop host
//! and assigns it to the supplier of that host: one generated earlier, a supplier whose website or name is that
//! host, or a new generated supplier. Each scan replaces the previous item list; suppliers are never removed.

use std::collections::HashMap;

use crate::operations::contracts::Role;
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::integration::api;
use crate::operations::kernel::Ctx;
use crate::operations::{kernel::Failure, kernel::timestamp};

const GENERATED_NOTE: &str = "Generated from item purchase links";

/// Lower-case shop host without a leading `www.`, or `None` for anything but an absolute http(s) URL.
pub(crate) fn host(value: &str) -> Option<String> {
    let url = reqwest::Url::parse(value.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_lowercase();
    let host = host.trim_end_matches('.');
    if host.is_empty() || !host.contains('.') {
        return None;
    }
    Some(host.strip_prefix("www.").unwrap_or(host).to_string())
}

fn website_host(website: Option<&str>) -> Option<String> {
    let value = website?.trim();
    if value.is_empty() {
        return None;
    }
    if value.contains("://") {
        host(value)
    } else {
        host(&format!("https://{value}"))
    }
}

async fn view(ctx: &Ctx, connection: &mut PgConnection) -> Result<Value, Failure> {
    let scan: Option<(i64, String, i32, i32, i32)> = sqlx::query_as(
        "SELECT s.created_at,u.name,s.linked_items,s.skipped_items,s.created_vendors
         FROM vendor_source_scans s JOIN app_users u ON u.id=s.actor_id ORDER BY s.created_at DESC,s.id DESC LIMIT 1",
    )
    .fetch_optional(&mut *connection)
    .await?;
    let changed: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM items i WHERE i.active AND i.access_policy_id IS NULL AND i.purchase_url IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM vendor_item_sources s WHERE s.item_id=i.id AND s.url=i.purchase_url))
          + (SELECT count(*) FROM vendor_item_sources s JOIN items i ON i.id=s.item_id
             WHERE NOT i.active OR i.purchase_url IS NULL)",
    )
    .fetch_one(&mut *connection)
    .await?;
    let rows: Vec<(Uuid, String, Option<String>, bool, Value)> = sqlx::query_as(
        "SELECT v.id,v.name,v.source_host,v.active,
            jsonb_agg(jsonb_build_object('itemId',i.id,'sku',i.sku,'itemName',i.name,'url',s.url,'currentUrl',i.purchase_url)
              ORDER BY lower(i.name),i.id)
         FROM vendor_item_sources s JOIN vendors v ON v.id=s.vendor_id JOIN items i ON i.id=s.item_id
         WHERE i.active AND rust_policy_visible(i.access_policy_id,$1,false)
         GROUP BY v.id ORDER BY lower(v.name),v.id",
    )
    .bind(ctx.actor_id())
    .fetch_all(&mut *connection)
    .await?;
    let vendors: Vec<Value> = rows
        .into_iter()
        .map(|(id, name, source_host, active, items)| {
            let host_name = source_host.clone().or_else(|| {
                items[0]["url"].as_str().and_then(host)
            });
            json!({"vendorId":id,"vendorName":name,"host":host_name,"generated":source_host.is_some(),
                "active":active,"items":items})
        })
        .collect();
    let (at, by, linked, skipped, created) = match scan {
        Some((at, by, linked, skipped, created)) => {
            (json!(at), json!(by), linked, skipped, created)
        }
        None => (Value::Null, Value::Null, 0, 0, 0),
    };
    Ok(
        json!({"lastScannedAt":at,"lastScannedBy":by,"linkedItems":linked,"skippedItems":skipped,
        "createdVendors":created,"changedLinks":changed,"vendors":vendors}),
    )
}

pub(crate) async fn sources(ctx: &Ctx, pool: &PgPool) -> Result<Value, Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    view(ctx, &mut *pool.acquire().await?).await
}

pub(crate) async fn scan(ctx: &Ctx, pool: &PgPool) -> Result<Value, Failure> {
    ctx.actor.require(Role::WarehouseCrew)?;
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(659743254)")
        .execute(&mut *tx)
        .await?;
    let now = timestamp(&mut tx).await?;
    // Active and preferred first, so a host shared by several suppliers resolves to the most useful one.
    let vendors: Vec<(Uuid, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id,name,website,source_host FROM vendors ORDER BY active DESC,preferred_vendor DESC,name,id",
    )
    .fetch_all(&mut *tx)
    .await?;
    let (mut generated, mut by_website, mut by_name) =
        (HashMap::new(), HashMap::new(), HashMap::new());
    for (id, name, website, source_host) in vendors {
        if let Some(source) = source_host {
            generated.entry(source).or_insert(id);
        }
        if let Some(website) = website_host(website.as_deref()) {
            by_website.entry(website).or_insert(id);
        }
        by_name.entry(name.trim().to_lowercase()).or_insert(id);
    }
    let items: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id,purchase_url FROM items WHERE active AND access_policy_id IS NULL AND purchase_url IS NOT NULL
         ORDER BY name,id",
    )
    .fetch_all(&mut *tx)
    .await?;
    let (mut skipped, mut created) = (0, 0);
    let mut item_ids = Vec::with_capacity(items.len());
    let mut vendor_ids = Vec::with_capacity(items.len());
    let mut urls = Vec::with_capacity(items.len());
    for (item, url) in items {
        let Some(shop) = host(&url) else {
            skipped += 1;
            continue;
        };
        let known = generated
            .get(&shop)
            .or_else(|| by_website.get(&shop))
            .or_else(|| by_name.get(&shop))
            .copied();
        let vendor = match known {
            Some(vendor) => vendor,
            None => {
                let vendor = Uuid::new_v4();
                sqlx::query(
                    "INSERT INTO vendors (id,name,website,source_host,internal_notes,preferred_vendor,active,created_at,updated_at)
                     VALUES ($1,$2,$3,$2,$4,false,true,$5,$5)",
                )
                .bind(vendor)
                .bind(&shop)
                .bind(format!("https://{shop}"))
                .bind(GENERATED_NOTE)
                .bind(now)
                .execute(&mut *tx)
                .await?;
                generated.insert(shop.clone(), vendor);
                by_name.insert(shop.clone(), vendor);
                created += 1;
                api::record(
                    &mut tx,
                    api::Event {
                        aggregate_type: "vendor",
                        aggregate_id: vendor,
                        event_type: "vendor.created",
                        actor: ctx.actor_id(),
                        impersonator: ctx.impersonator(),
                        command: None,
                        payload: json!({"name":shop,"sourceHost":shop}),
                        occurred_at: now,
                    },
                )
                .await?;
                vendor
            }
        };
        item_ids.push(item);
        vendor_ids.push(vendor);
        urls.push(url);
    }
    let linked = item_ids.len() as i32;
    sqlx::query(
        "INSERT INTO vendor_item_sources AS source (id,item_id,vendor_id,url,created_at,updated_at)
         SELECT gen_random_uuid(),target.item_id,target.vendor_id,target.url,$4,$4
         FROM unnest($1::uuid[],$2::uuid[],$3::text[]) AS target(item_id,vendor_id,url)
         ON CONFLICT (item_id) DO UPDATE SET vendor_id=excluded.vendor_id,url=excluded.url,updated_at=excluded.updated_at
         WHERE (source.vendor_id,source.url) IS DISTINCT FROM (excluded.vendor_id,excluded.url)",
    )
    .bind(&item_ids)
    .bind(&vendor_ids)
    .bind(&urls)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM vendor_item_sources s WHERE NOT EXISTS (
           SELECT 1 FROM unnest($1::uuid[]) target(item_id) WHERE target.item_id=s.item_id
         )",
    )
    .bind(&item_ids)
    .execute(&mut *tx)
    .await?;
    let scan = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO vendor_source_scans (id,actor_id,linked_items,skipped_items,created_vendors,created_at,updated_at)
         VALUES ($1,$2,$3,$4,$5,$6,$6)",
    )
    .bind(scan)
    .bind(ctx.actor_id())
    .bind(linked)
    .bind(skipped)
    .bind(created)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    api::record(
        &mut tx,
        api::Event {
            aggregate_type: "vendor_source_scan",
            aggregate_id: scan,
            event_type: "vendor.sources_scanned",
            actor: ctx.actor_id(),
            impersonator: ctx.impersonator(),
            command: None,
            payload: json!({"linkedItems":linked,"skippedItems":skipped,"createdVendors":created}),
            occurred_at: now,
        },
    )
    .await?;
    let result = view(ctx, &mut tx).await?;
    tx.commit().await?;
    Ok(result)
}
