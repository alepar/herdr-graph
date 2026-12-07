//! Plan, effect and plan-time-id types (spec §3.3).
use crate::daemon::registry::CallerInfo;
use crate::model::change::{ReliedOn, RequestKind, Requester};
use crate::model::{
    ActionId, AnyId, AppId, CloneId, CommitId, MemberId, OpId, PlanId, SeatId, TeamspaceId,
    TemplateId, Timestamp,
};
use crate::writer::MutationError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Canonical `PlanEffect::kind` strings shared across planners, guards, and undo.
pub mod effect_kind {
    pub const TEAMSPACE_RETIRE: &str = "teamspace.retire";
    pub const TEAMSPACE_RELEASE: &str = "teamspace.release";
    pub const TEAMSPACE_ACTIVATE: &str = "teamspace.activate";
    pub const TEAMSPACE_DEFAULT_MANAGER: &str = "teamspace.default_manager";
    pub const SEAT_CREATE: &str = "seat.create";
    pub const SEAT_ACTIVATE: &str = "seat.activate";
    pub const SEAT_DEACTIVATE: &str = "seat.deactivate";
    pub const SEAT_RETIRE: &str = "seat.retire";
    pub const SEAT_RESURRECT: &str = "seat.resurrect";
    pub const SEAT_RELEASE: &str = "seat.release";
    pub const SEAT_MANAGER: &str = "seat.manager";
    pub const CLONE_RETIRE: &str = "clone.retire";
    pub const GRAPH_NODE_MANAGER: &str = "graph.node_manager_seat";
    pub const RUNTIME_CLOSE_WORKSPACE: &str = "runtime.close_workspace";
    pub const RUNTIME_CLOSE_TAB: &str = "runtime.close_tab";
    pub const RUNTIME_CLOSE_PANE: &str = "runtime.close_pane";
}

/// One desired-state delta a plan will perform; the reconciler realizes the `runtime.*` ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEffect {
    pub kind: String,
    pub object: AnyId,
    #[serde(default)]
    pub detail: serde_json::Value,
    #[serde(default)]
    pub induced: bool,
}

impl PlanEffect {
    pub fn new(kind: &str, object: impl Into<AnyId>, detail: serde_json::Value) -> Self {
        Self {
            kind: kind.to_owned(),
            object: object.into(),
            detail,
            induced: false,
        }
    }

    pub fn induced(mut self) -> Self {
        self.induced = true;
        self
    }

    pub fn is_retire_or_close(&self) -> bool {
        matches!(
            self.kind.as_str(),
            effect_kind::SEAT_RETIRE
                | effect_kind::SEAT_RELEASE
                | effect_kind::SEAT_DEACTIVATE
                | effect_kind::RUNTIME_CLOSE_TAB
                | effect_kind::TEAMSPACE_RETIRE
                | effect_kind::RUNTIME_CLOSE_WORKSPACE
                | effect_kind::TEAMSPACE_RELEASE
                | effect_kind::CLONE_RETIRE
                | effect_kind::RUNTIME_CLOSE_PANE
        )
    }

    pub fn is_pointer_write(&self) -> bool {
        matches!(
            self.kind.as_str(),
            effect_kind::SEAT_MANAGER
                | effect_kind::TEAMSPACE_DEFAULT_MANAGER
                | effect_kind::GRAPH_NODE_MANAGER
        )
    }

    pub fn pointer_target(&self) -> Option<SeatId> {
        self.detail
            .get("to")
            .and_then(|v| v.as_str())
            .and_then(|s| SeatId::parse(s).ok())
    }

    pub fn pointer_from(&self) -> Option<SeatId> {
        self.detail
            .get("from")
            .and_then(|v| v.as_str())
            .and_then(|s| SeatId::parse(s).ok())
    }

    pub fn pointer_to(&self) -> Result<Option<SeatId>, MutationError> {
        self.detail
            .get("to")
            .cloned()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|err| {
                MutationError::Bug(format!(
                    "{} {}: malformed to: {err}",
                    self.kind, self.object
                ))
            })
            .map(Option::flatten)
    }

    pub fn clears_node_manager(&self, nm: &SeatId) -> bool {
        self.kind == effect_kind::GRAPH_NODE_MANAGER
            && self.pointer_from().as_ref() == Some(nm)
            && self.detail.get("to").is_some_and(|v| v.is_null())
    }

    /// The effect's unified diff detail, when it carries one (rendered as a block, never inline).
    pub fn diff(&self) -> Option<&str> {
        self.detail
            .get("diff")
            .and_then(|d| d.as_str())
            .filter(|d| !d.is_empty())
    }

    /// One-line human rendering: `<kind> <object> <detail summary>`, with an `(induced)` suffix.
    pub fn describe(&self) -> String {
        let mut s = format!("{} {}", self.kind, self.object);
        match &self.detail {
            serde_json::Value::Null => {}
            serde_json::Value::Object(m) if m.is_empty() => {}
            serde_json::Value::Object(m) => {
                let parts: Vec<String> = m
                    .iter()
                    .filter(|(k, _)| k.as_str() != "diff")
                    .map(|(k, v)| format!("{k}={}", short(v)))
                    .collect();
                if !parts.is_empty() {
                    s.push(' ');
                    s.push_str(&parts.join(" "));
                }
            }
            other => {
                s.push(' ');
                s.push_str(&short(other));
            }
        }
        if self.induced {
            s.push_str(" (induced)");
        }
        s
    }
}

fn short(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => crate::plan::hash::canonical_json(other),
    }
}

/// Ids minted at plan time (slot name → id string), stored with the plan and reused on every recompute.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reserved(pub BTreeMap<String, String>);

pub trait ReservedId: Sized {
    fn mint() -> Self;
    fn parse_str(s: &str) -> Option<Self>;
    fn as_string(&self) -> String;
}

macro_rules! reserved_id {
    ($($t:ty),* $(,)?) => {$(
        impl ReservedId for $t {
            fn mint() -> Self { <$t>::new() }
            fn parse_str(s: &str) -> Option<Self> { <$t>::parse(s).ok() }
            fn as_string(&self) -> String { self.to_string() }
        }
    )*};
}
reserved_id!(
    SeatId,
    CloneId,
    TeamspaceId,
    AppId,
    ActionId,
    MemberId,
    TemplateId
);

impl Reserved {
    /// The id in `slot`, minting and recording one when the slot is empty (or holds a foreign id).
    pub fn get_or_mint<I: ReservedId>(&mut self, slot: &str) -> I {
        if let Some(id) = self.get::<I>(slot) {
            return id;
        }
        let id = I::mint();
        self.0.insert(slot.to_owned(), id.as_string());
        id
    }

    pub fn get<I: ReservedId>(&self, slot: &str) -> Option<I> {
        self.0.get(slot).and_then(|s| I::parse_str(s))
    }

    /// Required plan-time id from `slot`; missing or malformed is a writer bug (apply recomputes).
    pub fn require<I: ReservedId>(&self, slot: &str) -> Result<I, MutationError> {
        self.get(slot)
            .ok_or_else(|| MutationError::Bug(format!("plan reserved no {slot} id")))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanRequest {
    pub kind: RequestKind,
    pub args: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub id: PlanId,
    pub request: PlanRequest,
    pub committed_rev: CommitId,
    pub relied_on: Vec<ReliedOn>,
    pub effects: Vec<PlanEffect>,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub repair_required: Option<String>,
    pub reserved: Reserved,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredPlan {
    pub plan: Plan,
    pub hash: String,
    pub created_at: Timestamp,
    pub caller: CallerInfo,
    pub requester: Requester,
    #[serde(default)]
    pub supersedes: Option<OpId>,
}
