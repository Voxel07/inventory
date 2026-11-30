use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Tenant,
    ReadOnly,
    FactionLeader,
    Ash,
    WarehouseCrew,
    Admin,
}

impl Role {
    pub const ALL: [Self; 6] = [
        Self::Tenant,
        Self::ReadOnly,
        Self::FactionLeader,
        Self::Ash,
        Self::WarehouseCrew,
        Self::Admin,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tenant => "tenant",
            Self::ReadOnly => "read_only",
            Self::FactionLeader => "faction_leader",
            Self::Ash => "ash",
            Self::WarehouseCrew => "warehouse_crew",
            Self::Admin => "admin",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: Uuid,
    pub name: String,
    pub email: Option<String>,
    pub active: bool,
    pub role: Role,
    pub roles: Vec<Role>,
    pub factions: Vec<String>,
    pub access_revision: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Person {
    pub id: Uuid,
    pub name: String,
    pub active: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharingGroup {
    pub id: Uuid,
    pub name: String,
    pub revision: i64,
    pub owner_id: Option<Uuid>,
    pub members: Vec<Person>,
    pub member_ids: Vec<Uuid>,
    pub owner_name: Option<String>,
    pub can_manage: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GroupInput {
    pub name: String,
    pub revision: i64,
    pub member_ids: Vec<Uuid>,
    pub admin_managed: Option<bool>,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GroupDeletion {
    pub revision: i64,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Share {
    pub user_id: Option<Uuid>,
    pub group_id: Option<Uuid>,
    pub can_edit: bool,
    pub name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SharingInput {
    pub revision: i64,
    pub grants: Vec<Share>,
    pub owner_id: Option<Uuid>,
    pub public_use: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InheritedShare {
    pub location_id: Uuid,
    pub location_name: String,
    pub kind: String,
    pub principal_id: Uuid,
    pub name: String,
    pub can_edit: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sharing {
    pub private_resource: bool,
    pub owner_id: Option<Uuid>,
    pub owner_name: Option<String>,
    pub revision: i64,
    pub can_edit: bool,
    pub can_manage: bool,
    pub public_use: bool,
    pub grants: Vec<Share>,
    pub inherited: Vec<InheritedShare>,
    pub audience: Vec<SharingAudience>,
    pub sources: Vec<SharingAudience>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SharingAudience {
    pub kind: String,
    pub principal_id: Uuid,
    pub name: String,
    pub can_edit: bool,
}
