//! Undo tests: a real writer, git store, journal, plan engine, core + template + undo kinds and the observer's
//! cascade mutation, so cascades are produced by committing `observed.cascade` requests directly.
use super::candidates::{list_candidates, render_list};
use super::preview::CLOSES_PANE_WARNING;
use super::register_kinds;
use crate::daemon::registry::CallerInfo;
use crate::journal::{Journal, OpRow};
use crate::model::action::{ActionKind, ActionRecord};
use crate::model::application::ApplicationRecord;
use crate::model::change::{ChangeRequest, RequestKind, Requester};
use crate::model::clone::CloneRecord;
use crate::model::common::{
    AppLifecycle, Availability, Binding, CloneLifecycle, Lifecycle, Occupant, RetireMechanism,
    Runtime,
};
use crate::model::harness::Harness;
use crate::model::operation::OpState;
use crate::model::seat::SeatRecord;
use crate::model::teamspace::TeamspaceRecord;
use crate::model::template::TemplateRecord;
use crate::model::{
    ActionId, AnyId, CloneId, HerdrPaneId, HerdrTabId, HerdrWorkspaceId, MemberId, NsId, PlanId,
    SeatId,
};
use crate::observe::classify::CascadeRule;
use crate::observe::mutations::cascade_request;
use crate::plan::commands::{PlanDeps, admit_apply, create_plan};
use crate::plan::core_kinds::register_core_kinds;
use crate::plan::kind::KindRegistry;
use crate::plan::store::PlanStore;
use crate::plan::types::StoredPlan;
use crate::ports::clock::{Clock, ManualClock};
use crate::ports::store::Store;
use crate::ports::writer::Writer;
use crate::store::GitStore;
use crate::store::init::init_instance;
use crate::store::layout;
use crate::store::record::read_toml;
use crate::store::tree::CommitView;
use crate::templates::register_kinds as register_template_kinds;
use crate::writer::{
    Applied, Mutation, MutationCx, MutationError, MutationRegistry, WriterConfig, WriterCore,
};
use chrono::TimeZone;
use serde_json::json;
use std::sync::Arc;

// ---------------------------------------------------------------------------------------------
// fixture
// ---------------------------------------------------------------------------------------------

fn t0() -> crate::model::Timestamp {
    chrono::Utc.with_ymd_and_hms(2026, 10, 2, 12, 0, 0).unwrap()
}

/// Test-only clone patch: `pane` binds the clone to that pane (present), `occupy` gives it a running session.
/// Stands in for what the reconciler and the observer write.
struct Patch;
impl Mutation for Patch {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<Applied, MutationError> {
        let a = &cx.request.args;
        let clone = CloneId::parse(a["clone"].as_str().unwrap())
            .map_err(|e| MutationError::Bug(e.to_string()))?;
        let loc = cx
            .tree
            .locate(&clone.to_any())?
            .ok_or_else(|| MutationError::Bug("no clone".into()))?;
        let mut rec: CloneRecord = cx
            .tree
            .read_record(&loc.record_path)?
            .ok_or_else(|| MutationError::Bug("no clone".into()))?;
        if let Some(p) = a.get("pane").and_then(|v| v.as_str()) {
            rec.runtime = Runtime {
                availability: Availability::Present,
                bound: Some(Binding {
                    token: Some("hg=test".into()),
                    workspace_id: Some(HerdrWorkspaceId("w1".into())),
                    tab_id: Some(HerdrTabId("t1".into())),
                    pane_id: Some(HerdrPaneId(p.into())),
                    terminal_id: None,
                    incarnation: Default::default(),
                }),
                observed_at: Some(cx.now),
            };
        }
        if a.get("occupy").is_some() {
            rec.occupant = Some(Occupant {
                native_session: NsId::new(),
                harness: Harness::Claude,
                since: cx.now,
            });
        }
        if a.get("keyless").is_some() {
            rec.keyless = true;
        }
        if let Some(state) = a.get("fact") {
            rec.seat_fact = Some(crate::model::clone::SeatFact {
                seat: rec.threads_seat.clone().unwrap(),
                state: serde_json::from_value(state.clone()).unwrap(),
                read_at: cx.now,
            });
        }
        cx.tree.put_record(loc.record_path, &mut rec)?;
        Ok(Applied {
            summary: "patch".into(),
            action: None,
        })
    }
}

struct Fx {
    _tmp: tempfile::TempDir,
    docs: std::path::PathBuf,
    deps: PlanDeps,
    w: Arc<WriterCore>,
    store: Arc<GitStore>,
    clock: Arc<ManualClock>,
    n: std::cell::Cell<u32>,
}

/// Fixture whose graph already names a (nonexistent) node manager, so first-seat assignment never fires.
fn fx() -> Fx {
    fx_with_opt_out(true)
}

/// Fixture on a pristine graph: no node manager, no seats.
fn fx_fresh() -> Fx {
    fx_with_opt_out(false)
}

fn fx_with_opt_out(opt_out: bool) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("inst");
    let docs = tmp.path().join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    init_instance(&root).unwrap();
    if opt_out {
        crate::plan::managers::testing::opt_out(&root);
    }
    let mut kinds = KindRegistry::default();
    register_core_kinds(&mut kinds);
    register_template_kinds(&mut kinds);
    register_kinds(&mut kinds);
    let kinds = Arc::new(kinds);
    let plans = Arc::new(PlanStore::new(root.join(".graph-local/plans")));
    let journal = Arc::new(Journal::open(&Journal::path_in(&root)).unwrap());
    let mut reg = MutationRegistry::default();
    reg.register("bookkeeping.patch", Arc::new(Patch));
    reg.register(
        crate::plan::managers::reparent::testing::SET_POINTER_KEY,
        Arc::new(crate::plan::managers::reparent::testing::SetPointer),
    );
    reg.register(
        crate::plan::managers::testing::SET_NODE_MANAGER_KEY,
        Arc::new(crate::plan::managers::testing::SetNodeManager),
    );
    kinds.register_mutations(&mut reg, plans.clone(), journal.clone());
    crate::observe::register_mutations(&mut reg);
    crate::reconcile::register_mutations(&mut reg);
    crate::threads::register_mutations(&mut reg);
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
        journal,
        writer: w.clone(),
        clock: clock.clone(),
        instance: root,
    };
    Fx {
        _tmp: tmp,
        docs,
        deps,
        w,
        store,
        clock,
        n: std::cell::Cell::new(0),
    }
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_owned).collect()
}

fn caller(pane: Option<&str>) -> CallerInfo {
    CallerInfo {
        pane_id: pane.map(str::to_owned),
        ..CallerInfo::default()
    }
}

fn plan_as(fx: &Fx, change: &str, pane: Option<&str>) -> StoredPlan {
    let v = create_plan(&fx.deps, &caller(pane), words(change))
        .unwrap_or_else(|e| panic!("{change}: {}", e.message));
    let id: PlanId = v["plan_id"].as_str().unwrap().parse().unwrap();
    fx.deps.plans.get(&id).unwrap().unwrap()
}

fn plan(fx: &Fx, change: &str) -> StoredPlan {
    plan_as(fx, change, None)
}

fn plan_err(fx: &Fx, change: &str) -> String {
    match create_plan(&fx.deps, &caller(None), words(change)) {
        Ok(_) => panic!("{change}: expected a planning error"),
        Err(e) => e.message,
    }
}

fn apply_plan(fx: &Fx, sp: &StoredPlan) -> OpRow {
    let op = admit_apply(
        &fx.deps,
        &caller(None),
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "relay",
    )
    .unwrap_or_else(|e| panic!("admit: {}", e.message));
    fx.w.drain().unwrap();
    fx.w.journal().get(&op).unwrap().unwrap()
}

fn commit(fx: &Fx, change: &str) -> OpRow {
    let row = apply_plan(fx, &plan(fx, change));
    assert_eq!(
        row.state,
        OpState::Committed,
        "{change}: {:?}",
        row.rejection
    );
    row
}

fn view(fx: &Fx) -> CommitView<'_> {
    CommitView {
        store: &*fx.store,
        at: fx.store.head().unwrap(),
    }
}

fn tick(fx: &Fx) {
    fx.clock.advance(chrono::Duration::minutes(1));
}

fn kinds_of(sp: &StoredPlan, kind: &str) -> Vec<AnyId> {
    sp.plan
        .effects
        .iter()
        .filter(|e| e.kind == kind)
        .map(|e| e.object.clone())
        .collect()
}

fn action(fx: &Fx, act: &ActionId) -> ActionRecord {
    let v = view(fx);
    let loc = layout::locate(&v, &act.to_any())
        .unwrap()
        .expect("action record committed");
    read_toml(&v, &loc.record_path).unwrap().unwrap()
}

fn action_of(fx: &Fx, row: &OpRow) -> ActionRecord {
    action(fx, row.action.as_ref().expect("op carries an action"))
}

fn seat_named(fx: &Fx, name: &str) -> SeatRecord {
    let mut found: Vec<_> = layout::all_seats(&view(fx))
        .unwrap()
        .into_iter()
        .filter(|(_, s)| s.name == name)
        .collect();
    assert_eq!(found.len(), 1, "seat {name}");
    found.remove(0).1
}

fn seat_by_id(fx: &Fx, id: &SeatId) -> SeatRecord {
    layout::all_seats(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, s)| s)
        .find(|s| &s.id == id)
        .expect("seat")
}

fn clones_of(fx: &Fx, seat: &SeatId) -> Vec<CloneRecord> {
    layout::all_clones(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, c)| c)
        .filter(|c| &c.seat == seat)
        .collect()
}

fn clone_by_id(fx: &Fx, id: &CloneId) -> CloneRecord {
    layout::all_clones(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, c)| c)
        .find(|c| &c.id == id)
        .expect("clone")
}

fn ts_named(fx: &Fx, name: &str) -> TeamspaceRecord {
    layout::list_teamspaces(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, t)| t)
        .find(|t| t.name == name)
        .expect("teamspace")
}

fn app(fx: &Fx, name: &str) -> ApplicationRecord {
    layout::list_applications(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, a)| a)
        .find(|a| a.name == name)
        .expect("application")
}

fn tpl(fx: &Fx, name: &str) -> TemplateRecord {
    layout::list_templates(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, t)| t)
        .find(|t| t.name == name)
        .expect("template")
}

/// An observed closure cascade, committed directly (what the observer does when the user closes a tab).
fn cascade(fx: &Fx, rule: CascadeRule, ids: &[AnyId]) -> ActionRecord {
    let op =
        fx.w.admit(cascade_request(rule, ids, fx.clock.now()))
            .unwrap();
    fx.w.drain().unwrap();
    let row = fx.w.journal().get(&op).unwrap().unwrap();
    assert_eq!(
        row.state,
        OpState::Committed,
        "cascade: {:?}",
        row.rejection
    );
    action_of(fx, &row)
}

fn patch(fx: &Fx, args: serde_json::Value) {
    let mut args = args;
    args["sub"] = json!("patch");
    let op =
        fx.w.admit(ChangeRequest {
            kind: RequestKind::Bookkeeping,
            args,
            relied_on: vec![],
            requester: Requester::default(),
            supersedes: None,
            confirmed: None,
        })
        .unwrap();
    fx.w.drain().unwrap();
    assert_eq!(
        fx.w.journal().get(&op).unwrap().unwrap().state,
        OpState::Committed
    );
}

fn alpha(fx: &Fx) {
    commit(fx, "teamspace create alpha");
}

/// One active seat with `n` clones.
fn active_seat(fx: &Fx, name: &str) -> SeatRecord {
    commit(
        fx,
        &format!("seat create {name} --teamspace alpha --active"),
    );
    seat_named(fx, name)
}

// template documents -----------------------------------------------------------------------------

struct M {
    id: MemberId,
    name: &'static str,
    startup: &'static str,
    model: Option<&'static str>,
}

fn m(id: &MemberId, name: &'static str, startup: &'static str) -> M {
    M {
        id: id.clone(),
        name,
        startup,
        model: None,
    }
}

fn doc_text(name: &str, members: &[M]) -> String {
    let mut s = format!("name = \"{name}\"\n");
    for m in members {
        s.push_str(&format!(
            "\n[[members]]\nid = \"{}\"\nname = \"{}\"\nstartup = \"{}\"\n",
            m.id, m.name, m.startup
        ));
        if let Some(model) = m.model {
            s.push_str(&format!("[members.defaults]\nmodel = \"{model}\"\n"));
        }
    }
    s
}

fn write_doc(fx: &Fx, text: &str) -> String {
    fx.n.set(fx.n.get() + 1);
    let p = fx.docs.join(format!("doc{}.toml", fx.n.get()));
    std::fs::write(&p, text).unwrap();
    p.to_str().unwrap().to_owned()
}

fn create_template(fx: &Fx, name: &str, members: &[M]) {
    let path = write_doc(fx, &doc_text(name, members));
    commit(fx, &format!("template create {name} --from {path}"));
}

fn edit_template(fx: &Fx, name: &str, members: &[M]) -> OpRow {
    let path = write_doc(fx, &doc_text(name, members));
    commit(fx, &format!("template edit {name} --from {path}"))
}

fn apply_app(fx: &Fx, template: &str, name: &str) -> OpRow {
    commit(
        fx,
        &format!("application apply {template} --teamspace alpha --name {name}"),
    )
}

// ---------------------------------------------------------------------------------------------
// closure cascades and retirements
// ---------------------------------------------------------------------------------------------

#[test]
fn undo_tab_close_cascade_restores_seat_and_clones_excluding_already_retired() {
    let fx = fx();
    alpha(&fx);
    let seat = active_seat(&fx, "foreman");
    commit(&fx, "clone add foreman");
    let clones = clones_of(&fx, &seat.id);
    assert_eq!(clones.len(), 2);
    let (c1, c2) = (clones[0].clone(), clones[1].clone());
    commit(&fx, &format!("clone retire {}", c2.id));
    let act = cascade(
        &fx,
        CascadeRule::Tab,
        &[seat.id.to_any(), c1.id.to_any(), c2.id.to_any()],
    );
    assert_eq!(act.kind, ActionKind::ClosureCascade);
    assert!(
        act.already_retired.contains(&c2.id.to_any()),
        "c2 was retired before the cascade"
    );
    assert!(act.retired.contains(&seat.id.to_any()) && act.retired.contains(&c1.id.to_any()));
    assert_eq!(seat_by_id(&fx, &seat.id).lifecycle, Lifecycle::Retired);

    let sp = plan(&fx, &format!("undo {}", act.id));
    assert_eq!(kinds_of(&sp, "seat.resurrect"), vec![seat.id.to_any()]);
    assert_eq!(
        kinds_of(&sp, "clone.resurrect"),
        vec![c1.id.to_any()],
        "exactly the retired clone, not the already-retired one"
    );
    assert_eq!(kinds_of(&sp, "runtime.open_tab"), vec![seat.id.to_any()]);
    assert!(
        kinds_of(&sp, "runtime.open_pane").contains(&c1.id.to_any()),
        "the restored runtime gets a new pane"
    );
    assert!(sp.plan.repair_required.is_none());

    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat_by_id(&fx, &seat.id).lifecycle, Lifecycle::Active);
    let c1_after = clone_by_id(&fx, &c1.id);
    assert_eq!(c1_after.lifecycle, CloneLifecycle::Active);
    assert_eq!(
        c1_after.runtime.availability,
        Availability::Absent,
        "the restored clone has no pane until the reconciler opens one"
    );
    assert_eq!(
        clone_by_id(&fx, &c2.id).lifecycle,
        CloneLifecycle::Retired,
        "the already-retired clone stays retired"
    );
}

#[test]
fn undo_of_a_purged_clones_retirement_is_refused() {
    let fx = fx();
    alpha(&fx);
    let seat = active_seat(&fx, "foreman");
    commit(&fx, "clone add foreman --name seatless");
    commit(&fx, "clone add foreman --name seated");
    let find = |name: &str| {
        clones_of(&fx, &seat.id)
            .into_iter()
            .find(|c| c.name == name)
            .unwrap()
    };
    let seated = find("seated");
    crate::threads::assignment::admit_threads_seat(
        &*fx.w,
        &seated.id,
        &crate::threads::assignment::SeatTransition::Assign {
            seat: "seat-42".into(),
        },
    )
    .unwrap();
    fx.w.drain().unwrap();
    for name in ["seatless", "seated"] {
        let id = find(name).id;
        let retire = commit(&fx, &format!("clone retire {id}"));
        // Before the purge the undo plans fine.
        plan(&fx, &format!("undo {}", retire.action.clone().unwrap()));
        commit(&fx, &format!("clone purge {id}"));
        let e = plan_err(&fx, &format!("undo {}", retire.action.unwrap()));
        assert!(
            e.contains(id.as_str()) && e.contains("purged"),
            "{name}: {e}"
        );
    }
}

#[test]
fn undo_keeps_previously_dormant_seats_dormant() {
    let fx = fx();
    alpha(&fx);
    let active = active_seat(&fx, "worker");
    commit(&fx, "seat create sleeper --teamspace alpha");
    let sleeper = seat_named(&fx, "sleeper");
    assert_eq!(sleeper.lifecycle, Lifecycle::Dormant);
    let ts = ts_named(&fx, "alpha");
    assert_eq!(ts.lifecycle, Lifecycle::Active);
    let act = cascade(&fx, CascadeRule::Workspace, &[ts.id.to_any()]);
    assert!(act.retired.contains(&sleeper.id.to_any()));

    let sp = plan(&fx, &format!("undo {}", act.id));
    let sleeper_effect = sp
        .plan
        .effects
        .iter()
        .find(|e| e.kind == "seat.resurrect" && e.object == sleeper.id.to_any())
        .unwrap();
    assert_eq!(sleeper_effect.detail["to"], json!("dormant"));
    assert_eq!(
        kinds_of(&sp, "runtime.open_tab"),
        vec![active.id.to_any()],
        "only the previously active seat gets a tab"
    );
    assert_eq!(
        kinds_of(&sp, "runtime.open_workspace"),
        vec![ts.id.to_any()]
    );

    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat_by_id(&fx, &sleeper.id).lifecycle, Lifecycle::Dormant);
    assert_eq!(seat_by_id(&fx, &active.id).lifecycle, Lifecycle::Active);
    assert_eq!(ts_named(&fx, "alpha").lifecycle, Lifecycle::Active);
}

#[test]
fn undo_plan_applied_seat_retirement_previews_and_applies_resurrection() {
    let fx = fx();
    alpha(&fx);
    let seat = active_seat(&fx, "foreman");
    let retire = commit(&fx, "seat retire foreman");
    let act = action_of(&fx, &retire);
    assert_eq!(act.kind, ActionKind::Retire);
    assert_eq!(seat_by_id(&fx, &seat.id).lifecycle, Lifecycle::Retired);

    let sp = plan(&fx, &format!("undo {}", act.id));
    assert_eq!(kinds_of(&sp, "seat.resurrect"), vec![seat.id.to_any()]);
    assert_eq!(kinds_of(&sp, "clone.resurrect").len(), 1);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let back = seat_by_id(&fx, &seat.id);
    assert_eq!(back.lifecycle, Lifecycle::Active);
    assert!(back.retired.is_none());
    assert!(
        clones_of(&fx, &seat.id)
            .iter()
            .all(|c| c.lifecycle == CloneLifecycle::Active)
    );
}

#[test]
fn undo_restore_assigns_first_restored_seat() {
    let fx = fx_fresh();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    let one = seat_named(&fx, "one");
    assert_eq!(graph_node_manager(&fx), Some(one.id.clone()));
    // Clear the role so retiring the only seat is not guarded, then restore it with an undo.
    let op =
        fx.w.admit(crate::plan::managers::testing::request(None))
            .unwrap();
    fx.w.drain().unwrap();
    assert_eq!(
        fx.w.journal().get(&op).unwrap().unwrap().state,
        OpState::Committed
    );
    let retire = commit(&fx, "seat retire one");
    let act = action_of(&fx, &retire);
    assert_eq!(graph_node_manager(&fx), None);

    let sp = plan(&fx, &format!("undo {}", act.id));
    let listed: Vec<_> = sp
        .plan
        .effects
        .iter()
        .filter(|e| e.kind == "graph.node_manager_seat")
        .collect();
    assert_eq!(listed.len(), 1, "{:?}", sp.plan.effects);
    assert_eq!(listed[0].detail["to"], json!(one.id));
    assert!(
        sp.plan
            .relied_on
            .iter()
            .any(|r| matches!(r.version, crate::model::change::Version::Blob(_)))
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let back = seat_by_id(&fx, &one.id);
    assert_eq!(back.lifecycle, Lifecycle::Active);
    assert_eq!(ts_named(&fx, "alpha").lifecycle, Lifecycle::Active);
    assert_eq!(graph_node_manager(&fx), Some(one.id));
}

fn graph_node_manager(fx: &Fx) -> Option<SeatId> {
    crate::store::layout::read_graph(&view(fx))
        .unwrap()
        .node_manager_seat
}

// ---------------------------------------------------------------------------------------------
// the caller's pane is left alone; restored clones reopen their own tab
// ---------------------------------------------------------------------------------------------

/// `foreman` (retired by a tab cascade) and `other`, whose only clone is bound to `pane`.
fn caller_pane_fixture(
    fx: &Fx,
    pane: &str,
) -> (SeatRecord, CloneRecord, CloneRecord, ActionRecord) {
    alpha(fx);
    let foreman = active_seat(fx, "foreman");
    let other = active_seat(fx, "other");
    let x = clones_of(fx, &other.id).remove(0);
    patch(fx, json!({ "clone": x.id, "pane": pane }));
    let f_clone = clones_of(fx, &foreman.id).remove(0);
    let act = cascade(
        fx,
        CascadeRule::Tab,
        &[foreman.id.to_any(), f_clone.id.to_any()],
    );
    (foreman, f_clone, clone_by_id(fx, &x.id), act)
}

fn assign_threads_seat(fx: &Fx, clone: &CloneId, seat: &str) {
    crate::threads::assignment::admit_threads_seat(
        &*fx.w,
        clone,
        &crate::threads::assignment::SeatTransition::Assign { seat: seat.into() },
    )
    .unwrap();
    fx.w.drain().unwrap();
}

#[test]
fn undo_from_a_bound_pane_leaves_the_callers_pane_alone_and_reopens_the_clones_own_tab() {
    let fx = fx();
    let (foreman, f_clone, x, act) = caller_pane_fixture(&fx, "p-caller");
    let sp = plan_as(&fx, &format!("undo {}", act.id), Some("p-caller"));
    assert!(
        sp.plan.repair_required.is_none(),
        "{:?}",
        sp.plan.repair_required
    );
    assert!(
        !sp.plan.effects.iter().any(|e| e.kind == "undo.adopt_pane"),
        "nothing is adopted: {:?}",
        sp.plan.effects
    );
    assert!(
        !sp.plan.effects.iter().any(|e| e.kind == "clone.retire"),
        "the clone bound to the caller's pane is not displaced"
    );
    assert!(
        kinds_of(&sp, "runtime.open_tab").contains(&foreman.id.to_any()),
        "the seat's own tab is reopened"
    );
    assert!(
        kinds_of(&sp, "runtime.open_pane").contains(&f_clone.id.to_any()),
        "the restored clone gets its own pane"
    );
    assert!(
        !sp.plan.warnings.iter().any(|w| w == CLOSES_PANE_WARNING),
        "{:?}",
        sp.plan.warnings
    );

    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let restored = clone_by_id(&fx, &f_clone.id);
    assert_eq!(restored.lifecycle, CloneLifecycle::Active);
    assert_eq!(
        restored.runtime,
        crate::plan::core_kinds::absent(),
        "committed with no runtime: the reconciler creates the pane and writes the binding"
    );
    let kept = clone_by_id(&fx, &x.id);
    assert_eq!(
        kept.lifecycle,
        CloneLifecycle::Active,
        "the caller's clone stays"
    );
    assert_eq!(kept.runtime.bound, x.runtime.bound, "its pane is untouched");
    let undo_act = action_of(&fx, &row);
    assert!(undo_act.compensation.get("adopt").is_none());
}

#[test]
fn undo_writes_a_restore_intent_for_a_seated_clone_only() {
    let fx = fx();
    alpha(&fx);
    let foreman = active_seat(&fx, "foreman");
    let f_clone = clones_of(&fx, &foreman.id).remove(0);
    assign_threads_seat(&fx, &f_clone.id, "seat-A");
    let act = cascade(
        &fx,
        CascadeRule::Tab,
        &[foreman.id.to_any(), f_clone.id.to_any()],
    );
    let row = apply_plan(&fx, &plan(&fx, &format!("undo {}", act.id)));
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let back = clone_by_id(&fx, &f_clone.id);
    assert_eq!(
        back.seat_intent,
        Some(crate::model::clone::SeatIntent::Restore {
            seat: "seat-A".into(),
            epoch: row.op.clone(),
            threads_done: false,
            launched: None,
            last_refusal: None,
        }),
        "the epoch is the undo commit's operation"
    );
    assert_eq!(back.threads_seat.as_deref(), Some("seat-A"));
}

/// A retired clone holding `seat-A`, closed at `t0()`, with `fact` as its committed seat read.
fn note_clone(keyless: bool, fact: Option<crate::model::clone::SeatFactState>) -> CloneRecord {
    let fx = fx();
    alpha(&fx);
    let foreman = active_seat(&fx, "foreman");
    let mut c = clones_of(&fx, &foreman.id).remove(0);
    c.keyless = keyless;
    c.threads_seat = Some("seat-A".into());
    c.seat_fact = fact.map(|state| crate::model::clone::SeatFact {
        seat: "seat-A".into(),
        state,
        read_at: t0(),
    });
    c.retired = Some(crate::model::common::Retirement {
        op: crate::model::OpId::new(),
        action: None,
        at: t0(),
        mechanism: RetireMechanism::ObservedTabClose,
    });
    c
}

fn reversible(keyed: bool) -> Option<crate::model::clone::SeatFactState> {
    Some(crate::model::clone::SeatFactState::Retired {
        reversible: true,
        keyed,
        retired_at: Some(t0()),
    })
}

#[test]
fn seat_window_note_names_each_window() {
    use super::preview::seat_window_note;
    let hours = |h: i64| t0() + chrono::Duration::hours(h);
    let c = note_clone(true, reversible(false));
    let within = seat_window_note(&c, hours(2)).unwrap();
    assert!(
        within.contains("comes back with everything") && within.contains("less than 24 h"),
        "{within}"
    );
    let middle = seat_window_note(&c, hours(30)).unwrap();
    assert!(
        middle.contains("memberships and history")
            && middle.contains("settled at 24 h")
            && !middle.contains("everything"),
        "{middle}"
    );
    let late = seat_window_note(&c, hours(24 * 7 + 1)).unwrap();
    assert!(
        late.contains("is final") && late.contains("fresh threads seat"),
        "{late}"
    );
    let final_fact = note_clone(
        true,
        Some(crate::model::clone::SeatFactState::Retired {
            reversible: false,
            keyed: false,
            retired_at: Some(t0()),
        }),
    );
    let note = seat_window_note(&final_fact, hours(1)).unwrap();
    assert!(
        note.contains("is final"),
        "a final fact is final whatever the age: {note}"
    );
    let unread = note_clone(true, None);
    let note = seat_window_note(&unread, hours(30)).unwrap();
    assert!(
        note.contains("settled at 24 h")
            && note.ends_with("if threads reports the close reversible"),
        "{note}"
    );
}

#[test]
fn seat_window_note_is_silent_for_a_keyed_seat() {
    use super::preview::seat_window_note;
    let keyed_fact = note_clone(false, reversible(true));
    assert_eq!(seat_window_note(&keyed_fact, t0()), None);
    let keyed_unread = note_clone(false, None);
    assert_eq!(seat_window_note(&keyed_unread, t0()), None);
    let mut seatless = note_clone(true, reversible(false));
    seatless.threads_seat = None;
    assert_eq!(seat_window_note(&seatless, t0()), None);
}

#[test]
fn restore_preview_names_the_keyless_seat_window() {
    let fx = fx();
    alpha(&fx);
    let foreman = active_seat(&fx, "foreman");
    let f_clone = clones_of(&fx, &foreman.id).remove(0);
    assign_threads_seat(&fx, &f_clone.id, "seat-A");
    patch(&fx, json!({ "clone": f_clone.id, "keyless": true }));
    let act = cascade(
        &fx,
        CascadeRule::Tab,
        &[foreman.id.to_any(), f_clone.id.to_any()],
    );
    patch(
        &fx,
        json!({ "clone": f_clone.id, "fact": { "state": "retired", "reversible": true, "keyed": false,
                 "retired_at": fx.clock.now() } }),
    );
    fx.clock.advance(chrono::Duration::hours(30));
    let sp = plan(&fx, &format!("undo {}", act.id));
    let notes: Vec<_> = sp
        .plan
        .warnings
        .iter()
        .filter(|w| w.contains("threads seat seat-A"))
        .collect();
    assert_eq!(notes.len(), 1, "{:?}", sp.plan.warnings);
    assert!(notes[0].contains("settled at 24 h"), "{}", notes[0]);
}

#[test]
fn seat_window_note_names_the_window_over_a_pre_close_fact() {
    use super::preview::seat_window_note;
    use crate::model::clone::SeatFactState as F;
    let hours = |h: i64| t0() + chrono::Duration::hours(h);
    for state in [
        F::Resolved {
            pane: crate::model::HerdrPaneId("p-old".into()),
        },
        F::Unresolved,
        F::KeyConflict { pane: None },
    ] {
        let mut c = note_clone(true, Some(state.clone()));
        // The fact is a read from well before the close; the window counts from the close.
        c.seat_fact.as_mut().unwrap().read_at = t0() - chrono::Duration::days(10);
        let within = seat_window_note(&c, hours(2)).unwrap_or_else(|| panic!("{state:?}"));
        assert!(
            within.contains("comes back with everything")
                && within.ends_with("if threads reports the close reversible"),
            "{state:?}: {within}"
        );
        let middle = seat_window_note(&c, hours(30)).unwrap();
        assert!(
            middle.contains("settled at 24 h")
                && middle.ends_with("if threads reports the close reversible"),
            "{state:?}: {middle}"
        );
        let late = seat_window_note(&c, hours(24 * 7 + 1)).unwrap();
        assert!(late.contains("is final"), "{state:?}: {late}");
        let keyed = note_clone(false, Some(state.clone()));
        assert_eq!(seat_window_note(&keyed, hours(2)), None, "{state:?}");
    }
}

/// Undo preview notes for `seat-A` after a keyless tab close, `fact` committed before the cascade
/// (the threads read graph held when it observed the close, 3 h before it), previewed `age_h` hours after the
/// close. A `retired` fact's `retired_at` is set to the read time.
fn preview_after_close(mut fact: serde_json::Value, age_h: i64) -> Vec<String> {
    let fx = fx();
    alpha(&fx);
    let foreman = active_seat(&fx, "foreman");
    let f_clone = clones_of(&fx, &foreman.id).remove(0);
    assign_threads_seat(&fx, &f_clone.id, "seat-A");
    patch(&fx, json!({ "clone": f_clone.id, "keyless": true }));
    if fact["state"] == "retired" {
        fact["retired_at"] = json!(fx.clock.now());
    }
    patch(&fx, json!({ "clone": f_clone.id, "fact": fact }));
    fx.clock.advance(chrono::Duration::hours(3));
    let act = cascade(
        &fx,
        CascadeRule::Tab,
        &[foreman.id.to_any(), f_clone.id.to_any()],
    );
    fx.clock.advance(chrono::Duration::hours(age_h));
    let sp = plan(&fx, &format!("undo {}", act.id));
    sp.plan
        .warnings
        .iter()
        .filter(|w| w.contains("threads seat seat-A"))
        .cloned()
        .collect()
}

#[test]
fn restore_preview_names_the_window_when_graph_saw_the_close_first() {
    let resolved = json!({ "state": "resolved", "pane": "p-old" });
    let within = preview_after_close(resolved.clone(), 2);
    assert_eq!(within.len(), 1, "{within:?}");
    assert!(
        within[0].contains("comes back with everything")
            && within[0].ends_with("if threads reports the close reversible"),
        "{}",
        within[0]
    );
    let middle = preview_after_close(resolved.clone(), 30);
    assert_eq!(middle.len(), 1, "{middle:?}");
    assert!(middle[0].contains("settled at 24 h"), "{}", middle[0]);
    let late = preview_after_close(resolved, 24 * 7 + 1);
    assert_eq!(late.len(), 1, "{late:?}");
    assert!(late[0].contains("is final"), "{}", late[0]);
}

#[test]
fn restore_preview_names_the_window_when_threads_reported_first() {
    // Threads retired the seat 3 h before graph's cascade.
    let retired = json!({ "state": "retired", "reversible": true, "keyed": false });
    let within = preview_after_close(retired.clone(), 2);
    assert_eq!(within.len(), 1, "{within:?}");
    assert!(
        within[0].contains("comes back with everything") && !within[0].contains("if threads"),
        "{}",
        within[0]
    );
    // 22 h after the close is 25 h after threads' retirement: the 24 h window has passed.
    let middle = preview_after_close(retired.clone(), 22);
    assert_eq!(middle.len(), 1, "{middle:?}");
    assert!(middle[0].contains("settled at 24 h"), "{}", middle[0]);
    let late = preview_after_close(retired, 24 * 7);
    assert_eq!(late.len(), 1, "{late:?}");
    assert!(late[0].contains("is final"), "{}", late[0]);
}

#[test]
fn undo_of_a_seatless_clone_writes_no_restore_intent() {
    let fx = fx();
    alpha(&fx);
    let foreman = active_seat(&fx, "foreman");
    let f_clone = clones_of(&fx, &foreman.id).remove(0);
    assert_eq!(f_clone.threads_seat, None);
    let act = cascade(
        &fx,
        CascadeRule::Tab,
        &[foreman.id.to_any(), f_clone.id.to_any()],
    );
    let row = apply_plan(&fx, &plan(&fx, &format!("undo {}", act.id)));
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let back = clone_by_id(&fx, &f_clone.id);
    assert_eq!(back.lifecycle, CloneLifecycle::Active);
    assert_eq!(back.seat_intent, None);
}

#[test]
fn undo_closing_caller_pane_warns() {
    let fx = fx();
    alpha(&fx);
    let e = MemberId::new();
    create_template(&fx, "solo", &[m(&e, "engineer", "active")]);
    let hydrate = apply_app(&fx, "solo", "one");
    let h = action_of(&fx, &hydrate);
    let seat = seat_named(&fx, "engineer");
    let clone = clones_of(&fx, &seat.id).remove(0);
    patch(&fx, json!({ "clone": clone.id, "pane": "p-me" }));

    let sp = plan_as(&fx, &format!("undo {}", h.id), Some("p-me"));
    assert!(
        sp.plan.warnings.iter().any(|w| w == CLOSES_PANE_WARNING),
        "{:?}",
        sp.plan.warnings
    );
    assert!(kinds_of(&sp, "seat.retire").contains(&seat.id.to_any()));
    let elsewhere = plan_as(&fx, &format!("undo {}", h.id), Some("p-other"));
    assert!(
        !elsewhere
            .plan
            .warnings
            .iter()
            .any(|w| w == CLOSES_PANE_WARNING),
        "a different pane is not closed"
    );
}

// ---------------------------------------------------------------------------------------------
// hydration and template-edit undo
// ---------------------------------------------------------------------------------------------

#[test]
fn hydration_undo_after_later_reuse_keeps_reused_seat() {
    let fx = fx();
    alpha(&fx);
    let (e_auth, reviewer_mem, e_billing) = (MemberId::new(), MemberId::new(), MemberId::new());
    create_template(
        &fx,
        "auth-tpl",
        &[
            m(&e_auth, "engineer", "deferred"),
            m(&reviewer_mem, "reviewer", "deferred"),
        ],
    );
    create_template(
        &fx,
        "billing-tpl",
        &[m(&e_billing, "billing-engineer", "deferred")],
    );
    let hydrate = apply_app(&fx, "auth-tpl", "auth");
    let h = action_of(&fx, &hydrate);
    assert_eq!(h.kind, ActionKind::Hydrate);
    let auth = app(&fx, "auth");
    let engineer = auth.member_map[&e_auth].clone();
    let reviewer = auth.member_map[&reviewer_mem].clone();
    commit(
        &fx,
        &format!(
            "application apply billing-tpl --teamspace alpha --name billing --reuse {e_billing}={engineer}"
        ),
    );

    let sp = plan(&fx, &format!("undo {}", h.id));
    assert_eq!(
        kinds_of(&sp, "seat.retire"),
        vec![reviewer.to_any()],
        "only the seat nothing else uses is withdrawn"
    );
    assert_eq!(
        kinds_of(&sp, "seat.keep"),
        vec![engineer.to_any()],
        "the seat billing reused later stays"
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);

    let r = seat_by_id(&fx, &reviewer);
    assert_eq!(r.lifecycle, Lifecycle::Retired);
    assert_eq!(
        r.retired.unwrap().mechanism,
        RetireMechanism::Undo,
        "retirements performed by undo use mechanism undo"
    );
    assert_ne!(seat_by_id(&fx, &engineer).lifecycle, Lifecycle::Retired);
    assert_eq!(app(&fx, "auth").lifecycle, AppLifecycle::Retired);
    assert_eq!(app(&fx, "billing").lifecycle, AppLifecycle::Active);
    let undo = action_of(&fx, &row);
    assert_eq!(undo.kind, ActionKind::Undo);
    assert_eq!(undo.undoes, Some(h.id.clone()));
}

#[test]
fn layout_compat_old_template_edit_undo_inverse_patch() {
    let fx = fx();
    let e = MemberId::new();
    create_template(&fx, "solo", &[m(&e, "engineer", "deferred")]);
    let before = tpl(&fx, "solo");
    assert_eq!(before.members[0].defaults.model, None);
    let edit = edit_template(
        &fx,
        "solo",
        &[M {
            model: Some("opus"),
            ..m(&e, "engineer", "deferred")
        }],
    );
    let act = action_of(&fx, &edit);
    assert_eq!(act.kind, ActionKind::TemplateEdit);
    assert_eq!(
        tpl(&fx, "solo").members[0].defaults.model.as_deref(),
        Some("opus")
    );

    // Recreate an action committed by the old layout. Preserve its compensation bytes exactly.
    let head = fx.store.head().unwrap();
    let current = layout::locate(&view(&fx), &act.id.to_any())
        .unwrap()
        .unwrap();
    let old_path =
        crate::ports::store::RepoPath::new(&format!("actions/2026-10/{}.toml", act.id)).unwrap();
    let original_bytes = fx
        .store
        .read_file(&head, &current.record_path)
        .unwrap()
        .unwrap();
    let mut edits = crate::store::tree::EditSet::default();
    edits.delete(current.record_path);
    edits.put(old_path.clone(), original_bytes.clone());
    let tree = fx.store.build_tree(&head, &edits).unwrap();
    fx.store
        .with_repo(|repo| {
            let sig = crate::store::git::graph_signature()?;
            let parent = repo.find_commit(git2::Oid::from_str(&head.0)?)?;
            repo.commit(
                Some("refs/heads/main"),
                &sig,
                &sig,
                "legacy action fixture",
                &repo.find_tree(tree)?,
                &[&parent],
            )
        })
        .unwrap();
    assert_eq!(
        fx.store
            .read_file(&fx.store.head().unwrap(), &old_path)
            .unwrap()
            .unwrap(),
        original_bytes
    );
    assert!(
        list_candidates(&view(&fx), 20)
            .unwrap()
            .iter()
            .any(|c| c.act == act.id)
    );
    let sp = plan(&fx, &format!("undo {}", act.id));
    assert_eq!(
        kinds_of(&sp, "template.edit").len(),
        1,
        "the inverse patch is a template edit"
    );
    assert!(sp.plan.repair_required.is_none());
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(
        tpl(&fx, "solo").members[0].defaults.model,
        None,
        "the changed field is back to its before-value"
    );
    let old_after: ActionRecord = read_toml(&view(&fx), &old_path).unwrap().unwrap();
    assert_eq!(old_after.compensation, act.compensation);
    assert_eq!(old_after.undone_by, vec![row.op.clone()]);
    assert_eq!(
        layout::locate(&view(&fx), &act.id.to_any())
            .unwrap()
            .unwrap()
            .record_path,
        old_path
    );
    let undo = action_of(&fx, &row);
    assert_eq!(
        (undo.kind, undo.undoes),
        (ActionKind::Undo, Some(act.id.clone()))
    );
}

#[test]
fn template_edit_undo_with_conflicting_later_edit_is_repair_required() {
    let fx = fx();
    let e = MemberId::new();
    create_template(&fx, "solo", &[m(&e, "engineer", "deferred")]);
    let first = action_of(
        &fx,
        &edit_template(
            &fx,
            "solo",
            &[M {
                model: Some("opus"),
                ..m(&e, "engineer", "deferred")
            }],
        ),
    );
    let second = action_of(
        &fx,
        &edit_template(
            &fx,
            "solo",
            &[M {
                model: Some("sonnet"),
                ..m(&e, "engineer", "deferred")
            }],
        ),
    );

    let sp = plan(&fx, &format!("undo {}", first.id));
    let why = sp
        .plan
        .repair_required
        .clone()
        .expect("a later edit of the same field blocks the undo");
    assert!(
        why.contains(second.id.as_str()),
        "the conflicting action is named: {why}"
    );
    let err = admit_apply(
        &fx.deps,
        &caller(None),
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "relay",
    )
    .unwrap_err();
    assert!(err.message.contains("repair"), "{}", err.message);
    assert_eq!(
        tpl(&fx, "solo").members[0].defaults.model.as_deref(),
        Some("sonnet"),
        "the later edit is untouched"
    );
}

// instruction edits ---------------------------------------------------------------------------

const RULE: &str = "rules/x.md";

fn instruction_src(fx: &Fx, name: &str, text: &str) -> String {
    let p = fx.docs.join(name);
    std::fs::write(&p, text).unwrap();
    p.display().to_string()
}

fn set_rule(fx: &Fx, name: &str, text: &str) -> OpRow {
    let f = instruction_src(fx, name, text);
    commit(fx, &format!("instructions set seat a1 {RULE} --from {f}"))
}

/// The text of seat a1's rule file at the current head, None when absent.
fn rule_text(fx: &Fx) -> Option<String> {
    use crate::store::instruction_source::{
        InstructionFile, InstructionTarget, ScopeKind, path, resolve_scope,
    };
    let v = view(fx);
    let target = InstructionTarget {
        scope: resolve_scope(&v, ScopeKind::Seat, Some("a1")).unwrap(),
        file: InstructionFile::parse(ScopeKind::Seat, RULE).unwrap(),
    };
    let p = path(&v, &target).unwrap();
    crate::store::tree::TreeRead::read_file(&v, &p)
        .unwrap()
        .map(|b| String::from_utf8(b).unwrap())
}

fn instruction_world(fx: &Fx) {
    alpha(fx);
    active_seat(fx, "a1");
}

fn rule_path(fx: &Fx) -> crate::ports::store::RepoPath {
    use crate::store::instruction_source::{
        InstructionFile, InstructionTarget, ScopeKind, path, resolve_scope,
    };
    let v = view(fx);
    let target = InstructionTarget {
        scope: resolve_scope(&v, ScopeKind::Seat, Some("a1")).unwrap(),
        file: InstructionFile::parse(ScopeKind::Seat, RULE).unwrap(),
    };
    path(&v, &target).unwrap()
}

/// Commit raw bytes at seat a1's rule file, bypassing `plan` (a hand-committed file).
fn seed_rule_bytes(fx: &Fx, bytes: &[u8]) {
    let head = fx.store.head().unwrap();
    let mut edits = crate::store::tree::EditSet::default();
    edits.put(rule_path(fx), bytes.to_vec());
    let tree = fx.store.build_tree(&head, &edits).unwrap();
    fx.store
        .with_repo(|repo| {
            let sig = crate::store::git::graph_signature()?;
            let parent = repo.find_commit(git2::Oid::from_str(&head.0)?)?;
            repo.commit(
                Some("refs/heads/main"),
                &sig,
                &sig,
                "raw instruction fixture",
                &repo.find_tree(tree)?,
                &[&parent],
            )
        })
        .unwrap();
}

fn rule_bytes(fx: &Fx) -> Option<Vec<u8>> {
    crate::store::tree::TreeRead::read_file(&view(fx), &rule_path(fx)).unwrap()
}

fn undo_restores_raw_bytes(raw: &[u8]) {
    let fx = fx();
    instruction_world(&fx);
    seed_rule_bytes(&fx, raw);
    let act = action_of(&fx, &set_rule(&fx, "a.md", "A\n"));
    assert_eq!(rule_text(&fx).as_deref(), Some("A\n"));

    let sp = plan(&fx, &format!("undo {}", act.id));
    assert_eq!(
        kinds_of(&sp, "instructions.set"),
        [seat_named(&fx, "a1").id.to_any()]
    );
    let diff = sp.plan.effects[0].detail["diff"].as_str().unwrap();
    assert!(
        diff.lines().any(|l| l.starts_with("+(")
            && l.contains("restored content is not admissible instruction text")),
        "{diff}"
    );
    let shown = crate::plan::commands::render(&sp.plan, &sp.hash);
    assert!(
        !shown.contains('\u{FFFD}') && !shown.contains('\x1b'),
        "{shown}"
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(rule_bytes(&fx).as_deref(), Some(raw));
}

#[test]
fn undo_instruction_set_over_non_utf8_restores_bytes() {
    undo_restores_raw_bytes(&[0xff, b'\n']);
}

#[test]
fn undo_instruction_clear_over_esc_restores_bytes() {
    let fx = fx();
    instruction_world(&fx);
    let raw = b"x\x1b[0my\n";
    seed_rule_bytes(&fx, raw);
    let row = commit(&fx, &format!("instructions clear seat a1 {RULE}"));
    assert!(rule_bytes(&fx).is_none());
    let sp = plan(&fx, &format!("undo {}", action_of(&fx, &row).id));
    let shown = crate::plan::commands::render(&sp.plan, &sp.hash);
    assert!(!shown.contains('\x1b'), "{shown}");
    assert!(
        shown.contains("restored content is not admissible instruction text"),
        "{shown}"
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(rule_bytes(&fx).as_deref(), Some(&raw[..]));
}

#[test]
fn undo_instruction_set_removes_a_new_file() {
    let fx = fx();
    instruction_world(&fx);
    let act = action_of(&fx, &set_rule(&fx, "a.md", "one\ntwo\n"));
    assert_eq!(rule_text(&fx).as_deref(), Some("one\ntwo\n"));

    let sp = plan(&fx, &format!("undo {}", act.id));
    assert_eq!(
        kinds_of(&sp, "instructions.clear"),
        [seat_named(&fx, "a1").id.to_any()]
    );
    assert_eq!(
        sp.plan.effects[0].detail["diff"],
        crate::plan::line_diff::unified("one\ntwo\n", "")
    );
    assert!(
        sp.plan.warnings.iter().any(|w| w
            .starts_with("takes effect at each affected seat's next /seat")
            && w.ends_with("a1")),
        "{:?}",
        sp.plan.warnings
    );

    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(
        rule_text(&fx),
        None,
        "the file that did not exist is removed"
    );
    assert_eq!(action(&fx, &act.id).undone_by, vec![row.op.clone()]);
    assert_eq!(action_of(&fx, &row).kind, ActionKind::Undo);

    let cands = list_candidates(&view(&fx), 20).unwrap();
    let c = cands
        .iter()
        .find(|c| c.act == act.id)
        .expect("still listed");
    assert!(c.undone, "the edit is marked undone");
    let again = plan_err(&fx, &format!("undo {}", act.id));
    assert!(again.contains("already undone"), "{again}");
}

#[test]
fn undo_instruction_edit_restores_previous_text() {
    let fx = fx();
    instruction_world(&fx);
    set_rule(&fx, "a.md", "A\n");
    let b = action_of(&fx, &set_rule(&fx, "b.md", "B\nmore\n"));

    let sp = plan(&fx, &format!("undo {}", b.id));
    assert_eq!(
        sp.plan.effects[0].detail["diff"],
        crate::plan::line_diff::unified("B\nmore\n", "A\n")
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(rule_text(&fx).as_deref(), Some("A\n"));
}

#[test]
fn undo_instruction_clear_restores_the_file() {
    let fx = fx();
    instruction_world(&fx);
    set_rule(&fx, "a.md", "A\n");
    let clear = action_of(
        &fx,
        &commit(&fx, &format!("instructions clear seat a1 {RULE}")),
    );
    assert_eq!(rule_text(&fx), None);

    let sp = plan(&fx, &format!("undo {}", clear.id));
    assert_eq!(kinds_of(&sp, "instructions.set").len(), 1);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(rule_text(&fx).as_deref(), Some("A\n"));
}

#[test]
fn undo_drifted_instruction_file_is_repair_required() {
    let fx = fx();
    instruction_world(&fx);
    let a = action_of(&fx, &set_rule(&fx, "a.md", "A\n"));
    set_rule(&fx, "b.md", "B\n");

    let sp = plan(&fx, &format!("undo {}", a.id));
    let why = sp
        .plan
        .repair_required
        .clone()
        .expect("a file changed after the edit blocks the undo");
    assert!(why.contains(RULE) && why.contains(a.id.as_str()), "{why}");
    assert!(sp.plan.effects.is_empty());
    let err = admit_apply(
        &fx.deps,
        &caller(None),
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "relay",
    )
    .unwrap_err();
    assert!(err.message.contains("repair"), "{}", err.message);
    assert_eq!(
        rule_text(&fx).as_deref(),
        Some("B\n"),
        "the later edit is untouched"
    );
}

// ---------------------------------------------------------------------------------------------
// candidates and the compensating record
// ---------------------------------------------------------------------------------------------

#[test]
fn candidates_newest_first_with_undone_marked() {
    let fx = fx();
    alpha(&fx);
    let mut acts = Vec::new();
    for name in ["a", "b", "c"] {
        active_seat(&fx, name);
        tick(&fx);
        acts.push(action_of(&fx, &commit(&fx, &format!("seat retire {name}"))));
        tick(&fx);
    }
    let undone = commit(&fx, &format!("undo {}", acts[1].id));
    assert_eq!(action_of(&fx, &undone).kind, ActionKind::Undo);

    let list = list_candidates(&view(&fx), 20).unwrap();
    let ids: Vec<&ActionId> = list.iter().map(|c| &c.act).collect();
    assert_eq!(
        ids,
        vec![&acts[2].id, &acts[1].id, &acts[0].id],
        "newest first; the undo itself is not a candidate"
    );
    assert_eq!(
        list.iter().map(|c| c.undone).collect::<Vec<_>>(),
        vec![false, true, false]
    );
    assert_eq!(
        list.iter().map(|c| c.index).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(
        list_candidates(&view(&fx), 2).unwrap().len(),
        2,
        "the list is limited"
    );
    let text = render_list(&list);
    assert_eq!(text.matches("[undone]").count(), 1, "{text}");
    assert!(
        text.lines().nth(1).unwrap().contains("[undone]"),
        "the undone entry is the second line: {text}"
    );
    assert!(text.contains("a") && text.contains(acts[0].id.as_str()));
}

#[test]
fn undo_writes_compensating_action_and_marks_original_undone() {
    let fx = fx();
    alpha(&fx);
    let seat = active_seat(&fx, "foreman");
    let act = action_of(&fx, &commit(&fx, "seat retire foreman"));
    let rev_before = act.rev;

    let row = commit(&fx, &format!("undo {}", act.id));
    let undo = action_of(&fx, &row);
    assert_eq!(undo.kind, ActionKind::Undo);
    assert_eq!(
        undo.undoes,
        Some(act.id.clone()),
        "kind undo, undoes the original act_"
    );
    assert_eq!(undo.ops, vec![row.op.clone()]);
    assert!(
        undo.affected.iter().any(|a| a.object == seat.id.to_any()),
        "the resurrected seat is recorded"
    );
    let orig = action(&fx, &act.id);
    assert_eq!(
        orig.undone_by,
        vec![row.op.clone()],
        "the original action names the undo op"
    );
    assert!(orig.rev > rev_before, "the original record's rev is bumped");

    let again = plan_err(&fx, &format!("undo {}", act.id));
    assert!(again.contains("already undone"), "{again}");
    assert!(
        plan_err(&fx, &format!("undo {}", undo.id)).contains("cannot be undone"),
        "an undo is history, not a candidate"
    );
}

// exclusions added by a retirement ------------------------------------------------------------

fn duo_setup(fx: &Fx) -> (MemberId, MemberId) {
    alpha(fx);
    let (e, r) = (MemberId::new(), MemberId::new());
    create_template(
        fx,
        "duo",
        &[m(&e, "engineer", "active"), m(&r, "reviewer", "active")],
    );
    apply_app(fx, "duo", "one");
    (e, r)
}

fn tab_close_engineer(fx: &Fx) -> (SeatRecord, ActionRecord) {
    let eng = seat_named(fx, "engineer");
    let mut ids = vec![eng.id.to_any()];
    ids.extend(
        clones_of(fx, &eng.id)
            .iter()
            .filter(|c| c.lifecycle == CloneLifecycle::Active)
            .map(|c| c.id.to_any()),
    );
    let act = cascade(fx, CascadeRule::Tab, &ids);
    (eng, act)
}

#[test]
fn undo_tab_close_removes_the_exclusion_it_added() {
    let fx = fx();
    let (e, _r) = duo_setup(&fx);
    let (eng, act) = tab_close_engineer(&fx);
    let a = app(&fx, "one");
    assert_eq!(a.exclusions, vec![e.clone()]);
    let rows = act.compensation["exclusions_added"]
        .as_array()
        .expect("recorded");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["seat"].as_str(), Some(eng.id.to_string().as_str()));
    assert_eq!(
        rows[0]["application"].as_str(),
        Some(a.id.to_string().as_str())
    );
    assert_eq!(rows[0]["member"].as_str(), Some(e.to_string().as_str()));
    let st = crate::templates::structure::effective_structure(&view(&fx), &a).unwrap();
    assert!(st.excluded.contains(&e));

    let sp = plan(&fx, &format!("undo {}", act.id));
    assert_eq!(apply_plan(&fx, &sp).state, OpState::Committed);
    let a = app(&fx, "one");
    assert!(a.exclusions.is_empty(), "{:?}", a.exclusions);
    let st = crate::templates::structure::effective_structure(&view(&fx), &a).unwrap();
    assert!(!st.excluded.contains(&e));
    assert!(st.seats.iter().any(|s| s.member.as_ref() == Some(&e)));
}

#[test]
fn undo_keeps_exclusions_it_did_not_add() {
    let fx = fx();
    let (e, r) = duo_setup(&fx);
    commit(&fx, "seat retire reviewer");
    assert_eq!(app(&fx, "one").exclusions, vec![r.clone()]);
    let (_eng, act) = tab_close_engineer(&fx);
    assert_eq!(app(&fx, "one").exclusions, vec![r.clone(), e.clone()]);
    let sp = plan(&fx, &format!("undo {}", act.id));
    assert_eq!(apply_plan(&fx, &sp).state, OpState::Committed);
    assert_eq!(app(&fx, "one").exclusions, vec![r]);
}

#[test]
fn seat_resurrect_removes_its_retirements_exclusion() {
    let fx = fx();
    let (e, _r) = duo_setup(&fx);
    let eng = seat_named(&fx, "engineer");
    commit(&fx, "seat retire engineer");
    assert_eq!(app(&fx, "one").exclusions, vec![e]);
    commit(&fx, &format!("seat resurrect {} --active", eng.id));
    assert!(app(&fx, "one").exclusions.is_empty());
}

#[test]
fn seat_resurrection_writes_a_restore_intent_for_a_seated_clone() {
    let fx = fx();
    alpha(&fx);
    let foreman = active_seat(&fx, "foreman");
    let c = clones_of(&fx, &foreman.id).remove(0);
    assign_threads_seat(&fx, &c.id, "seat-A");
    commit(&fx, "seat retire foreman");
    assert_eq!(clone_by_id(&fx, &c.id).lifecycle, CloneLifecycle::Retired);
    let row = commit(&fx, &format!("seat resurrect {} --active", foreman.id));
    let back = clone_by_id(&fx, &c.id);
    assert_eq!(back.lifecycle, CloneLifecycle::Active);
    assert_eq!(
        back.seat_intent,
        Some(crate::model::clone::SeatIntent::Restore {
            seat: "seat-A".into(),
            epoch: row.op.clone(),
            threads_done: false,
            launched: None,
            last_refusal: None,
        })
    );
}

#[test]
fn seat_resurrection_of_a_seatless_clone_writes_no_restore_intent() {
    let fx = fx();
    alpha(&fx);
    let foreman = active_seat(&fx, "foreman");
    let c = clones_of(&fx, &foreman.id).remove(0);
    assert_eq!(c.threads_seat, None);
    commit(&fx, "seat retire foreman");
    commit(&fx, &format!("seat resurrect {} --active", foreman.id));
    let back = clone_by_id(&fx, &c.id);
    assert_eq!(back.lifecycle, CloneLifecycle::Active);
    assert_eq!(back.seat_intent, None);
}

#[test]
fn review_legacy_added_member_compensation_without_agents_undoes() {
    let fx = fx();
    create_template(&fx, "legacy", &[]);
    let member = MemberId::new();
    let before = "name = 'legacy'\n";
    let after = format!(
        "name = 'legacy'\n[[members]]\nid = '{member}'\nname = 'dispatcher'\nstartup = 'deferred'\nrole = 'dispatcher'\nrole_ref = 'unused'\n"
    );
    let path = write_doc(&fx, &after);
    let row = commit(&fx, &format!("template edit legacy --from {path}"));
    let mut action = action_of(&fx, &row);
    // Persisted pre-seat-template compensation: no kind, no agents_md, old duty spelling.
    action.compensation.insert(
        "before".into(),
        toml::Value::Table(toml::from_str(before).unwrap()),
    );
    action.compensation.insert(
        "after".into(),
        toml::Value::Table(toml::from_str(&after).unwrap()),
    );
    let inverse = super::preview::template_inverse(&view(&fx), &action).unwrap();
    let super::preview::Inverse::Ready(args) = inverse else {
        panic!("historical member-add compensation should be undoable: {inverse:?}");
    };
    let template = args["template"].as_str().unwrap();
    let document: crate::templates::document::TemplateDocument =
        serde_json::from_value(args["document"].clone()).unwrap();
    assert!(document.members.is_empty());
    let path = write_doc(&fx, &toml::to_string(&document).unwrap());
    let p = plan(&fx, &format!("template edit {template} --from {path}"));
    assert!(p.plan.repair_required.is_none());
    assert_eq!(apply_plan(&fx, &p).state, OpState::Committed);
    assert!(tpl(&fx, "legacy").members.is_empty());
}

#[test]
fn reconnect_undo_refuses_external_boundary_with_reverse_reconnect_guidance() {
    let fx = fx();
    let head = fx.store.head().unwrap();
    let row = commit(
        &fx,
        &format!(
            "threads reconnect --from legacy --to {} --head {}",
            "02".repeat(16),
            head.0
        ),
    );
    let err = plan_err(&fx, &format!("undo {}", row.action.unwrap()));
    assert!(err.contains("external namespace boundary"), "{err}");
    assert!(err.contains("reverse reconnect"), "{err}");
}

#[test]
fn reconnect_prevents_preboundary_retirement_undo_reactivating_old_references() {
    let fx = fx();
    commit(&fx, "teamspace create alpha");
    commit(
        &fx,
        "seat create old --teamspace alpha --active --harness shell",
    );
    let retired = commit(&fx, "seat retire old");
    let head = fx.store.head().unwrap();
    commit(
        &fx,
        &format!(
            "threads reconnect --from legacy --to {} --head {}",
            "02".repeat(16),
            head.0
        ),
    );
    let err = plan_err(&fx, &format!("undo {}", retired.action.unwrap()));
    assert!(err.contains("previous threads namespace"), "{err}");
}

/// Make `seat` the node manager explicitly (independent of first-seat assignment).
fn make_node_manager(fx: &Fx, seat: &SeatId) {
    use crate::ports::writer::Writer;
    let op =
        fx.w.admit(crate::plan::managers::testing::request(Some(seat)))
            .unwrap();
    fx.w.drain().unwrap();
    assert_eq!(
        fx.w.journal().get(&op).unwrap().unwrap().state,
        OpState::Committed
    );
}

// ---------------------------------------------------------------------------------------------
// reparenting on retirement (hg-k4l.26): ApplicationRetire and undo-driven routes
// ---------------------------------------------------------------------------------------------

fn commit_request(fx: &Fx, req: ChangeRequest) {
    let op = fx.w.admit(req).unwrap();
    fx.w.drain().unwrap();
    let row = fx.w.journal().get(&op).unwrap().unwrap();
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
}

/// nm (node manager) <- mid <- lead (created by application `one` from template `lead-tpl`); `r`, outside the
/// application, reports to lead. Returns (hydrate row, ids of nm, lead, r).
fn lead_world(fx: &Fx) -> (OpRow, SeatId, SeatId, SeatId) {
    use crate::plan::managers::reparent::testing::seat_request;
    alpha(fx);
    for n in ["nm", "mid", "r"] {
        commit(fx, &format!("seat create {n} --teamspace alpha"));
    }
    let lead_member = MemberId::new();
    create_template(fx, "lead-tpl", &[m(&lead_member, "lead", "deferred")]);
    let hydrate = apply_app(fx, "lead-tpl", "one");
    let nm = seat_named(fx, "nm").id;
    let mid = seat_named(fx, "mid").id;
    let lead = seat_named(fx, "lead").id;
    let r = seat_named(fx, "r").id;
    commit_request(fx, crate::plan::managers::testing::request(Some(&nm)));
    commit_request(fx, seat_request(&mid, Some(&nm)));
    commit_request(fx, seat_request(&lead, Some(&mid)));
    commit_request(fx, seat_request(&r, Some(&lead)));
    (hydrate, nm, lead, r)
}

fn assert_rewrote_r(fx: &Fx, act: &ActionRecord, r: &SeatId, lead: &SeatId, mid: &SeatId) {
    use crate::plan::managers::reparent::{Rewrite, testing::recorded};
    assert_eq!(seat_by_id(fx, r).manager, Some(mid.clone()));
    assert_eq!(
        recorded(act),
        vec![Rewrite {
            holder: r.to_any(),
            field: "manager".into(),
            old: lead.clone(),
            new: Some(mid.clone()),
        }]
    );
}

#[test]
fn guard_undo_of_creating_hydrate() {
    let fx = fx();
    alpha(&fx);
    let e = MemberId::new();
    create_template(&fx, "team", &[m(&e, "main", "active")]);
    let row = apply_app(&fx, "team", "crew");
    let main = seat_named(&fx, "main");
    make_node_manager(&fx, &main.id);

    let act = action_of(&fx, &row);
    assert_eq!(act.kind, ActionKind::Hydrate);
    let msg = plan_err(&fx, &format!("undo {}", act.id));
    assert!(msg.contains("node manager main"), "{msg}");
    assert!(msg.contains("cannot be retired"), "{msg}");
    assert!(
        msg.contains(crate::plan::managers::NODE_MANAGER_SET_USAGE),
        "{msg}"
    );
    assert_eq!(seat_by_id(&fx, &main.id).lifecycle, Lifecycle::Active);
}

/// `SeatCreate` writes no action record, so "undo of the node manager's first SeatCreate" cannot exist; the
/// creating action undo can target is the hydrate (`guard_undo_of_creating_hydrate`).
#[test]
fn seat_create_has_no_undoable_action() {
    let fx = fx();
    alpha(&fx);
    let row = commit(&fx, "seat create foreman --teamspace alpha --active");
    assert_eq!(row.action, None);
    assert!(list_candidates(&view(&fx), 20).unwrap().is_empty());
}

#[test]
fn reparent_on_application_retire_records_rewrites() {
    let fx = fx();
    let (_hydrate, _nm, lead, r) = lead_world(&fx);
    let mid = seat_named(&fx, "mid").id;
    let row = commit(&fx, "application retire one");
    assert_eq!(seat_by_id(&fx, &lead).lifecycle, Lifecycle::Retired);
    let act = action_of(&fx, &row);
    assert_eq!(act.kind, ActionKind::ApplicationRetire);
    assert_rewrote_r(&fx, &act, &r, &lead, &mid);
}

#[test]
fn observed_cascade_of_leaf_with_broken_chain_records_no_fallback() {
    use crate::plan::managers::reparent::{
        REPARENT_FALLBACK_KEY, REPARENTED_KEY, testing::seat_request,
    };
    for cyclic in [false, true] {
        let fx = fx();
        alpha(&fx);
        for n in ["nm", "leaf", "x", "y"] {
            commit(&fx, &format!("seat create {n} --teamspace alpha"));
        }
        let nm = seat_named(&fx, "nm").id;
        let leaf = seat_named(&fx, "leaf").id;
        let (x, y) = (seat_named(&fx, "x").id, seat_named(&fx, "y").id);
        commit_request(&fx, crate::plan::managers::testing::request(Some(&nm)));
        if cyclic {
            // leaf leads into a cycle it is not part of: nothing points at leaf.
            commit_request(&fx, seat_request(&leaf, Some(&x)));
            commit_request(&fx, seat_request(&x, Some(&y)));
            commit_request(&fx, seat_request(&y, Some(&x)));
        } else {
            commit_request(&fx, seat_request(&leaf, Some(&SeatId::new())));
        }
        let act = cascade(&fx, CascadeRule::Tab, &[leaf.to_any()]);
        assert_eq!(seat_by_id(&fx, &leaf).lifecycle, Lifecycle::Retired);
        assert!(
            !act.compensation.contains_key(REPARENT_FALLBACK_KEY),
            "cyclic={cyclic}: {:?}",
            act.compensation
        );
        assert!(
            !act.compensation.contains_key(REPARENTED_KEY),
            "cyclic={cyclic}: {:?}",
            act.compensation
        );
    }
}

#[test]
fn reparent_on_undo_of_hydrate() {
    let fx = fx();
    let (hydrate, _nm, lead, r) = lead_world(&fx);
    let mid = seat_named(&fx, "mid").id;
    let h = action_of(&fx, &hydrate);
    assert_eq!(h.kind, ActionKind::Hydrate);
    let row = apply_plan(&fx, &plan(&fx, &format!("undo {}", h.id)));
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat_by_id(&fx, &lead).lifecycle, Lifecycle::Retired);
    let act = action_of(&fx, &row);
    assert_eq!(act.kind, ActionKind::Undo);
    assert_rewrote_r(&fx, &act, &r, &lead, &mid);
}

// ---------------------------------------------------------------------------------------------
// undo restores the manager pointers a retirement reparented (hg-k4l.17)
// ---------------------------------------------------------------------------------------------

/// nm (node manager) <- boss <- r; returns (nm, boss, r).
fn boss_world(fx: &Fx) -> (SeatId, SeatId, SeatId) {
    use crate::plan::managers::reparent::testing::seat_request;
    alpha(fx);
    for n in ["nm", "boss", "r"] {
        commit(fx, &format!("seat create {n} --teamspace alpha"));
    }
    let nm = seat_named(fx, "nm").id;
    let boss = seat_named(fx, "boss").id;
    let r = seat_named(fx, "r").id;
    commit_request(fx, crate::plan::managers::testing::request(Some(&nm)));
    commit_request(fx, seat_request(&boss, Some(&nm)));
    commit_request(fx, seat_request(&r, Some(&boss)));
    (nm, boss, r)
}

/// The reparented pointer goes back to `a` only if `a` comes back with the undo. Here `a` was resurrected and
/// retired again by a later action, so undoing the application retirement restores `b` but leaves `x` on the
/// node manager instead of pointing it at a retired seat.
#[test]
fn undo_retire_leaves_pointer_when_old_seat_stays_retired() {
    use crate::plan::managers::reparent::testing::seat_request;
    let fx = fx();
    alpha(&fx);
    for n in ["nm", "x"] {
        commit(&fx, &format!("seat create {n} --teamspace alpha"));
    }
    let (ma, mb) = (MemberId::new(), MemberId::new());
    create_template(
        &fx,
        "pair",
        &[m(&ma, "a", "deferred"), m(&mb, "b", "deferred")],
    );
    apply_app(&fx, "pair", "one");
    let (nm, x) = (seat_named(&fx, "nm").id, seat_named(&fx, "x").id);
    let (a, b) = (seat_named(&fx, "a").id, seat_named(&fx, "b").id);
    commit_request(&fx, crate::plan::managers::testing::request(Some(&nm)));
    commit_request(&fx, seat_request(&a, Some(&nm)));
    commit_request(&fx, seat_request(&x, Some(&a)));

    let first = action_of(&fx, &commit(&fx, "application retire one"));
    assert_eq!(seat_by_id(&fx, &x).manager, Some(nm.clone()));
    commit(&fx, "seat resurrect a");
    commit(&fx, "seat retire a");
    assert_eq!(seat_by_id(&fx, &a).lifecycle, Lifecycle::Retired);

    let sp = plan(&fx, &format!("undo {}", first.id));
    assert!(
        !sp.plan
            .effects
            .iter()
            .any(|e| e.kind == "seat.manager" && e.object == x.to_any()),
        "{:?}",
        sp.plan.effects
    );
    assert!(
        sp.plan
            .warnings
            .iter()
            .any(|w| w.contains("not brought back")),
        "{:?}",
        sp.plan.warnings
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat_by_id(&fx, &x).manager, Some(nm));
    assert_ne!(seat_by_id(&fx, &b).lifecycle, Lifecycle::Retired);
    assert_eq!(seat_by_id(&fx, &a).lifecycle, Lifecycle::Retired);
}

#[test]
fn undo_retire_restores_reparented_pointers() {
    let fx = fx();
    let (nm, boss, r) = boss_world(&fx);
    let ts = ts_named(&fx, "alpha").id;
    commit_request(
        &fx,
        crate::plan::managers::reparent::testing::teamspace_request(&ts, Some(&boss)),
    );
    let retire = commit(&fx, "seat retire boss");
    assert_eq!(seat_by_id(&fx, &r).manager, Some(nm.clone()));
    assert_eq!(ts_named(&fx, "alpha").default_manager, Some(nm.clone()));

    let act = action_of(&fx, &retire);
    let sp = plan(&fx, &format!("undo {}", act.id));
    let restores: Vec<_> = sp
        .plan
        .effects
        .iter()
        .filter(|e| e.kind == "seat.manager" || e.kind == "teamspace.default_manager")
        .collect();
    assert_eq!(restores.len(), 2, "{restores:?}");
    let seat_fx = restores.iter().find(|e| e.kind == "seat.manager").unwrap();
    assert_eq!(seat_fx.object, r.to_any());
    assert_eq!(seat_fx.detail["from"], json!(nm));
    assert_eq!(seat_fx.detail["to"], json!(boss));
    assert!(sp.plan.warnings.is_empty(), "{:?}", sp.plan.warnings);

    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat_by_id(&fx, &boss).lifecycle, Lifecycle::Dormant);
    assert_eq!(seat_by_id(&fx, &r).manager, Some(boss.clone()));
    assert_eq!(ts_named(&fx, "alpha").default_manager, Some(boss));
}

#[test]
fn undo_application_retire_restores_pointers() {
    let fx = fx();
    let (_hydrate, _nm, lead, r) = lead_world(&fx);
    let row = commit(&fx, "application retire one");
    let mid = seat_named(&fx, "mid").id;
    assert_eq!(seat_by_id(&fx, &r).manager, Some(mid));
    let act = action_of(&fx, &row);
    assert_eq!(act.kind, ActionKind::ApplicationRetire);

    let undo = apply_plan(&fx, &plan(&fx, &format!("undo {}", act.id)));
    assert_eq!(undo.state, OpState::Committed, "{:?}", undo.rejection);
    assert_ne!(seat_by_id(&fx, &lead).lifecycle, Lifecycle::Retired);
    assert_eq!(seat_by_id(&fx, &r).manager, Some(lead));
}

#[test]
fn undo_leaves_changed_pointer_and_lists_it() {
    use crate::plan::managers::reparent::testing::seat_request;
    let fx = fx();
    let (nm, boss, r) = boss_world(&fx);
    commit(&fx, "seat create other --teamspace alpha");
    let other = seat_named(&fx, "other").id;
    let retire = commit(&fx, "seat retire boss");
    assert_eq!(seat_by_id(&fx, &r).manager, Some(nm));
    commit_request(&fx, seat_request(&r, Some(&other)));

    let act = action_of(&fx, &retire);
    let sp = plan(&fx, &format!("undo {}", act.id));
    assert!(kinds_of(&sp, "seat.manager").is_empty());
    assert_eq!(sp.plan.warnings.len(), 1, "{:?}", sp.plan.warnings);
    assert!(
        sp.plan.warnings[0].contains(&r.to_string()) && sp.plan.warnings[0].contains("changed"),
        "{:?}",
        sp.plan.warnings
    );

    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_ne!(seat_by_id(&fx, &boss).lifecycle, Lifecycle::Retired);
    assert_eq!(seat_by_id(&fx, &r).manager, Some(other));
}

// ---------------------------------------------------------------------------------------------
// chained reparent rows on multi-seat retirement (hg-k4l.54)
// ---------------------------------------------------------------------------------------------

/// x -> a -> b -> nm, a and b both retiring in one mutation (a listed before b), x outside.
#[test]
fn undo_two_hop_teamspace_retire_restores_original() {
    use crate::plan::managers::reparent::{
        Rewrite,
        testing::{recorded, seat_request},
    };
    let fx = fx();
    alpha(&fx);
    commit(&fx, "teamspace create beta");
    for n in ["nm", "x"] {
        commit(&fx, &format!("seat create {n} --teamspace beta"));
    }
    for n in ["a", "b"] {
        commit(&fx, &format!("seat create {n} --teamspace alpha"));
    }
    let (nm, x) = (seat_named(&fx, "nm").id, seat_named(&fx, "x").id);
    let (a, b) = (seat_named(&fx, "a").id, seat_named(&fx, "b").id);
    commit_request(&fx, crate::plan::managers::testing::request(Some(&nm)));
    commit_request(&fx, seat_request(&b, Some(&nm)));
    commit_request(&fx, seat_request(&a, Some(&b)));
    commit_request(&fx, seat_request(&x, Some(&a)));

    let retire = commit(&fx, "teamspace retire alpha");
    assert_eq!(seat_by_id(&fx, &x).manager, Some(nm.clone()));
    let act = action_of(&fx, &retire);
    assert_eq!(
        recorded(&act),
        vec![Rewrite {
            holder: x.to_any(),
            field: "manager".into(),
            old: a.clone(),
            new: Some(nm.clone()),
        }]
    );

    let sp = plan(&fx, &format!("undo {}", act.id));
    let restores: Vec<_> = sp
        .plan
        .effects
        .iter()
        .filter(|e| e.kind == "seat.manager")
        .collect();
    assert_eq!(restores.len(), 1, "{restores:?}");
    assert_eq!(restores[0].object, x.to_any());
    assert_eq!(restores[0].detail["from"], json!(nm));
    assert_eq!(restores[0].detail["to"], json!(a));
    assert!(sp.plan.warnings.is_empty(), "{:?}", sp.plan.warnings);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat_by_id(&fx, &x).manager, Some(a));
}

/// Same chain, retired through an application: a (lead) and b (mid) are the application's seats.
#[test]
fn undo_two_hop_application_retire_restores_original() {
    use crate::plan::managers::reparent::{
        Rewrite,
        testing::{recorded, seat_request},
    };
    let fx = fx();
    alpha(&fx);
    for n in ["nm", "x"] {
        commit(&fx, &format!("seat create {n} --teamspace alpha"));
    }
    let (ma, mb) = (MemberId::new(), MemberId::new());
    create_template(
        &fx,
        "pair",
        &[m(&ma, "a", "deferred"), m(&mb, "b", "deferred")],
    );
    apply_app(&fx, "pair", "one");
    let (nm, x) = (seat_named(&fx, "nm").id, seat_named(&fx, "x").id);
    let (a, b) = (seat_named(&fx, "a").id, seat_named(&fx, "b").id);
    commit_request(&fx, crate::plan::managers::testing::request(Some(&nm)));
    commit_request(&fx, seat_request(&b, Some(&nm)));
    commit_request(&fx, seat_request(&a, Some(&b)));
    commit_request(&fx, seat_request(&x, Some(&a)));

    let retire = commit(&fx, "application retire one");
    assert_eq!(seat_by_id(&fx, &x).manager, Some(nm.clone()));
    let act = action_of(&fx, &retire);
    assert_eq!(
        recorded(&act),
        vec![Rewrite {
            holder: x.to_any(),
            field: "manager".into(),
            old: a.clone(),
            new: Some(nm),
        }]
    );
    let sp = plan(&fx, &format!("undo {}", act.id));
    assert!(sp.plan.warnings.is_empty(), "{:?}", sp.plan.warnings);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat_by_id(&fx, &x).manager, Some(a));
}

/// Action records written before the fix list chained rows (a -> b, then b -> nm): undo judges and restores them
/// as one a -> nm row.
#[test]
fn pointer_restores_collapses_chained_rows() {
    use crate::plan::managers::reparent::{REPARENTED_KEY, Rewrite, testing::seat_request};
    let fx = fx();
    let (nm, _boss, x) = boss_world(&fx);
    let (a, b) = (SeatId::new(), SeatId::new());
    commit_request(&fx, seat_request(&x, Some(&nm)));
    let mut act = action_of(&fx, &commit(&fx, "seat retire boss"));
    let row = |old: &SeatId, new: &SeatId| {
        Rewrite {
            holder: x.to_any(),
            field: "manager".into(),
            old: old.clone(),
            new: Some(new.clone()),
        }
        .to_toml()
    };
    act.compensation.insert(
        REPARENTED_KEY.into(),
        toml::Value::Array(vec![row(&a, &b), row(&b, &nm)]),
    );
    let (effects, warnings) =
        super::preview::pointer_restores(&view(&fx), &act, &[a.clone()].into()).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(effects.len(), 1, "{effects:?}");
    assert_eq!(effects[0].object, x.to_any());
    assert_eq!(effects[0].detail["from"], json!(nm));
    assert_eq!(effects[0].detail["to"], json!(a));
}

#[test]
fn undo_of_teamspace_retire_restores_reparented_default() {
    use crate::plan::managers::reparent::testing::{recorded, teamspace_request};
    let fx = fx();
    alpha(&fx);
    commit(&fx, "teamspace create beta");
    commit(&fx, "seat create nm --teamspace alpha");
    commit(&fx, "seat create r --teamspace beta");
    let (nm, r) = (seat_named(&fx, "nm").id, seat_named(&fx, "r").id);
    commit_request(&fx, crate::plan::managers::testing::request(Some(&nm)));
    let beta = ts_named(&fx, "beta").id;
    commit_request(&fx, teamspace_request(&beta, Some(&r)));

    let row = commit(&fx, "teamspace retire beta");
    let act = action_of(&fx, &row);
    assert_eq!(recorded(&act).len(), 1);
    assert_eq!(ts_named(&fx, "beta").default_manager, Some(nm));

    let sp = plan(&fx, &format!("undo {}", act.id));
    assert!(
        sp.plan.warnings.is_empty(),
        "no changed-since warning: {:?}",
        sp.plan.warnings
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(ts_named(&fx, "beta").default_manager, Some(r));
}
