//! Model Context Protocol over Streamable HTTP at `/mcp` (stateless JSON-RPC responses).
//! Tools call the domain services as the caller, so they share every authorization rule of the REST API.

use crate::operations::contracts::Role;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::{HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use serde::de::DeserializeOwned;

use crate::operations::auth::Caller;
use crate::operations::catalog::{assemblies, item_assets, items};
use crate::operations::events::records;
use crate::operations::kernel::{Ctx, Failure, Page, Paged, output::redact};
use crate::operations::maintenance::schedules;
use crate::operations::orders::{fulfilment, management};
use crate::operations::stock::{custody, lots, movements};
use crate::operations::storage::locations;

const PROTOCOL: &str = "2025-06-18";
const TOOLS: &str = include_str!("mcp_tools.json");
/// Tools whose result is one JSON document (privacy-filtered projections), not a list of records.
const DOCUMENT_TOOLS: [&str; 8] = [
    "list_custody",
    "list_movements",
    "get_order_details",
    "create_faction_order",
    "create_general_order",
    "prepare_order",
    "transition_order",
    "return_order",
];

pub(crate) fn routes() -> Router<PgPool> {
    Router::new().route("/mcp", post(rpc))
}

fn server_info() -> Value {
    json!({"name":"ash-inventory-mcp","version":"1.0.0"})
}

fn meta() -> Value {
    json!({"io.modelcontextprotocol/serverInfo":server_info()})
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

async fn rpc(
    ctx: Ctx,
    State(pool): State<PgPool>,
    Extension(caller): Extension<Caller>,
    body: Bytes,
) -> Response {
    let Ok(request) = serde_json::from_slice::<Value>(&body) else {
        return Json(rpc_error(Value::Null, -32700, "Parse error")).into_response();
    };
    let Some(method) = request["method"].as_str() else {
        return Json(rpc_error(request["id"].clone(), -32600, "Invalid request")).into_response();
    };
    let id = request.get("id").cloned();
    // Notifications (no id) are acknowledged without a body.
    let Some(id) = id else {
        return StatusCode::ACCEPTED.into_response();
    };
    let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
    // Calls that do work share the caller's REST budget; discovery, initialization and ping stay free.
    if matches!(method, "tools/call" | "resources/read" | "prompts/get")
        && let Err(denied) = caller.charge().await
    {
        let message = format!(
            "429: API rate limit exceeded; retry after {} seconds",
            denied.retry_after_seconds
        );
        return Json(if method == "tools/call" {
            json!({"jsonrpc":"2.0","id":id,"result":{"isError":true,"content":[{"type":"text","text":message}],
                "resultType":"complete","_meta":meta()}})
        } else {
            rpc_error(id, -32603, &message)
        })
        .into_response();
    }
    if ctx.actor.account.role < Role::ReadOnly && method != "initialize" && method != "ping" {
        return Json(rpc_error(
            id,
            -32001,
            "403: Your inventory role cannot use MCP",
        ))
        .into_response();
    }
    let result = match method {
        "initialize" => {
            let mut response = Json(json!({"jsonrpc":"2.0","id":id,"result":{
                "capabilities":{"resources":{"subscribe":true,"listChanged":true},"logging":{},
                    "tools":{"listChanged":true},"prompts":{"listChanged":true}},
                "serverInfo":{"name":"ash-inventory-mcp","version":"1.0.0","title":"ASH Inventory MCP Server",
                    "description":"Model Context Protocol server for the ASH Event-Driven Inventory Management System"},
                "protocolVersion":PROTOCOL,"resultType":"complete"}}))
            .into_response();
            if let Ok(session) = HeaderValue::from_str(&Uuid::new_v4().to_string()) {
                response.headers_mut().insert("mcp-session-id", session);
            }
            return response;
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(
            json!({"tools":serde_json::from_str::<Value>(TOOLS).unwrap_or(json!([])),
            "resultType":"complete","_meta":meta()}),
        ),
        "resources/list" => Ok(json!({"resources":[
            {"name":"Catalog Categories","description":"Distinct item categories in the inventory catalog","uri":"inventory://categories"},
            {"name":"Storage Locations","description":"Current list of active storage locations (locations, sections, storage places)","uri":"inventory://locations"},
            {"name":"System Overview","description":"High-level overview and schema metadata of the ASH Inventory system","uri":"inventory://system/overview"}],
            "resultType":"complete","_meta":meta()})),
        "resources/read" => {
            read_resource(&ctx, &pool, params["uri"].as_str().unwrap_or_default()).await
        }
        "prompts/list" => Ok(json!({"prompts":[
            {"name":"event_readiness_audit","description":"Generates a prompt for auditing gear and equipment readiness for an event",
             "arguments":[{"name":"eventName","description":"Name of the target event","required":true},
                {"name":"focusArea","description":"Specific gear category to prioritize (e.g., Comms, Generators, Safety, Weapons)","required":false}]},
            {"name":"procurement_restock_plan","description":"Generates a prompt to review low stock items and formulate a purchasing plan",
             "arguments":[{"name":"supplierPreference","description":"Preferred supplier or note","required":false}]}],
            "resultType":"complete","_meta":meta()})),
        "prompts/get" => prompt(&params),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default().to_string();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Ok(match call(&ctx, &pool, &name, &arguments).await {
                Ok(value) => {
                    // Record lists become one content entry per record; JSON documents stay one entry.
                    let content: Vec<Value> = match value {
                        Value::Array(rows) if !DOCUMENT_TOOLS.contains(&name.as_str()) => {
                            rows.iter().map(text).collect()
                        }
                        other => vec![text(&other)],
                    };
                    json!({"isError":false,"content":content,"resultType":"complete","_meta":meta()})
                }
                Err(message) => json!({"isError":true,"content":[{"type":"text","text":message}],
                    "resultType":"complete","_meta":meta()}),
            })
        }
        _ => Err((-32601, format!("Method not found: {method}"))),
    };
    Json(match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err((code, message)) => rpc_error(id, code, &message),
    })
    .into_response()
}

fn text(value: &Value) -> Value {
    json!({"type":"text","text":match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }})
}

fn prompt(params: &Value) -> Result<Value, (i64, String)> {
    let arguments = &params["arguments"];
    let argument = |name: &str| {
        arguments[name]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let text = match params["name"].as_str() {
        Some("event_readiness_audit") => {
            let Some(event) = argument("eventName") else {
                return Err((-32602, "Missing required argument: eventName".into()));
            };
            format!(
                "Please audit the equipment readiness for event '{event}'.{}\nSteps:\n1. Check active item stock levels vs planned allocations.\n2. Verify maintenance status and condition of serialized assets.\n3. Highlight any deficits, overdue repairs, or missing return handovers.\n4. Provide an executive summary and recommended action items.",
                argument("focusArea")
                    .map(|focus| format!(" Focus especially on: {focus}."))
                    .unwrap_or_default()
            )
        }
        Some("procurement_restock_plan") => format!(
            "Review current inventory items below minStock threshold.{}\nSteps:\n1. Identify all items in critical deficit.\n2. Calculate recommended replenishment quantities.\n3. Group by supplier and estimate budget needed based on unit value.\n4. Draft a purchase recommendation summary.",
            argument("supplierPreference")
                .map(|supplier| format!(" Preferred supplier: {supplier}."))
                .unwrap_or_default()
        ),
        _ => return Err((-32602, "Unknown prompt".into())),
    };
    Ok(
        json!({"messages":[{"role":"user","content":{"type":"text","text":text}}],"resultType":"complete",
        "_meta":meta()}),
    )
}

async fn read_resource(ctx: &Ctx, pool: &PgPool, uri: &str) -> Result<Value, (i64, String)> {
    let text = match uri {
        "inventory://system/overview" => "# ASH Inventory Management System\n- Purpose: Event-driven inventory management for Airsoft events and operations.\n- Features:\n  * Storage tree: top-level locations (sites, no stock) → sections → nested storage places (shelves, compartments).\n  * Company-owned and privately-owned inventory segregation.\n  * Assembly composition (bills of materials).\n  * Serialized asset tracking (generators, firearms, optics, comms).\n  * Event planning, order allocations, check-out / return custody workflows.\n".to_string(),
        "inventory://locations" => {
            let query = filters(&[("page", Some(json!(0))), ("size", Some(json!(101)))]).map_err(|error| (-32603, error))?;
            let rows = rows(locations::list(ctx, pool, query).await).map_err(|error| (-32603, error))?;
            let mut rows = rows.as_array().cloned().unwrap_or_default();
            let more = rows.len() > 100;
            rows.truncate(100);
            serde_json::to_string_pretty(&json!({"rows":rows,"page":0,"limit":100,"hasMore":more,
                "nextPage":if more { json!(1) } else { Value::Null },"continuationTool":"list_storage_locations"}))
                .unwrap_or_default()
        }
        "inventory://categories" => {
            let categories = items::categories(ctx, pool).await.map_err(|error| (-32603, failure_text(error)))?;
            serde_json::to_string_pretty(&categories).unwrap_or_default()
        }
        _ => return Err((-32002, format!("Resource not found: {uri}"))),
    };
    Ok(json!({"contents":[{"uri":uri,"mimeType":"text/plain","text":text}],"_meta":meta()}))
}

/// MCP pages default to 20 and hold at most 100 rows.
fn bounds(arguments: &Value) -> Result<(i64, i64), String> {
    let page = arguments["page"].as_i64().unwrap_or(0);
    let limit = arguments["limit"].as_i64().unwrap_or(20);
    if page < 0 || !(1..=100).contains(&limit) {
        return Err("400: Invalid page bounds".into());
    }
    Ok((page, limit))
}

fn page(page: i64, size: i64) -> Page {
    Page::new(
        u32::try_from(page).unwrap_or(u32::MAX),
        u32::try_from(size).unwrap_or(u32::MAX),
    )
}

fn uuid(arguments: &Value, name: &str) -> Result<Uuid, String> {
    arguments[name]
        .as_str()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("400: {name} is required"))
}

/// The tool error for a failed operation: `<status>: <message>`, as the REST API reports it.
fn failure_text(error: Failure) -> String {
    match error {
        Failure::Validation(_) => "400: Validation failed".into(),
        other => {
            let (status, message) = other.response_parts();
            format!("{}: {message}", status.as_u16())
        }
    }
}

/// Decodes a tool `input` object like a REST request body, with the same validation failures.
fn decode<T: DeserializeOwned>(value: &Value) -> Result<T, String> {
    crate::operations::kernel::decode(value).map_err(failure_text)
}

/// Builds the query of a listing from the tool arguments that are present.
fn filters<T: DeserializeOwned>(pairs: &[(&str, Option<Value>)]) -> Result<T, String> {
    let object: Map<String, Value> = pairs
        .iter()
        .filter_map(|(key, value)| Some(((*key).to_string(), value.clone()?)))
        .collect();
    serde_json::from_value(Value::Object(object)).map_err(|_| "400: Bad Request".to_string())
}

fn arg(arguments: &Value, key: &str) -> Option<Value> {
    arguments[key].as_str().map(|value| json!(value))
}

/// A projection as the API returns it: private markers removed.
fn view(result: Result<Value, Failure>) -> Result<Value, String> {
    result.map(|value| redact(value).0).map_err(failure_text)
}

fn rows(result: Result<Paged, Failure>) -> Result<Value, String> {
    view(result.map(|paged| Value::Array(paged.rows)))
}

fn input(arguments: &Value) -> Result<&Value, String> {
    arguments
        .get("input")
        .filter(|value| value.is_object())
        .ok_or_else(|| "400: input is required".into())
}

fn deleted(kind: &str, id: Uuid, message: &str) -> Value {
    json!({"success":true,"entityType":kind,"id":id,"message":message})
}

/// The order of either kind: faction first, then general.
async fn order_kind(ctx: &Ctx, pool: &PgPool, id: Uuid) -> Result<&'static str, String> {
    if management::read(ctx, pool, ("faction".into(), id))
        .await
        .is_ok()
    {
        return Ok("faction");
    }
    view(management::read(ctx, pool, ("general".into(), id)).await)?;
    Ok("general")
}

async fn call(ctx: &Ctx, pool: &PgPool, name: &str, arguments: &Value) -> Result<Value, String> {
    let subject = if name.contains("item")
        || name == "get_inventory_positions"
        || name == "list_asset_instances"
    {
        "Item"
    } else if name.contains("assembl") {
        "Assembly"
    } else if name.contains("event") {
        "Event"
    } else if name.contains("order") {
        "Order"
    } else {
        "Resource"
    };
    tool(ctx, pool, name, arguments).await.map_err(|error| {
        if error == "404: Resource not found" {
            format!("404: {subject} not found")
        } else {
            error
        }
    })
}

async fn tool(ctx: &Ctx, pool: &PgPool, name: &str, arguments: &Value) -> Result<Value, String> {
    match name {
        "search_items" => {
            let (number, limit) = bounds(arguments)?;
            let query = items::CatalogQuery {
                search: arguments["query"].as_str().unwrap_or_default().to_string(),
                category: arguments["category"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                ..Default::default()
            };
            rows(items::items(ctx, pool, query, page(number, limit)).await)
        }
        "get_item_details" => view(items::item(ctx, pool, uuid(arguments, "itemId")?).await),
        "create_item" => view(items::create_item(ctx, pool, decode(input(arguments)?)?).await),
        "save_items" => view(items::save_items(ctx, pool, decode(input(arguments)?)?).await),
        "update_item" => {
            let id = uuid(arguments, "itemId")?;
            view(items::update_item(ctx, pool, id, decode(input(arguments)?)?).await)
        }
        "delete_item" => {
            let id = uuid(arguments, "itemId")?;
            items::retire_item(ctx, pool, id)
                .await
                .map_err(failure_text)?;
            Ok(deleted("Item", id, "Item retired; history preserved"))
        }
        "create_assembly" => view(assemblies::create(ctx, pool, decode(input(arguments)?)?).await),
        "get_assembly_details" => {
            view(assemblies::read(ctx, pool, uuid(arguments, "assemblyId")?).await)
        }
        "list_assemblies" => {
            let (number, limit) = bounds(arguments)?;
            let query = filters(&[
                ("eventTag", arg(arguments, "eventTag")),
                ("page", Some(json!(number))),
                ("size", Some(json!(limit))),
            ])?;
            rows(assemblies::list(ctx, pool, query).await)
        }
        "update_assembly" => {
            let id = uuid(arguments, "assemblyId")?;
            view(assemblies::update(ctx, pool, id, decode(input(arguments)?)?).await)
        }
        "delete_assembly" => {
            let id = uuid(arguments, "assemblyId")?;
            assemblies::retire(ctx, pool, id)
                .await
                .map_err(failure_text)?;
            Ok(deleted(
                "Assembly",
                id,
                "Assembly retired; order history preserved",
            ))
        }
        "create_event" => view(records::create(ctx, pool, decode(input(arguments)?)?).await),
        "get_event_details" => view(records::read(ctx, pool, uuid(arguments, "eventId")?).await),
        "list_events" => {
            let (number, limit) = bounds(arguments)?;
            let query = filters(&[
                ("status", arg(arguments, "status")),
                ("page", Some(json!(number))),
                ("size", Some(json!(limit))),
            ])?;
            rows(records::list(ctx, pool, query).await)
        }
        "update_event" => {
            let id = uuid(arguments, "eventId")?;
            view(records::update(ctx, pool, id, decode(input(arguments)?)?).await)
        }
        "delete_event" => {
            let id = uuid(arguments, "eventId")?;
            records::remove(ctx, pool, id).await.map_err(failure_text)?;
            Ok(deleted("Event", id, "Event deleted"))
        }
        "list_storage_locations" => {
            let (number, limit) = bounds(arguments)?;
            let query = filters(&[
                ("subtreeId", arg(arguments, "locationId")),
                ("page", Some(json!(number))),
                ("size", Some(json!(limit))),
            ])?;
            rows(locations::list(ctx, pool, query).await)
        }
        "save_storage_structure" => {
            view(locations::structure(ctx, pool, decode(input(arguments)?)?).await)
        }
        "get_inventory_positions" => positions(ctx, pool, uuid(arguments, "itemId")?).await,
        "list_asset_instances" => {
            let (number, limit) = bounds(arguments)?;
            let id = uuid(arguments, "itemId")?;
            rows(item_assets::for_item(ctx, pool, id, page(number, limit)).await)
        }
        "check_low_stock_items" => low_stock(ctx, pool, arguments).await,
        "get_operational_summary" => summary(ctx, pool).await,
        "get_maintenance_alerts" => maintenance_alerts(ctx, pool, arguments).await,
        "get_order_details" => {
            let id = uuid(arguments, "orderId")?;
            let kind = order_kind(ctx, pool, id).await?;
            view(management::read(ctx, pool, (kind.into(), id)).await)
        }
        "create_faction_order" => {
            view(management::create(ctx, pool, "faction".into(), decode(input(arguments)?)?).await)
        }
        "create_general_order" => {
            view(management::create(ctx, pool, "general".into(), decode(input(arguments)?)?).await)
        }
        "prepare_order" => {
            let id = uuid(arguments, "orderId")?;
            let kind = order_kind(ctx, pool, id).await?;
            view(
                management::prepare(ctx, pool, (kind.into(), id), decode(input(arguments)?)?).await,
            )
        }
        "transition_order" => {
            let id = uuid(arguments, "orderId")?;
            let status = arguments["status"]
                .as_str()
                .filter(|status| status.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
                .ok_or("400: status is required")?;
            let kind = order_kind(ctx, pool, id).await?;
            if !fulfilment::known_status(status) {
                return Err("404: Not Found".into());
            }
            let body = arguments.get("input").cloned().unwrap_or_else(|| json!({}));
            view(
                management::transition(ctx, pool, (kind.into(), id, status.into()), decode(&body)?)
                    .await,
            )
        }
        "return_order" => {
            let id = uuid(arguments, "orderId")?;
            let kind = order_kind(ctx, pool, id).await?;
            view(
                management::reconcile(ctx, pool, (kind.into(), id), decode(input(arguments)?)?)
                    .await,
            )
        }
        "list_custody" => {
            if ctx.actor.account.role < Role::WarehouseCrew {
                return Err("403: Warehouse access required".into());
            }
            let (number, limit) = bounds(arguments)?;
            let rows = view(custody::list(ctx, pool, filters(&[])?).await)?;
            let filter = |key: &str| arguments[key].as_str().map(str::to_string);
            let (item, person, order) = (filter("itemId"), filter("personId"), filter("orderId"));
            let mut rows: Vec<Value> = rows
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|row| {
                    item.as_deref().is_none_or(|id| row["itemId"] == id)
                        && person.as_deref().is_none_or(|id| row["personId"] == id)
                        && order.as_deref().is_none_or(|id| row["orderId"] == id)
                })
                .collect();
            rows.sort_by(|a, b| a["key"].as_str().cmp(&b["key"].as_str()));
            Ok(Value::Array(
                rows.into_iter()
                    .skip((number * limit) as usize)
                    .take(limit as usize)
                    .collect(),
            ))
        }
        "list_movements" => {
            let (number, limit) = bounds(arguments)?;
            let query = filters(&[
                ("itemId", arg(arguments, "itemId")),
                ("assetInstanceId", arg(arguments, "assetId")),
                ("userId", arg(arguments, "personId")),
                ("type", arg(arguments, "type")),
                ("page", Some(json!(number))),
                ("size", Some(json!(limit))),
            ])?;
            rows(movements::list(ctx, pool, query).await)
        }
        _ => Err(format!("Tool not found: {name}")),
    }
}

/// Bulk/lot positions with command reservations; serialized items have none (use assets).
async fn positions(ctx: &Ctx, pool: &PgPool, item: Uuid) -> Result<Value, String> {
    let detail = view(items::item(ctx, pool, item).await)?;
    if detail["trackingMode"] == "serialized" {
        return Ok(json!([]));
    }
    let query = filters(&[
        ("itemId", Some(json!(item))),
        ("page", Some(json!(0))),
        ("size", Some(json!(200))),
    ])?;
    let rows = rows(lots::positions(ctx, pool, query).await)?;
    let rows = rows.as_array().cloned().unwrap_or_default();
    let filter = lots::LotFilter {
        page: Page::new(0, 200),
        ids: vec![item],
        location: None,
        search: String::new(),
        status: None,
    };
    let lots = rows_of(lots::lots(ctx, pool, filter).await);
    let location_ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|p| p["locationId"].as_str()?.parse().ok())
        .collect();
    let names = locations::names(ctx, pool, &location_ids)
        .await
        .map_err(|error| error.to_string())?;
    let mut result = Vec::new();
    for p in rows {
        let location = p["locationId"].as_str().unwrap_or_default();
        let name = location.parse::<Uuid>().ok().and_then(|id| names.get(&id));
        let lot = lots
            .iter()
            .find(|lot| !p["lotId"].is_null() && lot["id"] == p["lotId"])
            .cloned()
            .unwrap_or(Value::Null);
        result.push(json!({"id":p["id"],"locationId":location,"locationName":name,
            "quantityOnHand":p["quantityOnHand"],"quantityReserved":p["quantityReserved"],
            "availableQuantity":p["availableQuantity"],"quantityDamaged":p["quantityDamaged"],
            "quantityQuarantined":p["quantityQuarantined"],"quantityInTransit":p["quantityInTransit"],
            "lotNumber":lot["lotNumber"],"expiryDate":lot["expiryDate"]}));
    }
    Ok(Value::Array(result))
}

/// The rows of a listing, or none when it fails.
fn rows_of(result: Result<Paged, Failure>) -> Vec<Value> {
    rows(result)
        .ok()
        .and_then(|rows| rows.as_array().cloned())
        .unwrap_or_default()
}

async fn catalog_window(
    ctx: &Ctx,
    pool: &PgPool,
    number: i64,
    limit: i64,
) -> Result<(Vec<Value>, bool), String> {
    let window = items::items(
        ctx,
        pool,
        items::CatalogQuery::default(),
        page(0, (number + 1) * limit + 1),
    )
    .await;
    let window = match window {
        Ok(paged) => paged,
        // Large windows exceed the REST page bound; fall back to the exact page plus one probe row.
        Err(_) => items::items(
            ctx,
            pool,
            items::CatalogQuery::default(),
            page(number, limit),
        )
        .await
        .map_err(failure_text)?,
    };
    let mut rows = rows(Ok(window))?.as_array().cloned().unwrap_or_default();
    if rows.len() as i64 > limit && rows.len() as i64 > (number + 1) * limit {
        rows = rows.split_off((number * limit) as usize);
    }
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    Ok((rows, more))
}

async fn low_stock(ctx: &Ctx, pool: &PgPool, arguments: &Value) -> Result<Value, String> {
    let buffer = arguments["threshold"].as_i64().unwrap_or(0);
    if buffer < 0 {
        return Err("400: threshold must be non-negative".into());
    }
    let (page, limit) = bounds(arguments)?;
    let (items, more) = catalog_window(ctx, pool, page, limit).await?;
    let alerts: Vec<Value> = items
        .iter()
        .filter(|item| item["minStock"].as_i64().unwrap_or(0) > 0)
        .filter(|item| {
            item["stock"]["available"].as_i64().unwrap_or(0)
                <= item["minStock"].as_i64().unwrap_or(0) + buffer
        })
        .map(|item| {
            let available = item["stock"]["available"].as_i64().unwrap_or(0);
            let minimum = item["minStock"].as_i64().unwrap_or(0);
            json!({"itemId":item["id"],"sku":item["sku"],"name":item["name"],
                "currentOnHand":item["stock"]["onHand"],"currentAvailable":available,"minStock":minimum,
                "deficit":(minimum - available).max(0),
                "primaryLocation":item["expand"]["storageLocation"]["name"]})
        })
        .collect();
    Ok(json!({"alerts":alerts,"page":page,"limit":limit,"hasMore":more}))
}

async fn summary(ctx: &Ctx, pool: &PgPool) -> Result<Value, String> {
    let (items, assets, locations, events) = items::operational_counts(ctx, pool)
        .await
        .map_err(|error| error.to_string())?;
    Ok(
        json!({"totalActiveItems":items,"totalSerializedAssets":assets,
        "activeLocations":locations,"upcomingEventsCount":events}),
    )
}

async fn maintenance_alerts(ctx: &Ctx, pool: &PgPool, arguments: &Value) -> Result<Value, String> {
    let (page, limit) = bounds(arguments)?;
    let (items, more) = catalog_window(ctx, pool, page, limit).await?;
    let mut alerts = Vec::new();
    for item in &items {
        let id = item["id"].as_str().unwrap_or_default();
        if item["maintenanceStatus"] == "out_of_service" {
            alerts.push(
                json!({"type":"item","entityId":id,"codeOrSku":item["sku"],"name":item["name"],
                "issue":"Item maintenance","status":"out_of_service","dueDate":null}),
            );
        }
        let schedules = filters(&[
            ("itemId", Some(json!(id))),
            ("page", Some(json!(0))),
            ("size", Some(json!(200))),
        ])
        .ok()
        .map(|query| schedules::schedules(ctx, pool, query));
        let schedules = match schedules {
            Some(listing) => rows_of(listing.await),
            None => Vec::new(),
        };
        for schedule in schedules {
            let attention = schedule["attention"].as_str().unwrap_or("current");
            if attention == "current" {
                continue;
            }
            let status = match attention {
                "due_soon" => "warning",
                "overdue" => "due",
                other => other,
            };
            alerts.push(json!({"type":"schedule","entityId":schedule["id"],
                "codeOrSku":schedule["assetCode"].as_str().map_or(item["sku"].clone(), |code| json!(code)),
                "name":item["name"],"issue":format!("{} ({})",
                    schedule["input"]["maintenanceType"].as_str().unwrap_or_default(),
                    schedule["input"]["intervalType"].as_str().unwrap_or_default()),
                "status":status,"dueDate":schedule["input"]["dueAt"]}));
        }
        if item["trackingMode"] == "serialized" {
            let assets = match id.parse::<Uuid>() {
                Ok(item) => {
                    rows_of(item_assets::for_item(ctx, pool, item, Page::new(0, 200)).await)
                }
                Err(_) => Vec::new(),
            };
            for asset in assets {
                let condition = asset["conditionStatus"].as_str().unwrap_or_default();
                let service = asset["serviceStatus"].as_str().unwrap_or("certified");
                let damaged = matches!(condition, "damaged" | "unsafe");
                if damaged || service != "certified" {
                    alerts.push(json!({"type":"asset","entityId":asset["id"],"codeOrSku":asset["assetCode"],
                        "name":item["name"],"issue":format!("Condition: {condition}; service: {service}"),
                        "status":if damaged { condition } else { service },"dueDate":null}));
                }
            }
        }
    }
    Ok(json!({"alerts":alerts,"page":page,"limit":limit,"hasMore":more}))
}
