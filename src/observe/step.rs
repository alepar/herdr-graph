//! The shared runtime loop step (spec §4.3.6): complete snapshot → rebind pass or diff → observed
//! mutations (admitted, awaited) → baseline advance → session-ended hook → `Reconciler::step`.
use super::baseline::{self, Baseline};
use super::classify::{CascadeRule, Classified, ClassifyCx, EndedSession, classify};
use super::diff::{self, DiffCx, needs_process};
use super::matcher::{Matches, PaneLoc, SnapshotIndex, current_native_id, match_snapshot_indexed};
use super::mutations::{
    applied_ends, availability_request, cascade_request, cascade_request_with,
    move_request_following, occupancy_request, rename_request, seat_fact_request,
};
use super::seat_observation::{self, ThreadsRead};
use crate::config::InstancePaths;
use crate::journal::Journal;
use crate::model::change::ChangeRequest;
use crate::model::clone::SeatFactState;
use crate::model::common::{Availability, Binding, CloneLifecycle, Lifecycle, Runtime};
use crate::model::effect::EffectStatus;
use crate::model::harness::Harness;
use crate::model::native_session::SessionEndReason;
use crate::model::operation::OpState;
use crate::model::{AnyId, CloneId, EffectId, Incarnation, NsId, OpId, SeatId, Timestamp};
use crate::ports::clock::Clock;
use crate::ports::herdr::{HerdrApi, ProcessInfo, TabInfo, WorkspaceInfo};
use crate::ports::store::Store;
use crate::ports::threads::{ThreadsError, ThreadsSeatRef, ThreadsSeatView};
use crate::ports::writer::Writer;
use crate::reconcile::bookkeeping::binding_request;
use crate::reconcile::desired::DesiredRuntime;
use crate::reconcile::planner::{TOKEN_KEY, incarnation_changed_at};
use crate::reconcile::{Reconciler, StepReport, consume_prediction, predictions_with_status};
use crate::store::tree::CommitView;
use crate::threads::mapping::SeatRefusals;
use crate::writer::OpEvent;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use tokio::sync::{broadcast, watch};

/// Broadcast after the observed mutation that ended a native session commits (consumed by transcripts).
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEnded {
    pub clone: CloneId,
    pub seat: SeatId,
    pub ns: NsId,
    pub harness: Harness,
    pub transcript_path: Option<PathBuf>,
    pub reason: SessionEndReason,
    pub op: OpId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepMode {
    /// First complete snapshot after start, reconnect or incarnation change: identity matching only.
    Rebind,
    /// Diff between two complete snapshots of one incarnation.
    Diff,
    /// The snapshot failed; nothing was diffed.
    Disconnected,
}

#[derive(Debug, Clone, Default)]
pub struct StepSummary {
    pub mode: Option<StepMode>,
    /// Ops admitted by this step's observation half (observed and binding bookkeeping).
    pub observed: Vec<OpId>,
    pub committed: usize,
    /// Ops that ended rejected, failed, or did not finish in time.
    pub rejected: usize,
    pub baseline_advanced: bool,
    /// `None` when the observations did not all commit (the reconciler never acts on those) or on disconnect.
    pub reconcile: Option<StepReport>,
}

#[derive(Debug, Clone)]
pub struct LoopTuning {
    /// How long one observed op may take to reach a terminal state.
    pub commit_timeout: Duration,
    /// How long a step waits for ops already queued in the writer before it reads committed state.
    pub settle_timeout: Duration,
    /// Pause after a trigger so a burst of events becomes one step.
    pub debounce: Duration,
    /// First re-read delay while a seated clone's seat reads Unresolved. Threads pushes nothing, and an
    /// Unresolved seat is expected to change (threads reconciling a restarted pane, an agent's keyed check-in),
    /// so the loop reads it again on its own; the delay doubles per consecutive Unresolved read up to the tick.
    pub seat_recheck: Duration,
}

impl Default for LoopTuning {
    fn default() -> Self {
        Self {
            commit_timeout: Duration::from_secs(30),
            settle_timeout: Duration::from_secs(2),
            debounce: Duration::from_millis(100),
            seat_recheck: Duration::from_secs(1),
        }
    }
}

struct LoopState {
    /// The previous snapshot succeeded (so a failure now is a disconnect, not a still-down connection).
    healthy: bool,
    needs_rebind: bool,
    baseline: Option<Baseline>,
}

struct PlannedOp {
    request: ChangeRequest,
    ends: Vec<EndedSession>,
    /// A cascade: it decides at apply time which listed clones end, so `ends` is a plan and only the ends the
    /// committed tree shows are emitted.
    verify_ends: bool,
}

struct SeatObserver {
    /// Read-only threads seat inspection, once per step (SeatObservation).
    seat_view: Arc<dyn ThreadsSeatView>,
    seat_view_logged: AtomicBool,
    /// Per-seat refusal messages of the last read, when the seat view keeps them (the real one does).
    seat_refusals: OnceLock<SeatRefusals>,
    /// When each currently refused seat was first seen refused.
    refused_since: Mutex<BTreeMap<ThreadsSeatRef, Timestamp>>,
    /// Seats refused beyond `SEAT_LOST_AFTER`, for the `threads` status component.
    seat_lost: SeatLost,
    /// What the last full seat read left behind, for `roster --live`; written only by `observe_seats`.
    seat_read: SeatReadState,
    /// Consecutive successful seat reads that found a seated clone Unresolved (0: none did); paces the
    /// loop's own re-read of those seats.
    unresolved_reads: AtomicU32,
}

impl SeatObserver {
    fn new(seat_view: Arc<dyn ThreadsSeatView>) -> Self {
        Self {
            seat_view,
            seat_view_logged: AtomicBool::new(false),
            seat_refusals: OnceLock::new(),
            refused_since: Mutex::new(BTreeMap::new()),
            seat_lost: SeatLost::default(),
            seat_read: SeatReadState::default(),
            unresolved_reads: AtomicU32::new(0),
        }
    }

    /// The per-seat refusal messages the seat view kept from its last read.
    fn refusal_messages(&self) -> BTreeMap<ThreadsSeatRef, String> {
        self.seat_refusals
            .get()
            .map(|r| r.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_default()
    }

    /// Track the seats this read omitted (a per-seat refusal). A seat refused for longer than
    /// `SEAT_LOST_AFTER` is returned as lost and published to the status slot. A failed read leaves the
    /// tracking as it was: it says nothing about any seat.
    fn track_refusals(
        &self,
        seated: &[(CloneId, ThreadsSeatRef)],
        read: &ThreadsRead,
        messages: &BTreeMap<ThreadsSeatRef, String>,
        now: Timestamp,
    ) -> BTreeSet<ThreadsSeatRef> {
        let ThreadsRead::Statuses(statuses) = read else {
            return BTreeSet::new();
        };
        let mut since = self.refused_since.lock().unwrap_or_else(|e| e.into_inner());
        let mut lost = BTreeSet::new();
        let mut entries = Vec::new();
        let mut still_refused = BTreeSet::new();
        for (clone, seat) in seated {
            if statuses.contains_key(seat) {
                continue;
            }
            let message = refusal_message(messages, seat);
            let first = *since.entry(seat.clone()).or_insert_with(|| {
                eprintln!(
                    "herdr-graph: observe: threads refused seat {} of clone {clone}: {message}",
                    seat.0
                );
                now
            });
            still_refused.insert(seat.clone());
            if now - first >= seat_observation::SEAT_LOST_AFTER {
                entries.push(serde_json::json!({
                    "clone": clone.to_string(),
                    "seat": seat.0,
                    "error": message,
                    "since": first.to_rfc3339(),
                    "remedy": seat_observation::SEAT_LOST_REMEDY,
                }));
                lost.insert(seat.clone());
            }
        }
        since.retain(|seat, _| still_refused.contains(seat));
        *self.seat_lost.lock().unwrap_or_else(|e| e.into_inner()) = entries;
        lost
    }

    /// Read threads' view of the seated clones and let SeatObservation overlay it on `matches`.
    async fn observe_seats(
        &self,
        desired: &DesiredRuntime,
        snap_idx: &SnapshotIndex<'_>,
        changed_at: Option<Timestamp>,
        matches: &mut Matches,
        now: Timestamp,
    ) -> seat_observation::SeatOutcome {
        let seated = seat_observation::seated_clones(desired);
        if seated.is_empty() {
            self.refused_since
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.seat_lost
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            self.unresolved_reads.store(0, Ordering::Relaxed);
            // Nothing seated, nothing to read: healthy and empty.
            *self.seat_read.lock().unwrap_or_else(|e| e.into_inner()) = SeatReadSnapshot {
                last: Some(Ok(())),
                refusals: BTreeMap::new(),
            };
            return Default::default();
        }
        let seats: Vec<_> = seated.iter().map(|(_, s)| s.clone()).collect();
        let result = self.seat_view.inspect(&seats).await;
        let messages = match &result {
            Ok(_) => self.refusal_messages(),
            Err(_) => BTreeMap::new(),
        };
        // One snapshot per full read, from this read's own outcome, while the step lock is held.
        {
            let snapshot = match &result {
                Ok(statuses) => SeatReadSnapshot {
                    last: Some(Ok(())),
                    refusals: seats
                        .iter()
                        .filter(|s| !statuses.contains_key(*s))
                        .map(|s| (s.0.clone(), refusal_message(&messages, s)))
                        .collect(),
                },
                Err(e) => SeatReadSnapshot {
                    last: Some(Err(e.to_string())),
                    refusals: BTreeMap::new(),
                },
            };
            *self.seat_read.lock().unwrap_or_else(|e| e.into_inner()) = snapshot;
        }
        let read = match result {
            Ok(statuses) => ThreadsRead::Statuses(statuses),
            Err(e) => {
                // Threads being down changes no binding; a protocol problem is logged once.
                if matches!(e, ThreadsError::Rejected(_) | ThreadsError::Unsupported)
                    && !self.seat_view_logged.swap(true, Ordering::Relaxed)
                {
                    eprintln!("herdr-graph: observe: threads seat read refused: {e}");
                }
                ThreadsRead::Unavailable
            }
        };
        let lost = self.track_refusals(&seated, &read, &messages, now);
        let mut bare = BTreeSet::new();
        let mut live = BTreeSet::new();
        for (id, loc) in &snap_idx.pane_by_id {
            live.insert((*id).clone());
            if loc.pane.agent.is_none() {
                bare.insert((*id).clone());
            }
        }
        let out = seat_observation::observe_seated(
            desired, &seated, &read, &live, &bare, changed_at, &lost, matches, now,
        );
        if matches!(read, ThreadsRead::Statuses(_)) {
            if out
                .facts
                .iter()
                .any(|(_, f)| f.state == SeatFactState::Unresolved)
            {
                self.unresolved_reads.fetch_add(1, Ordering::Relaxed);
            } else {
                self.unresolved_reads.store(0, Ordering::Relaxed);
            }
        }
        out
    }

    /// Retirements threads decided and seat facts to commit, after the step's other observed ops.
    fn append_seat_ops(
        ops: &mut Vec<PlannedOp>,
        desired: &DesiredRuntime,
        out: seat_observation::SeatOutcome,
        changed_at: Option<Timestamp>,
        now: Timestamp,
    ) {
        if !out.retire.is_empty() {
            let retire: Vec<AnyId> = out.retire.iter().map(CloneId::to_any).collect();
            ops.push(PlannedOp {
                request: cascade_request(CascadeRule::Pane, &retire, now),
                ends: vec![],
                verify_ends: false,
            });
        }
        for clone in out.unknown() {
            if let Some(rec) = desired.clones.get(clone)
                && rec.runtime.bound.is_some()
                && rec.runtime.availability != Availability::Unknown
            {
                ops.push(PlannedOp {
                    request: availability_request(&clone.to_any(), Availability::Unknown),
                    ends: vec![],
                    verify_ends: false,
                });
            }
        }
        for (clone, fact) in out.facts {
            let Some(rec) = desired.clones.get(&clone) else {
                continue;
            };
            if seat_observation::fact_needs_write(rec, &fact, changed_at) {
                ops.push(PlannedOp {
                    request: seat_fact_request(&clone, &fact),
                    ends: vec![],
                    verify_ends: false,
                });
            }
        }
    }
}

pub struct RuntimeLoop {
    herdr: Arc<dyn HerdrApi>,
    store: Arc<dyn Store>,
    writer: Arc<dyn Writer>,
    journal: Arc<Journal>,
    reconciler: Arc<Reconciler>,
    clock: Arc<dyn Clock>,
    paths: InstancePaths,
    tick: Duration,
    session_ended: broadcast::Sender<SessionEnded>,
    op_events: Option<broadcast::Receiver<OpEvent>>,
    state: Mutex<LoopState>,
    step_lock: tokio::sync::Mutex<()>,
    tuning: RwLock<LoopTuning>,
    claude_root: RwLock<PathBuf>,
    seats: SeatObserver,
}

/// Seats refused beyond the staleness window: `{clone, seat, error, since, remedy}` entries.
pub type SeatLost = Arc<Mutex<Vec<serde_json::Value>>>;

/// Why threads refused `seat`: the seat view's message, else a generic one.
fn refusal_message(messages: &BTreeMap<ThreadsSeatRef, String>, seat: &ThreadsSeatRef) -> String {
    messages
        .get(seat)
        .cloned()
        .unwrap_or_else(|| "refused by threads".into())
}

/// What the last full seat read left behind, for `roster --live`. One value under one lock, so a reader never
/// pairs one read's outcome with another read's refusals.
#[derive(Default, Clone)]
pub struct SeatReadSnapshot {
    /// `None` until the first observe cycle (counted as unavailable); `Err` carries the failure reason of
    /// the last read, of any kind (a refusal, a transport error, threads not located).
    pub last: Option<Result<(), String>>,
    /// Per-seat refusals of the last successful read; empty after a failed one or with no seated clone.
    pub refusals: BTreeMap<String, String>,
}

/// The slot `observe_seats` writes once per step (the empty seated set included); a one-seat read such as the
/// reconciler's finalize never writes it. Unlike `SeatViewError` (the `status` slot) it is set by transient
/// failures too and never keeps a stale success.
pub type SeatReadState = Arc<Mutex<SeatReadSnapshot>>;

fn clone_binding(loc: &PaneLoc<'_>, inc: &Incarnation) -> Binding {
    Binding {
        token: loc.pane.metadata.get(TOKEN_KEY).cloned(),
        workspace_id: Some(loc.ws.id.clone()),
        tab_id: Some(loc.tab.id.clone()),
        pane_id: Some(loc.pane.id.clone()),
        terminal_id: loc.pane.terminal_id.clone(),
        incarnation: inc.clone(),
    }
}

fn seat_binding(ws: &WorkspaceInfo, tab: &TabInfo, inc: &Incarnation) -> Binding {
    Binding {
        token: None,
        workspace_id: Some(ws.id.clone()),
        tab_id: Some(tab.id.clone()),
        pane_id: None,
        terminal_id: None,
        incarnation: inc.clone(),
    }
}

fn ts_binding(ws: &WorkspaceInfo, inc: &Incarnation) -> Binding {
    Binding {
        token: ws.metadata.get(TOKEN_KEY).cloned(),
        workspace_id: Some(ws.id.clone()),
        tab_id: None,
        pane_id: None,
        terminal_id: None,
        incarnation: inc.clone(),
    }
}

fn runtime_of<'a>(d: &'a DesiredRuntime, object: &AnyId) -> Option<&'a Runtime> {
    if let Ok(c) = CloneId::parse(object.as_str()) {
        return d.clones.get(&c).map(|r| &r.runtime);
    }
    if let Ok(s) = SeatId::parse(object.as_str()) {
        return d.seats.get(&s).map(|r| &r.runtime);
    }
    crate::model::TeamspaceId::parse(object.as_str())
        .ok()
        .and_then(|t| d.teamspaces.get(&t))
        .map(|r| &r.runtime)
}

/// The operator warning for a node manager that was moved outside a plan (one per step): a recorded move of
/// one of its clones, or the seat flagged moved out. The placement is not reverted.
pub(super) fn node_manager_move_warning(d: &DesiredRuntime, c: &Classified) -> Option<String> {
    let n = d.node_manager.as_ref()?;
    let moved = c
        .moves
        .iter()
        .any(|m| d.clones.get(&m.clone).is_some_and(|rec| &rec.seat == n))
        || c.moved_out.contains(n);
    moved.then(|| {
        let name = d.seats.get(n).map_or("?", |s| s.name.as_str());
        format!(
            "herdr-graph: observe: node manager {name} ({n}) was moved outside a plan; its placement is not reverted"
        )
    })
}

fn build_move_ops(
    d: &DesiredRuntime,
    snap_idx: &SnapshotIndex<'_>,
    m: &Matches,
    c: &Classified,
    ops: &mut Vec<PlannedOp>,
) -> BTreeSet<CloneId> {
    let inc = &snap_idx.snap.incarnation;
    // The one tab a moved-out seat's surviving panes now share, when no other seat owns it or has a clone in it.
    let follow_of = |seat: &SeatId| -> Option<Binding> {
        let mut tabs = d
            .clones
            .values()
            .filter(|c| &c.seat == seat && c.lifecycle != CloneLifecycle::Retired)
            .filter_map(|c| m.clone_pane.get(&c.id).and_then(|p| snap_idx.pane(p)));
        let first = tabs.next()?;
        if tabs.any(|l| l.tab.id != first.tab.id) {
            return None;
        }
        let claimed = m.tabs.get(&first.tab.id).is_some_and(|s| s != seat)
            || first.tab.panes.iter().any(|p| {
                m.panes
                    .get(&p.id)
                    .and_then(|c| d.clones.get(c))
                    .is_some_and(|c| &c.seat != seat)
            });
        (!claimed).then(|| seat_binding(first.ws, first.tab, inc))
    };
    let mut attached: BTreeSet<SeatId> = BTreeSet::new();
    let mut moved: BTreeSet<CloneId> = BTreeSet::new();
    for mv in &c.moves {
        moved.insert(mv.clone.clone());
        let binding = if mv.known {
            m.clone_pane
                .get(&mv.clone)
                .and_then(|p| snap_idx.pane(p))
                .map(|loc| clone_binding(loc, inc))
        } else {
            None
        };
        let seat = d
            .clones
            .get(&mv.clone)
            .map(|r| r.seat.clone())
            .filter(|s| c.moved_out.contains(s) && !attached.contains(s));
        if let Some(s) = &seat {
            attached.insert(s.clone());
        }
        let follow = seat.as_ref().and_then(follow_of);
        ops.push(PlannedOp {
            request: move_request_following(
                Some(&mv.clone),
                binding.as_ref(),
                seat.as_ref(),
                follow.as_ref(),
            ),
            ends: vec![],
            verify_ends: false,
        });
    }
    for seat in c.moved_out.iter().filter(|s| !attached.contains(*s)) {
        ops.push(PlannedOp {
            request: move_request_following(None, None, Some(seat), follow_of(seat).as_ref()),
            ends: vec![],
            verify_ends: false,
        });
    }
    moved
}

fn build_binding_ops(
    d: &DesiredRuntime,
    snap_idx: &SnapshotIndex<'_>,
    m: &Matches,
    moved: &BTreeSet<CloneId>,
    retired_now: &BTreeSet<AnyId>,
    ops: &mut Vec<PlannedOp>,
) {
    // Bindings of matched objects. A clone living in a tab graph does not know stays as the move left it.
    let inc = &snap_idx.snap.incarnation;
    let mut emit_if_changed = |object: AnyId, rt: &Runtime, b: Binding| {
        if rt.bound.as_ref() != Some(&b) || rt.availability != Availability::Present {
            ops.push(PlannedOp {
                request: binding_request(&object, &b, Availability::Present),
                ends: vec![],
                verify_ends: false,
            });
        }
    };
    for (cid, pid) in &m.clone_pane {
        let (Some(rec), Some(loc)) = (d.clones.get(cid), snap_idx.pane(pid)) else {
            continue;
        };
        if rec.lifecycle == CloneLifecycle::Retired
            || moved.contains(cid)
            || retired_now.contains(&cid.to_any())
            || !m.tabs.contains_key(&loc.tab.id)
        {
            continue;
        }
        emit_if_changed(cid.to_any(), &rec.runtime, clone_binding(loc, inc));
    }
    for (tid, sid) in &m.tabs {
        let (Some(rec), Some((ws, tab))) = (d.seats.get(sid), snap_idx.tab(tid)) else {
            continue;
        };
        if rec.lifecycle == Lifecycle::Retired || retired_now.contains(&sid.to_any()) {
            continue;
        }
        emit_if_changed(sid.to_any(), &rec.runtime, seat_binding(ws, tab, inc));
    }
    for (wid, tsid) in &m.workspaces {
        let (Some(rec), Some(ws)) = (d.teamspaces.get(tsid), snap_idx.ws(wid)) else {
            continue;
        };
        if rec.lifecycle == Lifecycle::Retired || retired_now.contains(&tsid.to_any()) {
            continue;
        }
        emit_if_changed(tsid.to_any(), &rec.runtime, ts_binding(ws, inc));
    }
}

/// Turn a classification into the requests of one step, in commit order: cascades, renames, occupancy,
/// moves, explained closures, unknowns (rebind only), and finally binding write-backs for matched objects.
fn build_ops(
    d: &DesiredRuntime,
    snap_idx: &SnapshotIndex<'_>,
    m: &Matches,
    c: &Classified,
    rebind: bool,
    now: Timestamp,
) -> Vec<PlannedOp> {
    let mut ops: Vec<PlannedOp> = Vec::new();
    let retired_now = c.retired_now();
    let plain = |request: ChangeRequest| PlannedOp {
        request,
        ends: vec![],
        verify_ends: false,
    };

    for cas in &c.cascades {
        ops.push(PlannedOp {
            request: cascade_request_with(cas.rule, &cas.retire, &cas.survived, now),
            ends: cas.ends.clone(),
            verify_ends: true,
        });
    }
    for (object, new) in &c.renames {
        ops.push(plain(rename_request(object, new, now, None)));
    }
    for oc in &c.occupancy {
        ops.push(PlannedOp {
            request: occupancy_request(
                &oc.clone,
                oc.end.as_ref().map(|e| e.reason),
                oc.start.as_ref(),
                now,
            ),
            ends: oc.end.iter().cloned().collect(),
            verify_ends: false,
        });
    }

    let moved = build_move_ops(d, snap_idx, m, c, &mut ops);

    for object in &c.gone {
        let needs = runtime_of(d, object)
            .is_some_and(|rt| rt.availability != Availability::Absent || rt.bound.is_some());
        if !retired_now.contains(object) && needs {
            ops.push(plain(availability_request(object, Availability::Absent)));
        }
    }
    for e in &c.gone_ends {
        if !retired_now.contains(&e.clone.to_any()) {
            ops.push(PlannedOp {
                request: occupancy_request(&e.clone, Some(e.reason), None, now),
                ends: vec![e.clone()],
                verify_ends: false,
            });
        }
    }
    if rebind {
        for object in &m.unmatched {
            let known =
                runtime_of(d, object).is_some_and(|rt| rt.availability == Availability::Unknown);
            if !retired_now.contains(object) && !known {
                ops.push(plain(availability_request(object, Availability::Unknown)));
            }
        }
    }

    build_binding_ops(d, snap_idx, m, &moved, &retired_now, &mut ops);
    ops
}

impl RuntimeLoop {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        herdr: Arc<dyn HerdrApi>,
        store: Arc<dyn Store>,
        writer: Arc<dyn Writer>,
        journal: Arc<Journal>,
        reconciler: Arc<Reconciler>,
        clock: Arc<dyn Clock>,
        paths: InstancePaths,
        tick: Duration,
        op_events: Option<broadcast::Receiver<OpEvent>>,
        claude_root: PathBuf,
        seat_view: Arc<dyn ThreadsSeatView>,
    ) -> Arc<Self> {
        let (session_ended, _) = broadcast::channel(256);
        let baseline = baseline::load(&paths.baseline);
        Arc::new(Self {
            herdr,
            store,
            writer,
            journal,
            reconciler,
            clock,
            paths,
            tick,
            session_ended,
            op_events,
            // Always a rebind pass first: the daemon may have missed anything while it was down.
            state: Mutex::new(LoopState {
                healthy: false,
                needs_rebind: true,
                baseline,
            }),
            step_lock: tokio::sync::Mutex::new(()),
            tuning: RwLock::new(LoopTuning::default()),
            claude_root: RwLock::new(claude_root),
            seats: SeatObserver::new(seat_view),
        })
    }

    /// The slot this loop publishes lost seats to.
    pub fn seat_lost(&self) -> SeatLost {
        self.seats.seat_lost.clone()
    }

    /// The slot this loop publishes its last full seat read to.
    pub fn seat_read(&self) -> SeatReadState {
        self.seats.seat_read.clone()
    }

    /// Where the seat view keeps the message of each per-seat refusal, for the log and the lost-seat entries.
    pub fn set_seat_refusals(&self, refusals: SeatRefusals) {
        let _ = self.seats.seat_refusals.set(refusals);
    }

    pub fn subscribe_session_ended(&self) -> broadcast::Receiver<SessionEnded> {
        self.session_ended.subscribe()
    }

    pub fn set_tuning(&self, t: LoopTuning) {
        *self.tuning.write().unwrap_or_else(|e| e.into_inner()) = t;
    }

    pub fn set_claude_root(&self, root: PathBuf) {
        *self.claude_root.write().unwrap_or_else(|e| e.into_inner()) = root;
    }

    fn tuning(&self) -> LoopTuning {
        self.tuning
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LoopState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The next snapshot is a rebind pass (a subscription ended or was re-established).
    pub fn force_rebind(&self) {
        self.state().needs_rebind = true;
    }

    /// The persisted baseline as this loop currently holds it.
    pub fn baseline(&self) -> Option<Baseline> {
        self.state().baseline.clone()
    }

    fn subscribe_op_events(&self) -> Option<broadcast::Receiver<OpEvent>> {
        self.op_events
            .as_ref()
            .map(broadcast::Receiver::resubscribe)
    }

    async fn wait_writer_idle(&self, limit: Duration) {
        let mut rx = self.subscribe_op_events();
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            let busy = self
                .journal
                .list(&[OpState::Admitted, OpState::Applying], 1)
                .map(|r| !r.is_empty())
                .unwrap_or(false);
            if !busy {
                return;
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return;
            }
            match rx.as_mut() {
                Some(r) => {
                    if let Ok(Err(broadcast::error::RecvError::Closed)) =
                        tokio::time::timeout(rem.min(Duration::from_millis(50)), r.recv()).await
                    {
                        rx = None;
                    }
                }
                None => tokio::time::sleep(rem.min(Duration::from_millis(10))).await,
            }
        }
    }

    async fn wait_terminal(
        &self,
        op: &OpId,
        rx: &mut Option<broadcast::Receiver<OpEvent>>,
        limit: Duration,
    ) -> Option<OpState> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            match self.writer.status(op) {
                Ok(Some(s)) if !matches!(s, OpState::Admitted | OpState::Applying) => {
                    return Some(s);
                }
                Ok(None) | Err(_) => return None,
                Ok(Some(_)) => {}
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return None;
            }
            match rx.as_mut() {
                Some(r) => {
                    let wait = rem.min(Duration::from_millis(50));
                    let got = tokio::time::timeout(wait, async {
                        loop {
                            match r.recv().await {
                                Ok(ev)
                                    if &ev.op == op
                                        && !matches!(
                                            ev.state,
                                            OpState::Admitted | OpState::Applying
                                        ) =>
                                {
                                    return true;
                                }
                                Ok(_) => continue,
                                Err(broadcast::error::RecvError::Lagged(_)) => return true,
                                Err(broadcast::error::RecvError::Closed) => return false,
                            }
                        }
                    })
                    .await;
                    if matches!(got, Ok(false)) {
                        *rx = None;
                    }
                }
                None => tokio::time::sleep(rem.min(Duration::from_millis(10))).await,
            }
        }
    }

    /// The planned ends of a committed cascade that the new head shows as ended. A failed head read emits
    /// nothing: under-emitting is safe, the next diff re-derives the request.
    fn applied_ends_of(&self, planned: Vec<EndedSession>) -> Vec<EndedSession> {
        if planned.is_empty() {
            return planned;
        }
        let read = self.store.head().and_then(|at| {
            applied_ends(
                &CommitView {
                    store: &*self.store,
                    at,
                },
                &planned,
            )
        });
        read.unwrap_or_else(|e| {
            eprintln!("herdr-graph: observe: cannot verify cascade session ends: {e}");
            Vec::new()
        })
    }

    /// Admit `ops` in order and wait for each to reach a terminal state. Emits `SessionEnded` for every
    /// committed op that ended sessions. Returns whether all committed.
    async fn commit_ops(
        &self,
        ops: Vec<PlannedOp>,
        limit: Duration,
        summary: &mut StepSummary,
    ) -> bool {
        let mut rx = self.subscribe_op_events();
        let mut admitted: Vec<(OpId, Vec<EndedSession>, bool)> = Vec::new();
        let mut all_ok = true;
        for op in ops {
            match self.writer.admit(op.request) {
                Ok(id) => {
                    summary.observed.push(id.clone());
                    admitted.push((id, op.ends, op.verify_ends));
                }
                Err(e) => {
                    eprintln!("herdr-graph: observe: cannot admit observed mutation: {e}");
                    summary.rejected += 1;
                    all_ok = false;
                }
            }
        }
        for (id, ends, verify) in admitted {
            match self.wait_terminal(&id, &mut rx, limit).await {
                Some(OpState::Committed) => {
                    summary.committed += 1;
                    let ends = if verify {
                        self.applied_ends_of(ends)
                    } else {
                        ends
                    };
                    for e in ends {
                        // No subscribers is fine.
                        let _ = self.session_ended.send(SessionEnded {
                            clone: e.clone,
                            seat: e.seat,
                            ns: e.ns,
                            harness: e.harness,
                            transcript_path: e.transcript_path,
                            reason: e.reason,
                            op: id.clone(),
                        });
                    }
                }
                other => {
                    eprintln!(
                        "herdr-graph: observe: observed op {id} ended {other:?}; the next diff re-derives it"
                    );
                    summary.rejected += 1;
                    all_ok = false;
                }
            }
        }
        all_ok
    }

    /// When the loop reads an Unresolved seat again by itself: `seat_recheck` doubled per consecutive
    /// Unresolved read, capped at the tick; `None` while no seated clone reads Unresolved.
    fn seat_recheck(&self) -> Option<Duration> {
        let n = self.seats.unresolved_reads.load(Ordering::Relaxed);
        (n > 0)
            .then(|| crate::reconcile::backoff::deferred(self.tuning().seat_recheck, self.tick, n))
    }

    /// One shared step (spec §4.3.6).
    pub async fn step_once(&self) -> anyhow::Result<StepSummary> {
        let _one_at_a_time = self.step_lock.lock().await;
        let tuning = self.tuning();
        self.wait_writer_idle(tuning.settle_timeout).await;
        let head = self.store.head()?;
        let snap = match self.herdr.snapshot().await {
            Ok(s) => s,
            Err(e) => return self.on_disconnect(e, &tuning).await,
        };
        let now = self.clock.now();
        let (rebind, baseline) = {
            let mut st = self.state();
            st.healthy = true;
            let b = st.baseline.clone();
            let rebind =
                st.needs_rebind || b.as_ref().is_none_or(|b| b.incarnation != snap.incarnation);
            (rebind, b)
        };
        let desired = {
            let tree = CommitView {
                store: &*self.store,
                at: head.clone(),
            };
            self.reconciler
                .desired_cache()
                .get(&tree, &head, &self.paths.root)?
        };
        let snap_idx = SnapshotIndex::new(&snap);
        let changed_at = incarnation_changed_at(&self.journal);
        let mut matches = match_snapshot_indexed(&snap_idx, &desired);
        let seat_out = self
            .seats
            .observe_seats(&desired, &snap_idx, changed_at, &mut matches, now)
            .await;
        let panes = needs_process(&desired, &snap_idx, &matches);
        let mut procs: BTreeMap<crate::model::HerdrPaneId, ProcessInfo> = BTreeMap::new();
        if !panes.is_empty() {
            let mut set = tokio::task::JoinSet::new();
            for pane in panes {
                let herdr = self.herdr.clone();
                set.spawn(async move {
                    let res = herdr.process_info(&pane).await;
                    (pane, res)
                });
            }
            while let Some(joined) = set.join_next().await {
                if let Ok((pane, Ok(info))) = joined {
                    procs.insert(pane, info);
                }
            }
        }
        let claude_root = self
            .claude_root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let cx = DiffCx {
            desired: &desired,
            snap: &snap_idx,
            matches: &matches,
            claude_root: &claude_root,
            procs: &procs,
        };
        let base_matches;
        let (elements, baseline_matches) = match (&baseline, rebind) {
            (Some(b), false) => {
                let base_idx = SnapshotIndex::new(&b.snapshot);
                let mut bm = match_snapshot_indexed(&base_idx, &desired);
                // Clones threads unbound this step are Unknown, not closed.
                for clone in &seat_out.unbound {
                    if let Some(p) = bm.clone_pane.remove(clone) {
                        bm.panes.remove(&p);
                    }
                }
                base_matches = bm;
                (
                    diff::diff(&cx, &base_idx, &base_matches),
                    Some(&base_matches),
                )
            }
            _ => (diff::rebind(&cx), None),
        };
        let mut elements = elements;
        for clone in &seat_out.ended {
            let already = elements.iter().any(
                |e| matches!(e, diff::DiffElement::OccupancyEnded { clone: c, .. } if c == clone),
            );
            if !already && let Some(rec) = desired.clones.get(clone) {
                elements.push(diff::DiffElement::OccupancyEnded {
                    clone: clone.clone(),
                    ns_native: current_native_id(rec).map(str::to_owned),
                    reason: SessionEndReason::Unknown,
                });
            }
        }
        let raw_preds = predictions_with_status(&self.journal);
        let preds: Vec<_> = raw_preds
            .iter()
            .map(|p| (p.effect.clone(), p.end.clone()))
            .collect();
        let mut classified = classify(
            &ClassifyCx {
                desired: &desired,
                journal: &self.journal,
                preds: &preds,
                matches: &matches,
                baseline: baseline_matches,
            },
            elements,
        );
        classified
            .warnings
            .extend(node_manager_move_warning(&desired, &classified));
        for w in &classified.warnings {
            eprintln!("{w}");
        }
        let mut ops = build_ops(&desired, &snap_idx, &matches, &classified, rebind, now);
        SeatObserver::append_seat_ops(&mut ops, &desired, seat_out, changed_at, now);

        let mut summary = StepSummary {
            mode: Some(if rebind {
                StepMode::Rebind
            } else {
                StepMode::Diff
            }),
            ..Default::default()
        };
        if !self
            .commit_ops(ops, tuning.commit_timeout, &mut summary)
            .await
        {
            // Baseline stays; the next step re-derives what did not commit (spec §4.3.7).
            return Ok(summary);
        }

        // The observations are committed: predictions were used once, and every effect completed before this
        // snapshot has had its diff, so its prediction is spent (or discarded because the container remains).
        for ef in &classified.consumed {
            consume_prediction(&self.journal, ef);
        }
        let done_unconsumed: BTreeSet<EffectId> = raw_preds
            .into_iter()
            .filter(|p| p.status == EffectStatus::Done && !classified.consumed.contains(&p.effect))
            .map(|p| p.effect)
            .collect();
        for ef in done_unconsumed {
            consume_prediction(&self.journal, &ef);
        }
        let same_snap = baseline.as_ref().is_some_and(|b| b.snapshot == snap);
        let new_baseline = Baseline::new(snap.clone(), now);
        if !same_snap && let Err(e) = baseline::save(&self.paths.baseline, &new_baseline) {
            eprintln!("herdr-graph: observe: cannot persist baseline: {e}");
        }
        {
            let mut st = self.state();
            st.baseline = Some(new_baseline);
            st.needs_rebind = false;
        }
        summary.baseline_advanced = true;

        let head = self.store.head()?;
        summary.reconcile = Some(self.reconciler.step(&head, &snap).await);
        Ok(summary)
    }

    /// The snapshot failed. After a healthy connection every bound object becomes `unknown` (never retired);
    /// either way the next successful snapshot is a rebind pass.
    async fn on_disconnect(
        &self,
        err: crate::ports::herdr::HerdrError,
        tuning: &LoopTuning,
    ) -> anyhow::Result<StepSummary> {
        eprintln!("herdr-graph: observe: snapshot failed: {err}");
        let was_healthy = {
            let mut st = self.state();
            let was = st.healthy;
            st.healthy = false;
            st.needs_rebind = true;
            was
        };
        let mut summary = StepSummary {
            mode: Some(StepMode::Disconnected),
            ..Default::default()
        };
        if !was_healthy {
            return Ok(summary);
        }
        let head = self.store.head()?;
        let tree = CommitView {
            store: &*self.store,
            at: head.clone(),
        };
        let d = self
            .reconciler
            .desired_cache()
            .get(&tree, &head, &self.paths.root)?;
        let mut ops: Vec<PlannedOp> = Vec::new();
        let mut mark = |object: AnyId, rt: &Runtime| {
            if rt.bound.is_some() && rt.availability != Availability::Unknown {
                ops.push(PlannedOp {
                    request: availability_request(&object, Availability::Unknown),
                    ends: vec![],
                    verify_ends: false,
                });
            }
        };
        for t in d
            .teamspaces
            .values()
            .filter(|t| t.lifecycle != Lifecycle::Retired)
        {
            mark(t.id.to_any(), &t.runtime);
        }
        for s in d
            .seats
            .values()
            .filter(|s| s.lifecycle != Lifecycle::Retired)
        {
            mark(s.id.to_any(), &s.runtime);
        }
        for c in d
            .clones
            .values()
            .filter(|c| c.lifecycle != CloneLifecycle::Retired)
        {
            mark(c.id.to_any(), &c.runtime);
        }
        self.commit_ops(ops, tuning.commit_timeout, &mut summary)
            .await;
        Ok(summary)
    }

    /// Trigger loop: Herdr events, the tick, op-committed notifications and reconnects all just cause a new
    /// complete snapshot (spec §4.3.1), as do deferred effects' wake times and the re-read of an Unresolved
    /// seat (`LoopTuning::seat_recheck`). Returns when `shutdown` turns true.
    pub async fn run(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let mut op_rx = self.subscribe_op_events();
        let mut events: Option<crate::ports::herdr::HerdrEventStream> = None;
        let mut ticker = tokio::time::interval(self.tick.max(Duration::from_millis(1)));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            if *shutdown.borrow() {
                return;
            }
            if events.is_none() {
                match self.herdr.subscribe().await {
                    Ok(stream) => {
                        events = Some(stream);
                        self.force_rebind();
                    }
                    Err(e) => {
                        eprintln!("herdr-graph: observe: cannot subscribe to herdr events: {e}")
                    }
                }
            }
            if let Err(e) = self.step_once().await {
                eprintln!("herdr-graph: observe: step failed: {e:#}");
            }
            let resubscribe = events.is_none();
            // Deferred or backed-off effects need another look at their own time, not only on the tick.
            let wake = self.reconciler.next_wake().map(|t| {
                (t - self.clock.now())
                    .to_std()
                    .unwrap_or_default()
                    .clamp(Duration::from_millis(20), self.tick)
            });
            let wake = wake.into_iter().chain(self.seat_recheck()).min();
            let mut should_debounce = false;
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        return;
                    }
                }
                _ = async { match wake { Some(d) => tokio::time::sleep(d).await, None => std::future::pending::<()>().await } } => {}
                _ = ticker.tick() => {}
                _ = async { if resubscribe { tokio::time::sleep(Duration::from_secs(5)).await } else { std::future::pending::<()>().await } } => {}
                ev = async {
                    match events.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if ev.is_none() {
                        events = None;
                        self.force_rebind();
                    }
                    should_debounce = true;
                }
                ev = async {
                    match op_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    if matches!(ev, Err(broadcast::error::RecvError::Closed)) {
                        op_rx = None;
                    }
                    should_debounce = true;
                }
            }
            if should_debounce {
                let d = self.tuning().debounce;
                if !d.is_zero() {
                    tokio::select! {
                        _ = shutdown.changed() => {
                            if *shutdown.borrow() {
                                return;
                            }
                        }
                        _ = tokio::time::sleep(d) => {}
                    }
                }
            }
            if let Some(rx) = events.as_mut() {
                while rx.try_recv().is_ok() {}
            }
            if let Some(rx) = op_rx.as_mut() {
                while rx.try_recv().is_ok() {}
            }
        }
    }
}
