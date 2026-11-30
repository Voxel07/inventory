//! The operations a CSV import runs, as the job's account.
//!
//! Each method calls the domain service behind one REST operation with the same input decoding, result
//! projection and failure messages, so an import row behaves exactly like the request it replaces.

use std::{fmt::Display, future::Future};

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::csv_import::RowError;
use crate::operations::catalog::{assemblies, item_assets, items};
use crate::operations::events::{logistics, records};
use crate::operations::kernel::{Ctx, Failure, Page, Paged, output::redact};
use crate::operations::lending;
use crate::operations::maintenance::schedules;
use crate::operations::members;
use crate::operations::orders::{fulfilment, management};
use crate::operations::purchasing::{purchase_orders, vendors};
use crate::operations::stock::{counts, damage, lots, movements, repairs, transfers};
use crate::operations::storage::locations;

/// Listings are read in pages of this size.
const PAGE: u32 = 200;

/// The row failure for a failed operation, with the message the REST API reports.
fn failure(error: Failure) -> RowError {
    match error {
        Failure::Validation(_) => RowError {
            forbidden: false,
            retryable: false,
            message: "Validation failed".into(),
        },
        other => other.into(),
    }
}

fn bad_request() -> RowError {
    RowError {
        forbidden: false,
        retryable: false,
        message: "Bad Request".into(),
    }
}

fn decode<T: DeserializeOwned>(data: &Value) -> Result<T, RowError> {
    crate::operations::kernel::decode(data).map_err(failure)
}

/// A listing query from the given parameters.
fn query<T: DeserializeOwned>(pairs: &[(&str, Value)]) -> Result<T, RowError> {
    let object: Map<String, Value> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_string(), value.clone()))
        .collect();
    serde_json::from_value(Value::Object(object)).map_err(|_| bad_request())
}

fn uuid(id: impl Display) -> Result<Uuid, RowError> {
    id.to_string().parse().map_err(|_| bad_request())
}

/// A projection as the API returns it: private markers removed.
fn view<T: Serialize>(result: Result<T, Failure>) -> Result<Value, RowError> {
    result.map(|value| redact(json!(value)).0).map_err(failure)
}

/// Every row of a paged listing.
async fn every<T, F, Fut>(mut fetch: F) -> Result<Vec<Value>, RowError>
where
    T: Serialize,
    F: FnMut(Page) -> Fut,
    Fut: Future<Output = Result<Paged<T>, Failure>>,
{
    let mut rows = Vec::new();
    for number in 0.. {
        let page = fetch(Page::new(number, PAGE))
            .await
            .map_err(failure)?
            .into_values();
        let done = page.rows.len() < PAGE as usize;
        rows.extend(page.rows.into_iter().map(|row| redact(row).0));
        if done {
            break;
        }
    }
    Ok(rows)
}

fn paging(page: Page) -> [(&'static str, Value); 2] {
    [("page", json!(page.page)), ("size", json!(page.size))]
}

/// Repeats a listing query with each page's bounds.
fn paged<T: DeserializeOwned>(filters: &[(&str, Value)], page: Page) -> Result<T, Failure> {
    let pairs: Vec<(&str, Value)> = filters.iter().cloned().chain(paging(page)).collect();
    query(&pairs).map_err(|_| Failure::Invalid("Bad Request".into()))
}

pub(super) struct Api<'a> {
    pub(super) ctx: &'a Ctx,
    pub(super) pool: &'a PgPool,
    pub(super) job: Uuid,
    pub(super) lease: Uuid,
    pub(super) location_refs: tokio::sync::Mutex<Option<Vec<locations::LocationReference>>>,
}

impl Api<'_> {
    async fn require_access(&self) -> Result<(), RowError> {
        let allowed: Option<bool> = sqlx::query_scalar(
            "SELECT u.active AND u.access_revision=j.access_revision
             FROM csv_import_jobs j JOIN app_users u ON u.id=j.requested_by
             WHERE j.id=$1 AND j.lease=$2 AND j.lease_until>(extract(epoch FROM now())*1000)::bigint",
        )
        .bind(self.job)
        .bind(self.lease)
        .fetch_optional(self.pool)
        .await
        .map_err(Failure::from)?;
        match allowed {
            Some(true) => Ok(()),
            Some(false) => {
                Err(Failure::Forbidden("The submitting account's access changed").into())
            }
            None => Err(Failure::Unavailable("CSV import lease expired").into()),
        }
    }

    pub(super) async fn item(&self, id: impl Display) -> Result<Value, RowError> {
        view(items::item(self.ctx, self.pool, uuid(id)?).await)
    }

    pub(super) async fn item_reference(&self, reference: &str) -> Result<Option<Uuid>, RowError> {
        items::import_reference(self.ctx, self.pool, reference)
            .await
            .map_err(failure)
    }

    pub(super) async fn require_item(&self, id: Uuid) -> Result<(), RowError> {
        let mut connection = self.pool.acquire().await.map_err(Failure::from)?;
        items::item_policy(self.ctx, &mut connection, id)
            .await
            .map_err(failure)?;
        Ok(())
    }

    pub(super) async fn save_items(&self, key: Uuid, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(items::save_items_command(self.ctx, self.pool, decode(data)?, Some(key)).await)
    }

    pub(super) async fn item_assets(&self, item: impl Display) -> Result<Vec<Value>, RowError> {
        let item = uuid(item)?;
        every(|page| item_assets::for_item(self.ctx, self.pool, item, page)).await
    }

    pub(super) async fn create_assembly(&self, key: Uuid, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(assemblies::create_command(self.ctx, self.pool, decode(data)?, key).await)
    }

    pub(super) async fn locations(&self) -> Result<Vec<locations::LocationReference>, RowError> {
        let mut cached = self.location_refs.lock().await;
        if let Some(references) = cached.as_ref() {
            return Ok(references.clone());
        }
        let references = locations::import_references(self.ctx, self.pool)
            .await
            .map_err(failure)?;
        *cached = Some(references.clone());
        Ok(references)
    }

    pub(super) async fn create_location(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        let result = view(locations::create(self.ctx, self.pool, decode(data)?).await)?;
        *self.location_refs.lock().await = None;
        Ok(result)
    }

    pub(super) async fn factions(&self, event_type: &str) -> Result<Value, RowError> {
        view(records::factions(self.pool, query(&[("eventType", json!(event_type))])?).await)
    }

    pub(super) async fn create_faction(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(records::create_faction(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn lots(&self, search: &str) -> Result<Vec<Value>, RowError> {
        every(|page| {
            let filter = lots::LotFilter {
                page,
                ids: Vec::new(),
                location: None,
                search: search.to_string(),
                status: None,
            };
            lots::lots(self.ctx, self.pool, filter)
        })
        .await
    }

    pub(super) async fn movements(
        &self,
        item: Uuid,
        kind: &str,
        search: &str,
    ) -> Result<Vec<Value>, RowError> {
        let filters = &[
            ("itemId", json!(item)),
            ("transactionType", json!(kind)),
            ("search", json!(search)),
        ];
        every(
            |page| async move { movements::list(self.ctx, self.pool, paged(filters, page)?).await },
        )
        .await
    }

    pub(super) async fn create_movement(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(movements::create(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn events(&self, event_type: &str) -> Result<Vec<Value>, RowError> {
        let filters = &[("eventType", json!(event_type))];
        every(|page| async move { records::list(self.ctx, self.pool, paged(filters, page)?).await })
            .await
    }

    pub(super) async fn event(&self, id: impl Display) -> Result<Value, RowError> {
        view(records::read(self.ctx, self.pool, uuid(id)?).await)
    }

    pub(super) async fn save_event(
        &self,
        command: Uuid,
        event: Option<Uuid>,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(records::save_import(self.ctx, self.pool, event, decode(data)?, command).await)
    }

    pub(super) async fn people(&self) -> Result<Vec<Value>, RowError> {
        let people = view(logistics::people(self.pool, query(&paging(Page::new(0, PAGE)))?).await)?;
        Ok(people.as_array().cloned().unwrap_or_default())
    }

    pub(super) async fn attendees(&self, event: impl Display) -> Result<Value, RowError> {
        view(logistics::attendees(self.pool, uuid(event)?).await)
    }

    pub(super) async fn save_attendee(
        &self,
        event: &str,
        id: Option<&str>,
        data: &Value,
        command: Uuid,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(
            logistics::save_attendee(
                self.ctx,
                self.pool,
                uuid(event)?,
                id.map(uuid).transpose()?,
                decode(data)?,
                Some(command),
            )
            .await,
        )
    }

    pub(super) async fn timeline(&self, event: impl Display) -> Result<Value, RowError> {
        view(logistics::timeline(self.pool, uuid(event)?).await)
    }

    pub(super) async fn save_timeline(
        &self,
        event: &str,
        id: Option<&str>,
        data: &Value,
        command: Uuid,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(
            logistics::save_timeline(
                self.ctx,
                self.pool,
                uuid(event)?,
                id.map(uuid).transpose()?,
                decode(data)?,
                Some(command),
            )
            .await,
        )
    }

    pub(super) async fn orders(&self, kind: &str) -> Result<Vec<Value>, RowError> {
        every(|page| {
            let filter = management::OrderFilter {
                page,
                search: String::new(),
                status: Vec::new(),
                event_id: None,
                event_type: None,
                faction: None,
                code: None,
            };
            management::list(self.ctx, self.pool, kind.to_string(), filter)
        })
        .await
    }

    pub(super) async fn order(&self, kind: &str, id: impl Display) -> Result<Value, RowError> {
        view(management::read(self.ctx, self.pool, (kind.to_string(), uuid(id)?)).await)
    }

    pub(super) async fn create_order(&self, kind: &str, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(management::create(self.ctx, self.pool, kind.to_string(), decode(data)?).await)
    }

    pub(super) async fn imported_order(
        &self,
        kind: &str,
        command: Uuid,
        operation: &str,
    ) -> Result<Option<Value>, RowError> {
        let id = {
            let mut connection = self.pool.acquire().await.map_err(Failure::from)?;
            fulfilment::imported_order_id(self.ctx, &mut connection, command, operation)
                .await
                .map_err(failure)?
        };
        match id {
            Some(id) => self.order(kind, id).await.map(Some),
            None => Ok(None),
        }
    }

    pub(super) async fn update_order(
        &self,
        kind: &str,
        id: impl Display,
        data: &Value,
        command: Uuid,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(
            management::update_draft(
                self.ctx,
                self.pool,
                (kind.to_string(), uuid(id)?),
                decode(data)?,
                Some(command),
            )
            .await,
        )
    }

    pub(super) async fn transition_order(
        &self,
        kind: &str,
        id: impl Display,
        status: &str,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        let id = uuid(id)?;
        // An unknown transition is an unknown route.
        if !fulfilment::known_status(status) {
            return Err(RowError {
                forbidden: false,
                retryable: false,
                message: "Not Found".into(),
            });
        }
        view(
            management::transition(
                self.ctx,
                self.pool,
                (kind.to_string(), id, status.to_string()),
                decode(data)?,
            )
            .await,
        )
    }

    pub(super) async fn prepare_order(
        &self,
        kind: &str,
        id: impl Display,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(
            management::prepare(
                self.ctx,
                self.pool,
                (kind.to_string(), uuid(id)?),
                decode(data)?,
            )
            .await,
        )
    }

    pub(super) async fn return_order(
        &self,
        kind: &str,
        id: impl Display,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(
            management::reconcile(
                self.ctx,
                self.pool,
                (kind.to_string(), uuid(id)?),
                decode(data)?,
            )
            .await,
        )
    }

    pub(super) async fn return_all(
        &self,
        id: impl Display,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(management::return_all(self.ctx, self.pool, uuid(id)?, decode(data)?).await)
    }

    pub(super) async fn create_damage(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(damage::create(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn repairs(&self) -> Result<Vec<Value>, RowError> {
        every(|page| async move { repairs::list(self.ctx, self.pool, paged(&[], page)?).await })
            .await
    }

    pub(super) async fn create_repair(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(repairs::create(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn transition_repair(
        &self,
        id: impl Display,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(repairs::transition(self.ctx, self.pool, uuid(id)?, decode(data)?).await)
    }

    pub(super) async fn schedules(&self) -> Result<Vec<Value>, RowError> {
        every(|page| async move { schedules::schedules(self.ctx, self.pool, paged(&[], page)?).await }).await
    }

    pub(super) async fn create_schedule(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(schedules::create_schedule(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn vendors(&self, search: &str) -> Result<Vec<Value>, RowError> {
        every(|page| vendors::list(self.ctx, self.pool, search.trim(), None, page)).await
    }

    pub(super) async fn create_vendor(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(vendors::save_vendor(self.ctx, self.pool, None, decode(data)?).await)
    }

    pub(super) async fn purchase_orders(
        &self,
        search: Option<&str>,
    ) -> Result<Vec<Value>, RowError> {
        let filters: Vec<(&str, Value)> = search
            .map(|search| ("search", json!(search)))
            .into_iter()
            .collect();
        let filters = &filters;
        every(|page| async move {
            purchase_orders::list(self.ctx, self.pool, paged(filters, page)?).await
        })
        .await
    }

    pub(super) async fn create_purchase_order(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(purchase_orders::create(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn transition_purchase_order(
        &self,
        id: impl Display,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(purchase_orders::transition(self.ctx, self.pool, uuid(id)?, decode(data)?).await)
    }

    pub(super) async fn receive_goods(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(purchase_orders::receive(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn equipment(&self, item: impl Display) -> Result<Value, RowError> {
        view(lending::profile(self.ctx, self.pool, uuid(item)?).await)
    }

    pub(super) async fn update_equipment(
        &self,
        item: impl Display,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(lending::update(self.ctx, self.pool, uuid(item)?, decode(data)?).await)
    }

    pub(super) async fn commit_equipment(
        &self,
        item: impl Display,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(lending::commit(self.ctx, self.pool, uuid(item)?, decode(data)?).await)
    }

    pub(super) async fn loans(&self) -> Result<Vec<Value>, RowError> {
        every(|page| async move { lending::list(self.ctx, self.pool, paged(&[], page)?).await })
            .await
    }

    pub(super) async fn create_loan(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(lending::create(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn collect_loan(
        &self,
        id: impl Display,
        data: &Value,
        command: Uuid,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(
            lending::collect_for_import(self.ctx, self.pool, uuid(id)?, decode(data)?, command)
                .await,
        )
    }

    pub(super) async fn create_transfer(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(transfers::create(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn dispatch_transfer(
        &self,
        id: impl Display,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(transfers::dispatch(self.ctx, self.pool, uuid(id)?, decode(data)?).await)
    }

    pub(super) async fn receive_transfer(
        &self,
        id: impl Display,
        data: &Value,
    ) -> Result<Value, RowError> {
        self.require_access().await?;
        view(transfers::receive(self.ctx, self.pool, uuid(id)?, decode(data)?).await)
    }

    pub(super) async fn counts(&self, search: &str) -> Result<Vec<Value>, RowError> {
        let filters = &[("search", json!(search))];
        every(|page| async move { counts::list(self.ctx, self.pool, paged(filters, page)?).await })
            .await
    }

    pub(super) async fn create_count(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(counts::create(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn member_request(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(members::request(self.ctx, self.pool, decode(data)?).await)
    }

    pub(super) async fn member_custody(&self) -> Result<Value, RowError> {
        view(members::custody(self.ctx, self.pool).await)
    }

    pub(super) async fn member_return(&self, data: &Value) -> Result<Value, RowError> {
        self.require_access().await?;
        view(members::submit_return(self.ctx, self.pool, decode(data)?).await)
    }
}
