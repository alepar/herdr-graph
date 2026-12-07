//! Reconciler tests against FakeHerdr, a real writer/journal/git store and the plan engine.
use super::bookkeeping::{admit_binding, admit_runtime};
use super::*;
use crate::daemon::registry::CallerInfo;
use crate::herdr::fake::{FakeCall, FakeHerdr, Fault};
use crate::model::clone::CloneRecord;
use crate::model::common::{Availability, Binding, Lifecycle, Occupant};
use crate::model::effect::{ContainerKind, EndState};
use crate::model::harness::{Harness, StartOutcome};
use crate::model::launch::agent_env;
use crate::model::native_session::NativeSession;
use crate::model::operation::OpState;
use crate::model::seat::SeatRecord;
use crate::model::{AnyId, HerdrPaneId, NsId, SeatId};
use crate::plan::commands::{PlanDeps, admit_apply, create_plan};
use crate::plan::core_kinds::register_core_kinds;
use crate::plan::kind::KindRegistry;
use crate::plan::store::PlanStore;
use crate::plan::types::StoredPlan;
use crate::ports::clock::ManualClock;
use crate::ports::herdr::{AgentInfo, AgentStatus, KeyInput, ProcessInfo};
use crate::store::GitStore;
use crate::store::init::init_instance;
use crate::store::layout;
use crate::writer::{Applied, Mutation, MutationCx, MutationError, WriterConfig, WriterCore};
use chrono::TimeZone;
use serde_json::json;
use std::sync::Mutex;

fn t0() -> Timestamp {
    chrono::Utc.with_ymd_and_hms(2026, 10, 2, 12, 0, 0).unwrap()
}

#[derive(Default)]
struct RecordingNotifier(Mutex<Vec<(OpId, Severity, String)>>);
impl RecordingNotifier {
    fn messages(&self) -> Vec<String> {
        self.0.lock().unwrap().iter().map(|m| m.2.clone()).collect()
    }
}
impl RequesterNotifier for RecordingNotifier {
    fn notify(&self, op: &OpId, severity: Severity, text: &str) {
        self.0
            .lock()
            .unwrap()
            .push((op.clone(), severity, text.to_owned()));
    }
}

/// Test-only mutations: the real `seat override` and occupant observation belong to other tasks.
struct TestSetModel;
impl Mutation for TestSetModel {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<Applied, MutationError> {
        let seat: SeatId = cx.request.args["seat"].as_str().unwrap().parse().unwrap();
        let loc = cx.tree.locate(&seat.to_any())?.unwrap();
        let mut rec: SeatRecord = cx.tree.read_record(&loc.record_path)?.unwrap();
        rec.overrides.model = cx.request.args["model"].as_str().map(str::to_owned);
        cx.tree.put_record(loc.record_path, &mut rec)?;
        Ok(Applied {
            summary: "set model".into(),
            action: None,
        })
    }
}

/// Test-only: point `graph.toml node_manager_seat` at a seat.
struct TestNodeManager;
impl Mutation for TestNodeManager {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<Applied, MutationError> {
        let seat: SeatId = cx.request.args["seat"].as_str().unwrap().parse().unwrap();
        let mut g = layout::read_graph(&cx.tree)?;
        g.node_manager_seat = Some(seat);
        cx.tree.put_file(
            layout::graph_toml(),
            toml::to_string(&g).unwrap().into_bytes(),
        );
        Ok(Applied {
            summary: "set node manager".into(),
            action: None,
        })
    }
}

struct TestSetOccupant;
impl Mutation for TestSetOccupant {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<Applied, MutationError> {
        let clone: CloneId = cx.request.args["clone"].as_str().unwrap().parse().unwrap();
        let native = cx.request.args["native"].as_str().unwrap().to_owned();
        let harness: Harness = serde_json::from_value(cx.request.args["harness"].clone()).unwrap();
        let loc = cx.tree.locate(&clone.to_any())?.unwrap();
        let mut rec: CloneRecord = cx.tree.read_record(&loc.record_path)?.unwrap();
        let ns = NativeSession {
            id: NsId::new(),
            harness,
            native_session_id: native,
            transcript_path: None,
            transcript: None,
            cwd: "/".into(),
            started: cx.now,
            ended: None,
            end_reason: None,
        };
        rec.occupant = Some(Occupant {
            native_session: ns.id.clone(),
            harness,
            since: cx.now,
        });
        rec.sessions.push(ns);
        cx.tree.put_record(loc.record_path, &mut rec)?;
        Ok(Applied {
            summary: "set occupant".into(),
            action: None,
        })
    }
}

/// Test-only: gives a seat its channel thread (the notifier's delivery address).
struct TestSetThread;
impl Mutation for TestSetThread {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<Applied, MutationError> {
        let seat: SeatId = cx.request.args["seat"].as_str().unwrap().parse().unwrap();
        let loc = cx.tree.locate(&seat.to_any())?.unwrap();
        let mut rec: SeatRecord = cx.tree.read_record(&loc.record_path)?.unwrap();
        rec.channel.thread_id = cx.request.args["thread"].as_str().map(str::to_owned);
        cx.tree.put_record(loc.record_path, &mut rec)?;
        Ok(Applied {
            summary: "set thread".into(),
            action: None,
        })
    }
}

/// Test-only stand-in for the observer's occupancy end: clears the occupant and ends its session.
struct TestEndOccupant;
impl Mutation for TestEndOccupant {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<Applied, MutationError> {
        let clone: CloneId = cx.request.args["clone"].as_str().unwrap().parse().unwrap();
        let native = cx.request.args["native"].as_str().unwrap();
        let loc = cx.tree.locate(&clone.to_any())?.unwrap();
        let mut rec: CloneRecord = cx.tree.read_record(&loc.record_path)?.unwrap();
        rec.occupant = None;
        for ns in rec
            .sessions
            .iter_mut()
            .filter(|n| n.native_session_id == native)
        {
            ns.ended = Some(cx.now);
        }
        cx.tree.put_record(loc.record_path, &mut rec)?;
        Ok(Applied {
            summary: "end occupant".into(),
            action: None,
        })
    }
}

/// Test-only: what threads and the graph recorded about a clone's seat (the real writers are
/// SeatObservation and ThreadsSeatAssignment), and a pane id rewrite modelling Herdr keeping pane ids.
struct TestSeatState;
impl Mutation for TestSeatState {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<Applied, MutationError> {
        let clone: CloneId = cx.request.args["clone"].as_str().unwrap().parse().unwrap();
        let loc = cx.tree.locate(&clone.to_any())?.unwrap();
        let mut rec: CloneRecord = cx.tree.read_record(&loc.record_path)?.unwrap();
        let a = &cx.request.args;
        if let Some(seat) = a.get("threads_seat") {
            rec.threads_seat = seat.as_str().map(str::to_owned);
        }
        if let Some(f) = a.get("fact") {
            rec.seat_fact = serde_json::from_value(f.clone()).unwrap();
        }
        if let Some(i) = a.get("intent") {
            rec.seat_intent = serde_json::from_value(i.clone()).unwrap();
        }
        if let Some(p) = a.get("bound_pane").and_then(|p| p.as_str()) {
            rec.runtime.bound.as_mut().unwrap().pane_id = Some(HerdrPaneId(p.to_owned()));
        }
        if a.get("unknown").is_some() {
            rec.runtime.availability = crate::model::common::Availability::Unknown;
        }
        if a.get("keyless").is_some() {
            rec.keyless = true;
        }
        if a.get("drop_reservation").is_some() {
            rec.key_reservation = None;
        }
        if a.get("drop_token").is_some() {
            rec.runtime.bound.as_mut().unwrap().token = None;
        }
        cx.tree.put_record(loc.record_path, &mut rec)?;
        Ok(Applied {
            summary: "set seat state".into(),
            action: None,
        })
    }
}

struct Fx {
    _tmp: tempfile::TempDir,
    deps: PlanDeps,
    w: Arc<WriterCore>,
    store: Arc<GitStore>,
    journal: Arc<Journal>,
    herdr: Arc<FakeHerdr>,
    clock: Arc<ManualClock>,
    notes: Arc<RecordingNotifier>,
    rec: Arc<Reconciler>,
}

fn fx() -> Fx {
    fx_with(|cfg| {
        cfg.idle_timeout = Duration::from_millis(100);
        cfg.exit_timeout = Duration::from_millis(100);
        cfg.exit_followup = Duration::from_millis(20);
    })
}

fn fx_with(tune: impl FnOnce(&mut ReconcilerConfig)) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("inst");
    init_instance(&root).unwrap();
    crate::plan::managers::testing::opt_out(&root);
    let mut kinds = KindRegistry::default();
    register_core_kinds(&mut kinds);
    crate::templates::register_kinds(&mut kinds);
    crate::undo::register_kinds(&mut kinds);
    crate::plan::kinds_extra::register_kinds(&mut kinds);
    let kinds = Arc::new(kinds);
    let plans = Arc::new(PlanStore::new(root.join(".graph-local/plans")));
    let journal = Arc::new(Journal::open(&Journal::path_in(&root)).unwrap());
    let mut reg = crate::writer::MutationRegistry::default();
    kinds.register_mutations(&mut reg, plans.clone(), journal.clone());
    register_mutations(&mut reg);
    crate::threads::register_mutations(&mut reg);
    reg.register("bookkeeping.test_set_model", Arc::new(TestSetModel));
    reg.register("bookkeeping.test_set_occupant", Arc::new(TestSetOccupant));
    reg.register("bookkeeping.test_end_occupant", Arc::new(TestEndOccupant));
    reg.register("bookkeeping.test_set_thread", Arc::new(TestSetThread));
    reg.register("bookkeeping.test_seat_state", Arc::new(TestSeatState));
    reg.register("bookkeeping.test_node_manager", Arc::new(TestNodeManager));
    let store = Arc::new(GitStore::open(&root).unwrap());
    let clock = Arc::new(ManualClock::new(t0()));
    let w = WriterCore::new(
        store.clone(),
        journal.clone(),
        Arc::new(reg),
        clock.clone(),
        WriterConfig::default(),
    );
    let deps = PlanDeps {
        kinds,
        plans,
        store: store.clone(),
        journal: journal.clone(),
        writer: w.clone(),
        clock: clock.clone(),
        instance: root.clone(),
    };
    let herdr = FakeHerdr::new();
    let notes = Arc::new(RecordingNotifier::default());
    let mut cfg = ReconcilerConfig::new(root);
    tune(&mut cfg);
    let rec = Reconciler::new(
        store.clone(),
        journal.clone(),
        w.clone(),
        herdr.clone(),
        clock.clone(),
        notes.clone(),
        cfg,
    );
    Fx {
        _tmp: tmp,
        deps,
        w,
        store,
        journal,
        herdr,
        clock,
        notes,
        rec,
    }
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_owned).collect()
}

fn plan(fx: &Fx, change: &str) -> StoredPlan {
    let v = create_plan(&fx.deps, &CallerInfo::default(), words(change))
        .unwrap_or_else(|e| panic!("{change}: {}", e.message));
    let id: crate::model::PlanId = v["plan_id"].as_str().unwrap().parse().unwrap();
    fx.deps.plans.get(&id).unwrap().unwrap()
}

/// Plan and apply one change; it must commit.
fn commit(fx: &Fx, change: &str) {
    let sp = plan(fx, change);
    let op = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "relay",
    )
    .unwrap_or_else(|e| panic!("admit {change}: {}", e.message));
    fx.w.drain().unwrap();
    let row = fx.w.journal().get(&op).unwrap().unwrap();
    assert_eq!(
        row.state,
        OpState::Committed,
        "{change}: {:?}",
        row.rejection
    );
}

fn view(fx: &Fx) -> crate::store::tree::CommitView<'_> {
    crate::store::tree::CommitView {
        store: &*fx.store,
        at: fx.store.head().unwrap(),
    }
}

fn seat(fx: &Fx, name: &str) -> SeatRecord {
    let mut found: Vec<_> = layout::all_seats(&view(fx))
        .unwrap()
        .into_iter()
        .filter(|(_, s)| s.name == name)
        .collect();
    assert_eq!(found.len(), 1, "seat {name}");
    found.remove(0).1
}

fn clones_of(fx: &Fx, seat: &SeatId) -> Vec<CloneRecord> {
    layout::all_clones(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, c)| c)
        .filter(|c| &c.seat == seat)
        .collect()
}

fn only_clone(fx: &Fx, seat_name: &str) -> CloneRecord {
    let s = seat(fx, seat_name);
    let mut cs = clones_of(fx, &s.id);
    assert_eq!(cs.len(), 1);
    cs.remove(0)
}

/// One loop step: reconcile at the current head, then let the writer commit the write-backs.
async fn step_unreserved(fx: &Fx) -> StepReport {
    let r = fx.rec.step_fresh().await;
    fx.w.drain().unwrap();
    r
}

/// What the threads reserve-key and key-link wants have done by the time of a step: every live clone holds its
/// reservation, bound to the seat of its Restore intent when it has one (a launch waits for that, spec §14.4).
/// Tests of the launch gate itself use `step_unreserved` and record reservations by hand.
fn reserve_pending(fx: &Fx) {
    for (_, c) in layout::all_clones(&view(fx)).unwrap() {
        let want = match &c.seat_intent {
            Some(SeatIntent::Restore { seat, .. }) => Some(seat.clone()),
            Some(_) => continue,
            None => None,
        };
        let held = c.key_reservation.as_ref();
        if held.is_some() && (want.is_none() || held.and_then(|r| r.seat.clone()) == want) {
            continue;
        }
        record_reservation(fx, &c.id, want.as_deref());
    }
}

/// `ThreadsSeatAssignment`'s reservation write-back: the key is the clone id, `seat` what it is bound to.
fn record_reservation(fx: &Fx, clone: &CloneId, seat: Option<&str>) {
    admit_threads_seat(
        &*fx.w,
        clone,
        &SeatTransition::RecordReservation {
            key: clone.to_string(),
            seat: seat.map(str::to_owned),
        },
    )
    .unwrap();
    fx.w.drain().unwrap();
}

/// A step after the reserve-key and key-link wants ran.
async fn step(fx: &Fx) -> StepReport {
    reserve_pending(fx);
    step_unreserved(fx).await
}

/// A teamspace `alpha` and an active seat `foreman` of the given harness.
fn activate(fx: &Fx, harness: &str) {
    commit(fx, "teamspace create alpha");
    commit(
        fx,
        &format!("seat create foreman --teamspace alpha --active --harness {harness}"),
    );
}

fn calls(fx: &Fx) -> Vec<FakeCall> {
    fx.herdr.calls()
}

fn count_calls(fx: &Fx, pred: impl Fn(&FakeCall) -> bool) -> usize {
    calls(fx).iter().filter(|c| pred(c)).count()
}

fn rows(fx: &Fx, kind: EffectKind) -> Vec<EffectRecord> {
    let all = [
        EffectStatus::Pending,
        EffectStatus::Done,
        EffectStatus::Obsolete,
        EffectStatus::Failed,
        EffectStatus::Unknown,
        EffectStatus::NeedsRevision,
        EffectStatus::BlockedNeedsHuman,
    ];
    fx.journal
        .effects_with_status(&all)
        .unwrap()
        .into_iter()
        .filter(|r| r.kind == kind)
        .collect()
}

fn pane_of(fx: &Fx, c: &CloneRecord) -> HerdrPaneId {
    let fresh = clones_of(fx, &c.seat)
        .into_iter()
        .find(|x| x.id == c.id)
        .unwrap();
    fresh
        .runtime
        .bound
        .expect("clone is bound")
        .pane_id
        .expect("bound to a pane")
}

fn agent(status: AgentStatus) -> Option<AgentInfo> {
    Some(AgentInfo {
        kind: "claude".into(),
        status,
        session: None,
    })
}

fn admit_bookkeeping(fx: &Fx, args: serde_json::Value) {
    use crate::ports::writer::Writer;
    fx.w.admit(crate::model::change::ChangeRequest {
        kind: crate::model::change::RequestKind::Bookkeeping,
        args,
        relied_on: vec![],
        requester: Default::default(),
        supersedes: None,
        confirmed: None,
    })
    .unwrap();
    fx.w.drain().unwrap();
}

fn set_occupant(fx: &Fx, c: &CloneRecord, native: &str) {
    admit_bookkeeping(
        fx,
        json!({"sub": "test_set_occupant", "clone": c.id, "native": native, "harness": "claude"}),
    );
}

fn set_model(fx: &Fx, s: &SeatRecord, model: &str) {
    admit_bookkeeping(
        fx,
        json!({"sub": "test_set_model", "seat": s.id, "model": model}),
    );
}

// -------------------------------------------------------------------------------------------------

#[tokio::test]
async fn activate_seat_creates_tab_pane_agent_in_order() {
    let fx = fx();
    activate(&fx, "claude");
    let report = step(&fx).await;
    assert!(
        report
            .executed
            .iter()
            .all(|(_, s)| *s == EffectStatus::Done),
        "{report:?}"
    );

    let c = only_clone(&fx, "foreman");
    let s = seat(&fx, "foreman");
    let log = calls(&fx);
    let shape: Vec<&str> = log
        .iter()
        .map(|c| match c {
            FakeCall::CreateWorkspace(_) => "create_workspace",
            FakeCall::ReportWorkspaceMetadata(..) => "stamp_workspace",
            FakeCall::RenameWorkspace(..) => "rename_workspace",
            FakeCall::CreateTab(_) => "create_tab",
            FakeCall::ReportPaneMetadata(..) => "stamp_pane",
            FakeCall::RenameTab(..) => "rename_tab",
            FakeCall::StartAgent(_) => "start_agent",
            other => panic!("unexpected call {other:?}"),
        })
        .collect();
    assert_eq!(
        shape,
        [
            "create_workspace",
            "stamp_workspace",
            "rename_workspace",
            "create_tab",
            "stamp_pane",
            "rename_tab",
            "start_agent"
        ]
    );
    let FakeCall::CreateWorkspace(ws) = &log[0] else {
        unreachable!()
    };
    assert!(ws.label.starts_with("alpha ·"), "nonce label: {}", ws.label);
    let FakeCall::CreateTab(tab) = &log[3] else {
        unreachable!()
    };
    assert!(
        tab.label.starts_with("foreman ·"),
        "nonce label: {}",
        tab.label
    );
    let env: std::collections::BTreeMap<_, _> = tab.env.iter().cloned().collect();
    assert_eq!(env["HERDR_GRAPH"], "1");
    assert_eq!(env["HERDR_GRAPH_SEAT"], s.id.to_string());
    assert_eq!(env["HERDR_GRAPH_CLONE"], c.id.to_string());
    assert!(env.contains_key("HERDR_GRAPH_INSTANCE"));
    let FakeCall::ReportPaneMetadata(_, key, value) = &log[4] else {
        unreachable!()
    };
    assert_eq!(
        (key.as_str(), value.as_str()),
        ("hg", format!("hg={}", c.id).as_str())
    );
    let FakeCall::RenameTab(_, plain) = &log[5] else {
        unreachable!()
    };
    assert_eq!(plain, "foreman");
    let FakeCall::StartAgent(start) = &log[6] else {
        unreachable!()
    };
    assert_eq!(start.kind, "claude");
    assert!(start.args.is_empty());
    assert_eq!(start.env, agent_env(&c.id, true));

    // Binding written back as a bookkeeping mutation.
    let bound = clones_of(&fx, &s.id).remove(0).runtime;
    assert_eq!(bound.availability, Availability::Present);
    let b = bound.bound.expect("clone bound");
    assert_eq!(b.token.as_deref(), Some(format!("hg={}", c.id).as_str()));
    assert!(b.pane_id.is_some() && b.tab_id.is_some() && b.workspace_id.is_some());
    assert!(seat(&fx, "foreman").runtime.bound.is_some());

    // Level-triggered: a second step on the settled state does nothing.
    let before = calls(&fx).len();
    let again = step(&fx).await;
    assert_eq!(
        calls(&fx).len(),
        before,
        "no further herdr calls: {again:?}"
    );
    assert!(
        again.planned.is_empty() && again.executed.is_empty(),
        "{again:?}"
    );
}

#[tokio::test]
async fn start_records_the_exported_variable_names() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    let pane = fx
        .herdr
        .calls()
        .into_iter()
        .find_map(|call| match call {
            FakeCall::StartAgent(s) => Some(s.pane),
            _ => None,
        })
        .expect("an agent was started");
    let raw = fx
        .journal
        .meta_get(&planner::launch_env_key(&c.id))
        .unwrap()
        .expect("launch_env recorded with the start");
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["pane"], pane.0);
    assert_eq!(
        v["vars"],
        json!(["HERDR_GRAPH_CLONE", "HERDR_THREADS_CONTINUITY_KEY"])
    );
}

#[tokio::test]
async fn shell_harness_starts_no_agent() {
    let fx = fx();
    activate(&fx, "shell");
    step(&fx).await;
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::CreateTab(_))), 1);
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        0
    );
    assert!(rows(&fx, EffectKind::StartAgent).is_empty());
    let c = only_clone(&fx, "foreman");
    assert!(
        fx.journal
            .meta_get(&planner::launched_key(&c.id))
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn retire_after_queued_create_is_obsolete() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next("tab.create", Fault::Unavailable);
    let first = step(&fx).await;
    let queued = rows(&fx, EffectKind::CreateTab);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].status, EffectStatus::Pending);
    assert!(
        first
            .executed
            .contains(&(queued[0].id.clone(), EffectStatus::Pending)),
        "{first:?}"
    );

    commit(&fx, "seat retire foreman");
    let second = step(&fx).await;
    assert!(second.obsolete.contains(&queued[0].id), "{second:?}");
    assert_eq!(
        fx.journal
            .get_effect(&queued[0].id)
            .unwrap()
            .unwrap()
            .status,
        EffectStatus::Obsolete
    );
    // The failed attempt is the only create_tab call, and no tab exists for the seat.
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::CreateTab(_))), 1);
    let snap = fx.herdr.snapshot().await.unwrap();
    assert!(
        snap.workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .all(|t| !t.label.starts_with("foreman"))
    );
    // Its dependents were dropped with it.
    assert!(
        rows(&fx, EffectKind::StartAgent)
            .iter()
            .all(|r| r.status == EffectStatus::Obsolete)
    );
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        0
    );
}

/// A daemon restart (or its first subscribe) moves the connection generation but not the Herdr server: the
/// pane the tab create made is still the clone's, so the chain resumes on it instead of splitting a second,
/// never-stamped pane into the seat's tab (e2e_daemon_kill_mid_op_recovers_no_duplicates).
#[tokio::test]
async fn create_chain_survives_a_generation_change_on_the_same_server() {
    use crate::ports::herdr::HerdrApi;
    let fx = fx();
    activate(&fx, "shell");
    // The tab and its pane are created; the stamp of the pane does not get through before the "restart".
    fx.herdr
        .fail_next("pane.report_metadata", Fault::Unavailable);
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    assert_eq!(count_calls(&fx, |x| matches!(x, FakeCall::CreateTab(_))), 1);
    let before = fx.herdr.snapshot().await.unwrap().incarnation;
    let _events = fx.herdr.subscribe().await.unwrap();
    let after = fx.herdr.snapshot().await.unwrap().incarnation;
    assert_ne!(before.generation, after.generation);
    assert!(before.same_server(&after));

    fx.clock.advance(chrono::Duration::seconds(30));
    steps(&fx, 3).await;
    assert_eq!(
        count_calls(&fx, |x| matches!(x, FakeCall::SplitPane(_))),
        0,
        "{:?}",
        calls(&fx)
    );
    let snap = fx.herdr.snapshot().await.unwrap();
    let tab = snap
        .workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .find(|t| t.label == "foreman")
        .expect("the tab is renamed to the seat's name");
    assert_eq!(tab.panes.len(), 1);
    assert_eq!(
        tab.panes[0].metadata.get("hg"),
        Some(&format!("hg={}", c.id))
    );
    assert_eq!(pane_of(&fx, &c), tab.panes[0].id);
}

#[test]
fn same_server_ignores_the_connection_generation() {
    use crate::model::common::Incarnation;
    let a = Incarnation {
        generation: 1,
        server_pid: Some(7),
        server_started: Some("t0".into()),
    };
    let reconnected = Incarnation {
        generation: 0,
        ..a.clone()
    };
    assert!(a.same_server(&reconnected));
    let restarted = Incarnation {
        server_pid: Some(8),
        ..a.clone()
    };
    assert!(!a.same_server(&restarted));
    let restarted_same_pid = Incarnation {
        server_started: Some("t1".into()),
        ..a.clone()
    };
    assert!(!a.same_server(&restarted_same_pid));
    // Without a probed identity only full equality counts.
    let unprobed = Incarnation {
        generation: 1,
        server_pid: None,
        server_started: None,
    };
    assert!(!unprobed.same_server(&Incarnation {
        generation: 0,
        ..unprobed.clone()
    }));
    assert!(unprobed.same_server(&unprobed.clone()));
    assert!(!unprobed.same_server(&a));
}

#[tokio::test]
async fn transient_failure_retried_with_backoff() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next("tab.create", Fault::Unavailable);
    step(&fx).await;
    let ef = rows(&fx, EffectKind::CreateTab).remove(0);
    assert_eq!(ef.status, EffectStatus::Pending);
    assert_eq!(ef.attempts, 1);
    assert!(ef.last_error.is_some());

    // Not before the backoff has elapsed.
    let early = step(&fx).await;
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::CreateTab(_))), 1);
    assert!(early.deferred.contains(&ef.id), "{early:?}");

    fx.clock.advance(chrono::Duration::seconds(5));
    step(&fx).await;
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::CreateTab(_))), 2);
    assert_eq!(
        fx.journal.get_effect(&ef.id).unwrap().unwrap().status,
        EffectStatus::Done
    );
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        1
    );
}

#[tokio::test]
async fn completed_workspace_create_survives_generation_change_before_stamp() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr
        .fail_next("workspace.report_metadata", Fault::Unavailable);
    step(&fx).await;
    assert_eq!(
        rows(&fx, EffectKind::CreateWorkspace)[0].status,
        EffectStatus::Done
    );
    assert!(
        fx.herdr.snapshot().await.unwrap().workspaces[0]
            .metadata
            .is_empty()
    );

    // The startup pass can create a workspace before the event subscription advances the generation.
    // A later activation also changes the op used to derive new effect IDs.
    let _events = fx.herdr.subscribe().await.unwrap();
    commit(
        &fx,
        "seat create helper --teamspace alpha --active --harness claude",
    );
    fx.clock.advance(chrono::Duration::seconds(60));
    step(&fx).await;
    step(&fx).await;
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::CreateWorkspace(_))),
        1
    );
    let snap = fx.herdr.snapshot().await.unwrap();
    assert_eq!(snap.workspaces.len(), 1);
    assert!(snap.workspaces[0].metadata.contains_key("hg"));
    assert!(only_clone(&fx, "foreman").runtime.bound.is_some());
    assert!(only_clone(&fx, "helper").runtime.bound.is_some());
}

#[tokio::test]
async fn workspace_nonce_recovery_rejects_reused_ids_foreign_tokens_and_ambiguity() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr
        .fail_next("workspace.report_metadata", Fault::Unavailable);
    step(&fx).await;
    let _events = fx.herdr.subscribe().await.unwrap();
    let desired = super::desired::DesiredRuntime::load(&view(&fx), &fx.deps.instance).unwrap();
    let ts = desired.workspaces[0].ts.clone();
    let snap = fx.herdr.snapshot().await.unwrap();
    assert!(
        super::planner::LiveIndex::new(&snap, &desired, &fx.journal)
            .workspace(&ts)
            .is_some()
    );

    // Herdr never reuses an id within one server process: a reused id comes from another server, whose
    // incarnation shares no live refs with this one.
    let mut reused = snap.clone();
    reused.workspaces[0].label = "unrelated workspace".into();
    reused.incarnation.server_pid = reused.incarnation.server_pid.map(|p| p + 1);
    assert!(
        super::planner::LiveIndex::new(&reused, &desired, &fx.journal)
            .workspace(&ts)
            .is_none()
    );

    let mut foreign = snap.clone();
    foreign.workspaces[0]
        .metadata
        .insert("hg".into(), format!("hg={}", SeatId::new()));
    assert!(
        super::planner::LiveIndex::new(&foreign, &desired, &fx.journal)
            .workspace(&ts)
            .is_none()
    );

    let mut ambiguous = snap.clone();
    let mut duplicate = snap.workspaces[0].clone();
    duplicate.id = crate::model::HerdrWorkspaceId("other-workspace".into());
    ambiguous.workspaces.push(duplicate);
    // On the same server the create's own live ref names the workspace; the copy is a late duplicate.
    assert_eq!(
        super::planner::LiveIndex::new(&ambiguous, &desired, &fx.journal)
            .workspace(&ts)
            .map(|w| w.ws.id.clone()),
        Some(snap.workspaces[0].id.clone())
    );
    // On another server only the nonce is left, and two carriers of it place neither.
    ambiguous.incarnation.server_pid = ambiguous.incarnation.server_pid.map(|p| p + 1);
    assert!(
        super::planner::LiveIndex::new(&ambiguous, &desired, &fx.journal)
            .workspace(&ts)
            .is_none()
    );
}

#[tokio::test]
async fn live_index_matches_bound_tab_and_workspace_across_incarnations() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let seat_id = seat(&fx, "foreman").id;
    let before = fx.herdr.snapshot().await.unwrap();
    // No tokens survive, so only the bound ids can place the objects.
    fx.herdr.restart(false, false);
    let snap = fx.herdr.snapshot().await.unwrap();
    assert_ne!(snap.incarnation, before.incarnation);
    let desired = super::desired::DesiredRuntime::load(&view(&fx), &fx.deps.instance).unwrap();
    let ts = desired.workspaces[0].ts.clone();
    let idx = super::planner::LiveIndex::new(&snap, &desired, &fx.journal);
    let (ws, tab) = idx.tab_for_seat(&seat_id).expect("bound tab id survives");
    assert_eq!(tab.id, before.workspaces[0].tabs.last().unwrap().id);
    assert_eq!(ws.id, before.workspaces[0].id);
    assert_eq!(idx.workspace(&ts).expect("bound workspace id").ws.id, ws.id);
}

#[tokio::test]
async fn live_index_does_not_refind_an_absent_bound_tab_or_workspace_by_tokens() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let seat_id = seat(&fx, "foreman").id;
    // Tokens survive (the seat's clone pane and the workspace stay stamped) but the ids do not.
    fx.herdr.restart(true, true);
    fx.herdr.renumber_tabs_and_workspaces();
    let snap = fx.herdr.snapshot().await.unwrap();
    let desired = super::desired::DesiredRuntime::load(&view(&fx), &fx.deps.instance).unwrap();
    let idx = super::planner::LiveIndex::new(&snap, &desired, &fx.journal);
    assert!(
        snap.workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .any(|p| p.metadata.contains_key("hg")),
        "a token-stamped clone pane is still live"
    );
    assert!(idx.tab_for_seat(&seat_id).is_none());
}

/// A seated clone is located by its committed binding of this incarnation, which SeatObservation wrote; its
/// token, and a binding from before a restart, locate nothing. A seatless clone beside it is still found by
/// its token.
#[tokio::test]
async fn planner_uses_the_seat_observation_binding_not_a_rematch() {
    let fx = fx();
    activate(&fx, "shell");
    commit(&fx, "clone add foreman --name second");
    step(&fx).await;
    let s = seat(&fx, "foreman");
    let mut cs = clones_of(&fx, &s.id);
    let (a, b) = (cs.remove(0), cs.remove(0));
    let pb = pane_of(&fx, &b);
    admit_threads_seat(
        &*fx.w,
        &a.id,
        &SeatTransition::Assign {
            seat: "seat-a".into(),
        },
    )
    .unwrap();
    fx.w.drain().unwrap();

    // SeatObservation bound A to B's pane (threads resolved the seat there); A's own pane still has A's token.
    let snap = fx.herdr.snapshot().await.unwrap();
    let mut binding = the_clone(&fx, &a.id).runtime.bound.expect("bound");
    binding.pane_id = Some(pb.clone());
    binding.incarnation = snap.incarnation.clone();
    admit_binding(&*fx.w, &a.id.to_any(), &binding, Availability::Present).unwrap();
    fx.w.drain().unwrap();
    let desired = super::desired::DesiredRuntime::load(&view(&fx), &fx.deps.instance).unwrap();
    let idx = super::planner::LiveIndex::new(&snap, &desired, &fx.journal);
    assert_eq!(
        idx.pane(&a.id).map(|l| l.pane.id.clone()),
        Some(pb.clone()),
        "the binding, not the token"
    );

    // After a restart that keeps the tokens, the binding is of an older incarnation: with no answer from
    // threads yet nothing is planned against A's token pane. The seatless clone is still found by its token.
    fx.herdr.restart(true, true);
    let snap = fx.herdr.snapshot().await.unwrap();
    let desired = super::desired::DesiredRuntime::load(&view(&fx), &fx.deps.instance).unwrap();
    let idx = super::planner::LiveIndex::new(&snap, &desired, &fx.journal);
    assert!(
        snap.workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .any(|p| p
                .metadata
                .get("hg")
                .is_some_and(|v| *v == format!("hg={}", a.id))),
        "A's token pane is live"
    );
    assert!(
        idx.pane(&a.id).is_none(),
        "no token re-match for a seated clone"
    );
    assert!(
        idx.pane(&b.id).is_some(),
        "the seatless clone keeps its token"
    );
}

/// A seatless clone follows its preserved pane id into a new incarnation, but never onto a pane that carries
/// another clone's token; an id that was not preserved locates nothing.
#[tokio::test]
async fn planner_locates_a_seatless_clone_by_its_preserved_pane_id() {
    let fx = fx();
    activate(&fx, "shell");
    commit(&fx, "clone add foreman --name second");
    step(&fx).await;
    let s = seat(&fx, "foreman");
    let mut cs = clones_of(&fx, &s.id);
    let (a, b) = (cs.remove(0), cs.remove(0));
    let (pa, pb) = (pane_of(&fx, &a), pane_of(&fx, &b));
    let find = |a: &CloneId, snap: &crate::ports::herdr::HerdrSnapshot| {
        let desired = super::desired::DesiredRuntime::load(&view(&fx), &fx.deps.instance).unwrap();
        super::planner::LiveIndex::new(snap, &desired, &fx.journal)
            .pane(a)
            .map(|l| (l.pane.id.clone(), l.stamped))
    };

    // Pane ids preserved, tokens gone: found by id, not yet stamped.
    fx.herdr.cold_restart_keeping_pane_ids(false);
    let snap = fx.herdr.snapshot().await.unwrap();
    assert_eq!(find(&a.id, &snap), Some((pa.clone(), false)));
    assert_eq!(find(&b.id, &snap), Some((pb.clone(), false)));

    // A pane that carries another clone's token is not this clone's.
    fx.herdr
        .report_pane_metadata(&pa, "hg", &format!("hg={}", b.id))
        .await
        .unwrap();
    let snap = fx.herdr.snapshot().await.unwrap();
    assert_eq!(find(&a.id, &snap), None, "{:?}", find(&a.id, &snap));
    assert_eq!(find(&b.id, &snap), Some((pa.clone(), true)), "token first");

    // Pane ids renumbered: nothing to find.
    fx.herdr.restart(false, true);
    let snap = fx.herdr.snapshot().await.unwrap();
    assert_eq!(find(&a.id, &snap), None);
    assert_eq!(find(&b.id, &snap), None);
}

#[tokio::test]
async fn lost_response_create_adopted_by_nonce() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next("tab.create", Fault::LostResponse);
    step(&fx).await;
    let ef = rows(&fx, EffectKind::CreateTab).remove(0);
    assert_eq!(ef.status, EffectStatus::Unknown);

    step(&fx).await;
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::CreateTab(_))),
        1,
        "adopted, not duplicated"
    );
    assert_eq!(
        fx.journal.get_effect(&ef.id).unwrap().unwrap().status,
        EffectStatus::Done
    );
    // Adoption stamped the token, dropped the nonce and bound the clone.
    let snap = fx.herdr.snapshot().await.unwrap();
    let tabs: Vec<_> = snap
        .workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .filter(|t| t.label.starts_with("foreman"))
        .collect();
    assert_eq!(tabs.len(), 1);
    assert_eq!(tabs[0].label, "foreman");
    assert!(tabs[0].panes[0].metadata.contains_key("hg"));
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        1
    );
    assert!(only_clone(&fx, "foreman").runtime.bound.is_some());
}

/// Herdr applied the lost create only after recovery had re-created it: the late copy carries the
/// create's nonce, is untouched, and is closed; the re-created object stays.
#[tokio::test]
async fn late_applied_workspace_create_is_closed_as_duplicate() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next("workspace.create", Fault::AppliedLate);
    step(&fx).await;
    assert_eq!(
        rows(&fx, EffectKind::CreateWorkspace)[0].status,
        EffectStatus::Unknown
    );
    step(&fx).await;
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::CreateWorkspace(_))),
        2,
        "nothing to adopt yet: recovery re-creates"
    );
    let kept = fx.herdr.snapshot().await.unwrap().workspaces[0].clone();
    assert!(kept.metadata.contains_key("hg"));

    fx.herdr.apply_late();
    assert_eq!(fx.herdr.snapshot().await.unwrap().workspaces.len(), 2);
    step(&fx).await;
    let snap = fx.herdr.snapshot().await.unwrap();
    assert_eq!(snap.workspaces.len(), 1, "{:#?}", snap.workspaces);
    assert_eq!(snap.workspaces[0].id, kept.id);
    assert_eq!(snap.workspaces[0].tabs.len(), kept.tabs.len());
    let cleanup = rows(&fx, EffectKind::CloseDuplicate);
    assert_eq!(cleanup.len(), 1);
    assert_eq!(cleanup[0].status, EffectStatus::Done);
    assert!(cleanup[0].predicted.is_empty(), "no graph object changes");
    step(&fx).await;
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::CloseWorkspace(_))),
        1
    );
}

#[tokio::test]
async fn late_applied_tab_create_is_closed_as_duplicate() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next("tab.create", Fault::AppliedLate);
    step(&fx).await;
    assert_eq!(
        rows(&fx, EffectKind::CreateTab)[0].status,
        EffectStatus::Unknown
    );
    step(&fx).await;
    let before = fx.herdr.snapshot().await.unwrap().workspaces[0]
        .tabs
        .clone();
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::CreateTab(_))), 2);

    fx.herdr.apply_late();
    step(&fx).await;
    let tabs = fx.herdr.snapshot().await.unwrap().workspaces[0]
        .tabs
        .clone();
    assert_eq!(tabs, before, "the late tab is closed, the seat's tab kept");
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::CloseTab(_))), 1);
    assert_eq!(
        rows(&fx, EffectKind::CloseDuplicate)[0].status,
        EffectStatus::Done
    );
    assert!(only_clone(&fx, "foreman").runtime.bound.is_some());
}

/// A late copy someone has started using is left alone and reported instead.
#[tokio::test]
async fn late_duplicate_in_use_is_reported_not_closed() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next("workspace.create", Fault::AppliedLate);
    step(&fx).await;
    step(&fx).await;
    fx.herdr.apply_late();
    let late = fx
        .herdr
        .snapshot()
        .await
        .unwrap()
        .workspaces
        .into_iter()
        .find(|w| !w.metadata.contains_key("hg"))
        .expect("late copy");
    fx.herdr.set_process(&late.tabs[0].panes[0].id, non_shell());
    step(&fx).await;
    step(&fx).await;
    assert_eq!(fx.herdr.snapshot().await.unwrap().workspaces.len(), 2);
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::CloseWorkspace(_))),
        0
    );
    let cleanup = rows(&fx, EffectKind::CloseDuplicate);
    assert_eq!(cleanup.len(), 1);
    assert_eq!(cleanup[0].status, EffectStatus::NeedsRevision);
    assert!(
        fx.notes.messages().iter().any(|m| m.contains(&late.label)),
        "{:?}",
        fx.notes.messages()
    );
}

#[tokio::test]
async fn unknown_start_outcome_is_inspected_not_duplicated() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next("agent.start", Fault::LostResponse);
    step(&fx).await;
    let ef = rows(&fx, EffectKind::StartAgent).remove(0);
    assert_eq!(ef.status, EffectStatus::Unknown);
    step(&fx).await;
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        1
    );
    assert_eq!(
        fx.journal.get_effect(&ef.id).unwrap().unwrap().status,
        EffectStatus::Done
    );
    assert!(
        fx.journal
            .meta_get(&planner::launched_key(&only_clone(&fx, "foreman").id))
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn unknown_object_gets_no_create() {
    let fx = fx();
    activate(&fx, "claude");
    commit(
        &fx,
        "seat create other --teamspace alpha --active --harness shell",
    );
    let c = only_clone(&fx, "foreman");
    let b = Binding {
        pane_id: Some(HerdrPaneId("p9".into())),
        ..Default::default()
    };
    admit_binding(&*fx.w, &c.id.to_any(), &b, Availability::Unknown).unwrap();
    fx.w.drain().unwrap();
    step(&fx).await;
    // Nothing is created for the unknown clone ...
    assert_eq!(
        count_calls(&fx, |c| matches!(
            c,
            FakeCall::SplitPane(_) | FakeCall::StartAgent(_)
        )),
        0
    );
    let tabs: Vec<_> = calls(&fx)
        .into_iter()
        .filter_map(|c| {
            if let FakeCall::CreateTab(t) = c {
                Some(t.label)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(tabs.len(), 1, "{tabs:?}");
    assert!(tabs[0].starts_with("other ·"), "{tabs:?}");
    // ... while never-bound objects still are.
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::CreateWorkspace(_))),
        1
    );
}

#[tokio::test]
async fn unknown_only_clone_creates_nothing_at_all() {
    let fx = fx();
    activate(&fx, "claude");
    let c = only_clone(&fx, "foreman");
    let b = Binding {
        pane_id: Some(HerdrPaneId("p9".into())),
        ..Default::default()
    };
    admit_binding(&*fx.w, &c.id.to_any(), &b, Availability::Unknown).unwrap();
    fx.w.drain().unwrap();
    let report = step(&fx).await;
    assert!(calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert!(report.planned.is_empty(), "{report:?}");
}

#[tokio::test]
async fn node_manager_with_absent_runtime_gets_tab_and_panes() {
    use crate::reconcile::planner::plan_effects;
    let fx = fx();
    activate(&fx, "shell");
    let s = seat(&fx, "foreman");
    let c = only_clone(&fx, "foreman");
    let ts = layout::list_teamspaces(&view(&fx)).unwrap().remove(0).1;
    // Settled and node manager; then the observer has recorded the workspace as closed.
    step(&fx).await;
    admit_bookkeeping(&fx, json!({"sub": "test_node_manager", "seat": s.id}));
    fx.herdr
        .user_close_workspace(&fx.herdr.snapshot().await.unwrap().workspaces[0].id);
    for o in [ts.id.to_any(), s.id.to_any(), c.id.to_any()] {
        admit_binding(&*fx.w, &o, &Binding::default(), Availability::Absent).unwrap();
    }
    fx.w.drain().unwrap();
    let plan = |fx: &Fx, snap| {
        let d = crate::reconcile::desired::DesiredRuntime::load(
            &view(fx),
            std::path::Path::new("/inst"),
        )
        .unwrap();
        assert_eq!(d.node_manager, Some(s.id.clone()));
        plan_effects(&d, snap, &fx.journal, t0())
            .into_iter()
            .map(|p| p.record.kind)
            .collect::<Vec<_>>()
    };
    let snap = fx.herdr.snapshot().await.unwrap();
    let kinds = plan(&fx, &snap);
    let pos = |k: EffectKind| kinds.iter().position(|x| *x == k);
    let (ws, tab, pane) = (
        pos(EffectKind::CreateWorkspace),
        pos(EffectKind::CreateTab),
        pos(EffectKind::SplitPane).or(pos(EffectKind::StampToken)),
    );
    assert!(ws.is_some() && tab.is_some() && pane.is_some(), "{kinds:?}");
    assert!(ws < tab, "workspace first: {kinds:?}");

    // With the workspace still open and only the tab gone, no workspace is created.
    step(&fx).await;
    let snap = fx.herdr.snapshot().await.unwrap();
    let tab_id = snap.workspaces[0]
        .tabs
        .iter()
        .find(|t| t.label.starts_with("foreman"))
        .unwrap()
        .id
        .clone();
    fx.herdr.user_close_tab(&tab_id);
    for o in [s.id.to_any(), c.id.to_any()] {
        admit_binding(&*fx.w, &o, &Binding::default(), Availability::Absent).unwrap();
    }
    fx.w.drain().unwrap();
    let kinds = plan(&fx, &fx.herdr.snapshot().await.unwrap());
    assert!(kinds.contains(&EffectKind::CreateTab), "{kinds:?}");
    assert!(!kinds.contains(&EffectKind::CreateWorkspace), "{kinds:?}");
}

#[tokio::test]
async fn moved_out_seat_gets_no_create_tab() {
    let fx = fx();
    activate(&fx, "claude");
    commit(
        &fx,
        "seat create other --teamspace alpha --active --harness shell",
    );
    let s = seat(&fx, "foreman");
    admit_runtime(&*fx.w, &s.id.to_any(), Availability::Absent, Some(true)).unwrap();
    fx.w.drain().unwrap();
    assert!(seat(&fx, "foreman").moved_out);
    step(&fx).await;
    let tabs: Vec<_> = calls(&fx)
        .into_iter()
        .filter_map(|c| {
            if let FakeCall::CreateTab(t) = c {
                Some(t.label)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(tabs.len(), 1, "{tabs:?}");
    assert!(tabs[0].starts_with("other ·"), "{tabs:?}");
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        0
    );
}

#[tokio::test]
async fn start_agent_needs_shell_foreground() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next("agent.start", Fault::Unavailable);
    step(&fx).await;
    let pane = pane_of(&fx, &only_clone(&fx, "foreman"));
    fx.herdr.set_process(
        &pane,
        ProcessInfo {
            foreground_pid: Some(7),
            foreground_argv: vec!["vim".into()],
            is_shell: false,
        },
    );
    fx.clock.advance(chrono::Duration::seconds(5));
    step(&fx).await;
    let ef = rows(&fx, EffectKind::StartAgent).remove(0);
    assert_eq!(ef.status, EffectStatus::NeedsRevision);
    assert_eq!(
        ef.last_error.as_deref(),
        Some("pane foreground is not the shell")
    );
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        1,
        "the refused start never reached herdr"
    );
    let msgs = fx.notes.messages();
    assert_eq!(msgs.len(), 1);
    assert!(msgs[0].contains("not the shell"), "{msgs:?}");
}

/// Graph-created panes are unlabelled, so both claude agents would be named `claude` and Herdr refuses the
/// second as `agent_name_taken` (the fake enforces Herdr's live-name uniqueness). Both must still start.
#[tokio::test]
async fn two_unlabelled_claude_panes_both_start() {
    let fx = fx();
    activate(&fx, "claude");
    commit(
        &fx,
        "seat create helper --teamspace alpha --active --harness claude",
    );
    step(&fx).await;
    step(&fx).await;
    let starts = rows(&fx, EffectKind::StartAgent);
    assert_eq!(starts.len(), 2, "{starts:?}");
    for ef in &starts {
        assert_eq!(ef.status, EffectStatus::Done, "{ef:?}");
    }
    let a = pane_of(&fx, &only_clone(&fx, "foreman"));
    let b = pane_of(&fx, &only_clone(&fx, "helper"));
    let snap = fx.herdr.snapshot().await.unwrap();
    let panes: Vec<_> = snap
        .workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .flat_map(|t| &t.panes)
        .filter(|p| p.id == a || p.id == b)
        .collect();
    assert_eq!(panes.len(), 2);
    for p in panes {
        assert_eq!(p.label, None, "graph-created panes are unlabelled");
        assert_eq!(p.agent.as_ref().map(|g| g.kind.as_str()), Some("claude"));
    }
    let names = fx.herdr.agent_names();
    assert_eq!(names.len(), 2, "{names:?}");
    assert_ne!(names[&a], names[&b], "{names:?}");
}

#[tokio::test]
async fn blocked_needs_human_outcome() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next(
        "agent.start",
        Fault::StartOutcome(StartOutcome::BlockedNeedsHuman),
    );
    step(&fx).await;
    let ef = rows(&fx, EffectKind::StartAgent).remove(0);
    assert_eq!(ef.status, EffectStatus::BlockedNeedsHuman);
    assert_eq!(fx.notes.messages().len(), 1);
    // Not retried: the blocked agent is the occupant now.
    step(&fx).await;
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        1
    );
}

/// Launch a claude seat, then give its clone an occupant with native session `abc`.
async fn occupied(fx: &Fx) -> (SeatRecord, CloneRecord, HerdrPaneId) {
    activate(fx, "claude");
    step(fx).await;
    let c = only_clone(fx, "foreman");
    set_occupant(fx, &c, "abc");
    (
        seat(fx, "foreman"),
        only_clone(fx, "foreman"),
        pane_of(fx, &c),
    )
}

#[tokio::test]
async fn model_change_on_occupied_clone_replaces_with_resume() {
    let fx = fx();
    let (s, c, pane) = occupied(&fx).await;
    set_model(&fx, &s, "opus-x");
    fx.herdr.clear_calls();
    let report = step(&fx).await;
    assert!(
        report
            .executed
            .iter()
            .any(|(_, st)| *st == EffectStatus::Done),
        "{report:?}"
    );

    let log = calls(&fx);
    let ctrl_c = FakeCall::SendKeys(pane.clone(), vec![KeyInput::Key("ctrl+c".into())]);
    assert_eq!(log.iter().filter(|c| **c == ctrl_c).count(), 2, "{log:?}");
    let starts: Vec<_> = log
        .iter()
        .filter_map(|c| {
            if let FakeCall::StartAgent(s) = c {
                Some(s)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].env, agent_env(&c.id, true));
    assert_eq!(starts[0].pane, pane);
    assert_eq!(starts[0].args, ["--resume", "abc", "--model", "opus-x"]);
    // Exit keys come before the restart.
    let first_start = log
        .iter()
        .position(|c| matches!(c, FakeCall::StartAgent(_)))
        .unwrap();
    assert!(log[..first_start].iter().filter(|c| **c == ctrl_c).count() == 2);

    let launched: serde_json::Value = serde_json::from_str(
        &fx.journal
            .meta_get(&planner::launched_key(&c.id))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(launched["model"], "opus-x");

    // Level-triggered and idempotent: nothing more to do.
    fx.herdr.clear_calls();
    step(&fx).await;
    assert!(calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert_eq!(rows(&fx, EffectKind::ReplaceSession).len(), 1);
}

#[tokio::test]
async fn adopted_occupant_without_launch_record_not_replaced() {
    let fx = fx();
    let (s, c, _) = occupied(&fx).await;
    fx.journal
        .meta_delete(&planner::launched_key(&c.id))
        .unwrap();
    set_model(&fx, &s, "opus-x");
    fx.herdr.clear_calls();
    step(&fx).await;
    assert!(calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert!(rows(&fx, EffectKind::ReplaceSession).is_empty());
}

fn ms(n: i64) -> chrono::Duration {
    chrono::Duration::milliseconds(n)
}

#[tokio::test]
async fn replacement_busy_occupant_needs_revision() {
    let fx = fx();
    let (s, _, pane) = occupied(&fx).await;
    fx.herdr.set_agent(&pane, agent(AgentStatus::Working));
    set_model(&fx, &s, "opus-x");
    fx.herdr.clear_calls();
    let report = step(&fx).await;
    let ef = rows(&fx, EffectKind::ReplaceSession).remove(0);
    assert_eq!(ef.status, EffectStatus::Pending, "the wait is not over yet");
    assert_eq!(report.deferred, vec![ef.id.clone()]);
    assert!(
        calls(&fx).is_empty(),
        "a working agent is never interrupted: {:?}",
        calls(&fx)
    );
    assert!(fx.notes.messages().is_empty());

    fx.clock.advance(ms(100));
    step(&fx).await;
    let ef = rows(&fx, EffectKind::ReplaceSession).remove(0);
    assert_eq!(ef.status, EffectStatus::NeedsRevision);
    assert_eq!(ef.last_error.as_deref(), Some("occupant busy"));
    assert_eq!(
        count_calls(&fx, |c| matches!(
            c,
            FakeCall::SendKeys(..) | FakeCall::StartAgent(_)
        )),
        0,
        "{:?}",
        calls(&fx)
    );
    assert!(
        fx.notes
            .messages()
            .iter()
            .any(|m| m.contains("occupant busy"))
    );
}

#[tokio::test]
async fn replacement_exit_timeout_starts_no_agent() {
    let fx = fx();
    let (s, _, pane) = occupied(&fx).await;
    fx.herdr.set_process(
        &pane,
        ProcessInfo {
            foreground_pid: Some(7),
            foreground_argv: vec!["claude".into()],
            is_shell: false,
        },
    );
    set_model(&fx, &s, "opus-x");
    fx.herdr.clear_calls();
    step(&fx).await;
    assert_eq!(
        rows(&fx, EffectKind::ReplaceSession).remove(0).status,
        EffectStatus::Pending
    );
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::SendKeys(..))),
        2,
        "the two ctrl+c presses: {:?}",
        calls(&fx)
    );

    fx.clock.advance(ms(20));
    step(&fx).await;
    assert_eq!(
        rows(&fx, EffectKind::ReplaceSession).remove(0).status,
        EffectStatus::Pending
    );
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::SendKeys(..))),
        3,
        "the /exit fallback: {:?}",
        calls(&fx)
    );
    step(&fx).await;
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::SendKeys(..))),
        3,
        "the fallback is sent once"
    );

    fx.clock.advance(ms(80));
    step(&fx).await;
    let ef = rows(&fx, EffectKind::ReplaceSession).remove(0);
    assert_eq!(ef.status, EffectStatus::NeedsRevision);
    assert_eq!(ef.last_error.as_deref(), Some("occupant did not exit"));
    let log = calls(&fx);
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        0,
        "{log:?}"
    );
    let sent: Vec<_> = log
        .iter()
        .filter_map(|c| {
            if let FakeCall::SendKeys(_, k) = c {
                Some(k.clone())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(sent.len(), 3, "{sent:?}");
    assert_eq!(
        sent[2],
        vec![
            KeyInput::Text("/exit".into()),
            KeyInput::Key("enter".into())
        ]
    );
    assert!(
        fx.notes
            .messages()
            .iter()
            .any(|m| m.contains("occupant did not exit"))
    );
}

#[tokio::test]
async fn replacement_wait_does_not_block_other_effects() {
    // Default timeouts: a working occupant would hold the old inline wait for 10 minutes.
    let fx = fx_with(|_| {});
    let (s, _, pane) = occupied(&fx).await;
    commit(
        &fx,
        "seat create bench --teamspace alpha --active --harness shell",
    );
    step(&fx).await;
    fx.herdr.set_agent(&pane, agent(AgentStatus::Working));
    set_model(&fx, &s, "opus-x");
    commit(&fx, "seat rename bench zwei");
    fx.herdr.clear_calls();

    let report = tokio::time::timeout(Duration::from_secs(2), step(&fx))
        .await
        .expect("the step must not wait for the occupant");
    assert!(
        count_calls(&fx, |c| matches!(c, FakeCall::RenameTab(..))) >= 1,
        "{:?}",
        calls(&fx)
    );
    let rename = rows(&fx, EffectKind::RenameTab)
        .into_iter()
        .last()
        .expect("rename row");
    assert_eq!(rename.status, EffectStatus::Done);
    let repl = rows(&fx, EffectKind::ReplaceSession).remove(0);
    assert_eq!(repl.status, EffectStatus::Pending);
    assert!(report.deferred.contains(&repl.id), "{report:?}");
    assert_eq!(
        count_calls(&fx, |c| matches!(
            c,
            FakeCall::SendKeys(..) | FakeCall::StartAgent(_)
        )),
        0
    );
}

#[tokio::test]
async fn replacement_state_survives_restart() {
    let fx = fx();
    let (s, _, pane) = occupied(&fx).await;
    fx.herdr.set_agent(&pane, agent(AgentStatus::Working));
    set_model(&fx, &s, "opus-x");
    step(&fx).await;
    fx.clock.advance(ms(50));
    step(&fx).await;
    assert_eq!(
        rows(&fx, EffectKind::ReplaceSession).remove(0).status,
        EffectStatus::Pending
    );

    // A restarted daemon: fresh reconciler over the same journal, store and clock.
    let mut cfg = ReconcilerConfig::new(fx.deps.instance.clone());
    cfg.idle_timeout = Duration::from_millis(100);
    let rec2 = Reconciler::new(
        fx.store.clone(),
        fx.journal.clone(),
        fx.w.clone(),
        fx.herdr.clone(),
        fx.clock.clone(),
        fx.notes.clone(),
        cfg,
    );
    fx.clock.advance(ms(50));
    rec2.step_fresh().await;
    fx.w.drain().unwrap();
    let ef = rows(&fx, EffectKind::ReplaceSession).remove(0);
    assert_eq!(
        ef.status,
        EffectStatus::NeedsRevision,
        "the timer counts from the persisted start, not the restart"
    );
    assert_eq!(ef.last_error.as_deref(), Some("occupant busy"));
}

fn non_shell() -> ProcessInfo {
    ProcessInfo {
        foreground_pid: Some(7),
        foreground_argv: vec!["claude".into()],
        is_shell: false,
    }
}

fn shell() -> ProcessInfo {
    ProcessInfo {
        foreground_pid: None,
        foreground_argv: vec!["zsh".into()],
        is_shell: true,
    }
}

fn send_keys_count(fx: &Fx) -> usize {
    count_calls(fx, |c| matches!(c, FakeCall::SendKeys(..)))
}

fn start_calls(fx: &Fx) -> Vec<crate::ports::herdr::StartAgent> {
    calls(fx)
        .into_iter()
        .filter_map(|c| {
            if let FakeCall::StartAgent(s) = c {
                Some(s)
            } else {
                None
            }
        })
        .collect()
}

#[tokio::test]
async fn replacement_late_step_sends_fallback_before_timing_out() {
    let fx = fx();
    let (s, _, pane) = occupied(&fx).await;
    fx.herdr.set_process(&pane, non_shell());
    set_model(&fx, &s, "opus-x");
    fx.herdr.clear_calls();
    step(&fx).await;
    assert_eq!(send_keys_count(&fx), 2);
    assert_eq!(
        rows(&fx, EffectKind::ReplaceSession).remove(0).status,
        EffectStatus::Pending
    );

    // One late step, past both the follow-up and the timeout: the fallback still goes out first.
    fx.clock.advance(ms(150));
    step(&fx).await;
    assert_eq!(send_keys_count(&fx), 3);
    assert_eq!(
        rows(&fx, EffectKind::ReplaceSession).remove(0).status,
        EffectStatus::Pending
    );
    assert!(fx.notes.messages().is_empty());

    fx.clock.advance(ms(20));
    step(&fx).await;
    let ef = rows(&fx, EffectKind::ReplaceSession).remove(0);
    assert_eq!(ef.status, EffectStatus::NeedsRevision);
    assert_eq!(ef.last_error.as_deref(), Some("occupant did not exit"));
    assert!(start_calls(&fx).is_empty());
}

#[tokio::test]
async fn replacement_resumes_after_occupant_cleared() {
    let fx = fx();
    let (s, c, pane) = occupied(&fx).await;
    fx.herdr.set_process(&pane, non_shell());
    set_model(&fx, &s, "opus-x");
    fx.herdr.clear_calls();
    step(&fx).await;
    assert_eq!(send_keys_count(&fx), 2);
    assert_eq!(
        rows(&fx, EffectKind::ReplaceSession).remove(0).status,
        EffectStatus::Pending
    );

    // The agent exits and the observer records the occupancy end; only then does the shell show.
    fx.herdr.set_agent(&pane, None);
    admit_bookkeeping(
        &fx,
        json!({"sub": "test_end_occupant", "clone": c.id, "native": "abc"}),
    );
    fx.herdr.set_process(&pane, shell());
    step(&fx).await;

    let ef = rows(&fx, EffectKind::ReplaceSession).remove(0);
    assert_eq!(ef.status, EffectStatus::Done, "{ef:?}");
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{starts:?}");
    assert_eq!(starts[0].args, ["--resume", "abc", "--model", "opus-x"]);
    assert_eq!(starts[0].env, agent_env(&c.id, true));
    let launched: serde_json::Value = serde_json::from_str(
        &fx.journal
            .meta_get(&planner::launched_key(&c.id))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(launched["model"], "opus-x");
    assert_eq!(
        fx.journal.meta_get(&format!("replace:{}", ef.id)).unwrap(),
        None
    );
}

#[tokio::test]
async fn replacement_unknown_start_is_not_exited_again() {
    let fx = fx();
    let (s, c, pane) = occupied(&fx).await;
    fx.herdr.set_process(&pane, non_shell());
    set_model(&fx, &s, "opus-x");
    step(&fx).await;
    fx.herdr.set_agent(&pane, None);
    admit_bookkeeping(
        &fx,
        json!({"sub": "test_end_occupant", "clone": c.id, "native": "abc"}),
    );
    fx.herdr.set_process(&pane, shell());
    // The start goes through but its response is lost: the new agent is on the pane.
    fx.herdr.fail_next("agent.start", Fault::LostResponse);
    fx.herdr.clear_calls();
    step(&fx).await;
    assert_eq!(
        rows(&fx, EffectKind::ReplaceSession).remove(0).status,
        EffectStatus::Unknown
    );
    assert_eq!(start_calls(&fx).len(), 1);

    fx.herdr.clear_calls();
    step(&fx).await;
    assert_eq!(
        rows(&fx, EffectKind::ReplaceSession).remove(0).status,
        EffectStatus::Done
    );
    assert_eq!(
        send_keys_count(&fx),
        0,
        "the new agent must not be sent the exit keys: {:?}",
        calls(&fx)
    );
    assert!(start_calls(&fx).is_empty());
    let launched: serde_json::Value = serde_json::from_str(
        &fx.journal
            .meta_get(&planner::launched_key(&c.id))
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(launched["model"], "opus-x");
}

#[tokio::test]
async fn terminal_effect_clears_its_meta() {
    let fx = fx();
    let (s, _, pane) = occupied(&fx).await;
    fx.herdr.set_agent(&pane, agent(AgentStatus::Working));
    set_model(&fx, &s, "opus-x");
    step(&fx).await;
    let ef = rows(&fx, EffectKind::ReplaceSession).remove(0);
    assert!(
        fx.journal
            .meta_get(&format!("replace:{}", ef.id))
            .unwrap()
            .is_some(),
        "waiting state is kept"
    );
    assert!(ef.sched.wake_at.is_some());
    let mut with_retry = ef.clone();
    with_retry.sched.retry_at = Some(fx.clock.now());
    fx.journal.upsert_effect(&with_retry).unwrap();

    fx.clock.advance(ms(100));
    step(&fx).await;
    let ef = rows(&fx, EffectKind::ReplaceSession).remove(0);
    assert_eq!(ef.status, EffectStatus::NeedsRevision);
    assert_eq!(
        fx.journal.meta_get(&format!("replace:{}", ef.id)).unwrap(),
        None,
        "replace state leaked"
    );
    assert_eq!(
        ef.sched,
        Default::default(),
        "scheduling state leaked onto the ended row"
    );
}

#[tokio::test]
async fn next_wake_reports_earliest_deferred_or_retry() {
    let fx = fx_with(|cfg| {
        cfg.idle_timeout = Duration::from_secs(600);
        cfg.deferred_recheck = Duration::from_secs(5);
    });
    assert_eq!(fx.rec.next_wake(), None);
    let (s, _, pane) = occupied(&fx).await;
    fx.herdr.set_agent(&pane, agent(AgentStatus::Working));
    set_model(&fx, &s, "opus-x");
    step(&fx).await;
    assert_eq!(fx.rec.next_wake(), Some(t0() + ms(5000)));

    // A transient failure of another effect backs off for less than the recheck.
    commit(&fx, "seat rename foreman zwei");
    fx.herdr.fail_next("tab.rename", Fault::Unavailable);
    step(&fx).await;
    let rename = rows(&fx, EffectKind::RenameTab)
        .into_iter()
        .find(|r| r.status == EffectStatus::Pending)
        .expect("pending rename row");
    let retry = rename.sched.retry_at.expect("retry_at");
    assert!(
        retry < t0() + ms(5000),
        "backoff {retry} must be shorter than the recheck for this test"
    );
    assert_eq!(fx.rec.next_wake(), Some(retry));
}

#[tokio::test]
async fn close_effects_predict_induced_closures() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    // Herdr's own default tab goes, so the seat tab is the workspace's last.
    let snap = fx.herdr.snapshot().await.unwrap();
    let default_tab = snap.workspaces[0]
        .tabs
        .iter()
        .find(|t| t.label == "1")
        .unwrap()
        .id
        .clone();
    fx.herdr.user_close_tab(&default_tab);

    let c = only_clone(&fx, "foreman");
    let s = seat(&fx, "foreman");
    commit(&fx, &format!("clone retire {}", c.id));
    fx.herdr.clear_calls();
    step(&fx).await;

    let ef = rows(&fx, EffectKind::ClosePane).remove(0);
    assert_eq!(ef.status, EffectStatus::Done);
    let ts = s.teamspace.to_any();
    let p = |object: AnyId, container, induced| PredictedEnd {
        object,
        container,
        end: EndState::Closed,
        induced,
    };
    assert_eq!(ef.predicted.len(), 3, "{:?}", ef.predicted);
    assert!(
        ef.predicted
            .contains(&p(c.id.to_any(), ContainerKind::Pane, false))
    );
    assert!(
        ef.predicted
            .contains(&p(s.id.to_any(), ContainerKind::Tab, true))
    );
    assert!(
        ef.predicted
            .contains(&p(ts, ContainerKind::Workspace, true))
    );
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::ClosePane(_))), 1);
    // The reconciler never creates anything for the retired clone again.
    fx.herdr.clear_calls();
    step(&fx).await;
    assert!(calls(&fx).is_empty(), "{:?}", calls(&fx));
}

#[tokio::test]
async fn graph_retire_of_a_clone_with_an_open_pane_closes_it() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    let pane = c
        .runtime
        .bound
        .as_ref()
        .and_then(|b| b.pane_id.clone())
        .expect("the clone is bound to a live pane");
    let live = |snap: &crate::ports::herdr::HerdrSnapshot| {
        snap.workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| &t.panes)
            .any(|p| p.id == pane)
    };
    assert!(live(&fx.herdr.snapshot().await.unwrap()));
    commit(&fx, &format!("clone retire {}", c.id));
    fx.herdr.clear_calls();
    step(&fx).await;
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::ClosePane(p) if *p == pane)),
        1,
        "{:?}",
        calls(&fx)
    );
    assert!(
        !live(&fx.herdr.snapshot().await.unwrap()),
        "the pane is gone"
    );
}

#[tokio::test]
async fn deactivated_seat_closes_its_tab() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    commit(&fx, "seat deactivate foreman");
    fx.herdr.clear_calls();
    step(&fx).await;
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::CloseTab(_))), 1);
    let ef = rows(&fx, EffectKind::CloseTab).remove(0);
    assert_eq!(ef.status, EffectStatus::Done);
    assert!(
        ef.predicted
            .iter()
            .any(|p| p.container == ContainerKind::Tab && !p.induced)
    );
    assert!(
        ef.predicted
            .iter()
            .any(|p| p.container == ContainerKind::Pane && p.induced)
    );
}

#[tokio::test]
async fn reactivated_seat_starts_agent_again() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    commit(&fx, "seat deactivate foreman");
    step(&fx).await;
    commit(&fx, "seat activate foreman");
    fx.herdr.clear_calls();
    step(&fx).await;
    step(&fx).await;
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::CreateTab(_))), 1);
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        1,
        "{:?}",
        calls(&fx)
    );
}

#[tokio::test]
async fn relaunch_hook_enqueues_start_for_unoccupied_active_clone() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    let pane = pane_of(&fx, &c);
    fx.herdr.set_agent(&pane, None);
    let authority = OpId::new();
    let ef = fx.rec.request_relaunch(&c.id, &authority).unwrap();
    let row = fx.journal.get_effect(&ef).unwrap().unwrap();
    assert_eq!(
        (row.kind.clone(), row.op.clone(), row.status),
        (
            EffectKind::RelaunchOccupant,
            authority,
            EffectStatus::Pending
        )
    );
    // Enqueueing twice is the same effect.
    assert_eq!(fx.rec.request_relaunch(&c.id, &row.op).unwrap(), ef);

    fx.herdr.clear_calls();
    step(&fx).await;
    assert_eq!(
        count_calls(
            &fx,
            |call| matches!(call, FakeCall::StartAgent(s) if s.pane == pane
                && s.kind == "claude"
                && s.env == agent_env(&c.id, true))
        ),
        1
    );
    assert_eq!(
        fx.journal.get_effect(&ef).unwrap().unwrap().status,
        EffectStatus::Done
    );
}

#[tokio::test]
async fn relaunch_refused_for_dormant_seat() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    commit(&fx, "seat deactivate foreman");
    let err = fx.rec.request_relaunch(&c.id, &OpId::new()).unwrap_err();
    assert!(
        err.to_string()
            .contains("not an active clone of an active seat"),
        "{err}"
    );
    assert!(
        fx.rec
            .request_relaunch(&CloneId::new(), &OpId::new())
            .is_err()
    );
}

#[tokio::test]
async fn relaunch_waits_grace_after_incarnation_change() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    // Herdr restarts: new incarnation, pane ids change, tokens survive.
    fx.herdr.restart(true, true);
    let snap = fx.herdr.snapshot().await.unwrap();
    let new_pane = snap
        .workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .flat_map(|t| &t.panes)
        .find(|p| {
            p.metadata
                .get("hg")
                .is_some_and(|v| v == &format!("hg={}", c.id))
        })
        .unwrap()
        .id
        .clone();
    fx.herdr.set_agent(&new_pane, None);
    let ef = fx.rec.request_relaunch(&c.id, &OpId::new()).unwrap();
    fx.herdr.clear_calls();

    let early = step(&fx).await;
    assert!(early.deferred.contains(&ef), "{early:?}");
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        0
    );
    assert_eq!(
        fx.journal.get_effect(&ef).unwrap().unwrap().attempts,
        0,
        "waiting is not an attempt"
    );
    let changed = fx
        .journal
        .meta_get("incarnation:changed_at")
        .unwrap()
        .expect("incarnation:changed_at");
    let at = chrono::DateTime::parse_from_rfc3339(&changed)
        .unwrap()
        .to_utc();
    assert_eq!(
        fx.rec.next_wake(),
        Some(at + chrono::Duration::seconds(90)),
        "wakes at the end of the grace"
    );

    fx.clock.advance(chrono::Duration::seconds(60));
    step(&fx).await;
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        0,
        "still inside the 90 s grace"
    );

    fx.clock.advance(chrono::Duration::seconds(31));
    step(&fx).await;
    assert_eq!(
        count_calls(
            &fx,
            |c| matches!(c, FakeCall::StartAgent(s) if s.pane == new_pane)
        ),
        1
    );
    assert_eq!(
        fx.journal.get_effect(&ef).unwrap().unwrap().status,
        EffectStatus::Done
    );
}

#[tokio::test]
async fn effect_identity_is_deterministic() {
    let fx = fx();
    activate(&fx, "claude");
    // A second reconciler with its own journal and herdr, over the very same committed state.
    let tmp = tempfile::tempdir().unwrap();
    let other_journal = Arc::new(Journal::open(&tmp.path().join("other.sqlite3")).unwrap());
    let other_herdr = FakeHerdr::new();
    let other = Reconciler::new(
        fx.store.clone(),
        other_journal,
        fx.w.clone(),
        other_herdr,
        fx.clock.clone(),
        Arc::new(RecordingNotifier::default()),
        ReconcilerConfig::new(fx.deps.instance.clone()),
    );
    let a = fx.rec.step_fresh().await;
    let b = other.step_fresh().await;
    let mut ids_a = a.planned.clone();
    let mut ids_b = b.planned.clone();
    ids_a.sort();
    ids_b.sort();
    assert!(!ids_a.is_empty());
    assert_eq!(ids_a, ids_b);
}

#[tokio::test]
async fn bookkeeping_binding_mutation_updates_runtime() {
    let fx = fx();
    activate(&fx, "claude");
    let c = only_clone(&fx, "foreman");
    let binding = Binding {
        token: Some(format!("hg={}", c.id)),
        workspace_id: Some(crate::model::HerdrWorkspaceId("w7".into())),
        tab_id: Some(crate::model::HerdrTabId("t7".into())),
        pane_id: Some(HerdrPaneId("p7".into())),
        terminal_id: None,
        incarnation: Default::default(),
    };
    fx.clock.advance(chrono::Duration::seconds(3));
    admit_binding(&*fx.w, &c.id.to_any(), &binding, Availability::Present).unwrap();
    fx.w.drain().unwrap();
    let after = only_clone(&fx, "foreman");
    assert_eq!(after.runtime.bound.as_ref(), Some(&binding));
    assert_eq!(after.runtime.availability, Availability::Present);
    assert_eq!(
        after.runtime.observed_at,
        Some(t0() + chrono::Duration::seconds(3))
    );
    assert_eq!(after.rev, c.rev + 1);

    let s = seat(&fx, "foreman");
    admit_runtime(&*fx.w, &s.id.to_any(), Availability::Absent, Some(true)).unwrap();
    fx.w.drain().unwrap();
    let s2 = seat(&fx, "foreman");
    assert_eq!(
        (s2.runtime.availability, s2.moved_out),
        (Availability::Absent, true)
    );
    assert_eq!(
        s2.lifecycle,
        Lifecycle::Active,
        "bookkeeping never changes lifecycle"
    );

    // Unknown objects are rejected by the writer, not invented.
    let ghost = CloneId::new();
    admit_runtime(&*fx.w, &ghost.to_any(), Availability::Absent, None).unwrap();
    fx.w.drain().unwrap();
    let rejected = fx.journal.list(&[OpState::Rejected], 10).unwrap();
    assert_eq!(rejected.len(), 1);
    assert_eq!(
        rejected[0].rejection.as_ref().unwrap().reason,
        "object_missing"
    );
}

#[tokio::test]
async fn predictions_listed_until_consumed() {
    let fx = fx();
    activate(&fx, "shell");
    step(&fx).await;
    let preds = predictions(&fx.journal);
    assert!(
        preds
            .iter()
            .any(|(_, p)| p.container == ContainerKind::Workspace && p.end == EndState::Present)
    );
    assert!(
        preds
            .iter()
            .any(|(_, p)| matches!(&p.end, EndState::Renamed { name } if name == "foreman"))
    );
    let (ef, _) = preds[0].clone();
    consume_prediction(&fx.journal, &ef);
    assert!(predictions(&fx.journal).iter().all(|(id, _)| id != &ef));
}

struct CustomSource(AnyId);
impl EffectSource for CustomSource {
    fn effects(&self, cx: &DiffCx<'_>) -> Vec<PlannedEffect> {
        let kind = EffectKind::Custom("demo.ping".into());
        let op = OpId::from_ulid(ulid::Ulid::nil());
        let id = EffectRecord::identity(&op, &self.0, &kind, 1);
        vec![PlannedEffect {
            record: EffectRecord {
                id,
                op,
                object: self.0.clone(),
                kind,
                object_rev: 1,
                fencing_rev: 1,
                status: EffectStatus::Pending,
                predicted: vec![],
                nonce_label: None,
                attempts: 0,
                last_error: None,
                updated_at: cx.now,
                sched: Default::default(),
            },
            deps: vec![],
        }]
    }
}

struct CustomExec(Mutex<u32>);
#[async_trait::async_trait]
impl EffectExecutor for CustomExec {
    fn handles(&self, kind: &EffectKind) -> bool {
        matches!(kind, EffectKind::Custom(k) if k == "demo.ping")
    }
    async fn execute(&self, _cx: &ExecCx<'_>, _e: &EffectRecord) -> ExecOutcome {
        *self.0.lock().unwrap() += 1;
        ExecOutcome::Done
    }
}

#[tokio::test]
async fn custom_family_registers_source_and_executor() {
    let fx = fx();
    commit(&fx, "teamspace create alpha");
    let exec = Arc::new(CustomExec(Mutex::new(0)));
    fx.rec
        .register_source(Arc::new(CustomSource(SeatId::new().to_any())));
    fx.rec.register_executor(exec.clone());
    let report = step(&fx).await;
    assert_eq!(*exec.0.lock().unwrap(), 1);
    assert!(
        report
            .executed
            .iter()
            .any(|(_, s)| *s == EffectStatus::Done)
    );
    step(&fx).await;
    assert_eq!(*exec.0.lock().unwrap(), 1, "a done effect is not re-run");
}

#[tokio::test]
async fn replacement_exit_followup_wakes_at_three_seconds() {
    let fx = fx_with(|cfg| {
        cfg.idle_timeout = Duration::from_secs(600);
        cfg.exit_timeout = Duration::from_secs(30);
        cfg.exit_followup = Duration::from_secs(3);
        cfg.deferred_recheck = Duration::from_secs(2);
    });
    let (s, _, pane) = occupied(&fx).await;
    fx.herdr.set_process(&pane, non_shell());
    set_model(&fx, &s, "opus-x");
    fx.herdr.clear_calls();
    step(&fx).await;
    assert_eq!(send_keys_count(&fx), 2);
    let t1 = fx.clock.now();
    assert_eq!(fx.rec.next_wake(), Some(t1 + chrono::Duration::seconds(2)));

    fx.clock.set(t1 + chrono::Duration::seconds(2));
    step(&fx).await;
    assert_eq!(send_keys_count(&fx), 2);
    assert_eq!(fx.rec.next_wake(), Some(t1 + chrono::Duration::seconds(3)));

    fx.clock.set(t1 + chrono::Duration::seconds(3));
    step(&fx).await;
    assert_eq!(
        send_keys_count(&fx),
        3,
        "the /exit fallback goes out at the follow-up deadline"
    );
    assert_eq!(fx.rec.next_wake(), Some(t1 + chrono::Duration::seconds(5)));
    assert_eq!(
        rows(&fx, EffectKind::ReplaceSession).remove(0).status,
        EffectStatus::Pending
    );
}

struct WaitSource(AnyId);
impl EffectSource for WaitSource {
    fn effects(&self, cx: &DiffCx<'_>) -> Vec<PlannedEffect> {
        let kind = EffectKind::Custom("demo.wait".into());
        let op = OpId::from_ulid(ulid::Ulid::nil());
        let id = EffectRecord::identity(&op, &self.0, &kind, 1);
        vec![PlannedEffect {
            record: EffectRecord {
                id,
                op,
                object: self.0.clone(),
                kind,
                object_rev: 1,
                fencing_rev: 1,
                status: EffectStatus::Pending,
                predicted: vec![],
                nonce_label: None,
                attempts: 0,
                last_error: None,
                updated_at: cx.now,
                sched: Default::default(),
            },
            deps: vec![],
        }]
    }
}

struct WaitExec {
    calls: Mutex<u32>,
    ready: std::sync::atomic::AtomicBool,
}
#[async_trait::async_trait]
impl EffectExecutor for WaitExec {
    fn handles(&self, kind: &EffectKind) -> bool {
        matches!(kind, EffectKind::Custom(k) if k == "demo.wait")
    }
    async fn execute(&self, _cx: &ExecCx<'_>, _e: &EffectRecord) -> ExecOutcome {
        *self.calls.lock().unwrap() += 1;
        if self.ready.load(std::sync::atomic::Ordering::SeqCst) {
            ExecOutcome::Done
        } else {
            ExecOutcome::Deferred("not yet".into())
        }
    }
}

#[tokio::test]
async fn open_ended_deferral_backs_off_to_the_cap() {
    let fx = fx();
    commit(&fx, "teamspace create alpha");
    let exec = Arc::new(WaitExec {
        calls: Mutex::new(0),
        ready: std::sync::atomic::AtomicBool::new(false),
    });
    fx.rec
        .register_source(Arc::new(WaitSource(SeatId::new().to_any())));
    fx.rec.register_executor(exec.clone());
    let mut gaps = vec![];
    for _ in 0..8 {
        step(&fx).await;
        let gap = (fx.rec.next_wake().unwrap() - fx.clock.now()).num_seconds();
        gaps.push(gap);
        fx.clock.advance(chrono::Duration::seconds(gap));
    }
    assert_eq!(gaps, [2, 4, 8, 16, 32, 60, 60, 60]);

    exec.ready.store(true, std::sync::atomic::Ordering::SeqCst);
    step(&fx).await;
    let row = rows(&fx, EffectKind::Custom("demo.wait".into())).remove(0);
    assert_eq!(row.status, EffectStatus::Done);
    assert_eq!(row.attempts, 1, "deferrals are not attempts");
    assert_eq!(fx.rec.next_wake(), None);
    assert_eq!(row.sched, Default::default());
}

/// A custom effect that is `Done` on its first run: it makes `run_pending` take another pass.
struct OnceSource(AnyId);
impl EffectSource for OnceSource {
    fn effects(&self, cx: &DiffCx<'_>) -> Vec<PlannedEffect> {
        let kind = EffectKind::Custom("demo.once".into());
        let op = OpId::from_ulid(ulid::Ulid::nil());
        let id = EffectRecord::identity(&op, &self.0, &kind, 1);
        vec![PlannedEffect {
            record: EffectRecord {
                id,
                op,
                object: self.0.clone(),
                kind,
                object_rev: 1,
                fencing_rev: 1,
                status: EffectStatus::Pending,
                predicted: vec![],
                nonce_label: None,
                attempts: 0,
                last_error: None,
                updated_at: cx.now,
                sched: Default::default(),
            },
            deps: vec![],
        }]
    }
}

struct OnceExec;
#[async_trait::async_trait]
impl EffectExecutor for OnceExec {
    fn handles(&self, kind: &EffectKind) -> bool {
        matches!(kind, EffectKind::Custom(k) if k == "demo.once")
    }
    async fn execute(&self, _cx: &ExecCx<'_>, _e: &EffectRecord) -> ExecOutcome {
        ExecOutcome::Done
    }
}

#[tokio::test]
async fn deferred_row_defers_once_per_step() {
    let fx = fx();
    commit(&fx, "teamspace create alpha");
    let exec = Arc::new(WaitExec {
        calls: Mutex::new(0),
        ready: std::sync::atomic::AtomicBool::new(false),
    });
    fx.rec
        .register_source(Arc::new(WaitSource(SeatId::new().to_any())));
    fx.rec.register_executor(exec.clone());
    fx.rec
        .register_source(Arc::new(OnceSource(SeatId::new().to_any())));
    fx.rec.register_executor(Arc::new(OnceExec));
    let report = step(&fx).await;
    assert!(
        report
            .executed
            .iter()
            .any(|(id, st)| *st == EffectStatus::Done
                && rows(&fx, EffectKind::Custom("demo.once".into()))[0].id == *id),
        "the second row must finish so that run_pending makes another pass: {report:?}"
    );
    assert_eq!(
        *exec.calls.lock().unwrap(),
        1,
        "a deferred row is not executed again in the same step"
    );
    let row = rows(&fx, EffectKind::Custom("demo.wait".into())).remove(0);
    assert_eq!(row.sched.defer_n, 1);
    assert!(report.deferred.contains(&row.id), "{report:?}");
}

#[tokio::test]
async fn legacy_meta_scheduling_is_folded_into_the_row() {
    let fx = fx();
    let dep = EffectId::new();
    let object = SeatId::new().to_any();
    let kind = EffectKind::Custom("demo.legacy".into());
    let op = OpId::from_ulid(ulid::Ulid::nil());
    let row = EffectRecord {
        id: EffectRecord::identity(&op, &object, &kind, 1),
        op,
        object,
        kind,
        object_rev: 1,
        fencing_rev: 1,
        status: EffectStatus::Pending,
        predicted: vec![],
        nonce_label: None,
        attempts: 0,
        last_error: None,
        updated_at: t0(),
        sched: Default::default(),
    };
    fx.journal.upsert_effect(&row).unwrap();
    let retry = t0() + ms(7000);
    let wake = t0() + ms(9000);
    fx.journal
        .meta_set(
            &format!("deps:{}", row.id),
            &serde_json::to_string(&vec![dep.clone()]).unwrap(),
        )
        .unwrap();
    fx.journal
        .meta_set(&format!("retry_at:{}", row.id), &retry.to_rfc3339())
        .unwrap();
    fx.journal
        .meta_set(&format!("wake_at:{}", row.id), &wake.to_rfc3339())
        .unwrap();
    fx.journal
        .meta_set(&format!("defer_n:{}", row.id), "3")
        .unwrap();

    let cfg = ReconcilerConfig::new(fx.deps.instance.clone());
    let _rec = Reconciler::new(
        fx.store.clone(),
        fx.journal.clone(),
        fx.w.clone(),
        fx.herdr.clone(),
        fx.clock.clone(),
        fx.notes.clone(),
        cfg,
    );

    let got = fx.journal.get_effect(&row.id).unwrap().unwrap();
    assert_eq!(got.sched.deps, vec![dep]);
    assert_eq!(got.sched.retry_at, Some(retry));
    assert_eq!(got.sched.wake_at, Some(wake));
    assert_eq!(got.sched.defer_n, 3);
    for key in ["deps", "retry_at", "wake_at", "defer_n"] {
        assert_eq!(
            fx.journal.meta_get(&format!("{key}:{}", row.id)).unwrap(),
            None,
            "{key} meta left behind"
        );
    }
}

/// The agent a start left on `c`'s pane, if any.
async fn agent_on_pane(fx: &Fx, pane: &HerdrPaneId) -> bool {
    let snap = fx.herdr.snapshot().await.unwrap();
    snap.workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .flat_map(|t| &t.panes)
        .any(|p| p.id == *pane && p.agent.is_some())
}

#[tokio::test]
async fn dispatched_row_is_recovered_as_unknown() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next("agent.start", Fault::Unavailable);
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    let pane = pane_of(&fx, &c);
    let mut row = rows(&fx, EffectKind::StartAgent).remove(0);
    assert_eq!(row.status, EffectStatus::Pending);
    assert!(
        row.sched.retry_at.is_some(),
        "the failed start backs off: {row:?}"
    );
    // The row as a crash right after the Herdr call would have left it.
    row.sched.dispatched = Some(Dispatch {
        attempt: 2,
        at: fx.clock.now(),
    });
    row.sched.retry_at = None;
    fx.journal.upsert_effect(&row).unwrap();
    fx.herdr.set_agent(&pane, agent(AgentStatus::Idle));
    fx.herdr.clear_calls();

    step(&fx).await;
    let done = fx.journal.get_effect(&row.id).unwrap().unwrap();
    assert_eq!(done.status, EffectStatus::Done, "{done:?}");
    assert_eq!(done.sched.dispatched, None);
    assert!(
        start_calls(&fx).is_empty(),
        "the lost start was adopted, not repeated: {:?}",
        calls(&fx)
    );
    assert!(
        fx.journal
            .meta_get(&planner::launched_key(&c.id))
            .unwrap()
            .is_some(),
        "the launch is recorded"
    );
    assert!(
        fx.notes.messages().is_empty(),
        "no needs-revision for an adopted start: {:?}",
        fx.notes.messages()
    );
}

#[tokio::test]
async fn cancelled_start_agent_is_recovered_as_unknown() {
    let fx = fx();
    activate(&fx, "claude");
    reserve_pending(&fx);
    fx.herdr.fail_next("agent.start", Fault::Hang);
    // The daemon's first-pass timeout cancels the step the same way.
    assert!(
        tokio::time::timeout(Duration::from_millis(300), fx.rec.step_fresh())
            .await
            .is_err()
    );
    fx.w.drain().unwrap();
    let row = rows(&fx, EffectKind::StartAgent).remove(0);
    assert!(
        matches!(row.status, EffectStatus::Pending | EffectStatus::Unknown),
        "{row:?}"
    );
    assert!(
        row.sched.dispatched.is_some(),
        "the cancelled call left its write-ahead marker: {row:?}"
    );
    let pane = pane_of(&fx, &only_clone(&fx, "foreman"));
    assert!(
        agent_on_pane(&fx, &pane).await,
        "the hung call did reach Herdr"
    );

    step(&fx).await;
    let done = fx.journal.get_effect(&row.id).unwrap().unwrap();
    assert_eq!(done.status, EffectStatus::Done, "{done:?}");
    assert_eq!(
        start_calls(&fx).len(),
        1,
        "exactly one start in total: {:?}",
        calls(&fx)
    );
}

#[tokio::test]
async fn cancelled_replacement_start_is_recovered() {
    let fx = fx();
    let (s, c, pane) = occupied(&fx).await;
    fx.herdr.set_process(&pane, non_shell());
    set_model(&fx, &s, "opus-x");
    step(&fx).await;
    let ef = rows(&fx, EffectKind::ReplaceSession).remove(0);
    assert_eq!(ef.status, EffectStatus::Pending);
    // The old occupant exits and the shell shows; the next step starts the new agent, but is cancelled in the call.
    fx.herdr.set_agent(&pane, None);
    admit_bookkeeping(
        &fx,
        json!({"sub": "test_end_occupant", "clone": c.id, "native": "abc"}),
    );
    fx.herdr.set_process(&pane, shell());
    fx.herdr.clear_calls();
    fx.herdr.fail_next("agent.start", Fault::Hang);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), fx.rec.step_fresh())
            .await
            .is_err()
    );
    fx.w.drain().unwrap();
    assert_eq!(start_calls(&fx).len(), 1);
    let phase: super::session::ReplacePhase = serde_json::from_str(
        &fx.journal
            .meta_get(&format!("replace:{}", ef.id))
            .unwrap()
            .expect("phase saved"),
    )
    .unwrap();
    assert!(
        matches!(phase, super::session::ReplacePhase::Starting { .. }),
        "{phase:?}"
    );

    step(&fx).await;
    let done = fx.journal.get_effect(&ef.id).unwrap().unwrap();
    assert_eq!(done.status, EffectStatus::Done, "{done:?}");
    assert_eq!(
        start_calls(&fx).len(),
        1,
        "no second start: {:?}",
        calls(&fx)
    );
    assert_eq!(
        fx.journal.meta_get(&format!("replace:{}", ef.id)).unwrap(),
        None,
        "the phase is cleared"
    );
}

#[tokio::test]
async fn replacement_without_starting_phase_does_not_adopt_old_agent() {
    let fx = fx();
    let (s, _, pane) = occupied(&fx).await;
    fx.herdr.set_agent(&pane, agent(AgentStatus::Working));
    set_model(&fx, &s, "opus-x");
    step(&fx).await;
    let mut ef = rows(&fx, EffectKind::ReplaceSession).remove(0);
    // An Unknown row with no phase saved: no start was ever dispatched, so the agent is still the old occupant.
    fx.journal
        .meta_delete(&format!("replace:{}", ef.id))
        .unwrap();
    ef.status = EffectStatus::Unknown;
    ef.sched = Default::default();
    fx.journal.upsert_effect(&ef).unwrap();
    fx.herdr.set_agent(&pane, agent(AgentStatus::Idle));
    fx.herdr.set_process(&pane, non_shell());
    fx.herdr.clear_calls();

    step(&fx).await;
    assert_eq!(
        send_keys_count(&fx),
        2,
        "the exit sequence goes to the old agent: {:?}",
        calls(&fx)
    );
    assert_ne!(
        fx.journal.get_effect(&ef.id).unwrap().unwrap().status,
        EffectStatus::Done
    );
    assert!(start_calls(&fx).is_empty());
}

#[tokio::test]
async fn multiple_clones_split_into_one_tab() {
    let fx = fx();
    activate(&fx, "shell");
    commit(&fx, "clone add foreman --name second");
    step(&fx).await;
    let s = seat(&fx, "foreman");
    let cs = clones_of(&fx, &s.id);
    assert_eq!(cs.len(), 2);
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::CreateTab(_))), 1);
    assert_eq!(count_calls(&fx, |c| matches!(c, FakeCall::SplitPane(_))), 1);
    let panes: Vec<_> = cs.iter().map(|c| pane_of(&fx, c)).collect();
    assert_ne!(panes[0], panes[1]);
    let snap = fx.herdr.snapshot().await.unwrap();
    let tab = snap
        .workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .find(|t| t.label == "foreman")
        .unwrap();
    assert_eq!(tab.panes.len(), 2);
}

#[tokio::test]
async fn adopted_pane_of_retired_clone_is_not_closed() {
    use super::planner::{LiveRef, live_ref, set_live_ref};
    let fx = fx();
    activate(&fx, "shell");
    step(&fx).await;
    let a = only_clone(&fx, "foreman");
    let pa = pane_of(&fx, &a);
    commit(&fx, "clone add foreman --name second");
    let s = seat(&fx, "foreman");
    let b = clones_of(&fx, &s.id)
        .into_iter()
        .find(|c| c.id != a.id)
        .unwrap();
    commit(&fx, &format!("clone retire {}", a.id));

    let snap = fx.herdr.snapshot().await.unwrap();
    let (ws, tab, pane) = snap
        .workspaces
        .iter()
        .flat_map(|w| w.tabs.iter().map(move |t| (w, t)))
        .flat_map(|(w, t)| t.panes.iter().map(move |p| (w, t, p)))
        .find(|(_, _, p)| p.id == pa)
        .unwrap();
    // The undo's adoption: B's committed binding names PA, which still carries hg=<A>, and the journal still
    // holds the live ref the original create of A left behind.
    set_live_ref(
        &fx.journal,
        &a.id.to_any(),
        &LiveRef {
            workspace: Some(ws.id.clone()),
            tab: Some(tab.id.clone()),
            pane: Some(pa.clone()),
            incarnation: snap.incarnation.clone(),
        },
    );
    let binding = Binding {
        token: None,
        workspace_id: Some(ws.id.clone()),
        tab_id: Some(tab.id.clone()),
        pane_id: Some(pa.clone()),
        terminal_id: pane.terminal_id.clone(),
        incarnation: snap.incarnation.clone(),
    };
    admit_binding(&*fx.w, &b.id.to_any(), &binding, Availability::Present).unwrap();
    fx.w.drain().unwrap();

    fx.herdr.clear_calls();
    step(&fx).await;
    step(&fx).await;
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::ClosePane(_))),
        0,
        "{:?}",
        calls(&fx)
    );
    assert_eq!(
        count_calls(&fx, |c| matches!(
            c,
            FakeCall::SplitPane(_) | FakeCall::CreateTab(_)
        )),
        0,
        "{:?}",
        calls(&fx)
    );
    let snap = fx.herdr.snapshot().await.unwrap();
    let live = snap
        .workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .flat_map(|t| &t.panes)
        .find(|p| p.id == pa)
        .expect("PA survives");
    assert_eq!(live.metadata.get("hg"), Some(&format!("hg={}", b.id)));
    assert_eq!(live_ref(&fx.journal, &a.id.to_any()), None);
}

// ---- durable attention notices (hg-zmi.63) ----------------------------------------------------------

fn notices_in(fx: &Fx, state: &str) -> usize {
    fx.journal
        .notice_counts()
        .unwrap()
        .get(state)
        .copied()
        .unwrap_or(0) as usize
}

#[tokio::test]
async fn needs_revision_notice_survives_threads_down() {
    let fx = fx();
    let threads = Arc::new(crate::threads::fake::FakeThreads::new());
    threads.add_thread("t-foreman", "foreman");
    let rec = Reconciler::new(
        fx.store.clone(),
        fx.journal.clone(),
        fx.w.clone(),
        fx.herdr.clone(),
        fx.clock.clone(),
        Arc::new(ThreadsNotifier {
            threads: threads.clone(),
            journal: fx.journal.clone(),
            store: fx.store.clone(),
        }),
        ReconcilerConfig::new(fx.deps.instance.clone()),
    );
    let step2 = || async {
        reserve_pending(&fx);
        let r = rec.step_fresh().await;
        fx.w.drain().unwrap();
        r
    };
    activate(&fx, "claude");
    let foreman = seat(&fx, "foreman");
    admit_bookkeeping(
        &fx,
        json!({"sub": "test_set_thread", "seat": foreman.id, "thread": "t-foreman"}),
    );
    fx.herdr.fail_next("agent.start", Fault::Unavailable);
    step2().await;
    let ef = rows(&fx, EffectKind::StartAgent).remove(0);
    let requester = crate::model::change::Requester {
        seat: Some(foreman.id.clone()),
        ..Default::default()
    };
    fx.journal
        .set_requester(&ef.op, &requester, fx.clock.now())
        .unwrap();

    threads.disconnect();
    let pane = pane_of(&fx, &only_clone(&fx, "foreman"));
    fx.herdr.set_process(&pane, non_shell());
    fx.clock.advance(chrono::Duration::seconds(5));
    step2().await;
    let ef = rows(&fx, EffectKind::StartAgent).remove(0);
    assert_eq!(ef.status, EffectStatus::NeedsRevision);
    let due = fx
        .journal
        .due_notices(fx.clock.now() + chrono::Duration::hours(1))
        .unwrap();
    assert_eq!(due.len(), 1, "{due:?}");
    assert_eq!(due[0].effect, ef.id);
    assert!(
        due[0].attempts >= 1 && due[0].last_error.is_some(),
        "{:?}",
        due[0]
    );
    assert!(
        threads.notifications().is_empty(),
        "nothing reached threads while it was down"
    );
    assert!(
        rec.next_wake().is_some(),
        "the loop wakes for the notice retry"
    );

    threads.reconnect();
    fx.clock.advance(chrono::Duration::minutes(10));
    step2().await;
    let sent = threads.notifications();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].thread, ThreadRef("t-foreman".into()));
    assert!(
        sent[0].body.contains("needs revision") && sent[0].body.contains("not the shell"),
        "{}",
        sent[0].body
    );
    assert_eq!(notices_in(&fx, "delivered"), 1);
    assert_eq!(notices_in(&fx, "pending"), 0);

    fx.clock.advance(chrono::Duration::minutes(10));
    step2().await;
    assert_eq!(threads.notifications().len(), 1, "delivered exactly once");
}

#[tokio::test]
async fn seatless_attention_notice_waits_for_affected_seat_channel() {
    let fx = fx();
    let threads = Arc::new(crate::threads::fake::FakeThreads::new());
    threads.add_thread("t-foreman", "foreman");
    let rec = Reconciler::new(
        fx.store.clone(),
        fx.journal.clone(),
        fx.w.clone(),
        fx.herdr.clone(),
        fx.clock.clone(),
        Arc::new(ThreadsNotifier {
            threads: threads.clone(),
            journal: fx.journal.clone(),
            store: fx.store.clone(),
        }),
        ReconcilerConfig::new(fx.deps.instance.clone()),
    );
    activate(&fx, "claude");
    let foreman = seat(&fx, "foreman");
    fx.herdr.fail_next(
        "agent.start",
        Fault::StartOutcome(StartOutcome::BlockedNeedsHuman),
    );
    reserve_pending(&fx);
    rec.step_fresh().await;
    fx.w.drain().unwrap();
    assert_eq!(
        notices_in(&fx, "pending"),
        1,
        "no channel yet: do not drop the notice"
    );
    assert_eq!(notices_in(&fx, "logged"), 0);
    assert!(threads.notifications().is_empty());
    assert!(rec.next_wake().is_some());

    admit_bookkeeping(
        &fx,
        json!({"sub": "test_set_thread", "seat": foreman.id, "thread": "t-foreman"}),
    );
    fx.clock.advance(chrono::Duration::minutes(10));
    rec.deliver_notices().await;
    assert_eq!(notices_in(&fx, "pending"), 0);
    assert_eq!(notices_in(&fx, "delivered"), 1);
    let sent = threads.notifications();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].thread, ThreadRef("t-foreman".into()));
    rec.deliver_notices().await;
    assert_eq!(threads.notifications().len(), 1);
}

#[tokio::test]
async fn blocked_needs_human_is_noticed() {
    let fx = fx();
    activate(&fx, "claude");
    fx.herdr.fail_next(
        "agent.start",
        Fault::StartOutcome(StartOutcome::BlockedNeedsHuman),
    );
    step(&fx).await;
    let ef = rows(&fx, EffectKind::StartAgent).remove(0);
    assert_eq!(ef.status, EffectStatus::BlockedNeedsHuman);
    let key = notice_key(
        &ef.op,
        &format!(
            "agent on {} is waiting for a human (trust or auth dialog)",
            ef.object
        ),
    );
    let n = fx
        .journal
        .get_notice(&key.0)
        .unwrap()
        .expect("a notice was journaled with the status");
    assert_eq!(n.effect, ef.id);
    assert_eq!(
        n.state, "delivered",
        "the sweep at the end of the step delivered it"
    );
    assert_eq!(fx.notes.messages(), vec![n.text.clone()]);
    step(&fx).await;
    assert_eq!(fx.notes.messages().len(), 1, "not delivered again");
}

struct FailSource(AnyId);
impl EffectSource for FailSource {
    fn effects(&self, cx: &DiffCx<'_>) -> Vec<PlannedEffect> {
        let kind = EffectKind::Custom("demo.fail".into());
        let op = OpId::from_ulid(ulid::Ulid::nil());
        let id = EffectRecord::identity(&op, &self.0, &kind, 1);
        vec![PlannedEffect {
            record: EffectRecord {
                id,
                op,
                object: self.0.clone(),
                kind,
                object_rev: 1,
                fencing_rev: 1,
                status: EffectStatus::Pending,
                predicted: vec![],
                nonce_label: None,
                attempts: 0,
                last_error: None,
                updated_at: cx.now,
                sched: Default::default(),
            },
            deps: vec![],
        }]
    }
}

struct FailExec;
#[async_trait::async_trait]
impl EffectExecutor for FailExec {
    fn handles(&self, kind: &EffectKind) -> bool {
        matches!(kind, EffectKind::Custom(k) if k == "demo.fail")
    }
    async fn execute(&self, _cx: &ExecCx<'_>, _e: &EffectRecord) -> ExecOutcome {
        ExecOutcome::Failed("boom".into())
    }
}

#[tokio::test]
async fn failed_effect_is_noticed_and_counted() {
    let fx = fx();
    commit(&fx, "teamspace create alpha");
    fx.rec
        .register_source(Arc::new(FailSource(SeatId::new().to_any())));
    fx.rec.register_executor(Arc::new(FailExec));
    step(&fx).await;
    let ef = rows(&fx, EffectKind::Custom("demo.fail".into())).remove(0);
    assert_eq!(
        (ef.status, ef.last_error.as_deref()),
        (EffectStatus::Failed, Some("boom"))
    );
    let msgs = fx.notes.messages();
    assert_eq!(msgs.len(), 1, "{msgs:?}");
    assert!(msgs[0].contains("failed: boom"), "{msgs:?}");
    assert_eq!(notices_in(&fx, "delivered"), 1);
    let status = crate::daemon::compose::reconciler_status(&fx.journal);
    assert_eq!(status["failed_effects"], 1);
    assert_eq!(status["attention"][0]["last_error"], "boom");
}

#[tokio::test]
async fn notice_is_voided_when_the_effect_leaves_the_attention_status() {
    let fx = fx();
    let op = OpId::new();
    let object = SeatId::new().to_any();
    let kind = EffectKind::CreateTab;
    let mut row = EffectRecord {
        id: EffectRecord::identity(&op, &object, &kind, 1),
        op: op.clone(),
        object,
        kind,
        object_rev: 1,
        fencing_rev: 1,
        status: EffectStatus::NeedsRevision,
        predicted: vec![],
        nonce_label: None,
        attempts: 1,
        last_error: Some("x".into()),
        updated_at: fx.clock.now(),
        sched: Default::default(),
    };
    let n = Notice {
        key: "k".into(),
        effect: row.id.clone(),
        op,
        severity: Severity::Warn,
        text: "t".into(),
        state: "pending".into(),
        attempts: 0,
        last_error: None,
        next_at: None,
    };
    fx.journal.upsert_effect_with_notice(&row, &n).unwrap();
    row.status = EffectStatus::Done;
    fx.journal.upsert_effect(&row).unwrap();
    fx.rec.deliver_notices().await;
    assert_eq!(fx.journal.get_notice("k").unwrap().unwrap().state, "void");
    assert!(fx.notes.messages().is_empty());
}

// -------------------------------------------------------------------------------------------------
// resume driver (hg-66u.30): the restart and restore triggers
// -------------------------------------------------------------------------------------------------

use crate::model::clone::{SeatFact, SeatFactState, SeatIntent};
use crate::threads::assignment::{SeatTransition, admit_threads_seat};

fn seat_state(fx: &Fx, c: &CloneId, patch: serde_json::Value) {
    let mut args = patch;
    args["sub"] = json!("test_seat_state");
    args["clone"] = json!(c);
    admit_bookkeeping(fx, args);
}

fn fact(seat: &str, state: SeatFactState, read_at: Timestamp) -> serde_json::Value {
    serde_json::to_value(SeatFact {
        seat: seat.into(),
        state,
        read_at,
    })
    .unwrap()
}

fn restore_intent(
    seat: &str,
    epoch: &OpId,
    threads_done: bool,
    launched: bool,
) -> serde_json::Value {
    serde_json::to_value(SeatIntent::Restore {
        seat: seat.into(),
        epoch: epoch.clone(),
        threads_done,
        launched: launched.then(restore_launched_at),
        last_refusal: None,
    })
    .unwrap()
}

/// The intent with a recorded launch mark replaced by `restore_launched_at()` (the mark time is the clock's).
fn marked_normalized(intent: &Option<SeatIntent>) -> Option<SeatIntent> {
    let mut i = intent.clone();
    if let Some(SeatIntent::Restore { launched, .. }) = &mut i {
        assert!(launched.is_some(), "expected a launch mark: {i:?}");
        *launched = Some(restore_launched_at());
    }
    i
}

/// What `restore_intent(.., true)` records as the launch time: before any incarnation change a test makes.
fn restore_launched_at() -> Timestamp {
    chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap()
}

fn end_session(fx: &Fx, c: &CloneRecord, native: &str, harness: &str) {
    admit_bookkeeping(
        fx,
        json!({"sub": "test_set_occupant", "clone": c.id, "native": native, "harness": harness}),
    );
    admit_bookkeeping(
        fx,
        json!({"sub": "test_end_occupant", "clone": c.id, "native": native}),
    );
}

fn the_clone(fx: &Fx, id: &CloneId) -> CloneRecord {
    layout::all_clones(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, c)| c)
        .find(|c| &c.id == id)
        .unwrap()
}

/// A launched claude clone whose first session `abc` has ended and whose agent is gone from its pane.
async fn ended_clone(fx: &Fx) -> (CloneRecord, HerdrPaneId) {
    activate(fx, "claude");
    step(fx).await;
    let c = only_clone(fx, "foreman");
    end_session(fx, &c, "abc", "claude");
    let pane = pane_of(fx, &c);
    fx.herdr.set_agent(&pane, None);
    (only_clone(fx, "foreman"), pane)
}

/// The pane carrying `clone`'s token in the live snapshot.
async fn token_pane(fx: &Fx, clone: &CloneId) -> HerdrPaneId {
    let snap = fx.herdr.snapshot().await.unwrap();
    snap.workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .flat_map(|t| &t.panes)
        .find(|p| {
            p.metadata
                .get("hg")
                .is_some_and(|v| v == &format!("hg={clone}"))
        })
        .expect("token-stamped pane")
        .id
        .clone()
}

/// A cold Herdr restart seen by the reconciler (so `incarnation:changed_at` is recorded), pane ids renumbered
/// and every agent gone. Returns the clone's pane in the new incarnation.
async fn cold_restart(fx: &Fx, c: &CloneId) -> HerdrPaneId {
    fx.herdr.restart(true, true);
    step(fx).await;
    let pane = token_pane(fx, c).await;
    fx.herdr.set_agent(&pane, None);
    fx.herdr.clear_calls();
    pane
}

/// Herdr kept the pane id across the restart: the binding (old incarnation) names the pane that exists now.
/// SeatObservation (which these reconciler-only tests do not run) has marked the clone Unknown: its seat does
/// not resolve, so the old binding is held but locates nothing.
fn keep_pane_id(fx: &Fx, c: &CloneId, pane: &HerdrPaneId) {
    seat_state(fx, c, json!({ "bound_pane": pane.0, "unknown": true }));
}

fn unresolved(seat: &str, at: Timestamp) -> serde_json::Value {
    fact(seat, SeatFactState::Unresolved, at)
}

fn relaunch_rows(fx: &Fx) -> usize {
    rows(fx, EffectKind::RelaunchOccupant).len()
}

#[tokio::test]
async fn restart_resumes_each_clone_with_a_session_after_grace() {
    let fx = fx();
    activate(&fx, "claude");
    commit(&fx, "clone add foreman --name second");
    step(&fx).await;
    let seat_id = seat(&fx, "foreman").id;
    let clones = clones_of(&fx, &seat_id);
    assert_eq!(clones.len(), 2);
    for (c, native) in clones.iter().zip(["abc", "def"]) {
        end_session(&fx, c, native, "claude");
    }
    fx.herdr.restart(true, true);
    step(&fx).await;
    fx.herdr.clear_calls();
    let mut expect = Vec::new();
    for (c, native) in clones.iter().zip(["abc", "def"]) {
        let pane = token_pane(&fx, &c.id).await;
        fx.herdr.set_agent(&pane, None);
        keep_pane_id(&fx, &c.id, &pane);
        seat_state(
            &fx,
            &c.id,
            json!({ "threads_seat": format!("seat-{native}"), "fact": unresolved(&format!("seat-{native}"), fx.clock.now()) }),
        );
        expect.push((pane, native, c.id.clone()));
    }
    let early = step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 2, "{early:?}");
    assert!(start_calls(&fx).is_empty(), "inside the 90 s grace");
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 2, "{starts:?}");
    for (pane, native, id) in &expect {
        let s = starts
            .iter()
            .find(|s| &s.pane == pane)
            .expect("one start per pane");
        assert_eq!(s.args, ["--resume", native], "{id}");
        assert_eq!(s.env, agent_env(id, true));
    }
    fx.herdr.clear_calls();
    fx.clock.advance(chrono::Duration::seconds(300));
    step(&fx).await;
    assert!(start_calls(&fx).is_empty(), "one resume per restart");
}

#[tokio::test]
async fn no_resume_when_the_pane_has_an_agent() {
    let fx = fx();
    let (c, _) = ended_clone(&fx).await;
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    fx.herdr.set_agent(&pane, agent(AgentStatus::Idle));
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 0);
    assert!(start_calls(&fx).is_empty());
}

#[tokio::test]
async fn no_resume_without_a_resumable_session() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    // The only session is still open (no ended session to resume), and then another harness's ended one.
    set_occupant(&fx, &c, "abc");
    admit_bookkeeping(
        &fx,
        json!({"sub": "test_set_occupant", "clone": c.id, "native": "cx", "harness": "codex"}),
    );
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 0);
    assert!(start_calls(&fx).is_empty());
}

#[tokio::test]
async fn no_resume_while_threads_has_not_answered_since_the_restart() {
    let fx = fx();
    let (c, _) = ended_clone(&fx).await;
    let before = fx.clock.now() - chrono::Duration::seconds(30);
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", before) }),
    );
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 0, "the fact predates the restart");
    assert!(start_calls(&fx).is_empty());
    // Threads answers after the restart: now the clone is resumed.
    seat_state(
        &fx,
        &c.id,
        json!({ "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    step(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1);
}

#[tokio::test]
async fn agent_exit_without_restart_launches_nothing() {
    let fx = fx();
    let (c, pane) = ended_clone(&fx).await;
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": fact("seat-1", SeatFactState::Resolved { pane: pane.clone() }, fx.clock.now()) }),
    );
    fx.herdr.clear_calls();
    fx.clock.advance(chrono::Duration::seconds(600));
    step(&fx).await;
    assert!(start_calls(&fx).is_empty(), "the seat stays Resolved");
    // Even an Unresolved read launches nothing while no incarnation change was ever seen.
    seat_state(
        &fx,
        &c.id,
        json!({ "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 0);
    assert!(start_calls(&fx).is_empty());
}

#[tokio::test]
async fn missing_last_pane_launches_nothing_and_is_named_in_status() {
    let fx = fx();
    let (c, old_pane) = ended_clone(&fx).await;
    let new_pane = cold_restart(&fx, &c.id).await;
    assert_ne!(old_pane, new_pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 0);
    assert!(start_calls(&fx).is_empty());
    let st = crate::daemon::clone_status::clone_status_with_journal(&view(&fx), &fx.journal);
    let blocked = st["resume_blocked"].as_array().unwrap();
    assert_eq!(blocked.len(), 1, "{st}");
    assert_eq!(blocked[0]["clone"], c.id.to_string());
    assert_eq!(blocked[0]["pane"], old_pane.0);
    assert!(
        blocked[0]["remedy"]
            .as_str()
            .unwrap()
            .contains("retire the clone")
    );
    // Once the pane exists again the entry goes away.
    keep_pane_id(&fx, &c.id, &new_pane);
    step(&fx).await;
    let st = crate::daemon::clone_status::clone_status_with_journal(&view(&fx), &fx.journal);
    assert!(st["resume_blocked"].as_array().unwrap().is_empty(), "{st}");
}

#[test]
fn meta_change_writes_only_on_change() {
    use planner::{MetaChange, meta_change};
    assert_eq!(meta_change(None, None), MetaChange::Keep);
    assert_eq!(meta_change(None, Some("v")), MetaChange::Set);
    assert_eq!(meta_change(Some("v"), Some("v")), MetaChange::Keep);
    assert_eq!(meta_change(Some("v"), Some("w")), MetaChange::Set);
    assert_eq!(meta_change(Some("v"), None), MetaChange::Delete);
}

#[tokio::test]
async fn resume_blocked_meta_is_stable_across_passes() {
    let fx = fx();
    let (c, old_pane) = ended_clone(&fx).await;
    let new_pane = cold_restart(&fx, &c.id).await;
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()), "unknown": true }),
    );
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    let key = planner::resume_blocked_key(&c.id);
    let first = fx
        .journal
        .meta_get(&key)
        .unwrap()
        .expect("blocked meta set");
    let st_first = crate::daemon::clone_status::clone_status_with_journal(&view(&fx), &fx.journal);
    for _ in 0..3 {
        step(&fx).await;
        assert_eq!(
            fx.journal.meta_get(&key).unwrap().as_deref(),
            Some(first.as_str())
        );
    }
    let st = crate::daemon::clone_status::clone_status_with_journal(&view(&fx), &fx.journal);
    assert_eq!(st["resume_blocked"], st_first["resume_blocked"]);
    assert_eq!(st["resume_blocked"][0]["pane"], old_pane.0);
    keep_pane_id(&fx, &c.id, &new_pane);
    step(&fx).await;
    assert_eq!(fx.journal.meta_get(&key).unwrap(), None);
}

#[tokio::test]
async fn relaunch_in_another_harness_resumes_the_new_session() {
    let fx = fx();
    activate(&fx, "codex");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    // The clone ran claude first; a relaunch on the same pane put codex there, which ended later.
    end_session(&fx, &c, "old-claude", "claude");
    fx.clock.advance(chrono::Duration::seconds(10));
    end_session(&fx, &c, "new-codex", "codex");
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{starts:?}");
    assert_eq!(starts[0].kind, "codex");
    assert!(
        starts[0].args.contains(&"new-codex".to_string()),
        "{:?}",
        starts[0].args
    );
    assert!(!starts[0].args.contains(&"old-claude".to_string()));
}

#[tokio::test]
async fn auto_resumed_agent_during_grace_gets_no_launch() {
    let fx = fx();
    let (c, _) = ended_clone(&fx).await;
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 1, "planned, waiting out the grace");
    // Herdr auto-resumes the agent; it reattaches seat-1 by the same-native-session claim.
    fx.herdr.set_agent(&pane, agent(AgentStatus::Idle));
    seat_state(
        &fx,
        &c.id,
        json!({ "fact": fact("seat-1", SeatFactState::Resolved { pane: pane.clone() }, fx.clock.now()) }),
    );
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert_ne!(
        rows(&fx, EffectKind::RelaunchOccupant)[0].status,
        EffectStatus::Done
    );
}

/// A restored clone: ended session, acknowledged Restore of `epoch`, bare reopened pane, no restart seen.
async fn restored_clone(fx: &Fx, epoch: &OpId) -> (CloneRecord, HerdrPaneId) {
    let (c, pane) = ended_clone(fx).await;
    seat_state(
        fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "intent": restore_intent("seat-1", epoch, true, false),
                "fact": fact("seat-1", SeatFactState::Resolved { pane: pane.clone() }, fx.clock.now()) }),
    );
    fx.herdr.clear_calls();
    (c, pane)
}

#[tokio::test]
async fn restore_trigger_launches_once_without_grace() {
    let fx = fx();
    let epoch = OpId::new();
    let (c, _) = restored_clone(&fx, &epoch).await;
    // A restart is on record and its grace still running: the restore launch does not wait.
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    step(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    assert_eq!(starts[0].env, agent_env(&c.id, true));
    assert_eq!(
        marked_normalized(&the_clone(&fx, &c.id).seat_intent),
        serde_json::from_value(restore_intent("seat-1", &epoch, true, true)).unwrap(),
        "launched is marked before the dispatch"
    );
    assert_eq!(relaunch_rows(&fx), 0);
    fx.herdr.clear_calls();
    fx.clock.advance(chrono::Duration::seconds(300));
    step(&fx).await;
    assert!(start_calls(&fx).is_empty(), "exactly one launch");
}

#[tokio::test]
async fn cold_restart_after_restore_launch_relaunches_once_after_grace() {
    let fx = fx();
    let epoch = OpId::new();
    let (c, _) = restored_clone(&fx, &epoch).await;
    step(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "the restore launch");
    let marked = match the_clone(&fx, &c.id).seat_intent {
        Some(SeatIntent::Restore {
            launched: Some(t), ..
        }) => t,
        other => panic!("expected a launch mark, got {other:?}"),
    };
    // The daemon and Herdr restart before the agent reattaches: the restore launch is lost with the incarnation.
    fx.clock.advance(chrono::Duration::seconds(30));
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    let early = step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 1, "{early:?}");
    assert!(start_calls(&fx).is_empty(), "inside the 90 s grace");
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    assert_eq!(
        the_clone(&fx, &c.id).seat_intent.map(|i| match i {
            SeatIntent::Restore { launched, .. } => launched,
            other => panic!("{other:?}"),
        }),
        Some(Some(marked)),
        "the relaunch does not touch the launch mark"
    );
    fx.herdr.clear_calls();
    fx.clock.advance(chrono::Duration::seconds(300));
    step(&fx).await;
    assert!(start_calls(&fx).is_empty(), "one relaunch per incarnation");
    assert_eq!(relaunch_rows(&fx), 1);
    // The agent reattached: the intent clears.
    admit_threads_seat(
        &*fx.w,
        &c.id,
        &SeatTransition::ClearOnReattach {
            epoch: epoch.clone(),
        },
    )
    .unwrap();
    fx.w.drain().unwrap();
    assert_eq!(the_clone(&fx, &c.id).seat_intent, None);
}

#[tokio::test]
async fn ordinary_start_rule_skips_a_pending_restore() {
    let fx = fx();
    let epoch = OpId::new();
    let (c, _) = restored_clone(&fx, &epoch).await;
    // A fresh pane: no launch on record, so the ordinary rule would start the clone.
    fx.journal
        .meta_delete(&planner::launched_key(&c.id))
        .unwrap();
    seat_state(
        &fx,
        &c.id,
        json!({ "intent": restore_intent("seat-1", &epoch, false, false) }),
    );
    step(&fx).await;
    assert!(
        start_calls(&fx).is_empty(),
        "Restore not acknowledged by threads yet"
    );
    seat_state(
        &fx,
        &c.id,
        json!({ "intent": restore_intent("seat-1", &epoch, true, true) }),
    );
    step(&fx).await;
    assert!(
        start_calls(&fx).is_empty(),
        "already launched in this epoch"
    );
    // The agent reattached: the intent clears and the ordinary rule covers the clone again.
    admit_threads_seat(
        &*fx.w,
        &c.id,
        &SeatTransition::ClearOnReattach {
            epoch: epoch.clone(),
        },
    )
    .unwrap();
    fx.w.drain().unwrap();
    assert_eq!(the_clone(&fx, &c.id).seat_intent, None);
    step(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
}

#[tokio::test]
async fn restore_launch_is_bounded_and_named_stuck() {
    let fx = fx();
    let epoch = OpId::new();
    let (c, pane) = restored_clone(&fx, &epoch).await;
    step(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1);
    // The agent exits (or never checks in): the pane is bare again and nothing launches.
    fx.herdr.set_agent(&pane, None);
    for _ in 0..3 {
        fx.clock.advance(chrono::Duration::seconds(300));
        step(&fx).await;
    }
    assert_eq!(start_calls(&fx).len(), 1);
    let st = crate::daemon::clone_status::clone_status_with_journal(&view(&fx), &fx.journal);
    let stuck = st["stuck_restores"].as_array().unwrap();
    assert_eq!(stuck.len(), 1, "{st}");
    assert_eq!(stuck[0]["clone"], c.id.to_string());
    assert_eq!(stuck[0]["epoch"], epoch.to_string());
    assert_eq!(stuck[0]["reason"], "launched_no_reattach");
    assert!(
        stuck[0]["remedy"]
            .as_str()
            .unwrap()
            .contains("retire the clone")
    );
}

/// Refuses the restore launch mark at admission while `fail` is set; every other request passes through.
struct MarkRefusingWriter {
    inner: Arc<WriterCore>,
    fail: std::sync::atomic::AtomicBool,
}

impl crate::ports::writer::Writer for MarkRefusingWriter {
    fn admit(
        &self,
        request: crate::model::change::ChangeRequest,
    ) -> Result<OpId, crate::ports::writer::WriterError> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst)
            && request.args["transition"]["action"] == "mark_launched"
        {
            return Err(crate::ports::writer::WriterError::Journal(
                "disk full".into(),
            ));
        }
        self.inner.admit(request)
    }

    fn status(
        &self,
        op: &OpId,
    ) -> Result<Option<crate::model::operation::OpState>, crate::ports::writer::WriterError> {
        self.inner.status(op)
    }
}

fn stuck_restores(fx: &Fx) -> Vec<serde_json::Value> {
    let st = crate::daemon::clone_status::clone_status_with_journal(&view(fx), &fx.journal);
    st["stuck_restores"].as_array().unwrap().clone()
}

#[tokio::test]
async fn failed_mark_launched_is_retried_without_launching() {
    let mut fx = fx();
    let writer = Arc::new(MarkRefusingWriter {
        inner: fx.w.clone(),
        fail: std::sync::atomic::AtomicBool::new(true),
    });
    let mut cfg = ReconcilerConfig::new(fx._tmp.path().join("inst"));
    cfg.idle_timeout = Duration::from_millis(100);
    cfg.exit_timeout = Duration::from_millis(100);
    cfg.exit_followup = Duration::from_millis(20);
    fx.rec = Reconciler::new(
        fx.store.clone(),
        fx.journal.clone(),
        writer.clone(),
        fx.herdr.clone(),
        fx.clock.clone(),
        fx.notes.clone(),
        cfg,
    );
    let epoch = OpId::new();
    let (c, _) = restored_clone(&fx, &epoch).await;
    step(&fx).await;
    let starts = rows(&fx, EffectKind::StartAgent);
    assert!(
        starts.iter().any(|r| r.status == EffectStatus::Failed),
        "{starts:?}"
    );
    assert!(
        starts.iter().all(|r| r.status != EffectStatus::Obsolete),
        "{starts:?}"
    );
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    let stuck = stuck_restores(&fx);
    assert_eq!(stuck.len(), 1, "{stuck:?}");
    assert_eq!(stuck[0]["clone"], c.id.to_string());
    assert_eq!(stuck[0]["reason"], "mark_failed");
    assert!(stuck[0]["error"].as_str().unwrap().contains("disk full"));
    // Still failing: retried every pass, never launched.
    for _ in 0..2 {
        step(&fx).await;
    }
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert_eq!(stuck_restores(&fx).len(), 1);
    // The fault clears: the next passes mark and launch exactly once.
    writer
        .fail
        .store(false, std::sync::atomic::Ordering::SeqCst);
    for _ in 0..3 {
        step(&fx).await;
    }
    assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
    assert_eq!(
        marked_normalized(&the_clone(&fx, &c.id).seat_intent),
        serde_json::from_value(restore_intent("seat-1", &epoch, true, true)).unwrap(),
    );
    let stuck = stuck_restores(&fx);
    assert_eq!(stuck.len(), 1, "{stuck:?}");
    assert_eq!(stuck[0]["reason"], "launched_no_reattach");
}

#[tokio::test]
async fn restore_without_resumable_session_launches_fresh() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    let pane = token_pane(&fx, &c.id).await;
    fx.herdr.set_agent(&pane, None);
    let epoch = OpId::new();
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "intent": restore_intent("seat-1", &epoch, true, false),
                "fact": fact("seat-1", SeatFactState::Resolved { pane: pane.clone() }, fx.clock.now()) }),
    );
    fx.herdr.clear_calls();
    step(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].kind, "claude");
    assert!(
        !starts[0].args.iter().any(|a| a == "--resume"),
        "{:?}",
        starts[0].args
    );
    assert_eq!(starts[0].env, agent_env(&c.id, true));
    assert_eq!(
        marked_normalized(&the_clone(&fx, &c.id).seat_intent),
        serde_json::from_value(restore_intent("seat-1", &epoch, true, true)).unwrap(),
    );
    // Launched, not stuck as "not launchable": only the post-launch wait for the agent to reattach is named.
    let stuck = stuck_restores(&fx);
    assert_eq!(stuck.len(), 1, "{stuck:?}");
    assert_eq!(stuck[0]["reason"], "launched_no_reattach");
    // One launch per epoch.
    for _ in 0..3 {
        fx.clock.advance(chrono::Duration::seconds(300));
        step(&fx).await;
    }
    assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
}

#[tokio::test]
async fn failed_restore_launch_is_not_retried_by_either_trigger() {
    let fx = fx();
    let epoch = OpId::new();
    let (c, _) = restored_clone(&fx, &epoch).await;
    fx.herdr
        .fail_next("agent.start", Fault::Rejected("no".into()));
    step(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1);
    assert!(
        rows(&fx, EffectKind::StartAgent)
            .iter()
            .any(|r| r.status == EffectStatus::Failed),
        "{:?}",
        rows(&fx, EffectKind::StartAgent)
    );
    // Within this incarnation the restart trigger does not apply either: the Restore intent owns the clone.
    // (A cold restart after the launch is the separate case of
    // `cold_restart_after_restore_launch_relaunches_once_after_grace`.)
    let p = token_pane(&fx, &c.id).await;
    fx.herdr.set_agent(&p, None);
    seat_state(
        &fx,
        &c.id,
        json!({ "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    fx.herdr.clear_calls();
    fx.clock.advance(chrono::Duration::seconds(300));
    for _ in 0..2 {
        step(&fx).await;
    }
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert_eq!(relaunch_rows(&fx), 0);
    let st = crate::daemon::clone_status::clone_status_with_journal(&view(&fx), &fx.journal);
    assert_eq!(st["stuck_restores"].as_array().unwrap().len(), 1, "{st}");
}

#[tokio::test]
async fn restart_arm_needs_an_earlier_agent() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    // Never had an agent session, but graph launched an agent (`launched:` meta): treated as had-agent (spec
    // §4.3), so the resume rule relaunches it, fresh since there is no session to resume.
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 1);
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert!(starts[0].args.is_empty(), "fresh: {:?}", starts[0].args);
    fx.herdr.clear_calls();
    // Seatless clone with an earlier agent but no key reservation: the unseated arm needs the key (with one it
    // is covered by `clone_unseated_at_cold_restart_is_launched_then_seated`).
    end_session(&fx, &c, "abc", "claude");
    seat_state(&fx, &c.id, json!({ "threads_seat": null, "fact": null }));
    admit_bookkeeping(
        &fx,
        json!({"sub": "test_seat_state", "clone": c.id, "drop_reservation": true}),
    );
    step_unreserved(&fx).await;
    assert_eq!(relaunch_rows(&fx), 1, "no new relaunch row");
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
}

#[tokio::test]
async fn new_clone_gets_exactly_one_launch_by_the_ordinary_rule() {
    let fx = fx();
    activate(&fx, "claude");
    for _ in 0..3 {
        step(&fx).await;
    }
    assert_eq!(
        count_calls(&fx, |c| matches!(c, FakeCall::StartAgent(_))),
        1
    );
    assert_eq!(relaunch_rows(&fx), 0);
    assert_eq!(rows(&fx, EffectKind::StartAgent).len(), 1);
    // The keyed half (reservation, post-D1) is covered with hg-66u.13.
}

#[tokio::test]
async fn key_conflict_never_launches() {
    let fx = fx();
    let (c, _) = ended_clone(&fx).await;
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    let conflict = fact(
        "seat-1",
        SeatFactState::KeyConflict {
            pane: Some(pane.clone()),
        },
        fx.clock.now(),
    );
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": conflict }),
    );
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 0);
    assert!(start_calls(&fx).is_empty());
    // A Restore trigger on a conflicting seat does not fire either.
    seat_state(
        &fx,
        &c.id,
        json!({ "intent": restore_intent("seat-1", &OpId::new(), true, false) }),
    );
    step(&fx).await;
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
}

/// The workspace listing `pane` in the live snapshot.
async fn workspace_of(fx: &Fx, pane: &HerdrPaneId) -> Option<crate::model::HerdrWorkspaceId> {
    let snap = fx.herdr.snapshot().await.unwrap();
    snap.workspaces
        .iter()
        .find(|w| w.tabs.iter().any(|t| t.panes.iter().any(|x| &x.id == pane)))
        .map(|w| w.id.clone())
}

#[tokio::test]
async fn undo_reopens_the_tab_in_its_original_workspace_with_one_launch() {
    use crate::model::action::ActionKind;
    let fx = fx();
    let (c, pane) = ended_clone(&fx).await;
    let seat_rec = seat(&fx, "foreman");
    let workspace = workspace_of(&fx, &pane).await.expect("pane is listed");
    admit_threads_seat(
        &*fx.w,
        &c.id,
        &SeatTransition::Assign {
            seat: "seat-1".into(),
        },
    )
    .unwrap();
    fx.w.drain().unwrap();

    // Retire the seat (the tab closes), then undo it.
    commit(&fx, "seat retire foreman");
    step(&fx).await;
    assert_eq!(
        workspace_of(&fx, &pane).await,
        None,
        "the retired seat's pane is gone"
    );
    let retire_act = layout::list_actions(&view(&fx))
        .unwrap()
        .into_iter()
        .map(|(_, a)| a)
        .find(|a| a.kind == ActionKind::Retire)
        .expect("the retirement is an action");
    let sp = plan(&fx, &format!("undo {}", retire_act.id));
    let op = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "relay",
    )
    .unwrap_or_else(|e| panic!("admit undo: {}", e.message));
    fx.w.drain().unwrap();
    let row = fx.w.journal().get(&op).unwrap().unwrap();
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let restored = the_clone(&fx, &c.id);
    let epoch = row.op.clone();
    assert_eq!(
        restored.seat_intent,
        serde_json::from_value(restore_intent("seat-1", &epoch, false, false)).unwrap()
    );
    assert_eq!(restored.runtime, crate::plan::core_kinds::absent());

    // The reconciler reopens the seat's tab and writes the new pane as the binding; threads has not
    // acknowledged yet, so nothing launches.
    fx.herdr.clear_calls();
    step(&fx).await;
    step(&fx).await;
    let reopened = pane_of(&fx, &c);
    assert_ne!(reopened, pane);
    assert_eq!(
        workspace_of(&fx, &reopened).await,
        Some(workspace),
        "original workspace"
    );
    assert_eq!(seat(&fx, "foreman").id, seat_rec.id);
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));

    // Threads acknowledges the Restore (the succession want's outcome): exactly one resume launch.
    admit_threads_seat(
        &*fx.w,
        &c.id,
        &SeatTransition::Acknowledge {
            epoch: epoch.clone(),
        },
    )
    .unwrap();
    fx.w.drain().unwrap();
    step(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    fx.herdr.clear_calls();
    step(&fx).await;
    step(&fx).await;
    assert!(start_calls(&fx).is_empty(), "exactly one launch");
}

/// Hands `clone` back as the start rule sees it after a retirement was reversed: one `StartAgent` whose argv
/// resumes the clone's last session, no resume-driver row, and nothing more on later steps.
async fn assert_one_ordinary_resume_launch(fx: &Fx) {
    for _ in 0..2 {
        step(fx).await;
    }
    let starts = start_calls(fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(fx));
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    assert_eq!(
        rows(fx, EffectKind::StartAgent).len(),
        2,
        "first launch and the resume"
    );
    assert_eq!(relaunch_rows(fx), 0, "the resume driver plans nothing");
    fx.herdr.clear_calls();
    for _ in 0..2 {
        step(fx).await;
    }
    assert!(start_calls(fx).is_empty(), "exactly one launch");
    assert_eq!(relaunch_rows(fx), 0);
}

/// A seatless claude clone that had an agent, retired by closing its seat (the tab closes). Returns the clone
/// and the retire action's id.
async fn retired_seatless(fx: &Fx) -> (CloneRecord, crate::model::ActionId) {
    use crate::model::action::ActionKind;
    let (c, pane) = ended_clone(fx).await;
    assert_eq!(c.threads_seat, None);
    commit(fx, "seat retire foreman");
    step(fx).await;
    assert_eq!(workspace_of(fx, &pane).await, None, "the pane is gone");
    let act = layout::list_actions(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, a)| a)
        .find(|a| a.kind == ActionKind::Retire)
        .expect("the retirement is an action");
    (c, act.id)
}

#[tokio::test]
async fn seatless_undo_launches_once_through_the_ordinary_start_rule() {
    let fx = fx();
    let (c, act) = retired_seatless(&fx).await;
    commit(&fx, &format!("undo {act}"));
    assert_eq!(the_clone(&fx, &c.id).seat_intent, None, "no Restore intent");
    fx.herdr.clear_calls();
    assert_one_ordinary_resume_launch(&fx).await;
}

#[tokio::test]
async fn seatless_resurrection_launches_once_through_the_ordinary_start_rule() {
    let fx = fx();
    let (c, _) = retired_seatless(&fx).await;
    let id = seat(&fx, "foreman").id;
    commit(&fx, &format!("seat resurrect {id} --active"));
    assert_eq!(the_clone(&fx, &c.id).seat_intent, None, "no Restore intent");
    fx.herdr.clear_calls();
    assert_one_ordinary_resume_launch(&fx).await;
}

#[tokio::test]
async fn seatless_restored_pane_is_not_the_resume_drivers() {
    let fx = fx();
    let (c, _) = ended_clone(&fx).await;
    // A fresh pane has no `launched:<clone>` record (the executor's clear-on-new-pane rule).
    let _ = fx
        .journal
        .meta_delete(&crate::reconcile::planner::launched_key(&c.id));
    let fresh = the_clone(&fx, &c.id);
    assert_eq!(
        (fresh.seat_intent.as_ref(), fresh.threads_seat.as_ref()),
        (None, None)
    );
    fx.herdr.clear_calls();
    step(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    assert_eq!(relaunch_rows(&fx), 0);
}

/// The fixture's reconciler with the threads effect source on fakes: channels, invites, succession.
fn with_threads(
    fx: &Fx,
) -> (
    Arc<crate::threads::fake::FakeThreads>,
    Arc<crate::threads::mapping::FakePaneSeatMap>,
) {
    let threads = Arc::new(crate::threads::fake::FakeThreads::new());
    let map = Arc::new(crate::threads::mapping::FakePaneSeatMap::new());
    crate::threads::register_with(
        &fx.rec,
        threads.clone(),
        map.clone(),
        std::sync::Arc::new(crate::threads::FakeThreadsSeatView::new()),
    );
    (threads, map)
}

async fn steps(fx: &Fx, n: usize) {
    for _ in 0..n {
        step(fx).await;
    }
}

/// A seated claude clone with accepted memberships on seat-A and an ended session `abc`, whose live occupant
/// survives the deactivation close (the observer never saw it end); the seat is then reactivated with
/// `harness`. Drives the reactivation through the succession onto seat-B, the restore launch and the
/// re-invite, and checks the end state: `resumes` says whether the launch resumes `abc` or starts fresh.
async fn reactivate_seated(harness: &str, resumes: bool) {
    use crate::model::clone::{InvitationState, InviteConstraint};
    use crate::ports::threads::{ThreadRef, ThreadsSeatRef};
    let fx = fx();
    let (threads, map) = with_threads(&fx);
    let a = ThreadsSeatRef("seat-A".into());
    let b = ThreadsSeatRef("seat-B".into());
    activate(&fx, "claude");
    steps(&fx, 3).await;
    let c = only_clone(&fx, "foreman");
    map.set(&pane_of(&fx, &c), "seat-A");
    admit_threads_seat(
        &*fx.w,
        &c.id,
        &SeatTransition::Assign {
            seat: "seat-A".into(),
        },
    )
    .unwrap();
    fx.w.drain().unwrap();
    end_session(&fx, &c, "abc", "claude");
    // The surviving occupant: the live session the observer never saw end.
    admit_bookkeeping(
        &fx,
        json!({"sub": "test_set_occupant", "clone": c.id, "native": "live", "harness": "claude"}),
    );
    assert!(the_clone(&fx, &c.id).occupant.is_some());

    // Channels exist and the clone's Required invitations are accepted on seat-A.
    steps(&fx, 2).await;
    let st = ThreadRef(
        seat(&fx, "foreman")
            .channel
            .thread_id
            .expect("seat channel"),
    );
    let ts = ThreadRef(
        layout::list_teamspaces(&view(&fx))
            .unwrap()
            .remove(0)
            .1
            .channel
            .thread_id
            .expect("teamspace channel"),
    );
    threads.accept(&st, &a);
    threads.accept(&ts, &a);
    fx.clock.advance(chrono::Duration::minutes(10));
    step(&fx).await;

    commit(&fx, "seat deactivate foreman");
    steps(&fx, 2).await; // the tab closes
    if harness != "claude" {
        commit(&fx, &format!("seat override foreman --harness {harness}"));
    }
    commit(&fx, "seat activate foreman");
    let after = the_clone(&fx, &c.id);
    assert_eq!(after.occupant, None, "the helper cleared the survivor");
    assert_eq!(after.runtime, crate::plan::core_kinds::absent());
    let Some(SeatIntent::Restore {
        seat: ref s,
        threads_done: false,
        launched: None,
        ref epoch,
        ..
    }) = after.seat_intent
    else {
        panic!(
            "activation writes a Restore intent: {:?}",
            after.seat_intent
        );
    };
    assert_eq!(s, "seat-A");
    let epoch = epoch.clone();

    fx.herdr.clear_calls();
    steps(&fx, 3).await; // the tab and pane are recreated and bound
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    // Observer stand-in: the closed pane's seat reads final-retired; threads maps the reopened pane to seat-B.
    seat_state(
        &fx,
        &c.id,
        json!({ "fact": fact("seat-A", SeatFactState::Retired { reversible: false, keyed: true, retired_at: None }, fx.clock.now()) }),
    );
    map.set(&pane_of(&fx, &c), "seat-B");
    for _ in 0..5 {
        fx.clock.advance(chrono::Duration::minutes(10));
        step(&fx).await;
    }

    let c = the_clone(&fx, &c.id);
    assert_eq!(c.threads_seat.as_deref(), Some("seat-B"));
    assert_eq!(c.threads_seat_history, vec!["seat-A".to_owned()]);
    assert_eq!(c.lifecycle, crate::model::common::CloneLifecycle::Active);
    let succeeded = rows(
        &fx,
        EffectKind::Custom(crate::threads::effects::SUCCEED_KIND.into()),
    );
    assert_eq!(succeeded.len(), 1, "{succeeded:?}");
    assert_eq!(succeeded[0].status, EffectStatus::Done);
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].kind, harness);
    if resumes {
        assert_eq!(starts[0].args, ["--resume", "abc"]);
    } else {
        assert!(
            !starts[0].args.iter().any(|a| a == "--resume"),
            "{:?}",
            starts[0].args
        );
    }
    assert_eq!(starts[0].env, agent_env(&c.id, true));
    assert!(
        matches!(
            c.seat_intent,
            Some(SeatIntent::Restore { ref seat, epoch: ref e, threads_done: true, launched: Some(_), .. })
                if seat == "seat-B" && *e == epoch
        ),
        "{:?}",
        c.seat_intent
    );
    // The launch is awaiting its reattach; it is not "not launchable".
    assert!(
        stuck_restores(&fx)
            .iter()
            .all(|s| s["reason"] != "not_launchable"),
        "{:?}",
        stuck_restores(&fx)
    );
    for t in [&st, &ts] {
        let ma = threads.member(t, &a).unwrap();
        let mb = threads.member(t, &b).unwrap();
        assert_eq!(ma.state, InvitationState::Released, "{}", t.0);
        assert_eq!(
            (mb.constraint, mb.state),
            (InviteConstraint::Required, InvitationState::Pending),
            "{}",
            t.0
        );
        let link = c
            .invitations
            .iter()
            .find(|i| i.thread == t.0)
            .and_then(|i| i.link.as_ref())
            .unwrap_or_else(|| panic!("no invitation link to {}: {:?}", t.0, c.invitations));
        assert_eq!(link.seat, "seat-B");
    }
    let invites = threads.call_count("invite");
    for _ in 0..3 {
        fx.clock.advance(chrono::Duration::minutes(10));
        step(&fx).await;
    }
    assert_eq!(threads.call_count("invite"), invites, "invited once");
    assert_eq!(
        rows(
            &fx,
            EffectKind::Custom(crate::threads::effects::SUCCEED_KIND.into())
        )
        .len(),
        1,
        "no second succession"
    );
    assert_eq!(start_calls(&fx).len(), 1, "one launch per epoch");
}

#[tokio::test]
async fn seat_reactivation_succeeds_resumes_and_reinvites() {
    reactivate_seated("claude", true).await;
}

#[tokio::test]
async fn seat_reactivation_after_a_harness_change_launches_fresh() {
    reactivate_seated("codex", false).await;
}

// -------------------------------------------------------------------------------------------------
// keyed launches (hg-66u.44): launch gating on the recorded reservation and the keyed env (spec §5, §14.4)
// -------------------------------------------------------------------------------------------------

use crate::model::launch::ENV_CONTINUITY_KEY;

fn has_key(env: &[(String, String)]) -> bool {
    env.iter().any(|(k, _)| k == ENV_CONTINUITY_KEY)
}

#[tokio::test]
async fn reserve_before_first_keyed_launch() {
    let fx = fx();
    activate(&fx, "claude");
    // The pane is created, but no reservation is recorded: no agent starts, however many passes run.
    for _ in 0..3 {
        step_unreserved(&fx).await;
    }
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert!(only_clone(&fx, "foreman").key_reservation.is_none());
    assert!(rows(&fx, EffectKind::StartAgent).is_empty());
    // The reserve-key pass records the reservation; the next pass starts the agent, once.
    reserve_pending(&fx);
    step_unreserved(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
    step_unreserved(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "exactly one launch");
}

#[test]
fn the_key_env_is_emitted_only_for_a_reserved_clone() {
    let id = CloneId::new();
    assert!(!has_key(&agent_env(&id, false)));
    assert_eq!(
        agent_env(&id, true).last(),
        Some(&(ENV_CONTINUITY_KEY.to_owned(), id.to_string()))
    );
}

#[tokio::test]
async fn env_builder_emits_the_key_once_reserved() {
    let fx = fx();
    activate(&fx, "claude");
    step_unreserved(&fx).await;
    let c = only_clone(&fx, "foreman");
    assert!(start_calls(&fx).is_empty(), "nothing launches unkeyed");
    assert!(
        fx.journal
            .meta_get(&planner::launch_env_key(&c.id))
            .unwrap()
            .is_none(),
        "no launch env before the reservation"
    );
    reserve_pending(&fx);
    step_unreserved(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1);
    assert!(has_key(&starts[0].env), "{:?}", starts[0].env);
    assert!(
        starts[0]
            .env
            .contains(&(ENV_CONTINUITY_KEY.to_owned(), c.id.to_string())),
        "the key's value is the clone id: {:?}",
        starts[0].env
    );
    let raw = fx
        .journal
        .meta_get(&planner::launch_env_key(&c.id))
        .unwrap()
        .expect("launch env recorded");
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert!(
        v["vars"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == ENV_CONTINUITY_KEY),
        "{v}"
    );
}

#[tokio::test]
async fn new_clone_after_d1_launch_carries_the_key() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    assert!(c.key_reservation.is_some(), "reserved before its launch");
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].env, agent_env(&c.id, true));
    // Later passes by the ordinary start rule launch nothing more.
    step(&fx).await;
    step(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1);
}

#[tokio::test]
async fn pre_d1_clone_survives_headless_cold_restart_on_its_seat() {
    let fx = fx();
    activate(&fx, "claude");
    // A clone launched by a pre-D1 build: a session on record, a threads seat, no reservation.
    step_unreserved(&fx).await;
    let c = only_clone(&fx, "foreman");
    end_session(&fx, &c, "abc", "claude");
    fx.herdr.restart(true, true);
    step_unreserved(&fx).await;
    let pane = token_pane(&fx, &c.id).await;
    fx.herdr.set_agent(&pane, None);
    keep_pane_id(&fx, &c.id, &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    fx.herdr.clear_calls();
    fx.clock.advance(chrono::Duration::seconds(91));
    step_unreserved(&fx).await;
    assert!(
        start_calls(&fx).is_empty() && relaunch_rows(&fx) == 0,
        "no key yet: nothing resumes {:?}",
        calls(&fx)
    );
    // The backfill reserves the key linked to the clone's recorded seat.
    record_reservation(&fx, &c.id, Some("seat-1"));
    step_unreserved(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].pane, pane, "into its last pane");
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    assert_eq!(starts[0].env, agent_env(&c.id, true));
    let after = the_clone(&fx, &c.id);
    assert_eq!(
        after.threads_seat.as_deref(),
        Some("seat-1"),
        "seat unchanged"
    );
    assert_eq!(
        after.key_reservation.map(|r| (r.key, r.seat)),
        Some((c.id.to_string(), Some("seat-1".to_owned())))
    );
}

/// An unseated clone (reserved key, no `threads_seat`, no matcher evidence) whose agent is gone at a cold
/// restart is launched into its bare pane by the restart trigger, keyed; the keyed check-in binds the key to a
/// seat in threads, and the next pass admits it from the reservation answer.
#[tokio::test]
async fn clone_unseated_at_cold_restart_is_launched_then_seated() {
    let fx = fx();
    let (threads, map) = with_threads(&fx);
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    end_session(&fx, &c, "abc", "claude");
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    // No token evidence: the pane-based resolve does not apply, only the key can seat the clone.
    seat_state(&fx, &c.id, json!({ "drop_token": true }));
    let before = the_clone(&fx, &c.id);
    assert_eq!(before.threads_seat, None);
    assert_eq!(
        before.key_reservation.as_ref().map(|r| r.key.clone()),
        Some(c.id.to_string())
    );
    // Inside the grace nothing launches; after it the restart trigger resumes the session once, as soon as a
    // threads answer taken after the restart is on record (the first pass stamps it, the next launches).
    step(&fx).await;
    assert!(start_calls(&fx).is_empty(), "inside the 90 s grace");
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    step(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].pane, pane);
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    assert_eq!(starts[0].env, agent_env(&c.id, true));
    assert_eq!(the_clone(&fx, &c.id).threads_seat, None, "not seated yet");
    // The keyed agent checks in: threads binds the key to a seat. The pane map knows nothing (no matcher).
    let resolves = map.resolve_ops().len();
    threads.set_key_binding(&c.id.to_string(), "seat-K");
    fx.herdr.clear_calls();
    for _ in 0..4 {
        fx.clock.advance(chrono::Duration::minutes(10));
        step(&fx).await;
    }
    let after = the_clone(&fx, &c.id);
    assert_eq!(after.threads_seat.as_deref(), Some("seat-K"));
    assert_eq!(map.resolve_ops().len(), resolves, "no pane resolution");
    assert!(start_calls(&fx).is_empty(), "one launch: {:?}", calls(&fx));
}

/// With threads unreachable at a cold restart an unseated reserved clone is not launched, whatever the grace;
/// once threads answers, the restart trigger launches it.
#[tokio::test]
async fn unseated_clone_waits_for_threads_before_the_restart_launch() {
    let fx = fx();
    let (threads, _map) = with_threads(&fx);
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    end_session(&fx, &c, "abc", "claude");
    threads.set_reserve_error(Some(crate::threads::fake::FakeSeatViewError::Disconnected));
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    for _ in 0..3 {
        fx.clock.advance(chrono::Duration::seconds(91));
        step(&fx).await;
    }
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert_eq!(relaunch_rows(&fx), 0);
    assert_eq!(the_clone(&fx, &c.id).threads_seat, None);
    threads.set_reserve_error(None);
    for _ in 0..3 {
        fx.clock.advance(chrono::Duration::minutes(10));
        step(&fx).await;
    }
    assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
}

/// A restored clone with an acknowledged Restore of `epoch` for `seat-1`, its pane bare, whose key reservation
/// the test sets: `None` records none, `Some(seat)` records the key bound to `seat` (`Some(None)`: unbound).
async fn restored_unreserved(
    fx: &Fx,
    epoch: &OpId,
    reservation: Option<Option<&str>>,
) -> (CloneRecord, HerdrPaneId) {
    activate(fx, "claude");
    step_unreserved(fx).await;
    let c = only_clone(fx, "foreman");
    if let Some(seat) = reservation {
        record_reservation(fx, &c.id, seat);
    }
    end_session(fx, &c, "abc", "claude");
    let pane = pane_of(fx, &c);
    fx.herdr.set_agent(&pane, None);
    seat_state(
        fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "intent": restore_intent("seat-1", epoch, true, false),
                "fact": fact("seat-1", SeatFactState::Resolved { pane: pane.clone() }, fx.clock.now()) }),
    );
    fx.herdr.clear_calls();
    (only_clone(fx, "foreman"), pane)
}

fn restore_marked(fx: &Fx, c: &CloneId) -> bool {
    matches!(
        the_clone(fx, c).seat_intent,
        Some(SeatIntent::Restore {
            launched: Some(_),
            ..
        })
    )
}

#[tokio::test]
async fn restore_launch_waits_for_the_key_bound_to_restore_seat() {
    let fx = fx();
    let epoch = OpId::new();
    let (c, _) = restored_unreserved(&fx, &epoch, None).await;
    // No reservation at all: the reserve-key want comes first.
    step_unreserved(&fx).await;
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    // Reserved but unbound: the key-link want comes next.
    record_reservation(&fx, &c.id, None);
    step_unreserved(&fx).await;
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    // Bound to a seat other than Restore.seat (the predecessor): still held back.
    record_reservation(&fx, &c.id, Some("seat-0"));
    step_unreserved(&fx).await;
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert!(
        !restore_marked(&fx, &c.id),
        "a held-back launch spends no attempt"
    );
    // Bound to Restore.seat: exactly one keyed launch.
    record_reservation(&fx, &c.id, Some("seat-1"));
    step_unreserved(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    assert_eq!(starts[0].env, agent_env(&c.id, true));
    assert!(restore_marked(&fx, &c.id));
    fx.clock.advance(chrono::Duration::seconds(300));
    step_unreserved(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "exactly one launch");
}

#[tokio::test]
async fn restore_right_after_succession_plans_nothing_until_the_key_is_linked() {
    let fx = fx();
    let epoch = OpId::new();
    // The succession commit: Restore acknowledged, not launched, the reservation still bound to the predecessor.
    let (c, _) = restored_unreserved(&fx, &epoch, Some(Some("seat-0"))).await;
    for _ in 0..2 {
        step_unreserved(&fx).await;
    }
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert!(rows(&fx, EffectKind::StartAgent).is_empty());
    // The key-link want records the successor binding.
    record_reservation(&fx, &c.id, Some("seat-1"));
    step_unreserved(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
    step_unreserved(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "exactly one keyed launch");
}

#[tokio::test]
async fn unretired_restore_with_its_key_already_bound_launches_at_once() {
    let fx = fx();
    let epoch = OpId::new();
    let (c, pane) = restored_unreserved(&fx, &epoch, Some(Some("seat-1"))).await;
    step_unreserved(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].pane, pane);
    assert_eq!(starts[0].env, agent_env(&c.id, true));
}

// -------------------------------------------------------------------------------------------------
// D2 restore end to end (hg-66u.32): undo and resurrection un-retire the same seat, one keyed launch
// -------------------------------------------------------------------------------------------------

struct D2World {
    fx: Fx,
    threads: Arc<crate::threads::fake::FakeThreads>,
    seats: Arc<crate::threads::FakeThreadsSeatView>,
    clone: CloneRecord,
    old_pane: HerdrPaneId,
    workspace: crate::model::HerdrWorkspaceId,
    memberships: [crate::ports::threads::ThreadRef; 2],
}

/// A seated claude clone on seat-A with (when `resumable`) an ended session `abc`, accepted memberships and its key bound to
/// seat-A, whose seat is then retired through the graph (the tab closes) and read reversibly retired.
async fn d2_retired_world(resumable: bool) -> D2World {
    use crate::ports::threads::{ThreadRef, ThreadsSeatRef};
    let fx = fx();
    let threads = Arc::new(crate::threads::fake::FakeThreads::new());
    let map = Arc::new(crate::threads::mapping::FakePaneSeatMap::new());
    let seats = Arc::new(crate::threads::FakeThreadsSeatView::new());
    crate::threads::register_with(&fx.rec, threads.clone(), map.clone(), seats.clone());
    let a = ThreadsSeatRef("seat-A".into());
    activate(&fx, "claude");
    steps(&fx, 3).await;
    let c = only_clone(&fx, "foreman");
    let old_pane = pane_of(&fx, &c);
    map.set(&old_pane, "seat-A");
    admit_threads_seat(
        &*fx.w,
        &c.id,
        &SeatTransition::Assign {
            seat: "seat-A".into(),
        },
    )
    .unwrap();
    fx.w.drain().unwrap();
    if resumable {
        end_session(&fx, &c, "abc", "claude");
    }
    fx.herdr.set_agent(&old_pane, None);
    let workspace = workspace_of(&fx, &old_pane).await.expect("pane is listed");
    // Channels, invitations and the key link settle; the agent accepts both memberships.
    steps(&fx, 4).await;
    let st = ThreadRef(
        seat(&fx, "foreman")
            .channel
            .thread_id
            .expect("seat channel"),
    );
    let ts = ThreadRef(
        layout::list_teamspaces(&view(&fx))
            .unwrap()
            .remove(0)
            .1
            .channel
            .thread_id
            .expect("teamspace channel"),
    );
    threads.accept(&st, &a);
    threads.accept(&ts, &a);
    fx.clock.advance(chrono::Duration::minutes(10));
    step(&fx).await;
    let key = c.id.to_string();
    assert_eq!(threads.key_binding(&key).as_deref(), Some("seat-A"));
    // The pane closes: threads retires the keyed seat reversibly.
    commit(&fx, "seat retire foreman");
    step(&fx).await;
    assert_eq!(workspace_of(&fx, &old_pane).await, None, "the pane is gone");
    assert_eq!(
        threads.close_pane(&seats, &a),
        crate::ports::threads::RetirementKind::Reversible
    );
    D2World {
        fx,
        threads,
        seats,
        clone: c,
        old_pane,
        workspace,
        memberships: [st, ts],
    }
}

fn retire_action_id(fx: &Fx) -> crate::model::ActionId {
    use crate::model::action::ActionKind;
    layout::list_actions(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, a)| a)
        .find(|a| a.kind == ActionKind::Retire)
        .expect("the retirement is an action")
        .id
}

/// Commits `change` (an undo or a resurrection) and returns the Restore epoch it wrote.
fn commit_restore(fx: &Fx, clone: &CloneId, change: &str) -> OpId {
    let sp = plan(fx, change);
    let op = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "relay",
    )
    .unwrap_or_else(|e| panic!("admit {change}: {}", e.message));
    fx.w.drain().unwrap();
    let row = fx.w.journal().get(&op).unwrap().unwrap();
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let epoch = row.op.clone();
    assert_eq!(
        the_clone(fx, clone).seat_intent,
        serde_json::from_value(restore_intent("seat-A", &epoch, false, false)).unwrap(),
        "the commit writes the Restore intent for the same seat"
    );
    epoch
}

/// The observation after the commit: the closed seat reads reversibly retired.
fn observe_reversible(w: &D2World) {
    seat_state(
        &w.fx,
        &w.clone.id,
        json!({ "fact": fact("seat-A", SeatFactState::Retired { reversible: true, keyed: true, retired_at: None }, w.fx.clock.now()) }),
    );
}

/// Steps with the backoff expiring between passes.
async fn settle(fx: &Fx, n: usize) {
    for _ in 0..n {
        fx.clock.advance(chrono::Duration::minutes(10));
        step(fx).await;
    }
}

/// The restore, driven to the end state: same seat, memberships kept, the tab reopened in its workspace and
/// exactly one keyed resume launch by the resume driver.
async fn assert_d2_restore(w: &D2World, epoch: &OpId) {
    let (fx, threads) = (&w.fx, &w.threads);
    let id = &w.clone.id;
    let invites = threads.call_count("invite");
    fx.herdr.clear_calls();
    observe_reversible(w);
    settle(fx, 6).await;

    let c = the_clone(fx, id);
    assert_eq!(
        c.threads_seat.as_deref(),
        Some("seat-A"),
        "the same seat id"
    );
    assert!(c.threads_seat_history.is_empty(), "no succession");
    assert_eq!(threads.lifecycle_calls("unretire_seat"), vec!["seat-A"]);
    assert!(
        rows(
            fx,
            EffectKind::Custom(crate::threads::effects::SUCCEED_KIND.into())
        )
        .is_empty()
    );
    assert!(matches!(
        c.seat_intent,
        Some(SeatIntent::Restore { ref seat, epoch: ref e, threads_done: true, launched: Some(_), .. })
            if seat == "seat-A" && e == epoch
    ));
    for t in &w.memberships {
        let m = threads
            .member(t, &crate::ports::threads::ThreadsSeatRef("seat-A".into()))
            .unwrap();
        assert_eq!(
            m.state,
            crate::model::clone::InvitationState::Accepted,
            "{}",
            t.0
        );
    }
    assert_eq!(threads.call_count("invite"), invites, "no re-acceptance");
    // Reopened in the original workspace, on a new pane.
    let reopened = pane_of(fx, &c);
    assert_ne!(reopened, w.old_pane);
    assert_eq!(workspace_of(fx, &reopened).await, Some(w.workspace.clone()));
    // Exactly one launch: the resume driver's, resuming the last session with the continuity key.
    let starts = start_calls(fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(fx));
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    assert_eq!(starts[0].env, agent_env(id, true));
    assert!(has_key(&starts[0].env));
    settle(fx, 3).await;
    assert_eq!(start_calls(fx).len(), 1, "exactly one launch");
}

#[tokio::test]
async fn undo_reopens_the_tab_and_resumes_with_the_key_in_one_launch() {
    let w = d2_retired_world(true).await;
    let act = retire_action_id(&w.fx);
    let epoch = commit_restore(&w.fx, &w.clone.id, &format!("undo {act}"));
    assert_d2_restore(&w, &epoch).await;
}

#[tokio::test]
async fn resurrection_unretires_the_same_seat() {
    let w = d2_retired_world(true).await;
    let id = seat(&w.fx, "foreman").id;
    let epoch = commit_restore(&w.fx, &w.clone.id, &format!("seat resurrect {id} --active"));
    assert_d2_restore(&w, &epoch).await;
}

#[tokio::test]
async fn undo_with_threads_unreachable_commits_no_seat_change_and_launches_nothing() {
    let w = d2_retired_world(true).await;
    let act = retire_action_id(&w.fx);
    let epoch = commit_restore(&w.fx, &w.clone.id, &format!("undo {act}"));
    let fx = &w.fx;
    w.threads.disconnect();
    w.seats
        .set_error(Some(crate::threads::FakeSeatViewError::Disconnected));
    fx.herdr.clear_calls();
    observe_reversible(&w);
    settle(fx, 6).await;
    let c = the_clone(fx, &w.clone.id);
    assert_eq!(c.threads_seat.as_deref(), Some("seat-A"));
    assert_eq!(
        c.seat_intent,
        serde_json::from_value(restore_intent("seat-A", &epoch, false, false)).unwrap()
    );
    assert_eq!(w.threads.call_count("unretire_seat"), 0);
    assert!(start_calls(fx).is_empty(), "{:?}", calls(fx));
    // Threads answers again: the restore completes with its one launch.
    w.threads.reconnect();
    w.seats.set_error(None);
    settle(fx, 6).await;
    assert_eq!(start_calls(fx).len(), 1, "{:?}", calls(fx));
}

#[tokio::test]
async fn export_rejected_clone_with_a_resumable_session_reattaches_the_unretired_seat() {
    // The shell rejected the key export, so the resumed agent presents no key; threads reattaches it to the
    // unretired seat by its native session (C1). The graph sees the seat Resolved under Restore.seat.
    let w = d2_retired_world(true).await;
    let act = retire_action_id(&w.fx);
    let epoch = commit_restore(&w.fx, &w.clone.id, &format!("undo {act}"));
    assert_d2_restore(&w, &epoch).await;
    let fx = &w.fx;
    let reopened = pane_of(fx, &the_clone(fx, &w.clone.id));
    fx.herdr.set_agent(&reopened, agent(AgentStatus::Idle));
    // The observer records the resumed session as the occupant (the same native session as before).
    admit_bookkeeping(
        fx,
        json!({"sub": "test_set_occupant", "clone": w.clone.id, "native": "abc", "harness": "claude"}),
    );
    seat_state(
        fx,
        &w.clone.id,
        json!({ "fact": fact("seat-A", SeatFactState::Resolved { pane: reopened.clone() }, fx.clock.now()) }),
    );
    settle(fx, 4).await;
    let c = the_clone(fx, &w.clone.id);
    assert_eq!(c.seat_intent, None, "the reattach clears the Restore");
    assert_eq!(
        c.threads_seat.as_deref(),
        Some("seat-A"),
        "same seat, no re-acceptance"
    );
    assert!(stuck_restores(fx).is_empty(), "{:?}", stuck_restores(fx));
    assert_eq!(start_calls(fx).len(), 1, "no second launch");
}

#[tokio::test]
async fn export_rejected_clone_without_a_resumable_session_is_named_in_stuck_restores() {
    let w = d2_retired_world(false).await;
    let act = retire_action_id(&w.fx);
    let epoch = commit_restore(&w.fx, &w.clone.id, &format!("undo {act}"));
    let fx = &w.fx;
    fx.herdr.clear_calls();
    observe_reversible(&w);
    settle(fx, 6).await;
    let starts = start_calls(fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(fx));
    assert!(
        !starts[0].args.iter().any(|a| a == "--resume"),
        "{:?}",
        starts[0].args
    );
    // The agent never presents the key and has no session to reattach by: the restore is named, once.
    let stuck = stuck_restores(fx);
    assert_eq!(stuck.len(), 1, "{stuck:?}");
    assert_eq!(stuck[0]["clone"], w.clone.id.to_string());
    assert_eq!(stuck[0]["epoch"], epoch.to_string());
    assert_eq!(stuck[0]["reason"], "launched_no_reattach");
    assert!(
        stuck[0]["remedy"]
            .as_str()
            .unwrap()
            .contains("fix the pane shell")
    );
    settle(fx, 3).await;
    assert_eq!(start_calls(fx).len(), 1, "one launch per epoch");
}

// -------------------------------------------------------------------------------------------------
// fresh-agent path after a cold restart (hg-66u.21): a reserved clone with no resumable session
// -------------------------------------------------------------------------------------------------

/// A reserved claude clone that had an agent but has no session to resume (its only ended session is another
/// harness's), after a headless cold restart: its pane is bare and kept its id, its seat reads Unresolved.
async fn non_resumable_after_cold_restart(fx: &Fx) -> (CloneRecord, HerdrPaneId) {
    activate(fx, "claude");
    step(fx).await;
    let c = only_clone(fx, "foreman");
    assert!(c.key_reservation.is_some(), "reserved before its launch");
    end_session(fx, &c, "cx", "codex");
    let pane = cold_restart(fx, &c.id).await;
    keep_pane_id(fx, &c.id, &pane);
    assert!(
        crate::reconcile::desired::DesiredRuntime::load(&view(fx), &fx.deps.instance)
            .map(|d| d.panes.iter().all(|p| p.resume.is_none()))
            .unwrap_or(false),
        "the fixture has no resumable session"
    );
    (c, pane)
}

#[tokio::test]
async fn cold_restart_fresh_launches_a_non_resumable_reserved_clone_after_grace() {
    let fx = fx();
    let (c, pane) = non_resumable_after_cold_restart(&fx).await;
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    let early = step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 1, "{early:?}");
    assert!(start_calls(&fx).is_empty(), "inside the 90 s grace");
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].pane, pane, "into its last pane");
    assert!(
        !starts[0].args.iter().any(|a| a == "--resume"),
        "{:?}",
        starts[0].args
    );
    assert_eq!(starts[0].env, agent_env(&c.id, true));
    // Once per incarnation change.
    for _ in 0..3 {
        fx.clock.advance(chrono::Duration::seconds(300));
        step(&fx).await;
    }
    assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
}

#[tokio::test]
async fn fresh_path_needs_a_recorded_reservation() {
    let fx = fx();
    activate(&fx, "claude");
    step_unreserved(&fx).await;
    let c = only_clone(&fx, "foreman");
    end_session(&fx, &c, "cx", "codex");
    fx.herdr.restart(true, true);
    step_unreserved(&fx).await;
    let pane = token_pane(&fx, &c.id).await;
    fx.herdr.set_agent(&pane, None);
    keep_pane_id(&fx, &c.id, &pane);
    // A clone without a recorded reservation (the pre-D1 shape).
    assert!(the_clone(&fx, &c.id).key_reservation.is_none());
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    fx.herdr.clear_calls();
    fx.clock.advance(chrono::Duration::seconds(91));
    step_unreserved(&fx).await;
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert_eq!(relaunch_rows(&fx), 0);
    // With the reservation recorded the fresh launch follows.
    record_reservation(&fx, &c.id, Some("seat-1"));
    step_unreserved(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
}

#[tokio::test]
async fn fresh_path_unreachable_threads_launches_nothing() {
    let fx = fx();
    let (c, _) = non_resumable_after_cold_restart(&fx).await;
    // Threads did not answer since the restart (Disconnected / ServiceBusy): the fact is absent or stale.
    for fact_json in [
        serde_json::Value::Null,
        unresolved("seat-1", fx.clock.now() - chrono::Duration::seconds(30)),
    ] {
        seat_state(
            &fx,
            &c.id,
            json!({ "threads_seat": "seat-1", "fact": fact_json }),
        );
        fx.clock.advance(chrono::Duration::seconds(91));
        step(&fx).await;
        step(&fx).await;
        assert_eq!(relaunch_rows(&fx), 0);
        assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    }
}

#[tokio::test]
async fn fresh_path_agent_exit_without_restart_launches_nothing() {
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let c = only_clone(&fx, "foreman");
    end_session(&fx, &c, "cx", "codex");
    let pane = pane_of(&fx, &c);
    fx.herdr.set_agent(&pane, None);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    fx.herdr.clear_calls();
    for _ in 0..3 {
        fx.clock.advance(chrono::Duration::seconds(300));
        step(&fx).await;
    }
    assert_eq!(relaunch_rows(&fx), 0);
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
}

#[tokio::test]
async fn fresh_path_key_conflict_never_launches() {
    let fx = fx();
    let (c, pane) = non_resumable_after_cold_restart(&fx).await;
    let conflict = fact(
        "seat-1",
        SeatFactState::KeyConflict { pane: Some(pane) },
        fx.clock.now(),
    );
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-1", "fact": conflict }),
    );
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    step(&fx).await;
    assert_eq!(relaunch_rows(&fx), 0);
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
}

// -------------------------------------------------------------------------------------------------
// keyless clones (hg-ihi.2; spec G4): launch gates do not wait for a key reservation
// -------------------------------------------------------------------------------------------------

/// An active claude seat whose one clone is marked keyless, its pane created, no reservation recorded.
async fn keyless_claude(fx: &Fx, keyless: bool) -> CloneRecord {
    activate(fx, "claude");
    step_unreserved(fx).await;
    let c = only_clone(fx, "foreman");
    if keyless {
        seat_state(fx, &c.id, json!({ "keyless": true }));
    }
    only_clone(fx, "foreman")
}

#[tokio::test]
async fn keyless_clone_starts_without_a_reservation_and_without_the_key_env() {
    let fx = fx();
    let c = keyless_claude(&fx, true).await;
    assert!(c.keyless && c.key_reservation.is_none());
    step_unreserved(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert!(!has_key(&starts[0].env), "{:?}", starts[0].env);
    assert!(
        starts[0].env.iter().any(|(k, _)| k == "HERDR_GRAPH_CLONE"),
        "{:?}",
        starts[0].env
    );
    assert!(only_clone(&fx, "foreman").key_reservation.is_none());
    step_unreserved(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "exactly one launch");
}

#[tokio::test]
async fn keyed_clone_without_a_reservation_still_waits() {
    let fx = fx();
    let c = keyless_claude(&fx, false).await;
    assert!(!c.keyless);
    for _ in 0..3 {
        step_unreserved(&fx).await;
    }
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
}

#[tokio::test]
async fn keyless_restore_launches_without_a_key() {
    for keyless in [true, false] {
        let fx = fx();
        let c = keyless_claude(&fx, keyless).await;
        step_unreserved(&fx).await;
        let pane = pane_of(&fx, &c);
        fx.herdr.set_agent(&pane, None);
        let epoch = OpId::new();
        seat_state(
            &fx,
            &c.id,
            json!({
                "threads_seat": "seat-1",
                "intent": restore_intent("seat-1", &epoch, true, false),
                "drop_reservation": true,
            }),
        );
        fx.herdr.clear_calls();
        step_unreserved(&fx).await;
        let n = start_calls(&fx).len();
        assert_eq!(
            n,
            usize::from(keyless),
            "keyless={keyless}: {:?}",
            calls(&fx)
        );
        if keyless {
            assert!(!has_key(&start_calls(&fx)[0].env));
        }
    }
}

/// An undo-restored keyless clone (acknowledged Restore, bare pane, no launch on record) after its restore launch:
/// the agent checked in and exited with the pane open. Returns the clone, its pane and the epoch.
async fn undo_restored_exited(fx: &Fx, clear_intent: bool) -> (CloneRecord, HerdrPaneId, OpId) {
    let c = keyless_claude(fx, true).await;
    let pane = pane_of(fx, &c);
    // The pane is as undo leaves it: bare shell, no launch record of graph's.
    fx.journal
        .meta_delete(&planner::launched_key(&c.id))
        .unwrap();
    let epoch = OpId::new();
    seat_state(
        fx,
        &c.id,
        json!({
            "threads_seat": "seat-1",
            "intent": restore_intent("seat-1", &epoch, true, false),
            "fact": fact("seat-1", SeatFactState::Resolved { pane: pane.clone() }, fx.clock.now()),
        }),
    );
    fx.herdr.clear_calls();
    step_unreserved(fx).await;
    assert_eq!(
        start_calls(fx).len(),
        1,
        "the restore launch: {:?}",
        calls(fx)
    );
    assert!(matches!(
        the_clone(fx, &c.id).seat_intent,
        Some(SeatIntent::Restore {
            launched: Some(_),
            ..
        })
    ));
    // The agent checked in, then exited; the pane stays open.
    let c = the_clone(fx, &c.id);
    end_session(fx, &c, "abc", "claude");
    fx.herdr.set_agent(&pane, None);
    if clear_intent {
        admit_threads_seat(
            &*fx.w,
            &c.id,
            &SeatTransition::ClearOnReattach {
                epoch: epoch.clone(),
            },
        )
        .unwrap();
        fx.w.drain().unwrap();
        assert_eq!(the_clone(fx, &c.id).seat_intent, None);
    }
    fx.herdr.clear_calls();
    (c, pane, epoch)
}

#[tokio::test]
async fn undo_restored_agent_that_exits_is_relaunched() {
    // The agent reattached, so the Restore intent was cleared (ClearOnReattach) before it exited.
    let fx = fx();
    undo_restored_exited(&fx, true).await;
    for _ in 0..3 {
        step_unreserved(&fx).await;
    }
    assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
    assert!(!has_key(&start_calls(&fx)[0].env));
    // Like the adopted seat it was before the close: relaunched once, then left alone.
    fx.herdr.clear_calls();
    step_unreserved(&fx).await;
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
}

#[tokio::test]
async fn undo_restored_agent_whose_start_response_was_lost_is_relaunched_after_exit() {
    // The restore StartAgent goes through but its response is lost (Unknown); the re-run finds the agent on
    // the pane. It must not record `launched:` for the keyless clone, or the agent is never relaunched.
    for clear_intent in [true, false] {
        let fx = fx();
        let c = keyless_claude(&fx, true).await;
        let pane = pane_of(&fx, &c);
        fx.journal
            .meta_delete(&planner::launched_key(&c.id))
            .unwrap();
        let epoch = OpId::new();
        seat_state(
            &fx,
            &c.id,
            json!({
                "threads_seat": "seat-1",
                "intent": restore_intent("seat-1", &epoch, true, false),
                "fact": fact("seat-1", SeatFactState::Resolved { pane: pane.clone() }, fx.clock.now()),
            }),
        );
        fx.herdr.clear_calls();
        fx.herdr.fail_next("agent.start", Fault::LostResponse);
        step_unreserved(&fx).await;
        let ef = rows(&fx, EffectKind::StartAgent)
            .into_iter()
            .find(|r| r.status == EffectStatus::Unknown)
            .expect("the restore start is Unknown");
        // The re-run inspects the pane instead of launching again.
        step_unreserved(&fx).await;
        assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
        assert_eq!(
            fx.journal.get_effect(&ef.id).unwrap().unwrap().status,
            EffectStatus::Done
        );
        assert!(
            fx.journal
                .meta_get(&planner::launched_key(&c.id))
                .unwrap()
                .is_none(),
            "clear_intent={clear_intent}: a keyless restore launch records no launched:"
        );
        let marked = the_clone(&fx, &c.id).seat_intent;
        assert!(matches!(
            marked,
            Some(SeatIntent::Restore {
                launched: Some(_),
                ..
            })
        ));
        // The agent checked in, then exited; the pane stays open.
        let c = the_clone(&fx, &c.id);
        end_session(&fx, &c, "abc", "claude");
        fx.herdr.set_agent(&pane, None);
        if clear_intent {
            admit_threads_seat(
                &*fx.w,
                &c.id,
                &SeatTransition::ClearOnReattach {
                    epoch: epoch.clone(),
                },
            )
            .unwrap();
            fx.w.drain().unwrap();
        }
        fx.herdr.clear_calls();
        for _ in 0..3 {
            step_unreserved(&fx).await;
        }
        if clear_intent {
            // Relaunched once by the ordinary rule, like the adopted seat it was.
            assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
            assert!(!has_key(&start_calls(&fx)[0].env));
        } else {
            // The marked Restore still pending: the restore path never launches the epoch again.
            assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
            assert_eq!(the_clone(&fx, &c.id).seat_intent, marked);
        }
    }
}

#[tokio::test]
async fn adopted_keyless_clone_whose_agent_exits_is_relaunched() {
    // The control the undo-restored clone must match: no restore history, no launch on record.
    let fx = fx();
    let c = keyless_claude(&fx, true).await;
    let pane = pane_of(&fx, &c);
    fx.journal
        .meta_delete(&planner::launched_key(&c.id))
        .unwrap();
    fx.herdr.set_agent(&pane, None);
    fx.herdr.clear_calls();
    step_unreserved(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "{:?}", calls(&fx));
}

#[tokio::test]
async fn restore_epoch_launches_at_most_once_via_restore_path() {
    let fx = fx();
    let (c, _, epoch) = undo_restored_exited(&fx, false).await;
    let marked = the_clone(&fx, &c.id).seat_intent;
    for _ in 0..3 {
        step_unreserved(&fx).await;
    }
    // The intent is still the marked Restore (the clear has not landed): the restore path never launches it
    // again, and the ordinary rule leaves a pending Restore to it.
    assert!(start_calls(&fx).is_empty(), "{:?}", calls(&fx));
    assert_eq!(
        the_clone(&fx, &c.id).seat_intent,
        marked,
        "the epoch's launch mark is untouched: marked once, not re-marked"
    );
    // Marking again is refused: one restore launch per epoch (a re-mark would move the timestamp).
    fx.clock.advance(chrono::Duration::seconds(5));
    let _ = admit_threads_seat(
        &*fx.w,
        &c.id,
        &SeatTransition::MarkLaunched {
            epoch: epoch.clone(),
        },
    );
    let _ = fx.w.drain();
    assert_eq!(the_clone(&fx, &c.id).seat_intent, marked);
}

#[tokio::test]
async fn keyless_restart_resumes_after_grace() {
    let fx = fx();
    let c = keyless_claude(&fx, true).await;
    step_unreserved(&fx).await;
    end_session(&fx, &c, "abc", "claude");
    fx.herdr.restart(true, true);
    step_unreserved(&fx).await;
    let pane = token_pane(&fx, &c.id).await;
    fx.herdr.set_agent(&pane, None);
    keep_pane_id(&fx, &c.id, &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": "seat-abc", "fact": unresolved("seat-abc", fx.clock.now()) }),
    );
    fx.herdr.clear_calls();
    assert!(the_clone(&fx, &c.id).key_reservation.is_none());
    step_unreserved(&fx).await;
    assert!(start_calls(&fx).is_empty(), "inside the 90 s grace");
    fx.clock.advance(chrono::Duration::seconds(91));
    step_unreserved(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    assert_eq!(starts[0].env, agent_env(&c.id, false));
    assert!(!has_key(&starts[0].env));
}

/// Close effects planned over the live fixture once its records are retired in memory with `mech`: the clone
/// only (`whole == false`) or the whole teamspace with its seats and clones.
async fn closes_after_retiring(
    mech: crate::model::common::RetireMechanism,
    whole: bool,
) -> Vec<EffectKind> {
    use crate::model::common::{CloneLifecycle, Retirement};
    let fx = fx();
    activate(&fx, "claude");
    step(&fx).await;
    let snap = fx.herdr.snapshot().await.unwrap();
    let mut d = super::desired::DesiredRuntime::load(&view(&fx), &fx.deps.instance).unwrap();
    assert!(
        !d.panes.is_empty() && !d.workspaces.is_empty(),
        "the fixture is live"
    );
    let retirement = Retirement {
        op: OpId::new(),
        action: None,
        at: t0(),
        mechanism: mech,
    };
    for c in d.clones.values_mut() {
        c.lifecycle = CloneLifecycle::Retired;
        c.retired = Some(retirement.clone());
    }
    d.panes.clear();
    if whole {
        for s in d.seats.values_mut() {
            s.lifecycle = Lifecycle::Retired;
            s.retired = Some(retirement.clone());
        }
        for t in d.teamspaces.values_mut() {
            t.lifecycle = Lifecycle::Retired;
            t.retired = Some(retirement.clone());
        }
        d.tabs.clear();
        d.workspaces.clear();
    }
    super::planner::plan_effects(&d, &snap, &fx.journal, fx.clock.now())
        .into_iter()
        .map(|p| p.record.kind)
        .filter(|k| {
            matches!(
                k,
                EffectKind::ClosePane | EffectKind::CloseTab | EffectKind::CloseWorkspace
            )
        })
        .collect()
}

#[tokio::test]
async fn released_clone_pane_and_teamspace_workspace_are_never_closed() {
    use crate::model::common::RetireMechanism as M;
    // Controls: a user retirement closes the pane, and the workspace of a retired teamspace.
    assert!(
        closes_after_retiring(M::UserCli, false)
            .await
            .iter()
            .any(|k| matches!(k, EffectKind::ClosePane | EffectKind::CloseTab))
    );
    assert!(
        closes_after_retiring(M::UserCli, true)
            .await
            .contains(&EffectKind::CloseWorkspace)
    );
    // Released: graph forgot them, so nothing in Herdr closes.
    assert_eq!(closes_after_retiring(M::Released, false).await, vec![]);
    assert_eq!(closes_after_retiring(M::Released, true).await, vec![]);
}

// -------------------------------------------------------------------------------------------------
// restart rebind and the keyless start gate (hg-lnw.13, spec §4)
// -------------------------------------------------------------------------------------------------

use crate::ports::threads::{SeatStatus, ThreadsSeatRef};
use crate::reconcile::planner::{
    rebind_refused_in, rebind_refused_key, seat_unresolved_in, seat_unresolved_key,
};
use crate::threads::fake::{FakeThreads, FakeThreadsSeatView};

const HELD_SEAT: &str = "seat-1";

/// A foreman clone after a cold Herdr restart with threads on the fakes (the resurrect model on): its seat is
/// held for the restart (reads `Unresolved`, saved pane = the clone's pane), graph's fact for it is a fresh
/// `Unresolved` read, and no step has run since.
struct Restarted {
    fx: Fx,
    keyless: bool,
    threads: Arc<FakeThreads>,
    view: Arc<FakeThreadsSeatView>,
    clone: CloneRecord,
    pane: HerdrPaneId,
}

/// What the clone had before the restart.
#[derive(Clone, Copy, PartialEq)]
enum Had {
    /// An agent whose session `abc` ended.
    Session,
    /// An agent graph launched whose session was never captured (`launched:` meta only).
    LaunchedOnly,
    /// No agent was ever started: no session and no `launched:` meta.
    Nothing,
}

async fn restarted(keyless: bool, had: Had, harness: &str) -> Restarted {
    let fx = fx();
    let threads = Arc::new(FakeThreads::new());
    let map = Arc::new(crate::threads::mapping::FakePaneSeatMap::new());
    let view = Arc::new(FakeThreadsSeatView::new());
    activate(&fx, harness);
    if keyless {
        // As `keyless_claude`: the clone is adopted before any key is reserved, so threads reserves none.
        step_unreserved(&fx).await;
        seat_state(
            &fx,
            &only_clone(&fx, "foreman").id,
            json!({ "keyless": true }),
        );
        crate::threads::register_with(&fx.rec, threads.clone(), map, view.clone());
        step_unreserved(&fx).await;
    } else {
        crate::threads::register_with(&fx.rec, threads.clone(), map, view.clone());
        steps(&fx, 3).await;
    }
    threads.enable_resurrect(view.clone(), fx.clock.clone());
    let c = only_clone(&fx, "foreman");
    if had == Had::Session {
        end_session(&fx, &c, "abc", harness);
    }
    if had == Had::Nothing {
        let _ = fx
            .journal
            .meta_delete(&crate::reconcile::planner::launched_key(&c.id));
    }
    if had == Had::Nothing {
        // Seated before the restart, never launched: the pre-restart fact (Resolved, stale) is in hand when
        // the restart is first seen, so the ordinary start rule meets the keyless gate in that very step.
        seat_state(
            &fx,
            &c.id,
            json!({ "threads_seat": HELD_SEAT,
                    "fact": fact(HELD_SEAT, SeatFactState::Resolved { pane: pane_of(&fx, &c) }, fx.clock.now()) }),
        );
    }
    let pane = if keyless {
        // `cold_restart` records key reservations; an adopted clone has none.
        fx.herdr.restart(true, true);
        step_unreserved(&fx).await;
        let pane = token_pane(&fx, &c.id).await;
        fx.herdr.set_agent(&pane, None);
        fx.herdr.clear_calls();
        pane
    } else {
        cold_restart(&fx, &c.id).await
    };
    keep_pane_id(&fx, &c.id, &pane);
    if had == Had::Nothing {
        let _ = fx
            .journal
            .meta_delete(&crate::reconcile::planner::launched_key(&c.id));
    }
    threads.hold_for_restart(&ThreadsSeatRef(HELD_SEAT.into()), &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "threads_seat": HELD_SEAT, "fact": unresolved(HELD_SEAT, fx.clock.now()) }),
    );
    fx.herdr.clear_calls();
    Restarted {
        keyless,
        clone: the_clone(&fx, &c.id),
        fx,
        threads,
        view,
        pane,
    }
}

impl Restarted {
    /// One reconcile step; keyless clones record no key reservation (as `keyless_claude`'s tests).
    async fn step(&self) -> StepReport {
        if self.keyless {
            step_unreserved(&self.fx).await
        } else {
            step(&self.fx).await
        }
    }

    /// Observer stand-in: the fact graph holds now mirrors what the seat view reads.
    fn observe(&self) {
        let state = match self.view.status(&ThreadsSeatRef(HELD_SEAT.into())) {
            Some(SeatStatus::Resolved { pane }) => SeatFactState::Resolved { pane },
            _ => SeatFactState::Unresolved,
        };
        seat_state(
            &self.fx,
            &self.clone.id,
            json!({ "fact": fact(HELD_SEAT, state, self.fx.clock.now()) }),
        );
    }

    fn rebinds(&self) -> usize {
        self.threads.call_count("rebind_held_seat")
    }

    fn advance(&self, secs: i64) {
        self.fx.clock.advance(chrono::Duration::seconds(secs));
    }

    fn seat_is_placed(&self) -> bool {
        self.view.status(&ThreadsSeatRef(HELD_SEAT.into()))
            == Some(SeatStatus::Resolved {
                pane: self.pane.clone(),
            })
    }

    fn refused(&self) -> Option<String> {
        let changed = crate::reconcile::planner::incarnation_changed_at(&self.fx.journal).unwrap();
        rebind_refused_in(&self.fx.journal, &self.clone.id, changed)
    }
}

#[tokio::test]
async fn restart_keyed_session_seat_rebinds_and_resumes_without_waiting() {
    // Rows 1-2: the rebind runs; the keyed relaunch is the ordinary one (waits the grace, not the rebind).
    for had in [Had::Session, Had::LaunchedOnly] {
        let r = restarted(false, had, "claude").await;
        r.step().await;
        assert_eq!(r.rebinds(), 1);
        assert!(r.seat_is_placed());
        assert_eq!(relaunch_rows(&r.fx), 1);
        assert!(start_calls(&r.fx).is_empty(), "inside the 90 s grace");
        r.advance(91);
        r.step().await;
        let starts = start_calls(&r.fx);
        assert_eq!(starts.len(), 1, "{:?}", calls(&r.fx));
        assert_eq!(
            starts[0].args,
            if had == Had::Session {
                vec!["--resume", "abc"]
            } else {
                Vec::<&str>::new()
            }
        );
        assert_eq!(starts[0].env, agent_env(&r.clone.id, true));
    }
}

#[tokio::test]
async fn restart_keyless_session_seat_waits_for_placement_then_resumes() {
    // Row 3: the rebind places the seat at once, yet the occupant relaunch keeps its whole 90 s grace.
    let r = restarted(true, Had::Session, "claude").await;
    r.step().await;
    assert_eq!(r.rebinds(), 1);
    assert!(r.seat_is_placed());
    r.observe();
    r.advance(60);
    r.observe();
    r.step().await;
    assert!(
        start_calls(&r.fx).is_empty(),
        "placement does not release a relaunch"
    );
    r.advance(31);
    r.step().await;
    let starts = start_calls(&r.fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&r.fx));
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    assert_eq!(starts[0].pane, r.pane);
    assert!(!has_key(&starts[0].env));
}

#[tokio::test]
async fn restart_keyless_no_session_starts_fresh_on_the_original_seat() {
    // Row 4: an adopted agent with no captured session: rebind, then a fresh start on the original seat.
    let r = restarted(true, Had::LaunchedOnly, "claude").await;
    r.step().await;
    assert_eq!(r.rebinds(), 1);
    r.observe();
    assert_eq!(
        relaunch_rows(&r.fx),
        1,
        "covered by the restart rule (§4.3)"
    );
    r.advance(91);
    r.step().await;
    let starts = start_calls(&r.fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&r.fx));
    assert!(starts[0].args.is_empty(), "{:?}", starts[0].args);
    assert_eq!(starts[0].pane, r.pane);
    assert!(!has_key(&starts[0].env));
    assert!(r.seat_is_placed(), "the agent enrolls on the original seat");
}

#[tokio::test]
async fn restart_shell_seat_is_rebound_and_nothing_launches() {
    // Row 5: a graph-created shell seat is placed; no agent is ever started for it.
    let r = restarted(false, Had::Nothing, "shell").await;
    r.step().await;
    assert_eq!(r.rebinds(), 1);
    assert!(r.seat_is_placed());
    r.advance(300);
    r.observe();
    r.step().await;
    assert!(start_calls(&r.fx).is_empty(), "{:?}", calls(&r.fx));
    assert_eq!(relaunch_rows(&r.fx), 0);
    assert_eq!(r.rebinds(), 1);
}

#[tokio::test]
async fn restart_never_observed_keyed_clone_rebinds_then_starts_fresh_keyed() {
    // Row 7: `launched:` meta, no session: treated as had-agent (§4.3).
    let r = restarted(false, Had::LaunchedOnly, "claude").await;
    r.step().await;
    assert_eq!(r.rebinds(), 1);
    assert_eq!(relaunch_rows(&r.fx), 1);
    assert!(start_calls(&r.fx).is_empty());
    r.advance(91);
    r.step().await;
    let starts = start_calls(&r.fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&r.fx));
    assert!(starts[0].args.is_empty());
    assert_eq!(starts[0].env, agent_env(&r.clone.id, true));
    r.advance(300);
    r.step().await;
    assert_eq!(start_calls(&r.fx).len(), 1, "one start per incarnation");
}

#[tokio::test]
async fn restart_never_observed_keyless_clone_starts_after_placement() {
    // Row 8: no agent ever, no `launched:` meta: the fresh start waits for the seat, and opens on placement.
    let r = restarted(true, Had::Nothing, "claude").await;
    r.threads.set_reconcile_pending(true);
    r.step().await;
    assert!(
        start_calls(&r.fx).is_empty(),
        "seat not placed: {:?}",
        calls(&r.fx)
    );
    assert!(!r.seat_is_placed());
    r.threads.set_reconcile_pending(false);
    r.advance(10);
    r.step().await;
    assert!(r.seat_is_placed());
    r.observe();
    r.advance(10);
    r.step().await;
    let starts = start_calls(&r.fx);
    assert_eq!(
        starts.len(),
        1,
        "opened early, at 20 s of the grace: {:?}",
        calls(&r.fx)
    );
    assert!(!has_key(&starts[0].env));
}

#[tokio::test]
async fn restart_missing_pane_keeps_resume_blocked() {
    // Row 9: the last pane is gone; no rebind is emitted and the resume_blocked row stays.
    let r = restarted(false, Had::Session, "claude").await;
    seat_state(&r.fx, &r.clone.id, json!({ "bound_pane": "p-gone" }));
    r.advance(91);
    r.step().await;
    assert_eq!(r.rebinds(), 0);
    assert!(start_calls(&r.fx).is_empty());
    assert_eq!(relaunch_rows(&r.fx), 0);
    assert!(
        r.fx.journal
            .meta_get(&crate::reconcile::planner::resume_blocked_key(&r.clone.id))
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn threads_lag_stale_resolved_then_unresolved_emits_on_unresolved() {
    let r = restarted(true, Had::Nothing, "claude").await;
    let seat = ThreadsSeatRef(HELD_SEAT.into());
    // Threads has not caught up: the fact still reads Resolved on the pane, read after the restart.
    seat_state(
        &r.fx,
        &r.clone.id,
        json!({ "fact": fact(HELD_SEAT, SeatFactState::Resolved { pane: r.pane.clone() }, r.fx.clock.now()) }),
    );
    r.advance(20);
    r.step().await;
    assert_eq!(r.rebinds(), 0, "a stale Resolved read emits nothing");
    assert!(
        start_calls(&r.fx).is_empty(),
        "and the keyless gate stays closed"
    );
    let changed = crate::reconcile::planner::incarnation_changed_at(&r.fx.journal).unwrap();
    assert!(!seat_unresolved_in(&r.fx.journal, &r.clone.id, changed));
    // The first read after threads notices the restart: Unresolved. The rebind is refused once (busy).
    r.threads.set_reconcile_pending(true);
    seat_state(
        &r.fx,
        &r.clone.id,
        json!({ "fact": unresolved(HELD_SEAT, r.fx.clock.now()) }),
    );
    r.step().await;
    assert_eq!(r.rebinds(), 1, "emitted on the Unresolved read");
    assert!(seat_unresolved_in(&r.fx.journal, &r.clone.id, changed));
    assert!(
        start_calls(&r.fx).is_empty(),
        "the keyless relaunch waits for placement"
    );
    // Placed: the Resolved read is now fresh, and the start opens.
    r.threads.set_reconcile_pending(false);
    r.advance(10);
    r.step().await;
    assert_eq!(
        r.view.status(&seat),
        Some(SeatStatus::Resolved {
            pane: r.pane.clone()
        })
    );
    r.observe();
    r.advance(10);
    r.step().await;
    assert_eq!(start_calls(&r.fx).len(), 1, "{:?}", calls(&r.fx));
}

#[tokio::test]
async fn always_erroring_rebind_keyless_relaunch_proceeds_at_grace() {
    for had in [Had::Session, Had::Nothing] {
        let r = restarted(true, had, "claude").await;
        r.threads.set_reconcile_pending(true);
        r.step().await;
        r.advance(80);
        r.step().await;
        assert!(start_calls(&r.fx).is_empty(), "inside the grace");
        r.advance(11);
        r.step().await;
        let starts = start_calls(&r.fx);
        assert_eq!(starts.len(), 1, "{:?}", calls(&r.fx));
        assert!(!r.seat_is_placed());
        assert!(r.rebinds() >= 1);
        assert_eq!(r.refused(), None, "a transient error is not a refusal");
    }
}

#[tokio::test]
async fn never_emitted_rebind_keyless_start_proceeds_at_grace() {
    // The service answers nothing (disconnected): no rebind lands, the start still opens at the grace.
    let r = restarted(true, Had::Nothing, "claude").await;
    r.threads.disconnect();
    r.step().await;
    r.advance(80);
    r.step().await;
    assert!(start_calls(&r.fx).is_empty());
    r.advance(11);
    r.step().await;
    assert_eq!(start_calls(&r.fx).len(), 1, "{:?}", calls(&r.fx));
    assert_eq!(
        r.threads.call_count("rebind_held_seat"),
        0,
        "no call got through"
    );
}

/// A retryable `Unreachable` refusal (what every graph-local failure on the restore path becomes) records no
/// `rebind_refused` meta; once threads is reachable the next pass in the same incarnation issues the rebind and
/// places the seat (hg-lnw.24).
#[tokio::test]
async fn unreachable_rebind_is_retried_in_the_same_incarnation() {
    let r = restarted(true, Had::Session, "claude").await;
    let changed = crate::reconcile::planner::incarnation_changed_at(&r.fx.journal).unwrap();
    r.threads.disconnect();
    r.step().await;
    let row = rows(
        &r.fx,
        EffectKind::Custom(crate::threads::effects::REBIND_KIND.into()),
    );
    assert_eq!(row.len(), 1, "the rebind was attempted");
    assert_eq!(
        row[0].last_error.as_deref(),
        Some("rebind refused: unreachable")
    );
    assert_eq!(r.refused(), None, "a retryable refusal is not recorded");
    assert!(!r.seat_is_placed());
    r.threads.reconnect();
    for _ in 0..4 {
        r.advance(60);
        r.step().await;
        if r.seat_is_placed() {
            break;
        }
    }
    assert!(r.seat_is_placed());
    assert_eq!(r.rebinds(), 1, "the retried call got through once");
    assert_eq!(r.refused(), None);
    assert_eq!(
        crate::reconcile::planner::incarnation_changed_at(&r.fx.journal),
        Some(changed),
        "same incarnation"
    );
}

#[tokio::test]
async fn never_unresolved_seat_fresh_keyless_start_waits_full_grace() {
    // Accepted behaviour (spec §4): graph never read Unresolved (threads placed the seat first), so a stale
    // Resolved read cannot be told from a fresh one and the fresh start waits the full grace.
    let r = restarted(true, Had::Nothing, "claude").await;
    r.view.set(
        &ThreadsSeatRef(HELD_SEAT.into()),
        SeatStatus::Resolved {
            pane: r.pane.clone(),
        },
    );
    r.observe();
    r.step().await;
    assert_eq!(r.rebinds(), 0);
    r.advance(60);
    r.observe();
    r.step().await;
    assert!(start_calls(&r.fx).is_empty(), "{:?}", calls(&r.fx));
    r.advance(31);
    r.observe();
    r.step().await;
    assert_eq!(start_calls(&r.fx).len(), 1, "{:?}", calls(&r.fx));
}

#[tokio::test]
async fn late_rebind_after_grace_places_the_seat() {
    let r = restarted(true, Had::Session, "claude").await;
    r.threads.set_reconcile_pending(true);
    r.step().await;
    r.advance(91);
    r.step().await;
    assert_eq!(
        start_calls(&r.fx).len(),
        1,
        "the relaunch went ahead at the grace"
    );
    assert!(!r.seat_is_placed());
    r.observe();
    assert_eq!(r.held_rows().len(), 1, "held past the grace");
    let before = r.rebinds();
    // Threads recovers; the rebind kept retrying past the grace while the fact reads Unresolved.
    r.threads.set_reconcile_pending(false);
    for _ in 0..4 {
        r.advance(60);
        r.step().await;
        if r.seat_is_placed() {
            break;
        }
    }
    assert!(r.seat_is_placed(), "calls: {} -> {}", before, r.rebinds());
    r.observe();
    assert_eq!(
        the_clone(&r.fx, &r.clone.id).seat_fact.map(|f| f.state),
        Some(SeatFactState::Resolved {
            pane: r.pane.clone()
        })
    );
    assert_eq!(r.refused(), None);
    assert!(r.held_rows().is_empty(), "restart_held clears once placed");
    assert_eq!(
        start_calls(&r.fx).len(),
        1,
        "the agent was not started again"
    );
}

#[tokio::test]
async fn definitive_rebind_refusal_records_once_and_is_not_retried() {
    let r = restarted(true, Had::Session, "claude").await;
    r.threads.set_foreign_key(&ThreadsSeatRef(HELD_SEAT.into()));
    r.step().await;
    assert_eq!(r.rebinds(), 1);
    let changed = crate::reconcile::planner::incarnation_changed_at(&r.fx.journal).unwrap();
    assert_eq!(r.refused().as_deref(), Some("unauthorized"));
    let raw =
        r.fx.journal
            .meta_get(&rebind_refused_key(&r.clone.id))
            .unwrap()
            .unwrap();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(v["incarnation"], changed.to_rfc3339());
    assert_eq!(v["reason"], "unauthorized");
    for _ in 0..4 {
        r.advance(30);
        r.observe();
        r.step().await;
    }
    assert_eq!(r.rebinds(), 1, "not retried in this incarnation");
    assert_eq!(
        r.fx.journal
            .meta_get(&rebind_refused_key(&r.clone.id))
            .unwrap()
            .as_deref(),
        Some(raw.as_str()),
        "recorded once"
    );
    // A refused rebind does not block the relaunch.
    assert_eq!(start_calls(&r.fx).len(), 1, "{:?}", calls(&r.fx));
}

#[tokio::test]
async fn rebind_not_found_is_recorded_as_refused() {
    // The held seat's saved pane is another pane: NotFound is a definitive refusal (spec §1 wins over §4.2).
    let r = restarted(true, Had::Session, "claude").await;
    r.threads.hold_for_restart(
        &ThreadsSeatRef(HELD_SEAT.into()),
        &HerdrPaneId("p-elsewhere".into()),
    );
    r.step().await;
    assert_eq!(r.rebinds(), 1);
    assert_eq!(r.refused().as_deref(), Some("not_found"));
    r.step().await;
    assert_eq!(r.rebinds(), 1);
}

#[tokio::test]
async fn rebind_already_resolved_is_done() {
    let r = restarted(true, Had::Session, "claude").await;
    // Threads placed the seat on the pane between graph's read and the call.
    r.view.set(
        &ThreadsSeatRef(HELD_SEAT.into()),
        SeatStatus::Resolved {
            pane: r.pane.clone(),
        },
    );
    r.step().await;
    assert_eq!(r.rebinds(), 1);
    assert_eq!(r.refused(), None, "already placed is not a refusal");
    let done = rows(
        &r.fx,
        EffectKind::Custom(crate::threads::effects::REBIND_KIND.into()),
    );
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].status, EffectStatus::Done);
}

#[tokio::test]
async fn ordinary_restart_refuses_no_rebind() {
    for keyless in [false, true] {
        let r = restarted(keyless, Had::Session, "claude").await;
        r.step().await;
        r.observe();
        r.advance(91);
        r.step().await;
        assert_eq!(r.rebinds(), 1);
        assert_eq!(r.refused(), None);
        assert!(
            r.fx.journal
                .meta_get(&rebind_refused_key(&r.clone.id))
                .unwrap()
                .is_none(),
            "no rebind_refused meta"
        );
    }
}

#[tokio::test]
async fn first_unresolved_read_records_seat_unresolved() {
    let r = restarted(false, Had::Session, "claude").await;
    assert_eq!(
        r.fx.journal
            .meta_get(&seat_unresolved_key(&r.clone.id))
            .unwrap(),
        None
    );
    r.step().await;
    let changed = crate::reconcile::planner::incarnation_changed_at(&r.fx.journal).unwrap();
    assert_eq!(
        r.fx.journal
            .meta_get(&seat_unresolved_key(&r.clone.id))
            .unwrap(),
        Some(changed.to_rfc3339())
    );
    // A later Resolved read never clears it.
    r.observe();
    r.step().await;
    assert!(seat_unresolved_in(&r.fx.journal, &r.clone.id, changed));
}

#[tokio::test]
async fn keyless_relaunch_occupant_is_not_released_by_placement() {
    let r = restarted(true, Had::Session, "claude").await;
    r.step().await;
    assert!(r.seat_is_placed());
    r.observe();
    r.advance(5);
    r.step().await;
    assert_eq!(relaunch_rows(&r.fx), 1);
    assert!(
        start_calls(&r.fx).is_empty(),
        "placed, still inside the grace"
    );
    r.advance(90);
    r.step().await;
    assert_eq!(start_calls(&r.fx).len(), 1);
}

#[tokio::test]
async fn undo_then_restart_rebinds_and_relaunches_once() {
    // Undo: the Restore launch ran and its mark is on record; then Herdr restarts before the agent reattaches.
    let fx = fx();
    let threads = Arc::new(FakeThreads::new());
    let map = Arc::new(crate::threads::mapping::FakePaneSeatMap::new());
    let view = Arc::new(FakeThreadsSeatView::new());
    crate::threads::register_with(&fx.rec, threads.clone(), map, view.clone());
    threads.enable_resurrect(view.clone(), fx.clock.clone());
    let epoch = OpId::new();
    let (c, _) = restored_clone(&fx, &epoch).await;
    step(&fx).await;
    assert_eq!(start_calls(&fx).len(), 1, "the restore launch");
    fx.clock.advance(chrono::Duration::seconds(30));
    let pane = cold_restart(&fx, &c.id).await;
    keep_pane_id(&fx, &c.id, &pane);
    threads.hold_for_restart(&ThreadsSeatRef("seat-1".into()), &pane);
    seat_state(
        &fx,
        &c.id,
        json!({ "fact": unresolved("seat-1", fx.clock.now()) }),
    );
    step(&fx).await;
    assert_eq!(threads.call_count("rebind_held_seat"), 1);
    assert!(start_calls(&fx).is_empty(), "inside the grace");
    fx.clock.advance(chrono::Duration::seconds(91));
    step(&fx).await;
    let starts = start_calls(&fx);
    assert_eq!(starts.len(), 1, "{:?}", calls(&fx));
    assert_eq!(starts[0].args, ["--resume", "abc"]);
    fx.herdr.clear_calls();
    for _ in 0..3 {
        fx.clock.advance(chrono::Duration::seconds(120));
        step(&fx).await;
    }
    assert!(start_calls(&fx).is_empty(), "relaunched exactly once");
    assert_eq!(
        threads.call_count("rebind_held_seat"),
        1,
        "rebound exactly once"
    );
}

// -------------------------------------------------------------------------------------------------
// clones.restart_held (hg-lnw.11, spec §4.5)
// -------------------------------------------------------------------------------------------------

impl Restarted {
    /// The `restart_held` rows of the clones status at the fake clock's now.
    fn held_rows(&self) -> Vec<serde_json::Value> {
        let st = crate::daemon::clone_status::clone_status_at(
            &view(&self.fx),
            &self.fx.journal,
            self.fx.clock.now(),
        );
        st["restart_held"].as_array().unwrap().clone()
    }

    fn remedy(&self) -> String {
        format!(
            "herdr-threads human seat rebind {HELD_SEAT} --pane {} --operator",
            self.pane.0
        )
    }
}

#[tokio::test]
async fn restart_held_row_after_grace_when_rebind_refused() {
    let r = restarted(true, Had::Session, "claude").await;
    r.threads.set_foreign_key(&ThreadsSeatRef(HELD_SEAT.into()));
    r.step().await;
    assert_eq!(r.refused().as_deref(), Some("unauthorized"));
    assert!(r.held_rows().is_empty(), "inside the grace");
    r.advance(89);
    r.observe();
    r.step().await;
    assert!(r.held_rows().is_empty(), "89 s");
    r.advance(2);
    r.observe();
    r.step().await;
    let rows = r.held_rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["clone"], r.clone.id.to_string());
    assert_eq!(rows[0]["seat"], HELD_SEAT);
    assert_eq!(rows[0]["pane"], r.pane.0);
    assert_eq!(rows[0]["reason"], "rebind refused: unauthorized");
    assert_eq!(rows[0]["remedy"], r.remedy());
    // The operator resolves the seat: the row clears.
    r.view.set(
        &ThreadsSeatRef(HELD_SEAT.into()),
        SeatStatus::Resolved {
            pane: r.pane.clone(),
        },
    );
    r.observe();
    r.step().await;
    assert!(r.held_rows().is_empty(), "cleared once the seat resolves");
}

#[tokio::test]
async fn restart_held_row_after_grace_when_rebind_errors() {
    let r = restarted(true, Had::Session, "claude").await;
    r.threads.set_reconcile_pending(true);
    r.step().await;
    r.advance(91);
    r.observe();
    r.step().await;
    assert!(r.rebinds() >= 1);
    assert_eq!(r.refused(), None);
    let rows = r.held_rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["reason"], "rebind did not complete");
    assert_eq!(rows[0]["remedy"], r.remedy());
}

#[tokio::test]
async fn restart_held_row_after_grace_when_rebind_never_attempted() {
    let r = restarted(true, Had::Session, "claude").await;
    r.threads.disconnect();
    r.step().await;
    r.advance(91);
    r.observe();
    r.step().await;
    assert_eq!(r.rebinds(), 0, "no call got through");
    let rows = r.held_rows();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["reason"], "rebind did not complete");
}

#[tokio::test]
async fn no_restart_held_row_when_rebind_succeeds() {
    let r = restarted(true, Had::Session, "claude").await;
    r.step().await;
    assert!(r.seat_is_placed());
    r.observe();
    r.advance(120);
    r.observe();
    r.step().await;
    assert!(r.held_rows().is_empty());
}

#[tokio::test]
async fn no_restart_held_row_when_seat_resolves_by_itself() {
    let r = restarted(true, Had::Session, "claude").await;
    r.threads.set_busy(true);
    r.step().await;
    // Threads places the seat without graph's help (the agent checked in).
    r.view.set(
        &ThreadsSeatRef(HELD_SEAT.into()),
        SeatStatus::Resolved {
            pane: r.pane.clone(),
        },
    );
    r.advance(120);
    r.observe();
    r.step().await;
    assert!(r.held_rows().is_empty());
}
