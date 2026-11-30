mod access;
pub use access::*;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub id: Uuid,
    pub sku: String,
    pub name: String,
    pub category: String,
    pub description: Option<String>,
    pub storage_location_id: Option<Uuid>,
    pub on_hand: i64,
    pub in_transit: i64,
    pub reserved: i64,
    pub checked_out: i64,
    pub damaged: i64,
    pub ordered: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdjustmentInput {
    pub quantity: i32,
    pub reason: String,
    pub location_id: Option<Uuid>,
    pub idempotency_key: Uuid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Adjustment {
    pub id: Uuid,
    pub item_id: Uuid,
    pub quantity: i32,
    pub reason: String,
    pub location_id: Option<Uuid>,
    pub occurred_at: i64,
    pub balance_before: i32,
    pub balance_after: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StockPosition {
    pub location_id: Uuid,
    pub full_code: String,
    pub location_active: bool,
    pub quantity: i32,
    pub damaged: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ItemDetail {
    pub private_resource: bool,
    pub can_edit: bool,
    pub item: Item,
    pub adjustments: Vec<Adjustment>,
    pub positions: Vec<StockPosition>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssemblyLine {
    pub item_id: Uuid,
    pub sku: String,
    pub name: String,
    pub quantity: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Assembly {
    pub can_edit: bool,
    pub id: Uuid,
    pub name: String,
    pub category: Option<String>,
    pub description: Option<String>,
    pub lines: Vec<AssemblyLine>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ItemQuantity {
    pub item_id: Uuid,
    pub quantity: i32,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssemblyInput {
    #[serde(default, rename = "privateResource")]
    pub private_resource: bool,
    pub name: String,
    pub category: Option<String>,
    pub description: Option<String>,
    pub lines: Vec<ItemQuantity>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Requested,
    InTransit,
    PartiallyReceived,
    Received,
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferLine {
    pub id: Uuid,
    pub item_id: Uuid,
    pub item_name: String,
    pub asset_instance_id: Option<Uuid>,
    pub asset_code: Option<String>,
    pub lot_id: Option<Uuid>,
    pub requested_quantity: i32,
    pub picked_quantity: i32,
    pub received_quantity: i32,
    pub discrepancy_quantity: i32,
    pub discrepancy_notes: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transfer {
    pub id: Uuid,
    pub transfer_number: String,
    pub source_location_id: Uuid,
    pub destination_location_id: Uuid,
    pub status: TransferStatus,
    pub requested_by_id: Uuid,
    pub received_by_id: Option<Uuid>,
    pub dispatched_at: Option<i64>,
    pub received_at: Option<i64>,
    pub idempotency_key: Option<Uuid>,
    pub notes: Option<String>,
    pub lines: Vec<TransferLine>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TransferInput {
    pub idempotency_key: Uuid,
    pub source_location_id: Uuid,
    pub destination_location_id: Uuid,
    pub lines: Vec<ItemQuantity>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StockCommand {
    pub idempotency_key: Uuid,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReceiptLine {
    pub transfer_line_id: Uuid,
    pub received_quantity: i32,
    #[serde(default)]
    pub discrepancy_quantity: i32,
    pub discrepancy_notes: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReceiptInput {
    pub idempotency_key: Uuid,
    pub lines: Vec<ReceiptLine>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventStatus {
    #[default]
    Planned,
    Completed,
    Cancelled,
}

impl EventStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EventOccurrence {
    pub id: Uuid,
    pub event_type: String,
    pub name: String,
    pub start_date: i64,
    pub end_date: i64,
    pub status: EventStatus,
    pub notes: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EventInput {
    pub event_type: String,
    pub name: Option<String>,
    pub start_date: i64,
    pub end_date: Option<i64>,
    pub status: Option<EventStatus>,
    pub notes: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OrderKind {
    General,
    Faction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrderLine {
    pub id: Uuid,
    pub item_id: Uuid,
    pub item_name: String,
    pub requested: i32,
    pub prepared: i32,
    pub picked_up: i32,
    pub received_back: i32,
    pub consumed: i32,
    pub damaged: i32,
    pub written_off: i32,
    pub missing: i32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InventoryOrder {
    pub id: Uuid,
    pub kind: OrderKind,
    pub name: String,
    pub purpose: Option<String>,
    pub code: Option<String>,
    pub event_id: Option<Uuid>,
    pub faction_id: Option<Uuid>,
    pub status: String,
    pub revision: i64,
    pub lines: Vec<OrderLine>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OrderInput {
    pub kind: OrderKind,
    pub name: Option<String>,
    pub purpose: Option<String>,
    pub event_id: Option<Uuid>,
    pub faction_id: Option<Uuid>,
    pub lines: Vec<ItemQuantity>,
    pub idempotency_key: Uuid,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OrderDraftUpdate {
    pub name: Option<String>,
    pub purpose: Option<String>,
    pub lines: Vec<ItemQuantity>,
    pub expected_revision: i64,
    pub idempotency_key: Uuid,
}

/// A supplier; `sourceHost` is set when the item link scan generated it.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Vendor {
    pub id: Uuid,
    pub name: String,
    pub contact_person: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub address: Option<String>,
    pub website: Option<String>,
    pub payment_notes: Option<String>,
    pub preferred_vendor: bool,
    pub internal_notes: Option<String>,
    pub active: bool,
    pub source_host: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VendorInput {
    #[serde(default)]
    pub name: String,
    pub contact_person: Option<String>,
    pub email: Option<String>,
    pub phone: Option<String>,
    pub address: Option<String>,
    pub website: Option<String>,
    pub payment_notes: Option<String>,
    #[serde(default)]
    pub preferred_vendor: bool,
    pub internal_notes: Option<String>,
    pub active: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkDamageReport {
    pub id: Uuid,
    pub item_id: Uuid,
    pub item_name: String,
    pub location_id: Uuid,
    pub location_code: String,
    pub quantity: i32,
    pub repaired: i32,
    pub written_off: i32,
    pub severity: String,
    pub status: String,
    pub description: String,
    pub resolution_notes: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetUnit {
    pub held_by_me: bool,
    pub id: Uuid,
    pub code: String,
    pub status: String,
    pub condition: String,
    pub location_id: Option<Uuid>,
    pub version: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerializedItem {
    pub can_edit: bool,
    pub private_resource: bool,
    pub id: Uuid,
    pub sku: String,
    pub name: String,
    pub category: String,
    pub location_id: Option<Uuid>,
    pub assets: Vec<AssetUnit>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SerializedPage {
    pub items: Vec<SerializedItem>,
    pub has_more: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SerializedInput {
    #[serde(default)]
    pub private_resource: bool,
    pub sku: String,
    pub name: String,
    pub category: String,
    pub location_id: Option<Uuid>,
    pub initial_quantity: i32,
    pub idempotency_key: Uuid,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AddAsset {
    pub code: Option<String>,
    pub location_id: Option<Uuid>,
    pub idempotency_key: Uuid,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AssetChange {
    pub version: i64,
    pub code: Option<String>,
    pub condition: Option<String>,
    pub location_id: Option<Uuid>,
    pub idempotency_key: Uuid,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CateringSettings {
    pub daily_main_meal_stamps: i32,
    pub daily_breakfast_stamps: i32,
    pub first_day_main_meal_stamps: i32,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventPerson {
    pub id: Uuid,
    pub name: String,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttendeeRole {
    pub role: String,
    pub faction_id: Option<Uuid>,
    pub assignment: Option<String>,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttendeeInput {
    pub person_id: Option<Uuid>,
    pub person_name: String,
    pub arrives_at: Option<i64>,
    pub leaves_at: Option<i64>,
    pub food_stamps_issued: bool,
    pub notes: Option<String>,
    pub roles: Vec<AttendeeRole>,
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimelineInput {
    pub category: String,
    pub title: String,
    pub starts_at: i64,
    pub ends_at: Option<i64>,
    pub owner: Option<String>,
    pub location: Option<String>,
    pub status: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventPersonInput {
    pub name: String,
    pub user_id: Option<Uuid>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventDirectoryEntry {
    #[serde(flatten)]
    pub person: EventPerson,
    pub user_id: Option<Uuid>,
    pub user_name: Option<String>,
    pub attendances: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EventAccount {
    pub id: Uuid,
    pub name: String,
    pub linked_person_id: Option<Uuid>,
}

mod workflows;
pub use workflows::*;
