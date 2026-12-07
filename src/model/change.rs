//! ChangeRequest (spec §3.1): every write enters the system as one of these.
use crate::model::common::BlobHash;
use crate::model::ids::{AnyId, CloneId, NsId, OpId, PlanId, SeatId, TeamspaceId};
use crate::model::operation::Confirmation;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    TeamspaceCreate,
    TeamspaceRename,
    TeamspaceRetire,
    TeamspaceResurrect,
    TeamspaceAdopt,
    TeamspaceRelease,
    SeatCreate,
    SeatActivate,
    SeatDeactivate,
    SeatRename,
    SeatRetire,
    SeatResurrect,
    SeatAdopt,
    SeatRelease,
    SeatOverride,
    ManagerEdit,
    NodeManagerSet,
    CloneAdd,
    CloneRetire,
    ClonePurge,
    /// Legacy: the removed `clone rebind --pane` kind (hg-66u.15). Nothing creates it; the variant stays so old
    /// journal rows still deserialize.
    CloneRebind,
    ParticipationJoin,
    ParticipationLeave,
    TemplateCreate,
    TemplateEdit,
    TemplateCopy,
    ApplicationApply,
    ApplicationRetire,
    InstructionsEdit,
    ThreadsReconnect,
    Undo,
    /// Legacy: removed in H1; kept so journal rows and graph-change records written before still
    /// deserialize. Nothing creates it.
    ContentWrite,
    Observed,
    Bookkeeping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Organizational,
    /// Legacy: removed in H1 with `RequestKind::ContentWrite`; kept for deserialization only.
    Content,
    Observed,
    Bookkeeping,
}

impl RequestKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TeamspaceCreate => "teamspace_create",
            Self::TeamspaceRename => "teamspace_rename",
            Self::TeamspaceRetire => "teamspace_retire",
            Self::TeamspaceResurrect => "teamspace_resurrect",
            Self::TeamspaceAdopt => "teamspace_adopt",
            Self::TeamspaceRelease => "teamspace_release",
            Self::SeatCreate => "seat_create",
            Self::SeatActivate => "seat_activate",
            Self::SeatDeactivate => "seat_deactivate",
            Self::SeatRename => "seat_rename",
            Self::SeatRetire => "seat_retire",
            Self::SeatResurrect => "seat_resurrect",
            Self::SeatAdopt => "seat_adopt",
            Self::SeatRelease => "seat_release",
            Self::SeatOverride => "seat_override",
            Self::ManagerEdit => "manager_edit",
            Self::NodeManagerSet => "node_manager_set",
            Self::CloneAdd => "clone_add",
            Self::CloneRetire => "clone_retire",
            Self::ClonePurge => "clone_purge",
            Self::CloneRebind => "clone_rebind",
            Self::ParticipationJoin => "participation_join",
            Self::ParticipationLeave => "participation_leave",
            Self::TemplateCreate => "template_create",
            Self::TemplateEdit => "template_edit",
            Self::TemplateCopy => "template_copy",
            Self::ApplicationApply => "application_apply",
            Self::ApplicationRetire => "application_retire",
            Self::InstructionsEdit => "instructions_edit",
            Self::ThreadsReconnect => "threads_reconnect",
            Self::Undo => "undo",
            Self::ContentWrite => "content_write",
            Self::Observed => "observed",
            Self::Bookkeeping => "bookkeeping",
        }
    }
    pub fn category(self) -> Category {
        match self {
            RequestKind::ContentWrite => Category::Content,
            RequestKind::Observed => Category::Observed,
            RequestKind::Bookkeeping => Category::Bookkeeping,
            _ => Category::Organizational,
        }
    }
    /// Spec §3.2: only organizational kinds go through plan → confirm → apply.
    pub fn requires_confirmation(self) -> bool {
        self.category() == Category::Organizational
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Version {
    Rev(u64),
    Blob(BlobHash),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReliedOn {
    pub object: AnyId,
    pub version: Version,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Requester {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub teamspace: Option<TeamspaceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seat: Option<SeatId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clone: Option<CloneId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_session: Option<NsId>,
    #[serde(default, skip_serializing_if = "crate::model::common::is_false")]
    pub human: bool,
}

/// What `plan apply` admitted: the confirmed plan, the user's confirmation, and facts observed at admission
/// (e.g. the undo caller pane's live binding). Never part of the plan hash.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfirmedPlan {
    pub plan: PlanId,
    pub confirmation: Confirmation,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub observed: serde_json::Map<String, serde_json::Value>,
}

/// Every write (spec §3.1). Stored as JSON in the journal; `args` is kind-specific.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChangeRequest {
    pub kind: RequestKind,
    #[serde(default)]
    pub args: serde_json::Value,
    #[serde(default)]
    pub relied_on: Vec<ReliedOn>,
    pub requester: Requester,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<OpId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<ConfirmedPlan>,
}
