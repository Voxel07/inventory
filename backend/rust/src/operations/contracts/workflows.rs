use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReturnReportInput {
    pub item_id: Uuid,
    #[serde(default)]
    pub quantity: i32,
    pub asset_instance_id: Option<Uuid>,
    pub returned_for_user_id: Option<Uuid>,
    pub order_id: Option<Uuid>,
    pub placement_image: Option<String>,
    pub notes: Option<String>,
    pub event_occurrence_id: Option<Uuid>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReturnDecision {
    pub notes: Option<String>,
    pub hours_run: Option<f64>,
    pub meter_reading: Option<f64>,
}
