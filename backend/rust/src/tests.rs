use std::collections::BTreeMap;

use crate::operations::contracts::{
    Adjustment, AdjustmentInput, EventStatus, ItemDetail, SerializedItem, Sharing, SharingGroup,
    Transfer, TransferStatus, Vendor,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode},
    response::Response,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::{Uuid, uuid};

use crate::{initialize, operations};

const CABLE_TIES: Uuid = uuid!("00000000-0000-4000-8000-000000000010");
const GAFFER_TAPE: Uuid = uuid!("00000000-0000-4000-8000-000000000020");
const WAREHOUSE: Uuid = uuid!("00000000-0000-4000-8000-000000000001");
const COUNT_REVIEWER: Uuid = uuid!("00000000-0000-4000-8000-000000000002");

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Faction {
    id: Uuid,
    event_type: String,
    slug: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CountStatus {
    Counting,
    AwaitingRecount,
    AwaitingApproval,
    Approved,
    Posted,
}

/// The API with a rate limit no test reaches.
fn api_router(pool: PgPool, auth: operations::Auth) -> Router {
    operations::router(
        pool,
        auth,
        crate::platform::api::ApiBudget::new(1_000_000, std::time::Duration::from_secs(60)),
    )
}

async fn get(app: &Router, path: &str) -> Response {
    app.clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn post(app: &Router, item: Uuid, input: &AdjustmentInput) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/api/items/{item}/adjustments"))
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(input).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn body<T: DeserializeOwned>(response: Response) -> T {
    response_body(response, StatusCode::OK).await
}

async fn response_body<T: DeserializeOwned>(response: Response, status: StatusCode) -> T {
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    assert_eq!(actual, status, "{}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).unwrap()
}

fn command(quantity: i32) -> AdjustmentInput {
    AdjustmentInput {
        quantity,
        reason: "Count correction".into(),
        location_id: None,
        idempotency_key: Uuid::new_v4(),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogItem {
    id: Uuid,
    sku: String,
    name: String,
    storage_location: Option<Uuid>,
    stock: StockSummary,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StockSummary {
    on_hand: i64,
    reserved: i64,
    checked_out: i64,
    in_transit: i64,
    damaged: i64,
    ordered: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LocationResponse {
    id: Uuid,
    name: String,
    full_code: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssemblyResponse {
    id: Uuid,
    item_quantities: std::collections::BTreeMap<Uuid, i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EventResponse {
    id: Uuid,
    name: String,
    status: EventStatus,
    start_date: i64,
    end_date: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OrderResponse {
    id: Uuid,
    event_occurrence_id: Option<Uuid>,
    order_code: Option<String>,
    status: String,
    prepared_quantities: BTreeMap<Uuid, i32>,
    handed_over_quantities: BTreeMap<Uuid, i32>,
    returned_quantities: BTreeMap<Uuid, i32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CountResponse {
    id: Uuid,
    status: CountStatus,
    blind_count: bool,
    lines: Vec<CountLineResponse>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CountLineResponse {
    id: Uuid,
    expected_quantity: Option<i32>,
    variance_quantity: Option<i32>,
}

async fn page<T: DeserializeOwned>(response: Response) -> (Vec<T>, bool) {
    let header = response
        .headers()
        .get("x-has-more")
        .expect("pagination header");
    let more = header == "true";
    (body(response).await, more)
}

// InventoryApiTest.itemListsAreBoundedAndRejectInvalidPageSizes
#[sqlx::test(migrations = false)]
async fn catalog_search_and_paging(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool, operations::Auth::development());
    let (first, first_more) =
        page::<CatalogItem>(get(&app, "/api/items?search=pilot&page=0&size=1").await).await;
    let (second, second_more) =
        page::<CatalogItem>(get(&app, "/api/items?search=pilot&page=1&size=1").await).await;
    let (last, _) =
        page::<CatalogItem>(get(&app, "/api/items?search=pilot&page=2&size=1").await).await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id, CABLE_TIES);
    assert!(first_more);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].id, GAFFER_TAPE);
    assert!(!second_more);
    assert!(last.is_empty());
    assert_eq!(
        get(&app, "/api/items?size=201").await.status(),
        StatusCode::BAD_REQUEST
    );

    let (by_sku, _) = page::<CatalogItem>(get(&app, "/api/items?search=pilot-002").await).await;
    assert_eq!(by_sku.len(), 1);
    assert_eq!(by_sku[0].sku, "PILOT-002");
    let item: CatalogItem = body(get(&app, &format!("/api/items/{GAFFER_TAPE}")).await).await;
    assert_eq!(item.stock.on_hand, 5);
}

// PrivateInventoryApiTest.privateDefaultsHideCatalogHistoryAndCategoriesFromOutsidersAndWarehouseStaff
#[sqlx::test(migrations = false)]
async fn catalog_sharing_enforces_tenant_scope_and_inherited_grants(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let tenant = Uuid::new_v4();
    let reader = Uuid::new_v4();
    for (id, role) in [(tenant, "tenant"), (reader, "read_only")] {
        sqlx::query("INSERT INTO app_users (id,issuer,external_subject,name,role,roles,factions,created_at,updated_at)
            VALUES ($1::uuid,'test',$1::uuid::text,$2,$2,jsonb_build_array($2::text),'[]',0,0)")
            .bind(id).bind(role).execute(&pool).await.unwrap();
    }
    sqlx::query(
        "WITH policy AS (
            INSERT INTO inventory_access_policies (id, created_at, updated_at, owner_user_id, revision)
            SELECT gen_random_uuid(), 0, 0, id, 0 FROM app_users WHERE id = $2
            RETURNING id
         )
         UPDATE items SET access_policy_id = (SELECT id FROM policy) WHERE id = $1",
    )
    .bind(CABLE_TIES)
    .bind(tenant)
    .execute(&pool)
    .await
    .unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let (catalog, page_more) =
        page::<CatalogItem>(get(&app, "/api/items?page=0&size=1").await).await;
    assert_eq!(catalog.len(), 1);
    assert_eq!(catalog[0].id, GAFFER_TAPE);
    assert!(!page_more);
    assert_eq!(
        get(&app, &format!("/api/items/{CABLE_TIES}"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get(&app, &format!("/api/items/{CABLE_TIES}/adjustments"))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post(&app, CABLE_TIES, &command(1)).await.status(),
        StatusCode::NOT_FOUND
    );

    let tenant_app = api_router(pool.clone(), operations::Auth::test_as(tenant));
    let reader_app = api_router(pool, operations::Auth::test_as(reader));
    assert_eq!(
        get(&tenant_app, "/api/events").await.status(),
        StatusCode::FORBIDDEN
    );
    let (tenant_catalog, _) = page::<CatalogItem>(get(&tenant_app, "/api/items").await).await;
    assert_eq!(
        tenant_catalog
            .iter()
            .map(|item| item.id)
            .collect::<Vec<_>>(),
        vec![CABLE_TIES]
    );

    let root: LocationResponse = response_body(
        request(
            &tenant_app,
            Method::POST,
            "/api/storage-locations",
            json!({"name":"Private building","code":"PRIVATE","privateResource":true}),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    let shelf: LocationResponse = response_body(request(&tenant_app, Method::POST, "/api/storage-locations",
        json!({"name":"Shared shelf","code":"SHELF","parentLocationId":root.id,"privateResource":true})).await, StatusCode::OK).await;
    let item: CatalogItem = response_body(request(&tenant_app, Method::POST, "/api/items",
        json!({"sku":"SHARED-01","name":"Generator","category":"Equipment","storageLocation":shelf.id,
               "amount":2,"privateResource":true})).await, StatusCode::OK).await;
    let group: SharingGroup = response_body(request(&tenant_app, Method::POST, "/api/access/groups",
        json!({"name":"Building members","revision":0,"reason":"Initial group","memberIds":[reader]})).await, StatusCode::OK).await;
    let url = format!("/api/access/storage-locations/{}", root.id);
    let _: Sharing = body(
        request(
            &tenant_app,
            Method::PUT,
            &url,
            json!({"revision":0,"grants":[{"groupId":group.id,"canEdit":false}]}),
        )
        .await,
    )
    .await;
    let detail_url = format!("/api/items/{}/detail", item.id);
    let detail: ItemDetail = body(get(&reader_app, &detail_url).await).await;
    assert!(!detail.can_edit);
    assert_eq!(detail.positions[0].location_id, shelf.id);
    assert_eq!(
        post(&reader_app, item.id, &command(1)).await.status(),
        StatusCode::FORBIDDEN
    );
    let _: SharingGroup = body(request(&tenant_app,Method::PATCH,&format!("/api/access/groups/{}",group.id),
        json!({"name":group.name,"revision":group.revision,"reason":"Remove membership","memberIds":[]})).await).await;
    assert_eq!(
        get(&reader_app, &detail_url).await.status(),
        StatusCode::NOT_FOUND
    );

    // A direct item grant does not disclose a private home or position.
    let _: Sharing = body(
        request(
            &tenant_app,
            Method::PUT,
            &format!("/api/access/items/{}", item.id),
            json!({"revision":0,"grants":[{"userId":reader,"canEdit":true}]}),
        )
        .await,
    )
    .await;
    let detail: ItemDetail = body(get(&reader_app, &detail_url).await).await;
    assert!(detail.can_edit);
    assert!(detail.item.storage_location_id.is_none());
    assert!(detail.positions.is_empty());
    assert_eq!(detail.item.on_hand, 2);
}

// InventoryApiTest.approvedInventoryCountPostsSignedAdjustment and
// ConsumableRestockApiTest.directCheckoutRestockKeepsTheIssuedLimitAndIsIdempotent
#[sqlx::test(migrations = false)]
async fn signed_adjustment_replays_the_original_result(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let input = command(-3);
    let (first, replayed) = tokio::join!(
        post(&app, CABLE_TIES, &input),
        post(&app, CABLE_TIES, &input)
    );
    let first: Adjustment = body(first).await;
    let replayed: Adjustment = body(replayed).await;
    assert_eq!(first, replayed);
    assert_eq!(
        (first.quantity, first.balance_before, first.balance_after),
        (-3, 10, 7)
    );
    let changed = AdjustmentInput {
        quantity: -2,
        ..input.clone()
    };
    assert_eq!(
        post(&app, CABLE_TIES, &changed).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        post(&app, GAFFER_TAPE, &input).await.status(),
        StatusCode::CONFLICT
    );

    let row: CatalogItem = body(get(&app, &format!("/api/items/{CABLE_TIES}")).await).await;
    let history: Vec<Adjustment> =
        body(get(&app, &format!("/api/items/{CABLE_TIES}/adjustments")).await).await;
    assert_eq!(row.stock.on_hand, 7);
    assert_eq!(history, vec![first]);

    let events: Vec<(i64, i32)> = sqlx::query_as(
        "SELECT aggregate_revision, (payload->>'quantity')::integer FROM domain_event_outbox
         WHERE event_type = 'stock.changed' AND idempotency_key = $1",
    )
    .bind(input.idempotency_key)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(events, vec![(1, -3)]);
}

#[sqlx::test(migrations = false)]
async fn competing_removals_cannot_make_stock_negative(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool, operations::Auth::development());
    assert_eq!(
        post(&app, CABLE_TIES, &command(0)).await.status(),
        StatusCode::BAD_REQUEST
    );

    let first = command(-6);
    let second = command(-6);
    let (left, right) = tokio::join!(
        post(&app, CABLE_TIES, &first),
        post(&app, CABLE_TIES, &second)
    );
    let mut statuses = [left.status(), right.status()];
    statuses.sort_by_key(|status| status.as_u16());
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);

    let history: Vec<Adjustment> =
        body(get(&app, &format!("/api/items/{CABLE_TIES}/adjustments")).await).await;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].balance_after, 4);
}

#[sqlx::test(migrations = false)]
async fn failed_outbox_write_does_not_commit_the_movement(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    sqlx::query("ALTER TABLE domain_event_outbox ADD CHECK (event_type <> 'stock.changed')")
        .execute(&pool)
        .await
        .unwrap();

    let input = command(3);
    assert_eq!(
        post(&app, CABLE_TIES, &input).await.status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    let item: CatalogItem = body(get(&app, &format!("/api/items/{CABLE_TIES}")).await).await;
    let history: Vec<Adjustment> =
        body(get(&app, &format!("/api/items/{CABLE_TIES}/adjustments")).await).await;
    assert_eq!(item.stock.on_hand, 10);
    assert!(history.is_empty());

    let sequenced: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM integration_aggregate_sequences WHERE aggregate_id = $1)",
    )
    .bind(CABLE_TIES)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!sequenced);
}

async fn request(app: &Router, method: Method, path: &str, json: Value) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(json.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn create_location(
    app: &Router,
    name: &str,
    code: &str,
    parent: Option<Uuid>,
) -> LocationResponse {
    response_body(
        request(
            app,
            Method::POST,
            "/api/storage-locations",
            json!({
                "name": name,
                "code": code,
                "parentLocationId": parent,
            }),
        )
        .await,
        StatusCode::OK,
    )
    .await
}

// InventoryApiTest.deactivatingStorageLocationPreservesItemsAndAssets and
// InventoryApiTest.retiringItemPreservesItsTransactionHistory
#[sqlx::test(migrations = false)]
async fn catalog_lifecycle_preserves_positions_and_movement_history(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let warehouse = create_location(&app, "Main warehouse", "wh", None).await;
    let shelf = create_location(&app, "Supply shelf", "s1", Some(warehouse.id)).await;
    assert_eq!(shelf.full_code, "WH-S1");
    assert_eq!(
        request(
            &app,
            Method::DELETE,
            &format!("/api/storage-locations/{}", warehouse.id),
            Value::Null
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );

    let location_path = format!("/api/storage-locations/{}", shelf.id);
    let updated: LocationResponse = body(
        request(
            &app,
            Method::PATCH,
            &location_path,
            json!({"name":"New shelf name","keepParent":true}),
        )
        .await,
    )
    .await;
    assert_eq!(updated.name, "New shelf name");
    assert_eq!(updated.full_code, shelf.full_code);

    let details = json!({"name": "Packing rope", "sku": "NEW-001", "category": "Supplies",
        "storageLocation": shelf.id,"amount":8});
    let item: CatalogItem = response_body(
        request(&app, Method::POST, "/api/items", details).await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(item.name, "Packing rope");

    assert_eq!(
        request(
            &app,
            Method::POST,
            "/api/items",
            json!({"name":"Other rope", "sku":"new-001", "category":"Supplies","amount":0})
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );

    let mut adjustment = command(-3);
    adjustment.location_id = Some(shelf.id);
    let movement: Adjustment = body(post(&app, item.id, &adjustment).await).await;
    assert_eq!(movement.location_id, Some(shelf.id));
    assert_eq!((movement.balance_before, movement.balance_after), (8, 5));
    assert_eq!(
        post(&app, item.id, &command(-1)).await.status(),
        StatusCode::CONFLICT
    );

    let item_path = format!("/api/items/{}", item.id);
    let updated_item: CatalogItem = body(request(&app, Method::PATCH, &item_path,
        json!({"name":"Packing rope", "sku":"NEW-001", "category":"Packing", "description":"12 mm"})).await).await;
    assert_eq!(updated_item.storage_location, None);
    assert_eq!(updated_item.stock.on_hand, 5);

    assert_eq!(
        request(&app, Method::DELETE, &location_path, Value::Null)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    let detail: ItemDetail = body(get(&app, &format!("{item_path}/detail")).await).await;
    assert_eq!(detail.positions.len(), 1);
    assert_eq!(detail.positions[0].quantity, 5);
    assert!(!detail.positions[0].location_active);
    assert_eq!(detail.adjustments, vec![movement.clone()]);
    assert_eq!(
        post(&app, item.id, &adjustment).await.status(),
        StatusCode::NOT_FOUND
    );
    let mut new_adjustment = command(1);
    new_adjustment.location_id = Some(shelf.id);
    assert_eq!(
        post(&app, item.id, &new_adjustment).await.status(),
        StatusCode::NOT_FOUND
    );

    assert_eq!(
        request(&app, Method::DELETE, &item_path, Value::Null)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(get(&app, &item_path).await.status(), StatusCode::NOT_FOUND);
    let (history, _) =
        page::<Value>(get(&app, &format!("/api/transactions?itemId={}", item.id)).await).await;
    assert!(history.iter().any(|row| row["id"] == json!(movement.id)));
    let ledger: Vec<(String, i32)> = sqlx::query_as(
        "SELECT type, quantity FROM stock_transactions WHERE item_id = $1 ORDER BY type",
    )
    .bind(item.id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(ledger, vec![("added".into(), 8), ("adjusted".into(), -3)]);
}

#[sqlx::test(migrations = false)]
async fn location_adjustments_cannot_draw_from_another_position(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool, operations::Auth::development());
    let first = create_location(&app, "First shelf", "F1", None).await;
    let second = create_location(&app, "Second shelf", "S2", None).await;

    let addition = AdjustmentInput {
        location_id: Some(first.id),
        ..command(2)
    };
    assert_eq!(
        post(&app, CABLE_TIES, &addition).await.status(),
        StatusCode::OK
    );
    let wrong_location = AdjustmentInput {
        location_id: Some(second.id),
        ..addition.clone()
    };
    assert_eq!(
        post(&app, CABLE_TIES, &wrong_location).await.status(),
        StatusCode::CONFLICT
    );

    let take = AdjustmentInput {
        location_id: Some(first.id),
        ..command(-2)
    };
    let competing = AdjustmentInput {
        location_id: Some(first.id),
        ..command(-2)
    };
    let (first, second) = tokio::join!(
        post(&app, CABLE_TIES, &take),
        post(&app, CABLE_TIES, &competing)
    );
    let mut statuses = [first.status(), second.status()];
    statuses.sort_by_key(|status| status.as_u16());
    assert_eq!(statuses, [StatusCode::OK, StatusCode::CONFLICT]);

    let detail: ItemDetail =
        body(get(&app, &format!("/api/items/{CABLE_TIES}/detail")).await).await;
    assert_eq!(detail.item.on_hand, 10);
    assert!(detail.positions.is_empty());
}

// InventoryMcpTest.assemblyAndEventCommandsUseSharedContractsAndGuards and
// InventoryMcpTest.privateReadsNestedComponentsCategoriesAndEventMetricsAreScopedOverHttp
#[sqlx::test(migrations = false)]
async fn assembly_recipes_validate_components_without_consuming_stock(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool, operations::Auth::development());
    let path = "/api/assemblies";
    let input = json!({"name":"Setup kit","category":"Field","itemQuantities":{(CABLE_TIES.to_string()):2,(GAFFER_TAPE.to_string()):1}});
    let recipe: AssemblyResponse =
        body(request(&app, Method::POST, path, input.clone()).await).await;
    assert_eq!(recipe.item_quantities[&CABLE_TIES], 2);
    let (assemblies, _) =
        page::<AssemblyResponse>(get(&app, "/api/assemblies?search=field").await).await;
    assert_eq!(assemblies[0].id, recipe.id);
    let url = format!("{path}/{}", recipe.id);
    let invalid = json!({"name":"Other","itemQuantities":{(GAFFER_TAPE.to_string()):0}});
    assert_eq!(
        request(&app, Method::PATCH, &url, invalid).await.status(),
        StatusCode::BAD_REQUEST
    );
    let update = json!({"name":"Setup kit","itemQuantities":{(CABLE_TIES.to_string()):3}});
    let updated: AssemblyResponse = body(request(&app, Method::PATCH, &url, update).await).await;
    assert_eq!(updated.item_quantities.len(), 1);
    assert_eq!(updated.item_quantities[&CABLE_TIES], 3);
    let another: AssemblyResponse = body(
        request(
            &app,
            Method::POST,
            path,
            json!({
                "name":"Spare kit","itemQuantities":{(GAFFER_TAPE.to_string()):1}
            }),
        )
        .await,
    )
    .await;
    let item_url = format!("/api/items/{CABLE_TIES}");
    let item: CatalogItem = body(get(&app, &item_url).await).await;
    assert_eq!(item.stock.on_hand, 10);

    assert_eq!(
        request(&app, Method::DELETE, &item_url, Value::Null)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(get(&app, &url).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        request(&app, Method::POST, path, input).await.status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        request(&app, Method::DELETE, &url, Value::Null)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let another_url = format!("{path}/{}", another.id);
    assert_eq!(
        request(&app, Method::DELETE, &another_url, Value::Null)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        get(&app, &another_url).await.status(),
        StatusCode::NOT_FOUND
    );
}

// InventoryApiTest.transfersRejectEmptySourcesAndAmountsAboveAvailableStock
#[sqlx::test(migrations = false)]
async fn transfers_recheck_source_stock_before_dispatch(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool, operations::Auth::development());
    let source = create_location(&app, "Source", "SRC", None).await;
    let destination = create_location(&app, "Destination", "DST", None).await;
    let draft = |quantity, key| {
        json!({
            "idempotencyKey": key, "sourceLocationId": source.id, "destinationLocationId": destination.id,
            "lines": [{"itemId": CABLE_TIES, "quantity": quantity}],
        })
    };
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/api/transfers",
            draft(1, Uuid::new_v4())
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    let seed = AdjustmentInput {
        location_id: Some(source.id),
        ..command(3)
    };
    assert_eq!(post(&app, CABLE_TIES, &seed).await.status(), StatusCode::OK);
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/api/transfers",
            draft(4, Uuid::new_v4())
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );

    let key = Uuid::new_v4();
    let transfer: Transfer = response_body(
        request(&app, Method::POST, "/api/transfers", draft(3, key)).await,
        StatusCode::CREATED,
    )
    .await;
    let retried: Transfer = response_body(
        request(&app, Method::POST, "/api/transfers", draft(3, key)).await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(retried.id, transfer.id);
    assert_eq!(
        request(&app, Method::POST, "/api/transfers", draft(2, key))
            .await
            .status(),
        StatusCode::CONFLICT
    );

    let reduction = AdjustmentInput {
        location_id: Some(source.id),
        ..command(-2)
    };
    assert_eq!(
        post(&app, CABLE_TIES, &reduction).await.status(),
        StatusCode::OK
    );
    let url = format!("/api/transfers/{}", transfer.id);
    let dispatch = json!({"idempotencyKey": Uuid::new_v4()});
    assert_eq!(
        request(
            &app,
            Method::POST,
            &format!("{url}/dispatch"),
            dispatch.clone()
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    let unchanged: Transfer = body(get(&app, &url).await).await;
    assert_eq!(unchanged.status, TransferStatus::Requested);
    assert_eq!(unchanged.lines[0].picked_quantity, 0);
    let cancelled: Transfer =
        body(request(&app, Method::POST, &format!("{url}/cancel"), dispatch).await).await;
    assert_eq!(cancelled.status, TransferStatus::Cancelled);
}

// InventoryApiTest.serializedTransferPreservesIdentityAcrossTransit, adapted to bulk positions.
#[sqlx::test(migrations = false)]
async fn partial_transfer_receipts_are_idempotent_and_track_discrepancies(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool, operations::Auth::development());
    let source = create_location(&app, "Source", "SRC", None).await;
    let destination = create_location(&app, "Destination", "DST", None).await;
    let seed = AdjustmentInput {
        location_id: Some(source.id),
        ..command(5)
    };
    assert_eq!(
        post(&app, GAFFER_TAPE, &seed).await.status(),
        StatusCode::OK
    );
    let draft = json!({
        "idempotencyKey": Uuid::new_v4(), "sourceLocationId": source.id, "destinationLocationId": destination.id,
        "lines": [{"itemId": GAFFER_TAPE, "quantity": 5}],
    });
    let transfer: Transfer = response_body(
        request(&app, Method::POST, "/api/transfers", draft).await,
        StatusCode::CREATED,
    )
    .await;
    let url = format!("/api/transfers/{}", transfer.id);
    let dispatch = json!({"idempotencyKey": Uuid::new_v4()});
    let in_transit: Transfer =
        body(request(&app, Method::POST, &format!("{url}/dispatch"), dispatch).await).await;
    assert_eq!(in_transit.status, TransferStatus::InTransit);

    let item_url = format!("/api/items/{GAFFER_TAPE}");
    let item: CatalogItem = body(get(&app, &item_url).await).await;
    assert_eq!((item.stock.on_hand, item.stock.in_transit), (5, 5));
    assert_eq!(
        request(&app, Method::DELETE, &item_url, Value::Null)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let line = in_transit.lines[0].id;
    let receive = format!("{url}/receive");
    let partial = json!({
        "idempotencyKey": Uuid::new_v4(),
        "lines": [{"transferLineId": line, "receivedQuantity": 2, "discrepancyQuantity": 0}],
    });
    let posted: Transfer = body(request(&app, Method::POST, &receive, partial.clone()).await).await;
    assert_eq!(posted.status, TransferStatus::PartiallyReceived);
    let retried: Transfer = body(request(&app, Method::POST, &receive, partial).await).await;
    assert_eq!(retried.lines[0].received_quantity, 2);
    let item: CatalogItem = body(get(&app, &item_url).await).await;
    assert_eq!((item.stock.on_hand, item.stock.in_transit), (7, 3));

    let excessive = json!({
        "idempotencyKey": Uuid::new_v4(),
        "lines": [{"transferLineId": line, "receivedQuantity": 4, "discrepancyQuantity": 0}],
    });
    assert_eq!(
        request(&app, Method::POST, &receive, excessive)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let complete = json!({
        "idempotencyKey": Uuid::new_v4(),
        "lines": [{"transferLineId": line, "receivedQuantity": 2, "discrepancyQuantity": 1,
                   "discrepancyNotes": "One roll missing"}],
    });
    let receipt: Transfer = body(request(&app, Method::POST, &receive, complete).await).await;
    assert_eq!(receipt.status, TransferStatus::Received);
    assert_eq!(receipt.lines[0].received_quantity, 4);
    assert_eq!(receipt.lines[0].discrepancy_quantity, 1);
    let detail: ItemDetail = body(get(&app, &format!("{item_url}/detail")).await).await;
    assert_eq!((detail.item.on_hand, detail.item.in_transit), (9, 0));
    assert_eq!(detail.positions.len(), 1);
    assert_eq!(
        (
            detail.positions[0].location_id,
            detail.positions[0].quantity
        ),
        (destination.id, 4)
    );
}

// ReviewFollowupApiTest.restAndMcpEventPagesHaveStableContinuationWithoutDuplicates and
// InventoryApiTest.referenceFactionsAndEventTypesComeFromTheDatabase
#[sqlx::test(migrations = false)]
async fn event_dates_reference_data_and_paging_are_consistent(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool, operations::Auth::development());
    let event_types: Vec<String> = body(get(&app, "/api/event-types").await).await;
    assert!(event_types.iter().any(|value| value == "TNO"));
    let factions: Vec<Faction> = body(get(&app, "/api/factions?eventType=tno").await).await;
    assert!(factions.iter().any(|faction| faction.slug == "militar"));
    assert!(factions.iter().all(|faction| faction.event_type == "TNO"));

    // Calendar dates are midnight-UTC epoch milliseconds (2026-01-01).
    let start = 1_767_225_600_000_i64;
    let first: EventResponse = response_body(
        request(
            &app,
            Method::POST,
            "/api/events",
            json!({"eventType":"field", "startDate": start}),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(first.status, EventStatus::Planned);
    assert_eq!(first.start_date, first.end_date);
    assert_eq!(first.name, "FIELD 2026");
    let second: EventResponse = response_body(
        request(
            &app,
            Method::POST,
            "/api/events",
            json!({"eventType":"field", "startDate": start, "endDate":1_767_312_000_000_i64}),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(second.end_date, 1_767_312_000_000);
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/api/events",
            json!({"eventType":"field", "startDate":start, "endDate":1_767_139_200_000_i64})
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/api/events",
            json!({"eventType":"field", "startDate":1_767_229_200_000_i64})
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    let (one, more) =
        page::<EventResponse>(get(&app, "/api/events?eventType=field&size=1&page=0").await).await;
    let (two, last_more) =
        page::<EventResponse>(get(&app, "/api/events?eventType=field&size=1&page=1").await).await;
    assert!(more);
    assert!(!last_more);
    assert_ne!(one[0].id, two[0].id);
    assert_eq!(one[0].id, first.id.max(second.id));
}

// InventoryApiTest.unlinkedEventCanBeDeleted and InventoryMcpTest.eventDeletionRejectsPurchaseHistory.
#[sqlx::test(migrations = false)]
async fn events_can_be_updated_and_deleted_only_without_dependent_history(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let draft =
        json!({"eventType":"de", "name":"Warehouse event", "startDate":1_767_225_600_000_i64});
    let free: EventResponse = response_body(
        request(&app, Method::POST, "/api/events", draft.clone()).await,
        StatusCode::OK,
    )
    .await;
    let linked: EventResponse = response_body(
        request(&app, Method::POST, "/api/events", draft).await,
        StatusCode::OK,
    )
    .await;

    let free_url = format!("/api/events/{}", free.id);
    let update = json!({"eventType":"DE", "startDate":free.start_date, "status":"completed", "notes":"Finished"});
    let updated: EventResponse = body(request(&app, Method::PATCH, &free_url, update).await).await;
    assert_eq!(updated.status, EventStatus::Completed);
    assert_eq!(updated.name, free.name);
    assert_eq!(
        request(&app, Method::DELETE, &free_url, Value::Null)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(get(&app, &free_url).await.status(), StatusCode::NOT_FOUND);

    sqlx::query(
        "INSERT INTO stock_transactions
        (id,item_id,user_id,type,quantity,created_at,updated_at,occurred_at,event_occurrence_id)
        SELECT $1,$2,id,'added',1,0,0,0,$3 FROM app_users WHERE issuer = 'local-pilot'",
    )
    .bind(Uuid::new_v4())
    .bind(CABLE_TIES)
    .bind(linked.id)
    .execute(&pool)
    .await
    .unwrap();
    let linked_url = format!("/api/events/{}", linked.id);
    assert_eq!(
        request(&app, Method::DELETE, &linked_url, Value::Null)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(get(&app, &linked_url).await.status(), StatusCode::OK);
}

// InventoryApiTest.offlineFactionOrderCreationIsReplayedIdempotently and
// InventoryApiTest.rejectedOfflineCommandRollsBackItsPartialAggregateChanges
#[sqlx::test(migrations = false)]
async fn offline_adjustment_replay_matches_the_online_command_and_account(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let key = Uuid::new_v4();
    let input = json!({"itemId":CABLE_TIES,"transactionType":"adjusted","quantityChanged":4,"reason":"Count correction"});
    let offline = |command, owner| json!({"actions":[{"idempotencyKey":command,"ownerId":owner,"type":"transaction","payload":input}]});
    let wrong_key = Uuid::new_v4();
    let wrong: Value = body(
        request(
            &app,
            Method::POST,
            "/api/sync",
            offline(wrong_key, Uuid::new_v4()),
        )
        .await,
    )
    .await;
    assert_eq!(wrong["results"][0]["status"], "rejected");
    assert_eq!(
        wrong["results"][0]["error"],
        "The command was queued under another account"
    );
    let applied: Value =
        body(request(&app, Method::POST, "/api/sync", offline(key, WAREHOUSE)).await).await;
    assert_eq!(applied["results"][0]["status"], "applied", "{applied}");
    let mut online = input.clone();
    online["idempotencyKey"] = json!(key);
    let replay: Value = body(request(&app, Method::POST, "/api/transactions", online).await).await;
    assert_eq!(applied["results"][0]["entity"], replay);
    assert_eq!(replay["availabilityAfter"], 14);
    let conflict_key = Uuid::new_v4();
    let rejected: Value = body(
        request(
            &app,
            Method::POST,
            "/api/sync",
            json!({"actions":[
                {"idempotencyKey":conflict_key,"ownerId":WAREHOUSE,"type":"transaction",
                 "payload":{"itemId":CABLE_TIES,"transactionType":"checkout","quantityChanged":15}}
            ]}),
        )
        .await,
    )
    .await;
    assert_eq!(rejected["results"][0]["status"], "conflict", "{rejected}");
    let audit: BTreeMap<Uuid, String> = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT command_id,sync_status FROM sync_command_audit WHERE operation_type='transaction'",
    )
    .fetch_all(&pool)
    .await
    .unwrap()
    .into_iter()
    .collect();
    assert_eq!(
        audit,
        BTreeMap::from([
            (wrong_key, "rejected".into()),
            (key, "applied".into()),
            (conflict_key, "conflict".into()),
        ])
    );
    let item: CatalogItem = body(get(&app, &format!("/api/items/{CABLE_TIES}")).await).await;
    assert_eq!(item.stock.on_hand, 14);
}

async fn inventory_count(app: &Router, location: Uuid) -> CountResponse {
    response_body(
        request(
            app,
            Method::POST,
            "/api/inventory-counts",
            json!({"locationId":location,"blindCount":true}),
        )
        .await,
        StatusCode::CREATED,
    )
    .await
}

async fn submit_count(
    app: &Router,
    count: &CountResponse,
    action: &str,
    quantities: &[i32],
) -> CountResponse {
    assert_eq!(count.lines.len(), quantities.len());
    let lines = count
        .lines
        .iter()
        .zip(quantities)
        .map(|(line, quantity)| json!({"lineId":line.id,"quantity":quantity}))
        .collect::<Vec<_>>();
    body(
        request(
            app,
            Method::POST,
            &format!("/api/inventory-counts/{}/{action}", count.id),
            json!({"lines":lines}),
        )
        .await,
    )
    .await
}

// InventoryApiTest.approvedInventoryCountPostsSignedAdjustment
#[sqlx::test(migrations = false)]
async fn blind_count_requires_recount_and_reviewer_before_posting(pool: PgPool) {
    initialize(&pool).await.unwrap();
    sqlx::query(r#"UPDATE app_users SET role='admin', roles='["admin"]' WHERE id=$1"#)
        .bind(WAREHOUSE)
        .execute(&pool)
        .await
        .unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let place = create_location(&app, "Count shelf", "CNT", None).await;
    let opening = AdjustmentInput {
        location_id: Some(place.id),
        ..command(2)
    };
    assert_eq!(
        post(&app, CABLE_TIES, &opening).await.status(),
        StatusCode::OK
    );
    let count = inventory_count(&app, place.id).await;
    assert_eq!(count.status, CountStatus::Counting);
    assert!(count.blind_count);
    assert_eq!(count.lines[0].expected_quantity, None);
    let counted = submit_count(&app, &count, "submit", &[1]).await;
    assert_eq!(counted.status, CountStatus::AwaitingRecount);
    assert_eq!(counted.lines[0].expected_quantity, None);
    let recounted = submit_count(&app, &counted, "recount", &[1]).await;
    assert_eq!(recounted.status, CountStatus::AwaitingApproval);
    assert_eq!(recounted.lines[0].expected_quantity, Some(2));
    let approve = format!("/api/inventory-counts/{}/approve", count.id);
    assert_eq!(
        request(&app, Method::POST, &approve, json!({}))
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
    let reviewer = api_router(pool.clone(), operations::Auth::test_as(COUNT_REVIEWER));
    let approved: CountResponse =
        body(request(&reviewer, Method::POST, &approve, json!({})).await).await;
    assert_eq!(approved.lines[0].expected_quantity, Some(2));
    assert_eq!(approved.lines[0].variance_quantity, Some(-1));

    let post_url = format!("/api/inventory-counts/{}/post", count.id);
    let posted: CountResponse =
        body(request(&app, Method::POST, &post_url, Value::Null).await).await;
    assert_eq!(posted.status, CountStatus::Posted);
    assert_eq!(
        request(&app, Method::POST, &post_url, Value::Null)
            .await
            .status(),
        StatusCode::OK
    );
    let movements: Vec<i32> =
        sqlx::query_scalar("SELECT quantity FROM stock_transactions WHERE related_entity_id = $1")
            .bind(count.id)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(movements, vec![-1]);
    let item: ItemDetail = body(get(&app, &format!("/api/items/{CABLE_TIES}/detail")).await).await;
    assert_eq!(item.positions[0].quantity, 1);
}

// PriorityRefactorApiTest.relocatedCountRollsBackEveryLine
#[sqlx::test(migrations = false)]
async fn stale_position_blocks_entire_approved_count(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let place = create_location(&app, "Count shelf", "CNT", None).await;
    for item in [CABLE_TIES, GAFFER_TAPE] {
        let opening = AdjustmentInput {
            location_id: Some(place.id),
            ..command(2)
        };
        assert_eq!(post(&app, item, &opening).await.status(), StatusCode::OK);
    }
    let count = inventory_count(&app, place.id).await;
    let counted = submit_count(&app, &count, "submit", &[1, 1]).await;
    let recounted = submit_count(&app, &counted, "recount", &[1, 1]).await;
    let url = format!("/api/inventory-counts/{}", count.id);
    assert_eq!(recounted.status, CountStatus::AwaitingApproval);
    let reviewer = api_router(pool.clone(), operations::Auth::test_as(COUNT_REVIEWER));
    assert_eq!(
        request(
            &reviewer,
            Method::POST,
            &format!("{url}/approve"),
            json!({})
        )
        .await
        .status(),
        StatusCode::OK
    );

    let movement = AdjustmentInput {
        location_id: Some(place.id),
        ..command(1)
    };
    assert_eq!(
        post(&app, GAFFER_TAPE, &movement).await.status(),
        StatusCode::OK
    );
    assert_eq!(
        request(&app, Method::POST, &format!("{url}/post"), Value::Null)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let retained: CountResponse = body(get(&app, &url).await).await;
    assert_eq!(retained.status, CountStatus::Approved);
    let posted: i64 =
        sqlx::query_scalar("SELECT count(*) FROM stock_transactions WHERE related_entity_id = $1")
            .bind(count.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(posted, 0);
}

async fn order_draft(app: &Router, item: Uuid, quantity: i32) -> OrderResponse {
    response_body(
        request(
            app,
            Method::POST,
            "/api/orders/general",
            json!({"name":"Eventless order","purpose":"Warehouse workflow",
                "requestedQuantities":{(item.to_string()):quantity},"idempotencyKey":Uuid::new_v4()}),
        )
        .await,
        StatusCode::OK,
    )
    .await
}

async fn transition_order(app: &Router, kind: &str, id: Uuid, status: &str) -> Response {
    request(
        app,
        Method::POST,
        &format!("/api/orders/{kind}/{id}/transitions/{status}"),
        json!({"idempotencyKey":Uuid::new_v4(),"pickupLatitude":52.3791,"pickupLongitude":11.8233}),
    )
    .await
}

async fn prepare_order(
    app: &Router,
    kind: &str,
    order: Uuid,
    item: Uuid,
    quantity: i32,
) -> Response {
    request(
        app,
        Method::POST,
        &format!("/api/orders/{kind}/{order}/prepare"),
        json!({"idempotencyKey":Uuid::new_v4(),"preparedQuantities":{(item.to_string()):quantity}}),
    )
    .await
}

// InventoryFlowApiTest.eventlessOrderPicksAcrossLocationsAndReturnsToReturnPlace and
// InventoryApiTest.reservationsPreventDoubleAllocationAndBecomeCustodyOnPickup
#[sqlx::test(migrations = false)]
async fn bulk_order_reserves_across_positions_and_returns_idempotently(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let site = create_location(&app, "Order site", "ORD", None).await;
    let source = create_location(&app, "First shelf", "A", Some(site.id)).await;
    let second = create_location(&app, "Second shelf", "B", Some(site.id)).await;
    let returns = create_location(&app, "Returns shelf", "RET", Some(site.id)).await;
    let item: CatalogItem = response_body(request(&app, Method::POST, "/api/items", json!({
        "name":"Power cable","sku":"ORDER-CABLE","category":"Test","storageLocation":source.id,
        "returnLocation":returns.id,"amount":6
    })).await, StatusCode::OK).await;
    let opening = AdjustmentInput {
        location_id: Some(second.id),
        ..command(4)
    };
    assert_eq!(post(&app, item.id, &opening).await.status(), StatusCode::OK);

    let order = order_draft(&app, item.id, 10).await;
    assert_eq!(
        transition_order(&app, "general", order.id, "ready")
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        transition_order(&app, "general", order.id, "submitted")
            .await
            .status(),
        StatusCode::OK
    );
    let prepared: OrderResponse =
        body(prepare_order(&app, "general", order.id, item.id, 10).await).await;
    assert_eq!(prepared.prepared_quantities[&item.id], 10);
    let item_path = format!("/api/items/{}", item.id);
    let reserved: CatalogItem = body(get(&app, &item_path).await).await;
    assert_eq!((reserved.stock.on_hand, reserved.stock.reserved), (10, 10));

    let competing = order_draft(&app, item.id, 1).await;
    assert_eq!(
        transition_order(&app, "general", competing.id, "submitted")
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        prepare_order(&app, "general", competing.id, item.id, 1)
            .await
            .status(),
        StatusCode::CONFLICT
    );
    let adjustment = AdjustmentInput {
        location_id: Some(source.id),
        ..command(-1)
    };
    assert_eq!(
        post(&app, item.id, &adjustment).await.status(),
        StatusCode::CONFLICT
    );

    assert_eq!(
        transition_order(&app, "general", order.id, "ready")
            .await
            .status(),
        StatusCode::OK
    );
    let taken: OrderResponse =
        body(transition_order(&app, "general", order.id, "picked_up").await).await;
    assert_eq!(taken.handed_over_quantities[&item.id], 10);
    let checked_out: CatalogItem = body(get(&app, &item_path).await).await;
    assert_eq!(
        (
            checked_out.stock.on_hand,
            checked_out.stock.reserved,
            checked_out.stock.checked_out
        ),
        (0, 0, 10)
    );

    let return_url = format!("/api/orders/general/{}/return", order.id);
    let return_input = |quantity| {
        json!({
            "idempotencyKey":Uuid::new_v4(),
            "lines":{(item.id.to_string()):{"returned":quantity}}
        })
    };
    let first = return_input(6);
    let partially: OrderResponse =
        body(request(&app, Method::POST, &return_url, first.clone()).await).await;
    assert_eq!(partially.status, "partially_returned");
    let replay: OrderResponse = body(request(&app, Method::POST, &return_url, first).await).await;
    assert_eq!(replay.returned_quantities[&item.id], 6);
    assert_eq!(
        request(&app, Method::POST, &return_url, return_input(5))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    let returned: OrderResponse =
        body(request(&app, Method::POST, &return_url, return_input(4)).await).await;
    assert_eq!(returned.status, "returned");
    assert_eq!(
        transition_order(&app, "general", order.id, "closed")
            .await
            .status(),
        StatusCode::OK
    );

    let detail: ItemDetail = body(get(&app, &format!("{item_path}/detail")).await).await;
    assert_eq!((detail.item.on_hand, detail.item.checked_out), (10, 0));
    assert_eq!(detail.positions.len(), 1);
    assert_eq!(detail.positions[0].location_id, returns.id);
    let handovers: i64 =
        sqlx::query_scalar("SELECT count(*) FROM custody_handovers WHERE order_id = $1")
            .bind(order.id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(handovers, 3);
}

// InventoryApiTest.purchaseReceiptPostsStockDamageAndPositionIdempotently
#[sqlx::test(migrations = false)]
async fn purchase_receipt_posts_damaged_and_accepted_stock_once(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let site = create_location(&app, "Warehouse", "WH", None).await;
    let place = create_location(&app, "Receipt bay", "RCV", Some(site.id)).await;
    let vendor: Vendor = response_body(
        request(
            &app,
            Method::POST,
            "/api/vendors",
            json!({"name":"Warehouse vendor","preferredVendor":true}),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let item: CatalogItem = response_body(
        request(
            &app,
            Method::POST,
            "/api/items",
            json!({
                "name":"New supply","sku":"SUP-01","category":"Warehouse","amount":0,
            }),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    let item_url = format!("/api/items/{}", item.id);
    let purchase: Value = response_body(
        request(
            &app,
            Method::POST,
            "/api/purchase-orders",
            json!({
                "vendorId":vendor.id, "orderDate":1_767_225_600_000_i64,
                "lines":[{"itemId":item.id,"orderedQuantity":5,"unitPriceCents":125}],
            }),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    let draft_item: CatalogItem = body(get(&app, &item_url).await).await;
    assert_eq!(draft_item.stock.ordered, 0);
    assert_eq!(purchase["lines"][0]["unitPriceCents"], 125);
    let purchase_id = purchase["id"].as_str().unwrap();
    let line_id = purchase["lines"][0]["id"].as_str().unwrap();
    let url = format!("/api/purchase-orders/{purchase_id}/transitions");
    let ordered: Value =
        body(request(&app, Method::POST, &url, json!({"status":"ordered"})).await).await;
    assert_eq!(ordered["status"], "ordered");
    let ordered_item: CatalogItem = body(get(&app, &item_url).await).await;
    assert_eq!(ordered_item.stock.ordered, 5);

    let receipt_path = "/api/goods-receipts";
    let payload = json!({"purchaseOrderId":purchase_id,"receivingLocationId":place.id,
        "idempotencyKey":Uuid::new_v4(),"lines":[{
            "purchaseOrderLineId":line_id,"acceptedQuantity":2,"damagedQuantity":1,"rejectedQuantity":1
        }]
    });
    let receipt: Value = response_body(
        request(&app, Method::POST, receipt_path, payload.clone()).await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(receipt["status"], "partially_accepted");
    assert_eq!(receipt["lines"][0]["expectedQuantity"], 5);
    let replay: Value = response_body(
        request(&app, Method::POST, receipt_path, payload).await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(receipt["id"], replay["id"]);
    let reports: Vec<i32> =
        sqlx::query_scalar("SELECT quantity FROM damage_reports WHERE item_id=$1")
            .bind(item.id)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(reports, vec![1]);
    let stock: CatalogItem = body(get(&app, &item_url).await).await;
    assert_eq!(
        (
            stock.stock.on_hand,
            stock.stock.damaged,
            stock.stock.ordered
        ),
        (3, 1, 2)
    );
    let positions: Vec<Value> = body(
        get(
            &app,
            &format!(
                "/api/inventory-positions?itemId={}&locationId={}",
                item.id, place.id
            ),
        )
        .await,
    )
    .await;
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0]["quantityOnHand"], 3);
    assert_eq!(positions[0]["quantityDamaged"], 1);
    let attempts = AdjustmentInput {
        location_id: Some(place.id),
        ..command(-3)
    };
    assert_eq!(
        post(&app, item.id, &attempts).await.status(),
        StatusCode::CONFLICT
    );

    let cancelled: Value =
        body(request(&app, Method::POST, &url, json!({"status":"cancelled"})).await).await;
    assert_eq!(cancelled["status"], "cancelled");
    let stock: CatalogItem = body(get(&app, &item_url).await).await;
    assert_eq!((stock.stock.on_hand, stock.stock.ordered), (3, 0));
    let receipts: Vec<Value> = body(
        get(
            &app,
            &format!("{receipt_path}?purchaseOrderId={purchase_id}"),
        )
        .await,
    )
    .await;
    assert_eq!(receipts.len(), 1);
}

// InventoryFlowApiTest.damageStaysAtTheSelectedPositionThroughRepair
#[sqlx::test(migrations = false)]
async fn bulk_damage_hold_repairs_and_write_off_preserve_other_positions(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let first = create_location(&app, "First shelf", "A", None).await;
    let second = create_location(&app, "Second shelf", "B", None).await;
    for location in [first.id, second.id] {
        let stock = AdjustmentInput {
            location_id: Some(location),
            ..command(3)
        };
        assert_eq!(
            post(&app, CABLE_TIES, &stock).await.status(),
            StatusCode::OK
        );
    }
    let positions: Vec<Value> = body(
        get(
            &app,
            &format!(
                "/api/inventory-positions?itemId={CABLE_TIES}&locationId={}",
                second.id
            ),
        )
        .await,
    )
    .await;
    assert_eq!(positions.len(), 1);
    let report: Value = body(
        request(
            &app,
            Method::POST,
            "/api/damage-reports",
            json!({
                "itemId":CABLE_TIES,"positionId":positions[0]["id"],"amount":3,"severity":"medium",
                "description":"Cracked case","idempotencyKey":Uuid::new_v4()
            }),
        )
        .await,
    )
    .await;
    let withdrawal = AdjustmentInput {
        location_id: Some(second.id),
        ..command(-1)
    };
    assert_eq!(
        post(&app, CABLE_TIES, &withdrawal).await.status(),
        StatusCode::CONFLICT
    );

    let url = format!("/api/damage-reports/{}", report["id"].as_str().unwrap());
    let repair = json!({"amount":1,"status":"repaired","notes":"Fixed connector","idempotencyKey":Uuid::new_v4()});
    let patched: Value = body(request(&app, Method::PATCH, &url, repair.clone()).await).await;
    assert_eq!(patched["status"], "in_review");
    let replay: Value = body(request(&app, Method::PATCH, &url, repair).await).await;
    assert_eq!(replay["repairedAmount"], 1);
    let admin = api_router(pool, operations::Auth::test_as(COUNT_REVIEWER));
    let disposed: Value = body(request(&admin, Method::PATCH, &url,
        json!({"amount":2,"status":"written_off","notes":"Broken beyond repair","idempotencyKey":Uuid::new_v4()})).await).await;
    assert_eq!(disposed["status"], "resolved");
    assert_eq!(disposed["writtenOffAmount"], 2);

    let detail: ItemDetail =
        body(get(&app, &format!("/api/items/{CABLE_TIES}/detail")).await).await;
    assert_eq!((detail.item.on_hand, detail.item.damaged), (14, 0));
    assert_eq!(
        detail
            .positions
            .iter()
            .find(|pos| pos.location_id == first.id)
            .unwrap()
            .quantity,
        3
    );
    assert_eq!(
        detail
            .positions
            .iter()
            .find(|pos| pos.location_id == second.id)
            .unwrap()
            .quantity,
        1
    );
}

// InventoryApiTest.serializedItemCreationProvisionsAssetsAndBlocksTrackingModeChangeWithStock
// and InventoryApiTest.serializedAssetsCanBeSelectedForDirectCheckoutAndOrderPacking
#[sqlx::test(migrations = false)]
async fn serialized_units_keep_identity_and_code_across_custody(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool.clone(), operations::Auth::development());
    let place = create_location(&app, "Equipment shelf", "EQ", None).await;
    let item: SerializedItem = response_body(
        request(
            &app,
            Method::POST,
            "/api/serialized-items",
            json!({
                "sku":"GEN","name":"Generator","category":"Equipment","locationId":place.id,
                "initialQuantity":2,"idempotencyKey":Uuid::new_v4()
            }),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(
        item.assets
            .iter()
            .map(|asset| asset.code.as_str())
            .collect::<Vec<_>>(),
        vec!["GEN-001", "GEN-002"]
    );
    let url = format!("/api/serialized-items/{}/assets", item.id);
    let expanded: SerializedItem = response_body(
        request(
            &app,
            Method::POST,
            &url,
            json!({"idempotencyKey":Uuid::new_v4()}),
        )
        .await,
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(expanded.assets[2].code, "GEN-003");
    assert_eq!(
        request(
            &app,
            Method::POST,
            &url,
            json!({"code":"gen-003","idempotencyKey":Uuid::new_v4()})
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    let asset = &item.assets[0];
    let asset_url = format!("{url}/{}", asset.id);
    let checkout = json!({"version":asset.version,"idempotencyKey":Uuid::new_v4()});
    let taken: SerializedItem = body(
        request(
            &app,
            Method::POST,
            &format!("{asset_url}/checkout"),
            checkout.clone(),
        )
        .await,
    )
    .await;
    assert_eq!(taken.assets[0].status, "in_custody");
    assert_eq!(taken.assets[0].location_id, None);
    let replay: SerializedItem = body(
        request(
            &app,
            Method::POST,
            &format!("{asset_url}/checkout"),
            checkout,
        )
        .await,
    )
    .await;
    assert_eq!(taken.assets[0].version, replay.assets[0].version);
    assert_eq!(
        request(
            &app,
            Method::POST,
            &format!("{asset_url}/write-off"),
            json!({"version":taken.assets[0].version,"idempotencyKey":Uuid::new_v4()})
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    let returned: SerializedItem = body(
        request(
            &app,
            Method::POST,
            &format!("{asset_url}/checkin"),
            json!({"version":taken.assets[0].version,"idempotencyKey":Uuid::new_v4()}),
        )
        .await,
    )
    .await;
    assert_eq!(returned.assets[0].id, asset.id);
    assert_eq!(returned.assets[0].location_id, Some(place.id));
    let types: Vec<String> = sqlx::query_scalar(
        "SELECT type FROM stock_transactions WHERE asset_instance_id=$1 ORDER BY type",
    )
    .bind(asset.id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(types, vec!["added", "checkin", "checkout"]);
}

// InventoryApiTest.yearlyEventDatesAndSeparateFactionOrdersUseSelectedOccurrence
#[sqlx::test(migrations = false)]
async fn faction_order_requires_matching_faction_and_consumes_supplies_at_pickup(pool: PgPool) {
    initialize(&pool).await.unwrap();
    let app = api_router(pool, operations::Auth::development());
    let field: EventResponse = response_body(
        request(
            &app,
            Method::POST,
            "/api/events",
            json!({"eventType":"TNO","name":"Field event","startDate":1_767_225_600_000_i64}),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    let valid: Vec<Faction> = body(get(&app, "/api/factions?eventType=TNO").await).await;
    let invalid: Vec<Faction> = body(get(&app, "/api/factions?eventType=DE").await).await;
    let draft = |faction| {
        json!({"eventOccurrenceId":field.id,"factionId":faction,
        "requestedQuantities":{(CABLE_TIES.to_string()):2},"idempotencyKey":Uuid::new_v4()})
    };
    assert_eq!(
        request(
            &app,
            Method::POST,
            "/api/orders/faction",
            draft(invalid[0].id)
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let placed: OrderResponse = response_body(
        request(
            &app,
            Method::POST,
            "/api/orders/faction",
            draft(valid[0].id),
        )
        .await,
        StatusCode::OK,
    )
    .await;
    assert_eq!(placed.event_occurrence_id, Some(field.id));
    assert!(placed.order_code.is_some());
    for status in ["submitted", "preparing"] {
        let updated: OrderResponse =
            body(transition_order(&app, "faction", placed.id, status).await).await;
        assert_eq!(updated.status, status);
    }
    let prepared: OrderResponse =
        body(prepare_order(&app, "faction", placed.id, CABLE_TIES, 2).await).await;
    assert_eq!(prepared.prepared_quantities[&CABLE_TIES], 2);
    for (target, expected) in [
        ("ready", "ready"),
        ("picked_up", "returned"),
        ("closed", "closed"),
    ] {
        let updated: OrderResponse =
            body(transition_order(&app, "faction", placed.id, target).await).await;
        assert_eq!(updated.status, expected);
    }
    let stock: CatalogItem = body(get(&app, &format!("/api/items/{CABLE_TIES}")).await).await;
    assert_eq!(
        (
            stock.stock.on_hand,
            stock.stock.reserved,
            stock.stock.checked_out
        ),
        (8, 0, 0)
    );
}
