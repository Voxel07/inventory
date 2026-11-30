use std::sync::Arc;

use crate::operations::contracts::{Account, Role};
use uuid::Uuid;

use super::{Failure, commands::SyncEvidence};

/// The account an operation runs as.
#[derive(Clone)]
pub(crate) struct Actor {
    pub(crate) account: Account,
    pub(crate) development: bool,
    /// The signed-in administrator while `account` is impersonated (`IMPERSONATION_ENABLED`).
    pub(crate) impersonator: Option<Uuid>,
}

impl Actor {
    pub(crate) fn require(&self, minimum: Role) -> Result<(), Failure> {
        if self.account.role < minimum {
            return Err(Failure::Forbidden(
                "Your inventory role cannot perform this operation",
            ));
        }
        Ok(())
    }

    pub(crate) fn creates_inventory(&self) -> bool {
        self.account.role != Role::ReadOnly
    }
}

/// The caller of an operation. Authentication attaches it to each request; workers create it for the
/// account a job runs as. Offline replays also carry the device evidence that the command log records.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub(crate) actor: Actor,
    pub(crate) sync: Option<Arc<SyncEvidence>>,
}

impl Ctx {
    pub(crate) fn new(actor: Actor) -> Self {
        Self { actor, sync: None }
    }

    pub(crate) fn actor_id(&self) -> Uuid {
        self.actor.account.id
    }

    /// The administrator acting as `actor_id`; domain events record both.
    pub(crate) fn impersonator(&self) -> Option<Uuid> {
        self.actor.impersonator
    }

    /// The account that signed in: the administrator while impersonating, otherwise the actor.
    pub(crate) fn signed_in_id(&self) -> Uuid {
        self.actor.impersonator.unwrap_or(self.actor.account.id)
    }

    /// The same caller, replaying an offline command with its device evidence.
    pub(crate) fn replaying(&self, evidence: SyncEvidence) -> Self {
        Self {
            actor: self.actor.clone(),
            sync: Some(Arc::new(evidence)),
        }
    }
}
