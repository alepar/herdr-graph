//! Threads effect family for the reconciler (spec §7.1-7.3): channel creation, required invitations,
//! participation, notifications, membership tracking and occupancy-keyed cleanup.
//!
//! `ThreadsSource` turns committed state into *wants* (a pure function of the graph and a few journal
//! facts); each want becomes a deterministic effect row whose payload lives in the journal's `meta` table
//! keyed by effect id. `ThreadsExecutor` performs them through `ThreadsPort`, records what threads actually
//! reported as bookkeeping mutations, and never records acceptance threads did not report.
mod channels;
mod seat_lifecycle;

pub(crate) use super::graph::{Graph, GraphCache};
#[cfg(test)]
pub(crate) use seat_lifecycle::key_link_target;
pub use seat_lifecycle::{refused_meta, resurrect_refused_key};

use super::assignment::{SeatTransition, admit_threads_seat};
use super::mapping::PaneSeatMap;
use super::namespace;
use crate::journal::{Journal, OpRow};
use crate::model::clone::{CloneRecord, InviteConstraint};
use crate::model::common::NameSource;
use crate::model::effect::{EffectKind, EffectRecord, EffectStatus};
use crate::model::operation::OpState;
use crate::model::{AnyId, CloneId, EffectId, HerdrPaneId, IdKind, OpId, Timestamp};
use crate::plan::store::PlanStore;
use crate::ports::threads::*;
use crate::reconcile::{DiffCx, EffectExecutor, EffectSource, ExecCx, ExecOutcome, PlannedEffect};
use channels::{channel_wants, channel_wants_for, membership_wants_for, seat_notify_want};
use seat_lifecycle::{rebind_wants, rebindable, seat_lifecycle_wants_for};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `EffectKind::Custom` name of the membership poll.
pub const POLL_KIND: &str = "threads.membership";
/// `EffectKind::Custom` name of the seat resolution of a bound clone without a `threads_seat`.
pub const RESOLVE_KIND: &str = "threads.resolve_seat";
/// `EffectKind::Custom` name of the seat resolution of an unseated clone from its key reservation.
pub const RESOLVE_RESERVED_KIND: &str = "threads.resolve_reserved_seat";
/// `EffectKind::Custom` name of the clear-on-reattach of a finished Restore intent (spec §14.4).
pub const CLEAR_RESTORE_KIND: &str = "threads.clear_restore";
/// `EffectKind::Custom` name of the seat succession of an undone or resurrected clone (spec §2, §8 interim).
pub const SUCCEED_KIND: &str = "threads.succeed_seat";
/// `EffectKind::Custom` name of the acknowledgement of a Restore whose seat needs no succession.
pub const ACK_RESTORE_KIND: &str = "threads.ack_restore";
/// `EffectKind::Custom` name of the un-retire of a Restore intent's reversibly retired seat (spec §8, D2).
pub const UNRETIRE_KIND: &str = "threads.unretire_seat";
/// `EffectKind::Custom` name of the finalization of a `Finalize{seat}` purge tombstone (spec §14.2).
pub const FINALIZE_KIND: &str = "threads.finalize_seat";
/// `EffectKind::Custom` name of the key release of a `ReleaseKey{key}` purge tombstone (spec §14.3).
pub const RELEASE_KEY_KIND: &str = "threads.release_key";
/// `EffectKind::Custom` name of the seatless continuity-key reservation of an active clone (spec §5, §16.5). The
/// key-link want (hg-66u.68) is the only want that binds a key to a seat.
pub const RESERVE_KEY_KIND: &str = "threads.reserve_key";
/// `EffectKind::Custom` name of the key-link want: binds a recorded reservation to the clone's target seat
/// (spec §14.12). It is the only want that issues a seat-bearing `ReserveContinuityKey`.
pub const KEY_LINK_KIND: &str = "threads.key_link";
/// `EffectKind::Custom` name of the resurrection of a Restore intent's reversibly retired keyless seat onto the
/// reopened pane (spec §3).
pub const RESURRECT_KIND: &str = "threads.resurrect_seat";
/// `EffectKind::Custom` name of the restart rebind of a held seat onto its own saved pane (spec §4, U2).
pub const REBIND_KIND: &str = "threads.rebind_held_seat";

const CUSTOM_KINDS: &[&str] = &[
    POLL_KIND,
    RESOLVE_KIND,
    RESOLVE_RESERVED_KIND,
    CLEAR_RESTORE_KIND,
    SUCCEED_KIND,
    ACK_RESTORE_KIND,
    UNRETIRE_KIND,
    RESURRECT_KIND,
    FINALIZE_KIND,
    RELEASE_KEY_KIND,
    RESERVE_KEY_KIND,
    KEY_LINK_KIND,
    REBIND_KIND,
];

const PAYLOAD_PREFIX: &str = "threads:payload:";
const TOPIC_PREFIX: &str = "threads:topic:";
const RELOAD_PREFIX: &str = "threads:reload:";
/// Plan-intent notifications are only raised for ops that committed this recently.
const INTENT_WINDOW: chrono::Duration = chrono::Duration::hours(24);
/// Committed ops scanned for plan-intent notifications.
const INTENT_SCAN: usize = 64;

/// What an effect row means beyond its kind and object; stored as JSON under `threads:payload:<effect id>`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub(crate) enum Payload {
    None,
    Invite {
        thread: String,
        constraint: InviteConstraint,
    },
    Release {
        thread: String,
        constraint: InviteConstraint,
    },
    /// `leaving`: an ordinary participation being left; polled until threads reports the member gone.
    Poll {
        thread: String,
        constraint: InviteConstraint,
        leaving: bool,
    },
    Notify {
        purpose: String,
        severity: Severity,
        body: String,
        key: String,
    },
    /// Resolve the threads seat of the clone's verified pane (a different pane is a different effect).
    ResolveSeat {
        pane: HerdrPaneId,
    },
    /// Resolve the seat of an unseated clone from its recorded key reservation (`key`); no pane is needed.
    ResolveReserved {
        key: String,
    },
    /// Drop the Restore intent of `epoch`: the restored agent reattached its seat.
    ClearRestore {
        epoch: OpId,
    },
    /// Resolve the reopened `pane` to a fresh seat and succeed the final-retired seat `from` with it.
    SucceedSeat {
        pane: HerdrPaneId,
        from: String,
        epoch: OpId,
    },
    /// The Restore of `epoch` needs no threads command: its seat is not retired. Sets `threads_done`.
    AckRestore {
        epoch: OpId,
    },
    /// Un-retire `seat`, the reversibly retired seat of the Restore intent of `epoch`.
    UnretireSeat {
        seat: String,
        epoch: OpId,
    },
    /// Resurrect `seat`, the reversibly retired keyless seat of the Restore of `epoch`, onto the reopened `pane`.
    /// `replace` is not in the payload: it is read at execution time, because only threads knows which seat the
    /// reopened pane holds now.
    ResurrectSeat {
        seat: String,
        pane: HerdrPaneId,
        epoch: OpId,
    },
    /// Finalize the retirement of `seat` for its `Finalize` purge tombstone.
    FinalizeSeat {
        seat: String,
    },
    /// Release `key` for its `ReleaseKey` purge tombstone, or route it to its seat's finalization.
    ReleaseKey {
        key: String,
    },
    /// Reserve the clone's continuity key (its id) with threads, bound to no seat.
    ReserveKey,
    /// Bind the clone's reserved `key` to `seat` (the key-link want).
    KeyLink {
        key: String,
        seat: String,
    },
    /// Rebind the restart-held `seat` onto its own saved `pane`; one per incarnation (`incarnation` is the
    /// `incarnation:changed_at` it runs for).
    RebindHeldSeat {
        seat: String,
        pane: HerdrPaneId,
        incarnation: Timestamp,
    },
}

impl Payload {
    pub(crate) fn effect_kind(&self) -> Option<EffectKind> {
        Some(match self {
            Self::None => return None,
            Self::Invite { .. } => EffectKind::Invite,
            Self::Release { .. } => EffectKind::ReleaseRequirement,
            Self::Notify { .. } => EffectKind::Notify,
            Self::Poll { .. } => EffectKind::Custom(POLL_KIND.into()),
            Self::ResolveSeat { .. } => EffectKind::Custom(RESOLVE_KIND.into()),
            Self::ResolveReserved { .. } => EffectKind::Custom(RESOLVE_RESERVED_KIND.into()),
            Self::ClearRestore { .. } => EffectKind::Custom(CLEAR_RESTORE_KIND.into()),
            Self::SucceedSeat { .. } => EffectKind::Custom(SUCCEED_KIND.into()),
            Self::AckRestore { .. } => EffectKind::Custom(ACK_RESTORE_KIND.into()),
            Self::UnretireSeat { .. } => EffectKind::Custom(UNRETIRE_KIND.into()),
            Self::ResurrectSeat { .. } => EffectKind::Custom(RESURRECT_KIND.into()),
            Self::FinalizeSeat { .. } => EffectKind::Custom(FINALIZE_KIND.into()),
            Self::ReleaseKey { .. } => EffectKind::Custom(RELEASE_KEY_KIND.into()),
            Self::ReserveKey => EffectKind::Custom(RESERVE_KEY_KIND.into()),
            Self::KeyLink { .. } => EffectKind::Custom(KEY_LINK_KIND.into()),
            Self::RebindHeldSeat { .. } => EffectKind::Custom(REBIND_KIND.into()),
        })
    }
}

struct Want {
    kind: EffectKind,
    object: AnyId,
    op: OpId,
    /// Goes into the effect identity (`ef_ = hash(op, object, kind, rev)`).
    identity_rev: u64,
    /// The object's committed revision (what the reconciler fences against).
    fencing_rev: u64,
    payload: Payload,
    /// Wants that must finish first.
    after: Vec<After>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum After {
    /// The `EnsureThread` of this teamspace or seat.
    Ensure(AnyId),
    /// The `ReleaseRequirement` of this clone's invitation to this thread: the old seat's episode ends
    /// before the new seat's begins.
    Release(AnyId, String),
}

/// The thread id graph derives from an object id (also what the port derives from `ensure:<object>`).
#[cfg(test)]
pub(crate) fn derived_thread(object: &AnyId) -> String {
    thread_for_ensure_key(&OpKey(format!("ensure:{object}"))).0
}

impl Want {
    /// Several wants of one kind can share an object and revision (one invite per thread), so a payload
    /// is folded into the revision half of the identity.
    fn identity_rev(&self) -> u64 {
        if self.payload == Payload::None {
            return self.identity_rev;
        }
        let mut h = Sha256::new();
        h.update(self.identity_rev.to_be_bytes());
        h.update(serde_json::to_vec(&self.payload).unwrap_or_default());
        u64::from_be_bytes(h.finalize()[..8].try_into().expect("8 bytes"))
    }
}

fn want(g: &Graph, kind: EffectKind, object: AnyId, identity_rev: u64, payload: Payload) -> Want {
    let fencing_rev = g.rev_of(&object).unwrap_or(identity_rev);
    Want {
        op: g.op_for(&object),
        kind,
        object,
        identity_rev,
        fencing_rev,
        payload,
        after: Vec::new(),
    }
}

fn want_payload(g: &Graph, object: AnyId, identity_rev: u64, payload: Payload) -> Want {
    let kind = payload
        .effect_kind()
        .expect("want_payload requires non-empty Payload");
    want(g, kind, object, identity_rev, payload)
}

fn clone_wants_for(g: &Graph, journal: &Journal, c: &CloneRecord, out: &mut Vec<Want>) {
    seat_lifecycle_wants_for(g, journal, c, out);
    membership_wants_for(g, c, out);
}

/// Everything the committed graph implies, minus what is already settled.
fn system_wants(g: &Graph, journal: &Journal) -> Vec<Want> {
    let mut out = Vec::new();
    channel_wants(g, journal, &mut out);
    for c in g.clones.values() {
        clone_wants_for(g, journal, c, &mut out);
    }
    out
}

const RELOAD_TEXT: &str = "Your instructions changed on disk. Reload your session (restart the agent or /clear) so it \
                           picks them up.";

/// `reload_required` flags -> one warning per flag episode (cleared when the flag is).
fn reload_wants(g: &Graph, journal: &Journal) -> Vec<Want> {
    let mut out = Vec::new();
    let mut flagged: Vec<(AnyId, u64, bool)> = Vec::new();
    for s in g.seats.values() {
        flagged.push((s.id.to_any(), s.rev, s.reload_required && g.seat_active(s)));
    }
    for c in g.clones.values() {
        flagged.push((c.id.to_any(), c.rev, c.reload_required && g.clone_active(c)));
    }
    for (object, rev, on) in flagged {
        let key = namespace::salt(&g.epoch, &format!("{RELOAD_PREFIX}{object}"));
        let notified = journal.meta_get(&key).ok().flatten().is_some();
        if !on {
            if notified {
                let _ = journal.meta_delete(&key);
            }
            continue;
        }
        if notified {
            continue;
        }
        let payload = Payload::Notify {
            purpose: "reload_required".into(),
            severity: Severity::Warn,
            body: RELOAD_TEXT.into(),
            key: format!("notify:reload_required:{object}:{rev}"),
        };
        out.push(want_payload(g, object, rev, payload));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// source
// ---------------------------------------------------------------------------------------------

pub struct ThreadsSource {
    instance: PathBuf,
    plans: PlanStore,
    cache: Arc<GraphCache>,
}

impl ThreadsSource {
    pub(crate) fn new(instance: &Path, cache: Arc<GraphCache>) -> Self {
        Self {
            instance: instance.to_path_buf(),
            plans: PlanStore::new(instance.join(".graph-local").join("plans")),
            cache,
        }
    }

    /// `.graph-local/worktree_dirty` entries (spec §3.5) -> one warning per (op, file) to the channel of the
    /// active seat whose folder contains the file. The effect identity folds in the key, so the journal's
    /// known-id check makes it once per file per op, across restarts. Files outside every seat folder are
    /// left to `doctor`.
    fn dirty_wants(&self, g: &Graph) -> Vec<Want> {
        let entries = crate::writer::worktree::read_dirty_all(&self.instance);
        if entries.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for entry in entries {
            let owner = g
                .seats
                .values()
                .filter_map(|seat| {
                    let f = g.folders.get(&seat.id.to_any())?.as_str();
                    (!f.is_empty()
                        && entry
                            .path
                            .strip_prefix(f)
                            .is_some_and(|rest| rest.starts_with('/')))
                    .then_some((f.len(), seat))
                })
                .max_by_key(|(len, _)| *len);
            let Some((_, seat)) = owner else { continue };
            if !g.seat_active(seat) {
                continue;
            }
            let op = entry
                .op
                .clone()
                .unwrap_or_else(|| OpId::from_ulid(ulid::Ulid::nil()));
            let path = &entry.path;
            let body = format!(
                "Your local edit to {path} was left in place: graph op {op} changed that file and did not overwrite it \
                 (see `herdr-graph doctor`). Commit your change through a plan (herdr-graph plan instructions set …, then herdr-graph apply) or discard it."
            );
            let key = format!("notify:worktree_dirty:{op}:{path}");
            out.push(seat_notify_want(
                seat,
                op,
                "worktree_dirty",
                Severity::Warn,
                body,
                key,
            ));
        }
        out
    }

    /// `threads.notify_rename` and `participation.leave_instruction` plan effects of recently committed ops.
    fn intent_wants(&self, g: &Graph, rows: &[&OpRow], now: Timestamp) -> Vec<Want> {
        let mut out = Vec::new();
        for row in rows {
            if !matches!(
                row.request.kind,
                RequestKind::TeamspaceRename
                    | RequestKind::SeatRename
                    | RequestKind::ParticipationLeave
            ) || row.updated_at < now - INTENT_WINDOW
            {
                continue;
            }
            let Some(plan_id) = row.request.confirmed.as_ref().map(|c| c.plan.clone()) else {
                continue;
            };
            let Some(stored) = self.plans.get(&plan_id).ok().flatten() else {
                continue;
            };
            let moved = stored
                .plan
                .effects
                .iter()
                .find(|e| e.kind == "teamspace.rename")
                .map(|e| {
                    let p = |k: &str| {
                        e.detail
                            .get(k)
                            .and_then(|v| v.as_str())
                            .unwrap_or("?")
                            .to_owned()
                    };
                    (p("path_from"), p("path_to"))
                });
            for e in &stored.plan.effects {
                let text = |k: &str| {
                    e.detail
                        .get(k)
                        .and_then(|v| v.as_str())
                        .unwrap_or("?")
                        .to_owned()
                };
                let (purpose, body) = match e.kind.as_str() {
                    "threads.notify_rename" => {
                        if e.detail.get("seat").is_some() {
                            let mut body =
                                format!("Seat {:?} was renamed to {:?}.", text("from"), text("to"));
                            let (from, to) = (text("path_from"), text("path_to"));
                            if from != to {
                                body.push_str(&format!(" Its folder moved from {from} to {to}."));
                            }
                            ("rename", body)
                        } else {
                            let mut body = format!(
                                "Teamspace {:?} was renamed to {:?}.",
                                text("from"),
                                text("to")
                            );
                            if let Some((from, to)) = &moved
                                && from != to
                            {
                                body.push_str(&format!(
                                    " Its repository folder moved from {from} to {to}."
                                ));
                            }
                            ("rename", body)
                        }
                    }
                    "participation.leave_instruction" => {
                        let seat = text("seat");
                        let rev = e.detail.get("rev").and_then(|v| v.as_u64()).unwrap_or(0);
                        let thread = text("thread");
                        let instruction =
                            serde_json::json!({ "op": row.op, "seat": seat, "rev": rev });
                        (
                            "leave_instruction",
                            format!(
                                "This seat no longer participates in thread {thread}. Delayed instruction {instruction}: each clone: run \
                                 `herdr-graph check-instruction {} {seat} {rev}`; if current, leave the thread yourself \
                                 (`herdr-threads leave {thread}`).",
                                row.op
                            ),
                        )
                    }
                    _ => continue,
                };
                let Some(seat) = g.seat_by_any(&e.object) else {
                    continue;
                };
                if !g.seat_active(seat) {
                    continue;
                }
                let key = format!("notify:{purpose}:{}:{}", row.op, e.object);
                out.push(seat_notify_want(
                    seat,
                    row.op.clone(),
                    purpose,
                    Severity::Info,
                    body,
                    key,
                ));
            }
        }
        out
    }

    /// Observed renames (a tab, workspace or pane relabelled in Herdr) of recently committed ops -> a rename
    /// notice, with the new folder path, to each affected active seat channel. The old name comes from the
    /// committed `name_history` entry this op wrote; an op that recorded nothing (same name, retired object)
    /// notifies nobody.
    fn observed_rename_wants(&self, g: &Graph, rows: &[&OpRow], now: Timestamp) -> Vec<Want> {
        let mut out = Vec::new();
        for row in rows {
            let args = &row.request.args;
            if row.request.kind != crate::model::change::RequestKind::Observed
                || args.get("sub").and_then(|v| v.as_str()) != Some("rename")
                || row.updated_at < now - INTENT_WINDOW
            {
                continue;
            }
            let Some(object) = args
                .get("object")
                .and_then(|v| serde_json::from_value::<AnyId>(v.clone()).ok())
            else {
                continue;
            };
            let Some(new) = args.get("new").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(observed_at) = args
                .get("observed_at")
                .and_then(|v| serde_json::from_value::<Timestamp>(v.clone()).ok())
            else {
                continue;
            };
            let history = |h: &[crate::model::common::NameChange]| {
                h.iter()
                    .rev()
                    .find(|c| {
                        c.source == NameSource::Observed
                            && c.new == new
                            && c.observed_at == observed_at
                    })
                    .map(|c| c.old.clone())
            };
            let path_of = |id: &AnyId| g.folders.get(id).map(|f| f.as_str());
            let mut notes: Vec<(&crate::model::seat::SeatRecord, String)> = Vec::new();
            match object.kind() {
                IdKind::Teamspace => {
                    let Some(ts) = g.teamspace_by_any(&object) else {
                        continue;
                    };
                    let Some(old) = history(&ts.name_history) else {
                        continue;
                    };
                    let Some(ts_path) = path_of(&object) else {
                        continue;
                    };
                    for seat in g
                        .seats
                        .values()
                        .filter(|s| s.teamspace == ts.id && g.seat_active(s))
                    {
                        let Some(seat_path) = path_of(&seat.id.to_any()) else {
                            continue;
                        };
                        notes.push((
                            seat,
                            format!(
                                "Teamspace {old:?} was renamed to {new:?} in Herdr. Its folder is now {ts_path}; this seat's folder is now {seat_path}."
                            ),
                        ));
                    }
                }
                IdKind::Seat => {
                    let Some(seat) = g.seat_by_any(&object) else {
                        continue;
                    };
                    let Some(old) = history(&seat.name_history) else {
                        continue;
                    };
                    if !g.seat_active(seat) {
                        continue;
                    }
                    let Some(path) = path_of(&object) else {
                        continue;
                    };
                    notes.push((
                        seat,
                        format!("Seat {old:?} was renamed to {new:?} in Herdr. Its folder is now {path}."),
                    ));
                }
                IdKind::Clone => {
                    let Some(clone) = g.clone_by_any(&object) else {
                        continue;
                    };
                    let Some(old) = history(&clone.name_history) else {
                        continue;
                    };
                    let Some(seat) = g.seats.get(&clone.seat).filter(|s| g.seat_active(s)) else {
                        continue;
                    };
                    let Some(path) = path_of(&object) else {
                        continue;
                    };
                    notes.push((
                        seat,
                        format!("Clone {old:?} of this seat was renamed to {new:?} in Herdr. Its folder is now {path}."),
                    ));
                }
                _ => continue,
            }
            out.extend(notes.into_iter().map(|(seat, body)| {
                let key = format!("notify:rename:{}:{}", row.op, seat.id);
                seat_notify_want(seat, row.op.clone(), "rename", Severity::Info, body, key)
            }));
        }
        out
    }
}

use crate::model::change::RequestKind;

fn payload_key(id: &EffectId) -> String {
    format!("{PAYLOAD_PREFIX}{id}")
}

fn payload_of(journal: &Journal, id: &EffectId) -> Option<Payload> {
    serde_json::from_str(&journal.meta_get(&payload_key(id)).ok().flatten()?).ok()
}

fn cached_payload<'a>(
    journal: &Journal,
    cache: &'a mut BTreeMap<EffectId, Option<Payload>>,
    id: &EffectId,
) -> &'a Option<Payload> {
    cache
        .entry(id.clone())
        .or_insert_with(|| payload_of(journal, id))
}

impl EffectSource for ThreadsSource {
    fn effects(&self, cx: &DiffCx<'_>) -> Vec<PlannedEffect> {
        let g = match self.cache.get(cx.tree, cx.head) {
            Ok(g) => g,
            Err(e) => {
                eprintln!(
                    "herdr-graph: threads: cannot read the graph at {}: {e}",
                    cx.head.0
                );
                return Vec::new();
            }
        };
        let mut wants = system_wants(&g, cx.journal);
        wants.extend(reload_wants(&g, cx.journal));
        let committed_ops = cx
            .journal
            .list(&[OpState::Committed], INTENT_SCAN)
            .unwrap_or_default();
        let recent_ops: Vec<&OpRow> = match &g.namespace_op {
            None => committed_ops.iter().collect(),
            Some(op) => match cx.journal.get(op).ok().flatten().map(|r| r.seq) {
                None => Vec::new(),
                Some(boundary_seq) => committed_ops
                    .iter()
                    .filter(|row| row.seq > boundary_seq)
                    .collect(),
            },
        };
        wants.extend(self.intent_wants(&g, &recent_ops, cx.now));
        wants.extend(rebind_wants(&g, cx.journal, cx.snapshot));
        wants.extend(self.observed_rename_wants(&g, &recent_ops, cx.now));
        wants.extend(self.dirty_wants(&g));

        // Fetch open effects once instead of querying/deserializing every historical effect per want.
        let mut open_by_key: HashMap<(AnyId, EffectKind), Vec<EffectRecord>> = HashMap::new();
        for r in cx
            .journal
            .effects_with_status(&[EffectStatus::Pending, EffectStatus::Unknown])
            .unwrap_or_default()
        {
            open_by_key
                .entry((r.object.clone(), r.kind.clone()))
                .or_default()
                .push(r);
        }
        let mut payload_cache: BTreeMap<EffectId, Option<Payload>> = BTreeMap::new();
        let label = epoch_label(&g.epoch);

        // First pass: identities, dropping wants that an open row already covers.
        let mut ids: Vec<Option<EffectId>> = Vec::with_capacity(wants.len());
        let mut ensure_ids: BTreeMap<AnyId, EffectId> = BTreeMap::new();
        let mut release_ids: BTreeMap<(AnyId, String), EffectId> = BTreeMap::new();
        for w in &wants {
            let open = open_by_key
                .get(&(w.object.clone(), w.kind.clone()))
                .and_then(|rows| {
                    rows.iter().find(|r| {
                        r.nonce_label == label
                            && (matches!(w.payload, Payload::None)
                                || cached_payload(cx.journal, &mut payload_cache, &r.id).as_ref()
                                    == Some(&w.payload))
                    })
                });
            let id = EffectRecord::identity(
                &w.op,
                &w.object,
                &w.kind,
                epoch_rev(&g.epoch, w.identity_rev()),
            );
            if w.kind == EffectKind::EnsureThread {
                ensure_ids.insert(
                    w.object.clone(),
                    open.map_or_else(|| id.clone(), |r| r.id.clone()),
                );
            }
            if let Payload::Release { thread, .. } = &w.payload {
                release_ids.insert(
                    (w.object.clone(), thread.clone()),
                    open.map_or_else(|| id.clone(), |r| r.id.clone()),
                );
            }
            ids.push(open.is_none().then_some(id));
        }

        let mut planned = Vec::new();
        for (w, id) in wants.iter().zip(ids) {
            let Some(id) = id else { continue };
            if !matches!(w.payload, Payload::None)
                && let Ok(json) = serde_json::to_string(&w.payload)
            {
                let _ = cx.journal.meta_set(&payload_key(&id), &json);
            }
            let deps = w
                .after
                .iter()
                .filter_map(|a| match a {
                    After::Ensure(o) => ensure_ids.get(o),
                    After::Release(o, t) => release_ids.get(&(o.clone(), t.clone())),
                })
                .cloned()
                .collect();
            planned.push(PlannedEffect {
                record: EffectRecord {
                    id,
                    op: w.op.clone(),
                    object: w.object.clone(),
                    kind: w.kind.clone(),
                    object_rev: w.identity_rev(),
                    fencing_rev: w.fencing_rev,
                    status: EffectStatus::Pending,
                    predicted: vec![],
                    nonce_label: label.clone(),
                    attempts: 0,
                    last_error: None,
                    updated_at: cx.now,
                    sched: Default::default(),
                },
                deps,
            });
        }
        planned
    }
}

// ---------------------------------------------------------------------------------------------
// executor
// ---------------------------------------------------------------------------------------------

pub struct ThreadsExecutor {
    threads: Arc<dyn ThreadsPort>,
    mapping: Arc<dyn PaneSeatMap>,
    /// The finalize acknowledgement read: a refused finalization is done when the seat reads final-retired.
    seat_view: Arc<dyn ThreadsSeatView>,
    journal: Arc<Journal>,
    cache: Arc<GraphCache>,
}

pub(crate) fn port_outcome(e: ThreadsError) -> ExecOutcome {
    match e {
        // Backoff, never takeover: the reconciler schedules the retry.
        ThreadsError::ServiceBusy => ExecOutcome::Transient("threads service busy".into()),
        ThreadsError::Disconnected(m) => ExecOutcome::Transient(m),
        ThreadsError::Unsupported => {
            ExecOutcome::Failed("operation unsupported by this threads service".into())
        }
        ThreadsError::Rejected(m) => ExecOutcome::Failed(m),
    }
}

fn short(id: &EffectId) -> &str {
    id.suffix6()
}

impl ThreadsExecutor {
    pub(crate) fn new(
        threads: Arc<dyn ThreadsPort>,
        mapping: Arc<dyn PaneSeatMap>,
        seat_view: Arc<dyn ThreadsSeatView>,
        journal: Arc<Journal>,
        cache: Arc<GraphCache>,
    ) -> Self {
        Self {
            threads,
            mapping,
            seat_view,
            journal,
            cache,
        }
    }

    fn graph(&self, cx: &ExecCx<'_>) -> Result<Arc<Graph>, ExecOutcome> {
        self.cache
            .get(cx.tree, cx.head)
            .map_err(|e| ExecOutcome::Transient(format!("cannot read the graph: {e}")))
    }

    fn payload(&self, e: &EffectRecord) -> Option<Payload> {
        payload_of(&self.journal, &e.id)
    }

    pub(super) fn require_clone<'g>(
        g: &'g Graph,
        object: &AnyId,
    ) -> Result<&'g CloneRecord, ExecOutcome> {
        g.clone_by_any(object).ok_or(ExecOutcome::Obsolete)
    }

    pub(super) fn check_seat_free(
        g: &Graph,
        clone: &CloneId,
        seat: &str,
    ) -> Result<(), ExecOutcome> {
        if let Some(holder) = g.live_seat_holder(clone, seat) {
            return Err(ExecOutcome::NeedsRevision(format!(
                "threads seat {seat} resolved for {clone} is held by live clone {}",
                holder.id
            )));
        }
        Ok(())
    }

    pub(super) fn admit_seat(
        cx: &ExecCx<'_>,
        clone: &CloneId,
        transition: &SeatTransition,
        label: &str,
    ) -> ExecOutcome {
        match admit_threads_seat(cx.writer, clone, transition) {
            Ok(()) => ExecOutcome::Done,
            Err(err) => ExecOutcome::Transient(format!("{label}: {err}")),
        }
    }
}

#[async_trait::async_trait]
impl EffectExecutor for ThreadsExecutor {
    fn handles(&self, kind: &EffectKind) -> bool {
        match kind {
            EffectKind::EnsureThread
            | EffectKind::Invite
            | EffectKind::ReleaseRequirement
            | EffectKind::Notify
            | EffectKind::SetTopic => true,
            EffectKind::Custom(k) => CUSTOM_KINDS.contains(&k.as_str()),
            _ => false,
        }
    }

    fn is_implied(&self, cx: &ExecCx<'_>, e: &EffectRecord) -> bool {
        let Ok(g) = self.graph(cx) else { return true };
        if e.nonce_label != epoch_label(&g.epoch) {
            return false;
        }
        let payload = self.payload(e).unwrap_or(Payload::None);
        match (&e.kind, &payload) {
            (_, Payload::Notify { purpose, .. }) => {
                let alive = g
                    .notify_channel_owner(&e.object)
                    .and_then(|o| g.channel(&o))
                    .is_some_and(|c| c.3);
                if purpose == "reload_required" {
                    let seat = g.seat_by_any(&e.object).is_some_and(|s| s.reload_required);
                    let clone = g.clone_by_any(&e.object).is_some_and(|c| c.reload_required);
                    alive && (seat || clone)
                } else {
                    alive
                }
            }
            (EffectKind::Custom(k), Payload::RebindHeldSeat { .. }) if k == REBIND_KIND => {
                g.clone_by_any(&e.object).is_some_and(|c| {
                    rebindable(&g, &self.journal, cx.snapshot, c).is_some_and(
                        |(seat, pane, incarnation)| {
                            Payload::RebindHeldSeat {
                                seat,
                                pane,
                                incarnation,
                            } == payload
                        },
                    )
                })
            }
            _ => {
                let mut wants = Vec::new();
                match e.object.kind() {
                    IdKind::Teamspace | IdKind::Seat => {
                        channel_wants_for(&g, &self.journal, &e.object, &mut wants);
                    }
                    IdKind::Clone => {
                        if let Some(c) = g.clone_by_any(&e.object) {
                            clone_wants_for(&g, &self.journal, c, &mut wants);
                        }
                    }
                    _ => {}
                }
                wants
                    .iter()
                    .any(|w| w.kind == e.kind && w.object == e.object && w.payload == payload)
            }
        }
    }

    async fn execute(&self, cx: &ExecCx<'_>, e: &EffectRecord) -> ExecOutcome {
        let g = match self.graph(cx) {
            Ok(g) => g,
            Err(o) => return o,
        };
        if e.nonce_label != epoch_label(&g.epoch) {
            return ExecOutcome::Obsolete;
        }
        namespace::EXPECTED_EPOCH
            .scope(g.epoch.clone(), self.execute_scoped(cx, &g, e))
            .await
    }
}

impl ThreadsExecutor {
    async fn execute_scoped(&self, cx: &ExecCx<'_>, g: &Graph, e: &EffectRecord) -> ExecOutcome {
        match (&e.kind, self.payload(e)) {
            (EffectKind::EnsureThread, _) => self.ensure(cx, g, e).await,
            (EffectKind::SetTopic, _) => self.set_topic(g, e).await,
            (EffectKind::Invite, Some(Payload::Invite { thread, constraint })) => {
                self.invite(cx, g, e, &thread, constraint).await
            }
            (EffectKind::ReleaseRequirement, Some(Payload::Release { thread, constraint })) => {
                self.release(cx, g, e, &thread, constraint).await
            }
            (
                EffectKind::Notify,
                Some(Payload::Notify {
                    purpose,
                    severity,
                    body,
                    key,
                }),
            ) => {
                self.notify(
                    g,
                    e,
                    &purpose,
                    severity,
                    &body,
                    &namespace::salt(&g.epoch, &key),
                )
                .await
            }
            (EffectKind::Custom(_), Some(Payload::ResolveSeat { pane })) => {
                self.resolve_seat(cx, g, e, &pane).await
            }
            (EffectKind::Custom(_), Some(Payload::ResolveReserved { key })) => {
                self.resolve_reserved(cx, g, e, &key).await
            }
            (EffectKind::Custom(_), Some(Payload::ClearRestore { epoch })) => {
                self.clear_restore(cx, g, e, &epoch)
            }
            (EffectKind::Custom(_), Some(Payload::AckRestore { epoch })) => {
                self.ack_restore(cx, g, e, &epoch)
            }
            (EffectKind::Custom(_), Some(Payload::UnretireSeat { seat, epoch })) => {
                self.unretire_seat(cx, g, e, &seat, &epoch).await
            }
            (EffectKind::Custom(_), Some(Payload::ResurrectSeat { seat, pane, epoch })) => {
                self.resurrect_seat(cx, g, e, &seat, &pane, &epoch).await
            }
            (EffectKind::Custom(_), Some(Payload::FinalizeSeat { seat })) => {
                self.finalize_seat(cx, g, e, &seat).await
            }
            (EffectKind::Custom(_), Some(Payload::ReleaseKey { key })) => {
                self.release_key_tombstone(cx, g, e, &key).await
            }
            (EffectKind::Custom(_), Some(Payload::ReserveKey)) => self.reserve_key(cx, g, e).await,
            (EffectKind::Custom(_), Some(Payload::KeyLink { key, seat })) => {
                self.key_link(cx, g, e, &key, &seat).await
            }
            (
                EffectKind::Custom(_),
                Some(Payload::RebindHeldSeat {
                    seat,
                    pane,
                    incarnation,
                }),
            ) => {
                self.rebind_held_seat(cx, g, e, &seat, &pane, incarnation)
                    .await
            }
            (EffectKind::Custom(_), Some(Payload::SucceedSeat { pane, from, epoch })) => {
                self.succeed_seat(cx, g, e, &pane, &from, &epoch).await
            }
            (
                EffectKind::Custom(_),
                Some(Payload::Poll {
                    thread,
                    constraint,
                    leaving,
                }),
            ) => self.poll(cx, g, e, &thread, constraint, leaving).await,
            (kind, _) => {
                ExecOutcome::Failed(format!("{} effect {} has no payload", kind.as_str(), e.id))
            }
        }
    }
}

pub(crate) fn epoch_label(epoch: &str) -> Option<String> {
    if epoch.is_empty() {
        None
    } else {
        Some(format!("threads-epoch:{epoch}"))
    }
}
pub(crate) fn epoch_rev(epoch: &str, rev: u64) -> u64 {
    if epoch.is_empty() {
        return rev;
    }
    let mut h = Sha256::new();
    h.update(epoch.as_bytes());
    h.update(rev.to_be_bytes());
    u64::from_be_bytes(h.finalize()[..8].try_into().unwrap())
}
