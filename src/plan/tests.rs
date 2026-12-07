use super::commands::{
    PlanDeps, admit_apply, create_plan, op_result, register_commands, show_plan,
};
use super::core_kinds::register_core_kinds;
use super::hash::{canonical_json, plan_hash, same_effects};
use super::kind::{KindRegistry, OrgKind, PlanBody, PlanCx, PlanError, make_plan};
use super::store::PlanStore;
use super::types::{Plan, PlanEffect, PlanRequest, Reserved, StoredPlan};
use crate::daemon::registry::{CallerInfo, CommandCtx, Registry};
use crate::ipc::IpcErrorCode;
use crate::journal::{Journal, OpRow};
use crate::model::action::ActionRecord;
use crate::model::change::{ChangeRequest, ConfirmedPlan, RequestKind, Requester};
use crate::model::clone::CloneRecord;
use crate::model::common::{CloneLifecycle, Lifecycle, RetireMechanism};
use crate::model::operation::{Confirmation, OpState};
use crate::model::seat::SeatRecord;
use crate::model::teamspace::TeamspaceRecord;
use crate::model::{AnyId, CommitId, OpId, PlanId, SeatId};
use crate::ports::clock::ManualClock;
use crate::ports::store::{ObjectLocation, Store};
use crate::ports::writer::Writer;
use crate::store::GitStore;
use crate::store::init::init_instance;
use crate::store::layout;
use crate::store::tree::{CommitView, TreeRead};
use crate::writer::{MutationCx, MutationError, MutationRegistry, WriterConfig, WriterCore};
use chrono::TimeZone;
use serde_json::json;
use std::sync::Arc;

#[cfg(feature = "test-support")]
#[path = "../../tests/support/isolated.rs"]
mod isolated;

/// Run global failpoint tests in an exact-filtered, guarded private process.
#[cfg(feature = "test-support")]
fn isolated_crash_test(name: &str) -> bool {
    const CHILD: &str = "HG_PLAN_CRASH_TEST_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(name) {
        return true;
    }
    let root = isolated::TestRoot::new();
    let log_path = root.path().join("crash-test.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut child = root.spawn(
        root.command(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env(CHILD, name)
            .env("TMPDIR", root.path())
            .stdout(log.try_clone().unwrap())
            .stderr(log),
    );
    let status = child
        .wait_timeout(std::time::Duration::from_secs(30))
        .expect("isolated crash test timed out");
    let output = std::fs::read_to_string(&log_path).unwrap();
    assert!(status.success(), "isolated crash test failed: {output}");
    assert!(
        output.contains(&format!("test {name} ... ok"))
            && output.contains("test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;")
            && output
                .lines()
                .filter(|line| line.starts_with("test result:"))
                .count()
                == 1,
        "isolated crash test did not execute exactly its selected case: {output}"
    );
    assert!(root.violations().is_empty(), "{}", root.violations());
    false
}

fn t0() -> crate::model::Timestamp {
    chrono::Utc.with_ymd_and_hms(2026, 10, 2, 12, 0, 0).unwrap()
}

struct Fx {
    _tmp: tempfile::TempDir,
    root: std::path::PathBuf,
    deps: PlanDeps,
    w: Arc<WriterCore>,
    store: Arc<GitStore>,
}

/// Fixture whose graph already names a node manager (a seat that does not exist), so the first seat created is
/// not auto-assigned (and not forced Active). For tests about unrelated behaviour.
fn fx() -> Fx {
    fx_with_opt_out(true)
}

/// Fixture on a pristine graph: no node manager, no seats. Node-manager tests use this one.
fn fx_fresh() -> Fx {
    fx_with_opt_out(false)
}

fn fx_with_opt_out(opt_out: bool) -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("inst");
    init_instance(&root).unwrap();
    if opt_out {
        super::managers::testing::opt_out(&root);
    }
    let mut kinds = KindRegistry::default();
    register_core_kinds(&mut kinds);
    super::kinds_extra::register_kinds(&mut kinds);
    let kinds = Arc::new(kinds);
    let plans = Arc::new(PlanStore::new(root.join(".graph-local/plans")));
    let journal = Arc::new(Journal::open(&Journal::path_in(&root)).unwrap());
    let mut reg = MutationRegistry::default();
    kinds.register_mutations(&mut reg, plans.clone(), journal.clone());
    crate::threads::register_mutations(&mut reg);
    reg.register(
        super::managers::reparent::testing::SET_POINTER_KEY,
        Arc::new(super::managers::reparent::testing::SetPointer),
    );
    reg.register(
        super::managers::testing::SET_NODE_MANAGER_KEY,
        Arc::new(super::managers::testing::SetNodeManager),
    );
    reg.register(TEST_POINTERS_KEY, Arc::new(TestPointers));
    reg.register(SET_POINTERS_KEY, Arc::new(SetPointers));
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
        clock,
        instance: root.clone(),
    };
    Fx {
        _tmp: tmp,
        root,
        deps,
        w,
        store,
    }
}

fn words(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_owned).collect()
}

fn plan(fx: &Fx, change: &str) -> StoredPlan {
    let v = create_plan(&fx.deps, &CallerInfo::default(), words(change))
        .unwrap_or_else(|e| panic!("{change}: {}", e.message));
    let id: PlanId = v["plan_id"].as_str().unwrap().parse().unwrap();
    fx.deps.plans.get(&id).unwrap().unwrap()
}

fn apply_plan(fx: &Fx, sp: &StoredPlan) -> OpRow {
    let op = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "relay",
    )
    .unwrap_or_else(|e| panic!("admit: {}", e.message));
    fx.w.drain().unwrap();
    fx.w.journal().get(&op).unwrap().unwrap()
}

/// Plan and apply one change; it must commit.
fn commit(fx: &Fx, change: &str) -> OpRow {
    let sp = plan(fx, change);
    let row = apply_plan(fx, &sp);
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

fn seat(fx: &Fx, name: &str, lifecycle: Option<Lifecycle>) -> (ObjectLocation, SeatRecord) {
    let mut found: Vec<_> = layout::all_seats(&view(fx))
        .unwrap()
        .into_iter()
        .filter(|(_, s)| s.name == name && lifecycle.is_none_or(|l| s.lifecycle == l))
        .collect();
    assert_eq!(
        found.len(),
        1,
        "seat {name} {lifecycle:?}: {} matches",
        found.len()
    );
    found.remove(0)
}

fn teamspace(fx: &Fx, name: &str) -> (ObjectLocation, TeamspaceRecord) {
    let mut found: Vec<_> = layout::list_teamspaces(&view(fx))
        .unwrap()
        .into_iter()
        .filter(|(_, t)| t.name == name)
        .collect();
    assert_eq!(found.len(), 1, "teamspace {name}");
    found.remove(0)
}

fn clones_of(fx: &Fx, seat_id: &SeatId) -> Vec<(ObjectLocation, CloneRecord)> {
    layout::all_clones(&view(fx))
        .unwrap()
        .into_iter()
        .filter(|(_, c)| &c.seat == seat_id)
        .collect()
}

fn kinds_of(sp: &StoredPlan) -> Vec<String> {
    sp.plan.effects.iter().map(|e| e.kind.clone()).collect()
}

fn count(sp: &StoredPlan, kind: &str) -> usize {
    sp.plan.effects.iter().filter(|e| e.kind == kind).count()
}

fn action_of(fx: &Fx, row: &OpRow) -> ActionRecord {
    let act = row.action.clone().expect("op carries an action");
    let v = view(fx);
    let loc = layout::locate(&v, &act.to_any())
        .unwrap()
        .expect("action record committed");
    crate::store::record::read_toml(&v, &loc.record_path)
        .unwrap()
        .unwrap()
}

/// teamspace `alpha` (dormant) with a dormant seat `one` ready for use.
fn alpha(fx: &Fx) {
    commit(fx, "teamspace create alpha");
}

// ---------------------------------------------------------------------------------------------
// Step 1: types and hashing
// ---------------------------------------------------------------------------------------------

#[test]
fn canonical_json_sorts_nested_keys() {
    let v: serde_json::Value =
        serde_json::from_str(r#"{"b":{"z":1,"a":[{"y":2,"x":3}]},"a":null}"#).unwrap();
    assert_eq!(
        canonical_json(&v),
        r#"{"a":null,"b":{"a":[{"x":3,"y":2}],"z":1}}"#
    );
}

fn sample_plan() -> Plan {
    let seat = SeatId::new();
    Plan {
        id: PlanId::new(),
        request: PlanRequest {
            kind: RequestKind::SeatRetire,
            args: json!({"seat": "x", "n": 1}),
        },
        committed_rev: CommitId("a".repeat(40)),
        relied_on: vec![],
        effects: vec![PlanEffect::new(
            "seat.retire",
            seat,
            json!({"name": "x", "b": 1, "a": 2}),
        )],
        warnings: vec!["w".into()],
        repair_required: None,
        reserved: Reserved::default(),
    }
}

#[test]
fn plan_hash_stable_across_runs_and_key_order() {
    let p = sample_plan();
    let h1 = plan_hash(&p);
    assert_eq!(h1, plan_hash(&p.clone()));
    assert_eq!(h1.len(), 64);
    let mut q = p.clone();
    q.request.args = serde_json::from_str(r#"{"n":1,"seat":"x"}"#).unwrap();
    q.effects[0].detail = serde_json::from_str(r#"{"a":2,"name":"x","b":1}"#).unwrap();
    assert_eq!(h1, plan_hash(&q), "key order must not matter");
}

#[test]
fn plan_hash_ignores_commit_and_plan_id() {
    let p = sample_plan();
    let mut q = p.clone();
    q.id = PlanId::new();
    q.committed_rev = CommitId("b".repeat(40));
    q.warnings.push("another warning".into());
    q.reserved.0.insert("act".into(), "x".into());
    assert_eq!(plan_hash(&p), plan_hash(&q));
}

#[test]
fn plan_hash_changes_with_effects() {
    let p = sample_plan();
    let mut q = p.clone();
    q.effects[0].detail = json!({"name": "y"});
    assert_ne!(plan_hash(&p), plan_hash(&q));
    let mut r = p.clone();
    r.effects[0].induced = true;
    assert_ne!(plan_hash(&p), plan_hash(&r));
    let mut s = p.clone();
    s.request.args = json!({"seat": "other"});
    assert_ne!(plan_hash(&p), plan_hash(&s));
}

#[test]
fn same_effects_ignores_order() {
    let a = PlanEffect::new("seat.retire", SeatId::new(), json!({}));
    let b = PlanEffect::new(
        "clone.retire",
        crate::model::CloneId::new(),
        json!({"n": 1}),
    );
    assert!(same_effects(
        &[a.clone(), b.clone()],
        &[b.clone(), a.clone()]
    ));
    assert!(!same_effects(
        &[a.clone(), b.clone()],
        std::slice::from_ref(&a)
    ));
    assert!(
        !same_effects(&[a.clone(), a.clone()], &[a.clone(), b.clone()]),
        "multiset, not set"
    );
}

#[test]
fn reserved_ids_mint_once_and_survive_roundtrip() {
    let mut r = Reserved::default();
    let a: SeatId = r.get_or_mint("seat");
    assert_eq!(
        r.get_or_mint::<SeatId>("seat"),
        a,
        "second mint must return the same id"
    );
    assert_eq!(r.get::<SeatId>("seat"), Some(a.clone()));
    assert_eq!(r.get::<SeatId>("other"), None);
    let back: Reserved = serde_json::from_str(&serde_json::to_string(&r).unwrap()).unwrap();
    assert_eq!(back.get::<SeatId>("seat"), Some(a));
}

#[test]
fn effect_describe_marks_induced() {
    let e = PlanEffect::new("seat.retire", SeatId::new(), json!({"name": "foreman"}));
    assert!(e.describe().starts_with("seat.retire st_"));
    assert!(e.describe().contains("name=foreman"));
    assert!(!e.describe().contains("(induced)"));
    assert!(e.induced().describe().ends_with("(induced)"));
}

// ---------------------------------------------------------------------------------------------
// Step 2: store
// ---------------------------------------------------------------------------------------------

#[test]
fn plan_store_roundtrip_and_prune() {
    let tmp = tempfile::tempdir().unwrap();
    let store = PlanStore::new(tmp.path().join("plans"));
    let mk = |at| {
        let p = sample_plan();
        StoredPlan {
            hash: plan_hash(&p),
            plan: p,
            created_at: at,
            caller: CallerInfo::default(),
            requester: Requester::default(),
            supersedes: Some(OpId::new()),
        }
    };
    let old = mk(t0());
    let new = mk(t0() + chrono::Duration::hours(2));
    store.put(&old).unwrap();
    store.put(&new).unwrap();
    assert_eq!(store.get(&old.plan.id).unwrap().unwrap(), old);
    assert_eq!(store.get(&PlanId::new()).unwrap(), None);
    let removed = store
        .prune_older_than(t0() + chrono::Duration::hours(1))
        .unwrap();
    assert_eq!(removed, 1);
    assert_eq!(store.get(&old.plan.id).unwrap(), None);
    assert!(store.get(&new.plan.id).unwrap().is_some());
    let leftovers: Vec<_> = std::fs::read_dir(store.dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        leftovers,
        vec![format!("{}.json", new.plan.id)],
        "no temp files may linger"
    );
}

// ---------------------------------------------------------------------------------------------
// Grammar and registry
// ---------------------------------------------------------------------------------------------

#[test]
fn grammar_flag_positional_and_has() {
    use super::grammar::{flag, has, positional, positionals};
    let w = words("foreman --teamspace alpha --active --model=opus extra");
    assert_eq!(flag(&w, "--teamspace").as_deref(), Some("alpha"));
    assert_eq!(flag(&w, "--model").as_deref(), Some("opus"));
    assert_eq!(flag(&w, "--missing"), None);
    assert!(has(&w, "--active"));
    assert!(!has(&w, "--dormant"));
    assert_eq!(
        positionals(&w),
        vec!["foreman", "extra"],
        "value of --teamspace and boolean --active are not positional"
    );
    assert_eq!(positional(&w, 1).as_deref(), Some("extra"));
    assert_eq!(positional(&w, 2), None);
}

#[test]
fn registry_resolves_noun_verb_and_rejects_unknown() {
    let mut reg = KindRegistry::default();
    register_core_kinds(&mut reg);
    let (k, rest) = reg
        .resolve(&words("seat create foreman --teamspace a"))
        .unwrap();
    assert_eq!(k.kind(), RequestKind::SeatCreate);
    assert_eq!(rest, words("foreman --teamspace a"));
    let err = reg.resolve(&words("seat explode x")).err().unwrap();
    assert!(
        err.to_string().contains("seat retire"),
        "usage lists the known changes: {err}"
    );
    assert!(reg.resolve(&[]).is_err());
}

struct Observer;
impl OrgKind for Observer {
    fn kind(&self) -> RequestKind {
        RequestKind::Observed
    }
    fn verbs(&self) -> &'static [(&'static str, &'static str)] {
        &[("observed", "x")]
    }
    fn parse(&self, _: &[String], _: &CallerInfo) -> Result<serde_json::Value, PlanError> {
        Ok(json!({}))
    }
    fn plan(
        &self,
        _: &PlanCx<'_>,
        _: &serde_json::Value,
        _: &mut Reserved,
    ) -> Result<PlanBody, PlanError> {
        unreachable!()
    }
    fn mutate(
        &self,
        _: &mut MutationCx<'_>,
        _: &serde_json::Value,
        _: &Plan,
    ) -> Result<crate::writer::Applied, MutationError> {
        unreachable!()
    }
}

#[test]
#[should_panic(expected = "not an organizational kind")]
fn non_organizational_kind_cannot_register() {
    KindRegistry::default().register(Arc::new(Observer));
}

#[test]
#[should_panic(expected = "registered twice")]
fn duplicate_kind_cannot_register() {
    let mut reg = KindRegistry::default();
    register_core_kinds(&mut reg);
    register_core_kinds(&mut reg);
}

#[test]
fn register_mutations_registers_one_key_per_kind() {
    let mut kinds = KindRegistry::default();
    register_core_kinds(&mut kinds);
    let kinds = Arc::new(kinds);
    let mut reg = MutationRegistry::default();
    let tmp = tempfile::tempdir().unwrap();
    let journal = Arc::new(Journal::open(&tmp.path().join("journal.sqlite3")).unwrap());
    kinds.register_mutations(
        &mut reg,
        Arc::new(PlanStore::new("/nonexistent/.graph-local/plans".into())),
        journal,
    );
    let keys = reg.keys();
    assert_eq!(keys.len(), kinds.kinds().len());
    for k in [
        "seat_create",
        "seat_retire",
        "teamspace_resurrect",
        "clone_retire",
    ] {
        assert!(keys.contains(&k.to_owned()), "{k} missing from {keys:?}");
    }
}

// ---------------------------------------------------------------------------------------------
// Step 8: engine behavior
// ---------------------------------------------------------------------------------------------

#[test]
fn plan_hash_stable() {
    let fx = fx();
    alpha(&fx);
    let first = plan(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    let (kind, rest) = fx
        .deps
        .kinds
        .resolve(&words(
            "seat create foreman --teamspace alpha --active --harness shell",
        ))
        .unwrap();
    let args = kind.parse(&rest, &CallerInfo::default()).unwrap();
    let head = fx.store.head().unwrap();
    let v = view(&fx);
    let caller = CallerInfo::default();
    let pcx = PlanCx {
        tree: &v,
        at: head,
        caller: &caller,
        now: t0(),
        instance: &fx.root,
    };
    let again = make_plan(&*kind, &pcx, args, first.plan.reserved.clone()).unwrap();
    assert_ne!(again.id, first.plan.id, "a recompute is a new plan");
    assert_eq!(
        plan_hash(&again),
        first.hash,
        "same change, same revision, same reserved ids"
    );
    // A fresh plan mints different ids, so its hash differs.
    let other = plan(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    assert_ne!(other.hash, first.hash);
}

#[test]
fn unrelated_commit_does_not_stale() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    commit(&fx, "seat create two --teamspace alpha");
    let pending = plan(&fx, "seat rename one uno");
    commit(&fx, "seat rename two dos");
    let row = apply_plan(&fx, &pending);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat(&fx, "uno", None).1.name_history.len(), 1);
    assert_eq!(seat(&fx, "dos", None).1.name, "dos");
}

#[test]
fn same_object_revision_bump_without_effect_change_does_not_stale() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    let pending = plan(&fx, "seat rename one uno");
    let rev_before = seat(&fx, "one", None).1.rev;
    // Two commits on the very same seat that leave it exactly as planned against: rename away and back.
    commit(&fx, "seat rename one tmp");
    commit(&fx, "seat rename tmp one");
    assert!(
        seat(&fx, "one", None).1.rev > rev_before,
        "the relied-on object really was revised"
    );
    let row = apply_plan(&fx, &pending);
    assert_eq!(
        row.state,
        OpState::Committed,
        "identical effects apply despite the revision bump: {:?}",
        row.rejection
    );
    assert_eq!(seat(&fx, "uno", None).1.name, "uno");
}

#[test]
fn same_object_change_stales() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    let one = seat(&fx, "one", None).1.id;
    let stale = plan(&fx, &format!("seat rename {one} uno"));
    commit(&fx, &format!("seat rename {one} eins"));
    let row = apply_plan(&fx, &stale);
    assert_eq!(row.state, OpState::Rejected);
    let rej = row.rejection.unwrap();
    assert_eq!(rej.reason, "stale_plan");
    let new_id = rej
        .explanation
        .split("new plan ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    let new_plan = fx
        .deps
        .plans
        .get(&new_id.parse().unwrap())
        .unwrap()
        .expect("replacement plan stored");
    assert_ne!(new_plan.plan.id, stale.plan.id);
    assert_ne!(new_plan.hash, stale.hash);
    assert!(
        rej.explanation.contains(&new_plan.hash),
        "{}",
        rej.explanation
    );
    assert_eq!(
        seat(&fx, "eins", None).1.name,
        "eins",
        "the stale apply must not have renamed anything"
    );
    // The replacement plan is itself applicable.
    let row = apply_plan(&fx, &new_plan);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat(&fx, "uno", None).1.name, "uno");
}

#[test]
fn plan_whose_name_no_longer_resolves_is_stale_not_applied() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    let pending = plan(&fx, "seat retire one");
    commit(&fx, "seat rename one eins");
    let row = apply_plan(&fx, &pending);
    assert_eq!(row.state, OpState::Rejected);
    let rej = row.rejection.unwrap();
    assert_eq!(rej.reason, "stale_plan");
    assert!(
        rej.explanation.contains("no seat named"),
        "{}",
        rej.explanation
    );
    assert_eq!(
        seat(&fx, "eins", None).1.lifecycle,
        Lifecycle::Dormant,
        "nothing was retired"
    );
}

#[test]
fn effects_change_without_relied_on_change_stales() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    let pending = plan(&fx, "teamspace retire alpha");
    let ts_rev = teamspace(&fx, "alpha").1.rev;
    commit(&fx, "seat create two --teamspace alpha");
    assert_eq!(
        teamspace(&fx, "alpha").1.rev,
        ts_rev,
        "the teamspace record itself is untouched"
    );
    let row = apply_plan(&fx, &pending);
    assert_eq!(row.state, OpState::Rejected);
    let rej = row.rejection.unwrap();
    assert_eq!(rej.reason, "stale_plan");
    assert!(
        rej.explanation.contains("seat.retire"),
        "diff names the new seat effect: {}",
        rej.explanation
    );
    assert_eq!(teamspace(&fx, "alpha").1.lifecycle, Lifecycle::Dormant);
}

#[test]
fn create_plan_reuses_reserved_ids() {
    let fx = fx();
    alpha(&fx);
    let pending = plan(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    let planned_seat: SeatId = pending.plan.reserved.get("seat").unwrap();
    let planned_clone: crate::model::CloneId = pending.plan.reserved.get("clone:0").unwrap();
    commit(&fx, "seat create unrelated --teamspace alpha");
    let row = apply_plan(&fx, &pending);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let (_, rec) = seat(&fx, "foreman", None);
    assert_eq!(rec.id, planned_seat);
    assert_eq!(
        clones_of(&fx, &rec.id)
            .into_iter()
            .map(|(_, c)| c.id)
            .collect::<Vec<_>>(),
        vec![planned_clone]
    );
}

fn active_seat_with_two_clones(fx: &Fx) {
    alpha(fx);
    commit(
        fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    commit(fx, "clone add foreman --name second");
}

#[test]
fn retire_seat_plan_lists_clones_and_closes_tab() {
    let fx = fx();
    active_seat_with_two_clones(&fx);
    let (_, rec) = seat(&fx, "foreman", None);
    let sp = plan(&fx, "seat retire foreman");
    assert_eq!(count(&sp, "seat.retire"), 1);
    assert_eq!(count(&sp, "clone.retire"), 2, "{:?}", kinds_of(&sp));
    assert_eq!(count(&sp, "runtime.close_tab"), 1);
    let listed: Vec<AnyId> = sp
        .plan
        .effects
        .iter()
        .filter(|e| e.kind == "clone.retire")
        .map(|e| e.object.clone())
        .collect();
    for (_, c) in clones_of(&fx, &rec.id) {
        assert!(
            listed.contains(&c.id.to_any()),
            "clone {} missing from plan",
            c.id
        );
    }
    assert!(
        sp.plan.effects.iter().all(|e| !e.induced),
        "an explicit retire has no induced effects"
    );
}

#[test]
fn retire_seat_writes_action_record_with_retired_and_already_retired() {
    let fx = fx();
    active_seat_with_two_clones(&fx);
    let (_, rec) = seat(&fx, "foreman", None);
    let first = clones_of(&fx, &rec.id)
        .into_iter()
        .find(|(_, c)| c.name == "foreman")
        .unwrap()
        .1;
    let second = clones_of(&fx, &rec.id)
        .into_iter()
        .find(|(_, c)| c.name == "second")
        .unwrap()
        .1;
    commit(&fx, &format!("clone retire {}", first.id));
    let row = commit(&fx, "seat retire foreman");
    let act = action_of(&fx, &row);
    assert_eq!(act.kind, crate::model::action::ActionKind::Retire);
    assert_eq!(act.ops, vec![row.op.clone()]);
    let mut retired = act.retired.clone();
    retired.sort();
    let mut want = vec![rec.id.to_any(), second.id.to_any()];
    want.sort();
    assert_eq!(retired, want);
    assert_eq!(act.already_retired, vec![first.id.to_any()]);
    let (_, after) = seat(&fx, "foreman", Some(Lifecycle::Retired));
    let r = after.retired.unwrap();
    assert_eq!(r.action, Some(act.id.clone()));
    assert_eq!(r.op, row.op);
    assert_eq!(
        r.mechanism,
        RetireMechanism::AgentRequest,
        "plan came from a non-human caller"
    );
    assert_eq!(row.action, Some(act.id));
}

#[test]
fn retire_seat_moves_folder_to_archive() {
    let fx = fx();
    active_seat_with_two_clones(&fx);
    let (loc, rec) = seat(&fx, "foreman", None);
    assert!(
        loc.folder.as_str().ends_with("/seats/foreman"),
        "{}",
        loc.folder.as_str()
    );
    commit(&fx, "seat retire foreman");
    let (after, _) = seat(&fx, "foreman", Some(Lifecycle::Retired));
    let want = format!(
        "teamspaces/alpha/archive/seats/foreman-{}",
        rec.id.suffix6().to_ascii_lowercase()
    );
    assert_eq!(after.folder.as_str(), want);
    let v = view(&fx);
    assert!(
        v.store
            .list_dir(
                &v.at,
                &crate::ports::store::RepoPath::new("teamspaces/alpha/seats/foreman").unwrap()
            )
            .unwrap()
            .is_empty()
    );
    for (cloc, c) in clones_of(&fx, &rec.id) {
        assert!(
            cloc.record_path.as_str().starts_with(&want),
            "clone {} did not move with its seat",
            c.id
        );
    }
    // The name is free for reuse.
    commit(&fx, "seat create foreman --teamspace alpha");
    assert_eq!(
        seat(&fx, "foreman", Some(Lifecycle::Dormant))
            .0
            .folder
            .as_str(),
        "teamspaces/alpha/seats/foreman"
    );
}

#[test]
fn resurrect_restores_ids() {
    let fx = fx();
    active_seat_with_two_clones(&fx);
    let (_, rec) = seat(&fx, "foreman", None);
    let all: Vec<_> = clones_of(&fx, &rec.id)
        .into_iter()
        .map(|(_, c)| c)
        .collect();
    let (early, late) = (
        all.iter().find(|c| c.name == "foreman").unwrap(),
        all.iter().find(|c| c.name == "second").unwrap(),
    );
    commit(&fx, &format!("clone retire {}", early.id));
    let retire = commit(&fx, "seat retire foreman");

    let sp = plan(&fx, &format!("seat resurrect {}", rec.id));
    assert_eq!(
        count(&sp, "clone.resurrect"),
        1,
        "only the clone retired by the same act: {:?}",
        kinds_of(&sp)
    );
    let res = apply_plan(&fx, &sp);
    assert_eq!(res.state, OpState::Committed, "{:?}", res.rejection);

    let (loc, back) = seat(&fx, "foreman", None);
    assert_eq!(back.id, rec.id);
    assert_eq!(back.lifecycle, Lifecycle::Dormant);
    assert!(back.retired.is_none());
    assert_eq!(
        loc.folder.as_str(),
        "teamspaces/alpha/seats/foreman",
        "folder back at a live path"
    );
    let clones = clones_of(&fx, &rec.id);
    let by_id = |id: &crate::model::CloneId| {
        clones
            .iter()
            .find(|(_, c)| &c.id == id)
            .map(|(_, c)| c.clone())
            .unwrap()
    };
    assert_eq!(by_id(&late.id).lifecycle, CloneLifecycle::Active);
    assert!(by_id(&late.id).retired.is_none());
    assert_eq!(
        by_id(&early.id).lifecycle,
        CloneLifecycle::Retired,
        "an already-retired clone stays retired"
    );
    let act = action_of(&fx, &res);
    assert_eq!(act.kind, crate::model::action::ActionKind::Resurrect);
    assert_eq!(
        act.compensation.get("resurrects").and_then(|v| v.as_str()),
        retire.action.as_ref().map(|a| a.as_str())
    );
}

#[test]
fn resurrect_active_opens_runtime() {
    let fx = fx();
    active_seat_with_two_clones(&fx);
    commit(&fx, "seat retire foreman");
    let (_, rec) = seat(&fx, "foreman", None);
    let sp = plan(&fx, &format!("seat resurrect {} --active", rec.id));
    assert_eq!(count(&sp, "runtime.open_tab"), 1);
    assert_eq!(count(&sp, "clone.resurrect"), 2);
    assert_eq!(count(&sp, "runtime.open_pane"), 2);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let (_, back) = seat(&fx, "foreman", None);
    assert_eq!(back.lifecycle, Lifecycle::Active);
    assert_eq!(back.activation.last_op, Some(row.op));
}

#[test]
fn retire_last_clone_includes_induced_seat_retirement_and_warning() {
    let fx = fx();
    alpha(&fx);
    commit(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    let (_, rec) = seat(&fx, "foreman", None);
    let only = clones_of(&fx, &rec.id).remove(0).1;
    let sp = plan(&fx, &format!("clone retire {}", only.id));
    let induced: Vec<&PlanEffect> = sp.plan.effects.iter().filter(|e| e.induced).collect();
    assert!(
        induced
            .iter()
            .any(|e| e.kind == "seat.retire" && e.object == rec.id.to_any()),
        "{:?}",
        kinds_of(&sp)
    );
    assert!(induced.iter().any(|e| e.kind == "runtime.close_tab"));
    assert!(
        sp.plan
            .effects
            .iter()
            .any(|e| e.kind == "clone.retire" && !e.induced)
    );
    assert_eq!(sp.plan.warnings.len(), 1);
    assert!(
        sp.plan.warnings[0].contains("seat deactivate"),
        "{:?}",
        sp.plan.warnings
    );

    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat(&fx, "foreman", Some(Lifecycle::Retired)).1.id, rec.id);
    let act = action_of(&fx, &row);
    assert!(
        act.retired.contains(&rec.id.to_any()) && act.retired.contains(&only.id.to_any()),
        "one act covers both"
    );
}

#[test]
fn retire_non_last_clone_leaves_seat_alone() {
    let fx = fx();
    active_seat_with_two_clones(&fx);
    let (_, rec) = seat(&fx, "foreman", None);
    let second = clones_of(&fx, &rec.id)
        .into_iter()
        .find(|(_, c)| c.name == "second")
        .unwrap()
        .1;
    let sp = plan(&fx, &format!("clone retire {}", second.id));
    assert!(sp.plan.warnings.is_empty());
    assert_eq!(kinds_of(&sp), vec!["clone.retire", "runtime.close_pane"]);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat(&fx, "foreman", None).1.lifecycle, Lifecycle::Active);
    let act = action_of(&fx, &row);
    assert_eq!(act.retired, vec![second.id.to_any()]);
}

#[test]
fn deactivate_keeps_clones_active_runtime_absent() {
    let fx = fx();
    alpha(&fx);
    commit(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    let (_, rec) = seat(&fx, "foreman", None);
    let before = clones_of(&fx, &rec.id).remove(0).1;
    let sp = plan(&fx, "seat deactivate foreman");
    assert_eq!(
        kinds_of(&sp),
        vec!["seat.deactivate", "runtime.close_tab"],
        "no clone effects"
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let (_, after) = seat(&fx, "foreman", None);
    assert_eq!(after.lifecycle, Lifecycle::Dormant);
    assert_eq!(after.activation.last_op, Some(row.op));
    let clone = clones_of(&fx, &rec.id).remove(0).1;
    assert_eq!(clone.lifecycle, CloneLifecycle::Active);
    assert_eq!(
        clone.runtime.availability,
        crate::model::common::Availability::Absent
    );
    assert_eq!(clone.rev, before.rev, "the clone record is untouched");
}

#[test]
fn rename_writes_name_history_and_moves_folder() {
    let fx = fx();
    alpha(&fx);
    commit(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    let sp = plan(&fx, "seat rename foreman chief");
    assert_eq!(
        kinds_of(&sp),
        vec!["seat.rename", "runtime.rename_tab", "threads.notify_rename"]
    );
    let n = &sp.plan.effects[2].detail;
    assert_eq!(
        (n["from"].as_str(), n["to"].as_str()),
        (Some("foreman"), Some("chief"))
    );
    assert_eq!(n["path_to"], "teamspaces/alpha/seats/chief");
    let d = &sp.plan.effects[0].detail;
    assert_eq!(
        (d["from"].as_str(), d["to"].as_str()),
        (Some("foreman"), Some("chief"))
    );
    assert_eq!(d["path_to"], "teamspaces/alpha/seats/chief");
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let (loc, rec) = seat(&fx, "chief", None);
    assert_eq!(loc.folder.as_str(), "teamspaces/alpha/seats/chief");
    assert_eq!(rec.name_history.len(), 1);
    let h = &rec.name_history[0];
    assert_eq!((h.old.as_str(), h.new.as_str()), ("foreman", "chief"));
    assert_eq!(h.source, crate::model::common::NameSource::Request);
    assert_eq!(h.observed_at, t0());
    assert!(h.event_at.is_none(), "event time is never invented");
    assert_eq!(clones_of(&fx, &rec.id).len(), 1);
    assert!(
        clones_of(&fx, &rec.id)[0]
            .0
            .record_path
            .as_str()
            .starts_with("teamspaces/alpha/seats/chief/clones/")
    );
}

#[test]
fn rename_to_same_name_is_rejected_at_plan_time() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create foreman --teamspace alpha");
    let err = create_plan(
        &fx.deps,
        &CallerInfo::default(),
        words("seat rename foreman foreman"),
    )
    .unwrap_err();
    assert_eq!(err.code, IpcErrorCode::BadRequest);
}

#[test]
fn teamspace_retire_includes_dormant_seats() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create dormant --teamspace alpha");
    commit(
        &fx,
        "seat create live --teamspace alpha --active --harness shell",
    );
    let sp = plan(&fx, "teamspace retire alpha");
    assert_eq!(count(&sp, "teamspace.retire"), 1);
    assert_eq!(
        count(&sp, "seat.retire"),
        2,
        "dormant seats are retired too: {:?}",
        kinds_of(&sp)
    );
    assert_eq!(count(&sp, "clone.retire"), 1);
    assert_eq!(
        count(&sp, "runtime.close_workspace"),
        1,
        "the active seat made the teamspace active"
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let (loc, ts) = teamspace(&fx, "alpha");
    assert_eq!(ts.lifecycle, Lifecycle::Retired);
    assert!(
        loc.folder.as_str().starts_with("archive/teamspaces/alpha-"),
        "{}",
        loc.folder.as_str()
    );
    let act = action_of(&fx, &row);
    assert_eq!(
        act.retired.len(),
        4,
        "teamspace + two seats + one clone: {:?}",
        act.retired
    );
    for name in ["dormant", "live"] {
        assert_eq!(seat(&fx, name, None).1.lifecycle, Lifecycle::Retired);
    }

    // And back: only what that act retired.
    let sp = plan(&fx, &format!("teamspace resurrect {}", ts.id));
    assert_eq!(count(&sp, "seat.resurrect"), 2);
    assert_eq!(count(&sp, "clone.resurrect"), 1);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let (loc, back) = teamspace(&fx, "alpha");
    assert_eq!(
        (back.id.clone(), back.lifecycle),
        (ts.id, Lifecycle::Dormant)
    );
    assert_eq!(loc.folder.as_str(), "teamspaces/alpha");
    for name in ["dormant", "live"] {
        let (sloc, s) = seat(&fx, name, None);
        assert_eq!(
            s.lifecycle,
            Lifecycle::Dormant,
            "resurrected seats come back dormant"
        );
        assert!(
            sloc.folder.as_str().starts_with("teamspaces/alpha/seats/"),
            "{}",
            sloc.folder.as_str()
        );
    }
}

#[test]
fn teamspace_resurrect_leaves_earlier_retired_seats_retired() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create early --teamspace alpha");
    commit(&fx, "seat create late --teamspace alpha");
    commit(&fx, "seat retire early");
    commit(&fx, "teamspace retire alpha");
    let (_, ts) = teamspace(&fx, "alpha");
    let sp = plan(&fx, &format!("teamspace resurrect {}", ts.id));
    assert_eq!(count(&sp, "seat.resurrect"), 1);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat(&fx, "late", None).1.lifecycle, Lifecycle::Dormant);
    assert_eq!(seat(&fx, "early", None).1.lifecycle, Lifecycle::Retired);
}

#[test]
fn activate_seat_in_dormant_teamspace_induces_teamspace_activation() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create foreman --teamspace alpha --harness shell");
    let (_, ts) = teamspace(&fx, "alpha");
    assert_eq!(ts.lifecycle, Lifecycle::Dormant);
    let sp = plan(&fx, "seat activate foreman");
    let induced: Vec<_> = sp
        .plan
        .effects
        .iter()
        .filter(|e| e.induced)
        .map(|e| (e.kind.as_str(), e.object.clone()))
        .collect();
    assert_eq!(induced, vec![("teamspace.activate", ts.id.to_any())]);
    assert_eq!(count(&sp, "clone.add"), 1, "a seat with no clone gets one");
    assert_eq!(count(&sp, "runtime.open_tab"), 1);
    assert_eq!(count(&sp, "runtime.open_pane"), 1);
    assert_eq!(
        count(&sp, "runtime.start_agent"),
        0,
        "shell harness starts no agent"
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(teamspace(&fx, "alpha").1.lifecycle, Lifecycle::Active);
    let (_, s) = seat(&fx, "foreman", None);
    assert_eq!(
        (s.lifecycle, s.activation.last_op.clone()),
        (Lifecycle::Active, Some(row.op))
    );
    assert_eq!(clones_of(&fx, &s.id).len(), 1);
}

#[test]
fn seat_create_active_starts_agent_for_agent_harness() {
    let fx = fx();
    commit(&fx, "teamspace create alpha --active");
    let sp = plan(
        &fx,
        "seat create foreman --teamspace alpha --active --harness codex --model gpt-x",
    );
    assert_eq!(count(&sp, "runtime.start_agent"), 1);
    let start = sp
        .plan
        .effects
        .iter()
        .find(|e| e.kind == "runtime.start_agent")
        .unwrap();
    assert_eq!(start.detail["harness"], "codex");
    assert_eq!(start.detail["model"], "gpt-x");
    assert_eq!(
        count(&sp, "teamspace.activate"),
        0,
        "the teamspace is already active"
    );
}

#[test]
fn teamspace_create_active_opens_workspace() {
    let fx = fx();
    let sp = plan(
        &fx,
        "teamspace create alpha --active --project-repo /tmp/repo",
    );
    assert_eq!(
        kinds_of(&sp),
        vec!["teamspace.create", "runtime.open_workspace"]
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let (loc, ts) = teamspace(&fx, "alpha");
    assert_eq!(
        (loc.folder.as_str(), ts.lifecycle),
        ("teamspaces/alpha", Lifecycle::Active)
    );
    assert_eq!(ts.project_repo, Some(std::path::PathBuf::from("/tmp/repo")));
}

#[test]
fn seat_name_ambiguity_is_reported_not_guessed() {
    let fx = fx();
    commit(&fx, "teamspace create alpha");
    commit(&fx, "teamspace create beta");
    commit(&fx, "seat create twin --teamspace alpha");
    commit(&fx, "seat create twin --teamspace beta");
    let err = create_plan(
        &fx.deps,
        &CallerInfo::default(),
        words("seat rename twin other"),
    )
    .unwrap_err();
    assert_eq!(err.code, IpcErrorCode::BadRequest);
    assert!(
        err.message.contains("ambiguous") && err.message.contains("st_"),
        "{}",
        err.message
    );
}

#[test]
fn seat_create_unknown_teamspace_and_harness_are_rejected_at_plan_time() {
    let fx = fx();
    alpha(&fx);
    assert!(
        create_plan(
            &fx.deps,
            &CallerInfo::default(),
            words("seat create x --teamspace nowhere")
        )
        .is_err()
    );
    assert!(
        create_plan(
            &fx.deps,
            &CallerInfo::default(),
            words("seat create x --teamspace alpha --harness vim")
        )
        .is_err()
    );
    assert!(create_plan(&fx.deps, &CallerInfo::default(), words("seat create x")).is_err());
}

#[test]
fn confirmation_mismatch_rejected() {
    let fx = fx();
    alpha(&fx);
    let sp = plan(&fx, "seat create foreman --teamspace alpha");
    // Through the command layer a wrong hash never reaches the writer.
    let err = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        sp.plan.id.as_str(),
        Some("deadbeef"),
        "relay",
    )
    .unwrap_err();
    assert_eq!(err.code, IpcErrorCode::BadRequest);
    // A request that bypasses the command layer is still refused by the writer.
    let bad_confirmation = serde_json::from_value(
        json!({"mode": "relay", "plan_hash": "deadbeef", "at": "2026-10-02T12:00:00Z"}),
    )
    .unwrap();
    let op = fx
        .deps
        .writer
        .admit(ChangeRequest {
            kind: sp.plan.request.kind,
            args: sp.plan.request.args.clone(),
            relied_on: vec![],
            requester: Requester::default(),
            supersedes: None,
            confirmed: Some(ConfirmedPlan {
                plan: sp.plan.id.clone(),
                confirmation: bad_confirmation,
                observed: Default::default(),
            }),
        })
        .unwrap();
    fx.w.drain().unwrap();
    let row = fx.w.journal().get(&op).unwrap().unwrap();
    assert_eq!(row.state, OpState::Rejected);
    assert_eq!(row.rejection.unwrap().reason, "confirmation_mismatch");
    assert!(
        layout::all_seats(&view(&fx)).unwrap().is_empty(),
        "nothing was created"
    );
}

#[test]
fn writer_rejects_unknown_plan_and_tampered_args() {
    let fx = fx();
    alpha(&fx);
    let sp = plan(&fx, "seat create foreman --teamspace alpha");
    let admit = |args: serde_json::Value, confirmed: Option<ConfirmedPlan>| {
        let op = fx
            .deps
            .writer
            .admit(ChangeRequest {
                kind: RequestKind::SeatCreate,
                args,
                relied_on: vec![],
                requester: Requester::default(),
                supersedes: None,
                confirmed,
            })
            .unwrap();
        fx.w.drain().unwrap();
        fx.w.journal()
            .get(&op)
            .unwrap()
            .unwrap()
            .rejection
            .unwrap()
            .reason
    };
    let confirmation: Confirmation = serde_json::from_value(
        json!({"mode": "relay", "plan_hash": sp.hash, "at": "2026-10-02T12:00:00Z"}),
    )
    .unwrap();
    let confirmed = |plan: PlanId| {
        Some(ConfirmedPlan {
            plan,
            confirmation: confirmation.clone(),
            observed: Default::default(),
        })
    };
    assert_eq!(
        admit(json!({"name": "x", "teamspace": "alpha"}), None),
        "unknown_plan"
    );
    assert_eq!(
        admit(
            json!({"name": "x", "teamspace": "alpha"}),
            confirmed(PlanId::new())
        ),
        "unknown_plan"
    );
    let mut tampered = sp.plan.request.args.clone();
    tampered["name"] = json!("evil");
    assert_eq!(
        admit(tampered, confirmed(sp.plan.id.clone())),
        "confirmation_mismatch",
        "confirmed plan, different request"
    );
    // Underscore keys in args are ordinary (tamperable) args now, never the confirmation envelope.
    let mut smuggled = sp.plan.request.args.clone();
    smuggled["_plan"] = json!(sp.plan.id);
    assert_eq!(
        admit(smuggled, None),
        "unknown_plan",
        "an args-borne plan id is not a confirmed plan"
    );
}

#[test]
fn apply_with_no_confirmed_plan_is_unknown_plan() {
    let fx = fx();
    alpha(&fx);
    let sp = plan(&fx, "seat create foreman --teamspace alpha");
    let op = fx
        .deps
        .writer
        .admit(ChangeRequest {
            kind: sp.plan.request.kind,
            args: sp.plan.request.args.clone(),
            relied_on: vec![],
            requester: Requester::default(),
            supersedes: None,
            confirmed: None,
        })
        .unwrap();
    fx.w.drain().unwrap();
    let rej = fx.w.journal().get(&op).unwrap().unwrap().rejection.unwrap();
    assert_eq!(
        (
            rej.reason.as_str(),
            rej.explanation.contains("no confirmed plan")
        ),
        ("unknown_plan", true)
    );
    assert!(layout::all_seats(&view(&fx)).unwrap().is_empty());
}

#[tokio::test]
async fn apply_without_confirmation_is_bad_request() {
    let fx = fx();
    alpha(&fx);
    let sp = plan(&fx, "seat create foreman --teamspace alpha");
    let err = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        sp.plan.id.as_str(),
        None,
        "relay",
    )
    .unwrap_err();
    assert_eq!(
        (err.code, err.message.contains("confirmation required")),
        (IpcErrorCode::BadRequest, true)
    );
    // tty confirmation cannot be claimed from a non-terminal caller.
    let err = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "tty",
    )
    .unwrap_err();
    assert_eq!(err.code, IpcErrorCode::BadRequest);
    // Same refusal through the registered IPC handler.
    let mut reg = Registry::default();
    register_commands(&mut reg, fx.deps_clone());
    let h = reg.handler("plan.apply").unwrap();
    let cx = CommandCtx {
        request_id: "r".into(),
        caller: CallerInfo::default(),
    };
    let err = h.call(cx, json!({"plan": sp.plan.id})).await.unwrap_err();
    assert_eq!(
        (err.code, err.message.contains("confirmation required")),
        (IpcErrorCode::BadRequest, true)
    );
    assert!(layout::all_seats(&view(&fx)).unwrap().is_empty());
}

impl Fx {
    fn deps_clone(&self) -> PlanDeps {
        PlanDeps {
            kinds: self.deps.kinds.clone(),
            plans: self.deps.plans.clone(),
            store: self.deps.store.clone(),
            journal: self.deps.journal.clone(),
            writer: self.deps.writer.clone(),
            clock: self.deps.clock.clone(),
            instance: self.deps.instance.clone(),
        }
    }
}

/// A writer that admits (journals) but never reports progress.
struct StuckWriter(Arc<dyn crate::ports::writer::Writer>);

impl crate::ports::writer::Writer for StuckWriter {
    fn admit(&self, request: ChangeRequest) -> Result<OpId, crate::ports::writer::WriterError> {
        self.0.admit(request)
    }
    fn status(&self, _: &OpId) -> Result<Option<OpState>, crate::ports::writer::WriterError> {
        Ok(Some(OpState::Admitted))
    }
}

#[tokio::test]
async fn apply_reply_names_op_when_writer_is_slow() {
    let fx = fx();
    alpha(&fx);
    let sp = plan(&fx, "seat create foreman --teamspace alpha");
    let mut deps = fx.deps_clone();
    deps.writer = Arc::new(StuckWriter(fx.deps.writer.clone()));
    let mut reg = Registry::default();
    register_commands(&mut reg, deps);
    let h = reg.handler("plan.apply").unwrap();
    let cx = CommandCtx {
        request_id: "r".into(),
        caller: CallerInfo::default(),
    };
    let began = std::time::Instant::now();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(300);
    let v = crate::daemon::budget::within(
        deadline,
        h.call(
            cx,
            json!({"plan": sp.plan.id, "confirm": sp.hash, "mode": "relay"}),
        ),
    )
    .await
    .unwrap();
    assert!(
        began.elapsed() < std::time::Duration::from_secs(2),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(v["state"], "admitted", "{v}");
    let op: OpId = v["op"]
        .as_str()
        .expect("reply names the op")
        .parse()
        .unwrap();
    assert!(
        fx.w.journal().get(&op).unwrap().is_some(),
        "the named op is journaled"
    );
}

#[tokio::test]
async fn ipc_handlers_create_show_and_apply_end_to_end() {
    let fx = fx();
    alpha(&fx);
    let mut reg = Registry::default();
    register_commands(&mut reg, fx.deps_clone());
    let cx = || CommandCtx {
        request_id: "r".into(),
        caller: CallerInfo::default(),
    };
    let created = reg
        .handler("plan.create")
        .unwrap()
        .call(
            cx(),
            json!({"words": ["seat", "create", "foreman", "--teamspace", "alpha"]}),
        )
        .await
        .unwrap();
    let (id, hash) = (
        created["plan_id"].as_str().unwrap().to_owned(),
        created["hash"].as_str().unwrap().to_owned(),
    );
    assert!(
        created["rendered"]
            .as_str()
            .unwrap()
            .contains("seat.create")
    );
    let shown = show_plan(&fx.deps, &id).unwrap();
    assert_eq!(shown["hash"], created["hash"]);

    // The daemon's writer loop is the thing that drains; run it for the wait inside plan.apply.
    let (tx, rx) = tokio::sync::watch::channel(false);
    let runner = tokio::spawn(fx.w.clone().run(rx));
    let done = reg
        .handler("plan.apply")
        .unwrap()
        .call(cx(), json!({"plan": id, "confirm": hash, "mode": "relay"}))
        .await
        .unwrap();
    let _ = tx.send(true);
    let _ = runner.await;
    assert_eq!(done["state"], "committed", "{done}");
    assert!(done["commit"].is_string());
    assert_eq!(seat(&fx, "foreman", None).1.name, "foreman");
    let op: OpId = done["op"].as_str().unwrap().parse().unwrap();
    assert_eq!(op_result(&fx.deps, &op).unwrap()["state"], "committed");
}

#[test]
fn rejected_apply_reports_rejection_through_op_result() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    let one = seat(&fx, "one", None).1.id;
    let stale = plan(&fx, &format!("seat rename {one} uno"));
    commit(&fx, &format!("seat rename {one} eins"));
    let op = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        stale.plan.id.as_str(),
        Some(&stale.hash),
        "relay",
    )
    .unwrap();
    fx.w.drain().unwrap();
    let v = op_result(&fx.deps, &op).unwrap();
    assert_eq!(v["state"], "rejected");
    assert_eq!(v["rejection"]["reason"], "stale_plan");
    assert!(
        v["rejection"]["explanation"]
            .as_str()
            .unwrap()
            .contains("new plan pl_")
    );
}

#[test]
fn supersedes_flag_carried_into_change_request() {
    let fx = fx();
    alpha(&fx);
    let earlier = OpId::new();
    let v = create_plan(
        &fx.deps,
        &CallerInfo::default(),
        words(&format!(
            "seat create foreman --supersedes {earlier} --teamspace alpha"
        )),
    )
    .unwrap();
    let id: PlanId = v["plan_id"].as_str().unwrap().parse().unwrap();
    let sp = fx.deps.plans.get(&id).unwrap().unwrap();
    assert_eq!(sp.supersedes, Some(earlier.clone()));
    assert!(
        !sp.plan.request.args.to_string().contains("supersedes"),
        "the flag is removed before kind parsing"
    );
    let op = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        id.as_str(),
        Some(&sp.hash),
        "relay",
    )
    .unwrap();
    let row = fx.w.journal().get(&op).unwrap().unwrap();
    assert_eq!(row.request.supersedes, Some(earlier));
    assert_eq!(row.request.kind, RequestKind::SeatCreate);
    assert!(row.request.relied_on.is_empty());
    assert_eq!(
        row.request.args, sp.plan.request.args,
        "the stored args carry no envelope keys"
    );
    let confirmed = row.request.confirmed.clone().unwrap();
    assert_eq!(
        (
            confirmed.plan.clone(),
            confirmed.confirmation.plan_hash.clone()
        ),
        (id.clone(), sp.hash.clone())
    );
}

#[test]
fn operation_record_carries_plan_and_confirmation() {
    let fx = fx();
    alpha(&fx);
    let sp = plan(&fx, "seat create foreman --teamspace alpha");
    let op = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "relay",
    )
    .unwrap();
    fx.w.drain().unwrap();
    let head = fx.w.store().head().unwrap();
    let day = fx.w.journal().get(&op).unwrap().unwrap().updated_at;
    let rec: crate::model::operation::OperationRecord = crate::ports::store::read_record(
        &**fx.w.store(),
        &head,
        &layout::operation_record(day, &op),
    )
    .unwrap()
    .unwrap();
    assert_eq!(rec.plan, Some(sp.plan.id.clone()));
    assert_eq!(rec.confirmation.map(|c| c.plan_hash), Some(sp.hash.clone()));
}

#[test]
fn retire_mechanism_follows_requester() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create foreman --teamspace alpha");
    let sp = plan(&fx, "seat retire foreman");
    let op = admit_apply(
        &fx.deps,
        &CallerInfo {
            tty: true,
            ..Default::default()
        },
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "tty",
    )
    .unwrap();
    fx.w.drain().unwrap();
    assert_eq!(
        fx.w.journal().get(&op).unwrap().unwrap().state,
        OpState::Committed
    );
    let r = seat(&fx, "foreman", Some(Lifecycle::Retired))
        .1
        .retired
        .unwrap();
    assert_eq!(r.mechanism, RetireMechanism::UserCli);
    let committed_op = fx.w.journal().get(&op).unwrap().unwrap();
    assert!(committed_op.request.requester.human);
}

#[test]
fn retire_template_member_seat_adds_exclusion_to_each_application() {
    use crate::model::application::ApplicationRecord;
    use crate::model::common::AppLifecycle;
    use crate::model::seat::TemplateRef;
    use crate::model::{AppId, MemberId, TemplateId};
    use std::collections::BTreeMap;
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create member --teamspace alpha");
    let (loc, rec) = seat(&fx, "member", None);
    let (app_id, member) = (AppId::new(), MemberId::new());
    // Task 9 owns application writes; seed the records directly in one commit via a bookkeeping mutation.
    struct Seed(
        SeatRecord,
        std::path::PathBuf,
        ApplicationRecord,
        crate::ports::store::RepoPath,
    );
    impl crate::writer::Mutation for Seed {
        fn apply(&self, cx: &mut MutationCx<'_>) -> Result<crate::writer::Applied, MutationError> {
            let mut s = self.0.clone();
            cx.tree.put_record(self.3.clone(), &mut s)?;
            let mut a = self.2.clone();
            cx.tree
                .put_record(layout::application_record(&a.id), &mut a)?;
            let _ = &self.1;
            Ok(crate::writer::Applied {
                summary: "seed".into(),
                action: None,
            })
        }
    }
    let mut seeded = rec.clone();
    seeded.template_ref = Some(TemplateRef {
        template: TemplateId::new(),
        member: member.clone(),
    });
    seeded.applications = vec![app_id.clone()];
    let app = ApplicationRecord {
        schema: 1,
        id: app_id.clone(),
        rev: 0,
        name: "app".into(),
        template: TemplateId::new(),
        teamspace: rec.teamspace.clone(),
        lifecycle: AppLifecycle::Active,
        retired: None,
        member_map: BTreeMap::from([(member.clone(), rec.id.clone())]),
        additions: vec![],
        exclusions: vec![],
        reused: vec![],
        contributions: Default::default(),
        created_by: crate::model::application::CreatedBy {
            op: OpId::new(),
            action: crate::model::ActionId::new(),
        },
    };
    let mut reg = MutationRegistry::default();
    reg.register(
        "bookkeeping.seed",
        Arc::new(Seed(seeded, fx.root.clone(), app, loc.record_path.clone())),
    );
    let mut kinds = KindRegistry::default();
    register_core_kinds(&mut kinds);
    let kinds = Arc::new(kinds);
    let journal = Arc::new(Journal::open(&Journal::path_in(&fx.root)).unwrap());
    kinds.register_mutations(&mut reg, fx.deps.plans.clone(), journal.clone());
    let w = WriterCore::new(
        fx.store.clone(),
        journal,
        Arc::new(reg),
        Arc::new(ManualClock::new(t0() + chrono::Duration::minutes(5))),
        WriterConfig::default(),
    );
    let seed_op = crate::ports::writer::Writer::admit(
        &*w,
        ChangeRequest {
            kind: RequestKind::Bookkeeping,
            args: json!({"sub": "seed"}),
            relied_on: vec![],
            requester: Requester::default(),
            supersedes: None,
            confirmed: None,
        },
    )
    .unwrap();
    w.drain().unwrap();
    assert_eq!(
        w.journal().get(&seed_op).unwrap().unwrap().state,
        OpState::Committed
    );

    let sp = plan(&fx, "seat retire member");
    let ex: Vec<_> = sp
        .plan
        .effects
        .iter()
        .filter(|e| e.kind == "exclusion.add")
        .collect();
    assert_eq!(ex.len(), 1, "{:?}", kinds_of(&sp));
    assert_eq!(ex[0].object, app_id.to_any());
    assert_eq!(ex[0].detail["member"], json!(member));
    let op = admit_apply(
        &fx.deps,
        &CallerInfo::default(),
        sp.plan.id.as_str(),
        Some(&sp.hash),
        "relay",
    )
    .unwrap();
    w.drain().unwrap();
    assert_eq!(
        w.journal().get(&op).unwrap().unwrap().state,
        OpState::Committed
    );
    let v = view(&fx);
    let loc = layout::locate(&v, &app_id.to_any()).unwrap().unwrap();
    let after: ApplicationRecord = crate::store::record::read_toml(&v, &loc.record_path)
        .unwrap()
        .unwrap();
    assert_eq!(after.exclusions, vec![member]);
}

#[test]
fn plan_cli_non_tty_never_applies() {
    use crate::cli::plan::{Decision, decide};
    assert_eq!(decide(false, false), Decision::PrintOnly);
    assert_eq!(decide(false, true), Decision::Json);
    assert_eq!(
        decide(true, true),
        Decision::Json,
        "--json never applies, even on a terminal"
    );
    assert_eq!(decide(true, false), Decision::Prompt);
}

#[test]
fn render_lists_effects_warnings_and_repair() {
    let mut p = sample_plan();
    p.warnings = vec!["careful".into()];
    p.repair_required = Some("narrow the request".into());
    p.effects
        .push(PlanEffect::new("runtime.close_tab", SeatId::new(), json!({})).induced());
    let text = super::commands::render(&p, "abc123");
    assert!(text.contains(p.id.as_str()) && text.contains("abc123"));
    assert!(
        text.contains("1. seat.retire")
            && text.contains("2. runtime.close_tab")
            && text.contains("(induced)")
    );
    assert!(text.contains("careful") && text.contains("narrow the request"));
}

// ---------------------------------------------------------------------------------------------
// Step 4: effective config
// ---------------------------------------------------------------------------------------------

mod effective {
    use super::t0;
    use crate::model::clone::CloneRecord;
    use crate::model::common::{Availability, CloneLifecycle, Occupant, Runtime, SystemDuty};
    use crate::model::effective::{EffectiveSeatConfig, resolve, session_replacements};
    use crate::model::graph::GraphDefaults;
    use crate::model::harness::Harness;
    use crate::model::seat::{InstructionSection, SeatRecord};
    use crate::model::template::{MemberDefaults, Startup, TemplateMember, TemplateRecord};
    use crate::model::{CloneId, MemberId, NsId, SCHEMA_VERSION, SeatId, TeamspaceId, TemplateId};

    fn seat() -> SeatRecord {
        SeatRecord {
            schema: SCHEMA_VERSION,
            id: SeatId::new(),
            rev: 1,
            name: "s".into(),
            name_history: vec![],
            teamspace: TeamspaceId::new(),
            lifecycle: crate::model::common::Lifecycle::Active,
            retired: None,
            system_duty: None,
            template_ref: None,
            manager: None,
            applications: vec![],
            overrides: Default::default(),
            participation: Default::default(),
            activation: Default::default(),
            runtime: Default::default(),
            channel: Default::default(),
            reload_required: false,
            moved_out: false,
        }
    }

    fn template(defaults: MemberDefaults) -> TemplateRecord {
        TemplateRecord {
            kind: crate::model::template::TemplateKind::Team,
            schema: SCHEMA_VERSION,
            id: TemplateId::new(),
            rev: 1,
            name: "t".into(),
            name_history: vec![],
            defaults,
            members: vec![],
            relationships: vec![],
            copied_from: None,
        }
    }

    fn member(defaults: MemberDefaults, system_duty: Option<SystemDuty>) -> TemplateMember {
        TemplateMember {
            id: MemberId::new(),
            name: "m".into(),
            seat_template: None,
            responsibility: None,
            system_duty,
            startup: Startup::Active,
            defaults,
        }
    }

    fn defaults(
        h: Option<Harness>,
        model: Option<&str>,
        args: Option<&[&str]>,
        summaries: Option<bool>,
    ) -> MemberDefaults {
        MemberDefaults {
            harness: h,
            model: model.map(str::to_owned),
            args: args.map(|a| a.iter().map(|s| s.to_string()).collect()),
            summaries,
        }
    }

    #[test]
    fn precedence_seat_over_member_over_template_over_graph() {
        let graph = GraphDefaults {
            args: None,
            summaries: None,
            harness: Some(Harness::Shell),
            model: Some("graph-model".into()),
        };
        let tpl = template(defaults(
            Some(Harness::Codex),
            Some("tpl-model"),
            Some(&["--tpl"]),
            Some(false),
        ));
        let mem = member(defaults(None, Some("mem-model"), None, None), None);
        let mut s = seat();

        // graph < template: the template harness wins; member beats template for model; args come from the template.
        let c = resolve(&graph, Some(&tpl), Some(&mem), &s);
        assert_eq!(c.harness, Harness::Codex);
        assert_eq!(c.model.as_deref(), Some("mem-model"));
        assert_eq!(c.args, vec!["--tpl"]);
        assert!(!c.summaries, "template default summaries=false applies");

        // member harness beats template harness.
        let mem2 = member(
            defaults(Some(Harness::Claude), None, Some(&["--mem"]), None),
            None,
        );
        let c = resolve(&graph, Some(&tpl), Some(&mem2), &s);
        assert_eq!(
            (c.harness, c.model.as_deref(), c.args),
            (
                Harness::Claude,
                Some("tpl-model"),
                vec!["--mem".to_string()]
            )
        );

        // seat overrides beat everything.
        s.overrides.harness = Some(Harness::Shell);
        s.overrides.model = Some("seat-model".into());
        s.overrides.args = Some(vec!["--seat".into()]);
        s.overrides.summaries = Some(true);
        let c = resolve(&graph, Some(&tpl), Some(&mem2), &s);
        assert_eq!(c.harness, Harness::Shell);
        assert_eq!(c.model.as_deref(), Some("seat-model"));
        assert_eq!(c.args, vec!["--seat"]);
        assert!(c.summaries);

        // an explicitly empty seat args list overrides non-empty defaults.
        s.overrides.args = Some(vec![]);
        assert!(resolve(&graph, Some(&tpl), Some(&mem2), &s).args.is_empty());
    }

    #[test]
    fn graph_defaults_apply_without_template() {
        let graph = GraphDefaults {
            args: None,
            summaries: None,
            harness: Some(Harness::Codex),
            model: Some("gm".into()),
        };
        let c = resolve(&graph, None, None, &seat());
        assert_eq!(
            (c.harness, c.model.as_deref()),
            (Harness::Codex, Some("gm"))
        );
    }

    #[test]
    fn builtin_defaults() {
        let c = resolve(&GraphDefaults::default(), None, None, &seat());
        assert_eq!(
            c,
            EffectiveSeatConfig {
                harness: Harness::Claude,
                model: None,
                args: vec![],
                summaries: true,
                system_duty: None,
                cwd: None,
                instructions_sections: vec![],
            }
        );
    }

    #[test]
    fn summaries_default_by_role() {
        let g = GraphDefaults::default();
        assert!(
            resolve(&g, None, None, &seat()).summaries,
            "no system_duty: true"
        );
        let summarizer = member(MemberDefaults::default(), Some(SystemDuty::Summarizer));
        let c = resolve(&g, None, Some(&summarizer), &seat());
        assert_eq!(
            (c.system_duty, c.summaries),
            (Some(SystemDuty::Summarizer), false),
            "member system_duty summarizer: false"
        );
        let mut s = seat();
        s.system_duty = Some(SystemDuty::Cron);
        assert!(!resolve(&g, None, Some(&summarizer), &s).summaries);
        assert_eq!(
            resolve(&g, None, Some(&summarizer), &s).system_duty,
            Some(SystemDuty::Cron),
            "seat system_duty beats member system_duty"
        );
        s.overrides.summaries = Some(true);
        assert!(
            resolve(&g, None, Some(&summarizer), &s).summaries,
            "seat override wins"
        );
    }

    #[test]
    fn instructions_sections_appended() {
        let mut s = seat();
        s.overrides.instructions_sections = vec![
            InstructionSection {
                name: "b".into(),
                body: "two".into(),
            },
            InstructionSection {
                name: "a".into(),
                body: "one".into(),
            },
        ];
        let c = resolve(&GraphDefaults::default(), None, None, &s);
        let names: Vec<_> = c
            .instructions_sections
            .iter()
            .map(|x| x.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["b", "a"],
            "named sections keep their order and are never merged"
        );
    }

    fn clone_of(
        seat: &SeatRecord,
        lifecycle: CloneLifecycle,
        occupied: Option<Harness>,
    ) -> CloneRecord {
        CloneRecord {
            schema: SCHEMA_VERSION,
            id: CloneId::new(),
            rev: 1,
            seat: seat.id.clone(),
            name: "c".into(),
            name_history: vec![],
            lifecycle,
            retired: None,
            runtime: Runtime {
                availability: Availability::Present,
                bound: None,
                observed_at: None,
            },
            occupant: occupied.map(|harness| Occupant {
                native_session: NsId::new(),
                harness,
                since: t0(),
            }),
            sessions: vec![],
            opt_outs: vec![],
            invitations: vec![],
            reload_required: false,
            threads_seat: None,
            threads_seat_history: vec![],
            seat_intent: None,
            seat_fact: None,
            key_reservation: None,
            keyless: false,
        }
    }

    fn cfg(h: Harness, model: Option<&str>, args: &[&str]) -> EffectiveSeatConfig {
        EffectiveSeatConfig {
            harness: h,
            model: model.map(str::to_owned),
            args: args.iter().map(|s| s.to_string()).collect(),
            summaries: true,
            system_duty: None,
            cwd: None,
            instructions_sections: vec![],
        }
    }

    #[test]
    fn replace_session_only_for_occupied_active_clones_and_changed_fields() {
        let s = seat();
        let occupied = clone_of(&s, CloneLifecycle::Active, Some(Harness::Claude));
        let empty = clone_of(&s, CloneLifecycle::Active, None);
        let retired = clone_of(&s, CloneLifecycle::Retired, Some(Harness::Claude));
        let foreign = clone_of(&seat(), CloneLifecycle::Active, Some(Harness::Claude));
        let clones = [occupied.clone(), empty, retired, foreign];
        let old = cfg(Harness::Claude, Some("a"), &[]);

        let fx = session_replacements(&s, &clones, &old, &cfg(Harness::Claude, Some("b"), &[]));
        assert_eq!(fx.len(), 1, "{fx:?}");
        assert_eq!(
            (fx[0].kind.as_str(), fx[0].object.clone()),
            ("session.replace", occupied.id.to_any())
        );
        assert_eq!(fx[0].detail["from"]["model"], "a");
        assert_eq!(fx[0].detail["to"]["model"], "b");

        assert_eq!(
            session_replacements(
                &s,
                &clones,
                &old,
                &cfg(Harness::Claude, Some("a"), &["--x"])
            )
            .len(),
            1,
            "args change"
        );
        assert_eq!(
            session_replacements(&s, &clones, &old, &cfg(Harness::Codex, Some("a"), &[])).len(),
            1,
            "harness change"
        );
        assert!(
            session_replacements(&s, &clones, &old, &old.clone()).is_empty(),
            "nothing changed"
        );
        let mut only_summaries = old.clone();
        only_summaries.summaries = false;
        assert!(
            session_replacements(&s, &clones, &old, &only_summaries).is_empty(),
            "summaries is not a session property"
        );
    }

    #[test]
    fn resume_flag_follows_profile() {
        let s = seat();
        let c = [clone_of(&s, CloneLifecycle::Active, Some(Harness::Claude))];
        let resume = |from: Harness, to: Harness| {
            let fx =
                session_replacements(&s, &c, &cfg(from, Some("a"), &[]), &cfg(to, Some("b"), &[]));
            fx[0].detail["resume"].as_bool().unwrap()
        };
        assert!(
            resume(Harness::Claude, Harness::Claude),
            "same harness, resume supported"
        );
        assert!(resume(Harness::Codex, Harness::Codex));
        assert!(
            !resume(Harness::Claude, Harness::Codex),
            "different harness cannot resume the old session"
        );
        assert!(
            !resume(Harness::Shell, Harness::Shell),
            "shell has no resume"
        );
    }
}

#[test]
fn corrupt_plan_store_entry_fails_the_op() {
    let fx = fx();
    let broken = plan(&fx, "teamspace create beta");
    let good = plan(&fx, "teamspace create gamma");
    let admit = |sp: &StoredPlan| {
        admit_apply(
            &fx.deps,
            &CallerInfo::default(),
            sp.plan.id.as_str(),
            Some(&sp.hash),
            "relay",
        )
        .unwrap()
    };
    let bad_op = admit(&broken);
    let good_op = admit(&good);
    std::fs::write(
        fx.root
            .join(format!(".graph-local/plans/{}.json", broken.plan.id)),
        "{not json",
    )
    .unwrap();
    fx.w.drain().unwrap();
    let bad = fx.w.journal().get(&bad_op).unwrap().unwrap();
    assert_eq!(bad.state, OpState::Failed);
    assert!(
        bad.rejection.unwrap().reason.contains("corrupt"),
        "reason names the corruption"
    );
    assert_eq!(
        fx.w.journal().get(&good_op).unwrap().unwrap().state,
        OpState::Committed
    );
    assert_eq!(
        fx.w.journal()
            .meta_get(crate::writer::WRITER_HALTED)
            .unwrap(),
        None
    );
}

// ---------------------------------------------------------------------------------------------
// hg-zmi.71: a confirmed plan applies at most once
// ---------------------------------------------------------------------------------------------

fn plan_files(fx: &Fx) -> usize {
    std::fs::read_dir(fx.root.join(".graph-local/plans"))
        .unwrap()
        .count()
}

#[test]
fn reapplying_a_committed_create_plan_is_already_applied() {
    let fx = fx();
    alpha(&fx);
    let sp = plan(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    let first = apply_plan(&fx, &sp);
    assert_eq!(first.state, OpState::Committed, "{:?}", first.rejection);
    let head = fx.store.head().unwrap();
    let second = apply_plan(&fx, &sp);
    assert_eq!(second.state, OpState::Rejected);
    let r = second.rejection.expect("rejection");
    assert_eq!(r.reason, "already_applied", "{r:?}");
    assert!(
        r.explanation.contains(first.op.as_str()),
        "names the op: {}",
        r.explanation
    );
    assert_eq!(fx.store.head().unwrap(), head, "nothing committed");
    let seats = layout::all_seats(&view(&fx)).unwrap();
    let planned: SeatId = sp.plan.reserved.get("seat").unwrap();
    assert_eq!(seats.iter().filter(|(_, s)| s.id == planned).count(), 1);
    assert_eq!(clones_of(&fx, &planned).len(), 1);
}

#[test]
fn reapplying_teamspace_create_and_clone_add_is_already_applied() {
    let fx = fx();
    alpha(&fx);
    commit(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    for change in ["teamspace create beta", "clone add foreman --name second"] {
        let sp = plan(&fx, change);
        let first = apply_plan(&fx, &sp);
        assert_eq!(
            first.state,
            OpState::Committed,
            "{change}: {:?}",
            first.rejection
        );
        let head = fx.store.head().unwrap();
        let second = apply_plan(&fx, &sp);
        assert_eq!(second.state, OpState::Rejected, "{change}");
        assert_eq!(
            second.rejection.expect("rejection").reason,
            "already_applied",
            "{change}"
        );
        assert_eq!(
            fx.store.head().unwrap(),
            head,
            "{change}: nothing committed"
        );
    }
    assert_eq!(
        layout::list_teamspaces(&view(&fx))
            .unwrap()
            .iter()
            .filter(|(_, t)| t.name == "beta")
            .count(),
        1
    );
    let clones = layout::all_clones(&view(&fx)).unwrap();
    let mut ids: Vec<_> = clones.iter().map(|(_, c)| c.id.clone()).collect();
    let n = ids.len();
    ids.sort_by_key(|i| i.to_string());
    ids.dedup();
    assert_eq!(ids.len(), n, "no duplicate clone ids");
    assert_eq!(n, 2);
}

#[test]
fn reapplying_a_plan_without_reserved_ids_is_already_applied() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    let sp = plan(&fx, "seat rename one uno");
    assert!(sp.plan.reserved.0.is_empty());
    let first = apply_plan(&fx, &sp);
    assert_eq!(first.state, OpState::Committed, "{:?}", first.rejection);
    let second = apply_plan(&fx, &sp);
    assert_eq!(second.state, OpState::Rejected);
    let r = second.rejection.expect("rejection");
    assert_eq!(r.reason, "already_applied", "{r:?}");
    assert!(
        r.explanation.contains(first.op.as_str()),
        "{}",
        r.explanation
    );
}

#[test]
fn already_applied_writes_no_replacement_plan() {
    let fx = fx();
    alpha(&fx);
    let sp = plan(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    assert_eq!(apply_plan(&fx, &sp).state, OpState::Committed);
    let before = plan_files(&fx);
    let second = apply_plan(&fx, &sp);
    assert_eq!(
        second.rejection.expect("rejection").reason,
        "already_applied"
    );
    assert_eq!(plan_files(&fx), before, "no replacement plan stored");
}

#[test]
fn replacement_of_an_applied_stale_plan_is_already_applied() {
    let fx = fx();
    alpha(&fx);
    let p = plan(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    // A conflicting change makes P stale: the slug `foreman` is now taken, so the effects differ.
    commit(&fx, "seat create foreman --teamspace alpha");
    let stale = apply_plan(&fx, &p);
    let rej = stale.rejection.expect("rejection");
    assert_eq!(rej.reason, "stale_plan", "{rej:?}");
    let new_id = rej
        .explanation
        .split("new plan ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap();
    let r = fx
        .deps
        .plans
        .get(&new_id.parse().unwrap())
        .unwrap()
        .expect("replacement plan stored");
    let applied = apply_plan(&fx, &r);
    assert_eq!(applied.state, OpState::Committed, "{:?}", applied.rejection);
    let before = plan_files(&fx);
    let again = apply_plan(&fx, &p);
    assert_eq!(again.state, OpState::Rejected);
    let rej = again.rejection.expect("rejection");
    assert_eq!(rej.reason, "already_applied", "{rej:?}");
    assert_eq!(plan_files(&fx), before, "no second replacement plan");
    let planned: SeatId = p.plan.reserved.get("seat").unwrap();
    let seats = layout::all_seats(&view(&fx)).unwrap();
    assert_eq!(seats.iter().filter(|(_, s)| s.id == planned).count(), 1);
}

#[test]
fn reconnect_legacy_plan_is_reviewed_and_head_fenced() {
    let fx = fx();
    let before = fx.store.head().unwrap();
    let sp = plan(
        &fx,
        &format!(
            "threads reconnect --from legacy --to {} --head {}",
            "02".repeat(16),
            before.0
        ),
    );
    assert!(
        sp.plan
            .effects
            .iter()
            .any(|e| e.kind == "threads.reconnect")
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert!(
        view(&fx)
            .read_file(&crate::ports::store::RepoPath::new("threads-namespace.json").unwrap())
            .unwrap()
            .is_some()
    );
    let again = apply_plan(&fx, &sp);
    assert_eq!(again.state, OpState::Rejected);
}

fn reconnect_seed(fx: &Fx, edits: crate::store::tree::EditSet) {
    let head = fx.store.head().unwrap();
    let tree = fx.store.build_tree(&head, &edits).unwrap();
    fx.store
        .with_repo(|repo| {
            let oid = crate::writer::commit::create_commit(
                repo,
                git2::Oid::from_str(&head.0).unwrap(),
                tree,
                "fixture old namespace",
            )
            .unwrap();
            crate::writer::commit::cas_main(
                repo,
                git2::Oid::from_str(&head.0).unwrap(),
                oid,
                "fixture",
                &WriterConfig::default(),
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
}

#[test]
fn reconnect_preserves_history_requests_external_refs_and_pending_intents() {
    use crate::model::{ByteRange, RequestId, TranscriptId, clone::*, request::*};
    use crate::threads::namespace as ns;
    let fx = fx();
    let old = herdr_threads::node::NodeUuid::from_bytes([1; 16]);
    let new = herdr_threads::node::NodeUuid::from_bytes([2; 16]);
    let intents = ns::default_intents(&fx.root);
    ns::ensure(&intents, old, Some(&fx.root)).unwrap();
    active_seat_with_two_clones(&fx);
    let (loc, mut s) = seat(&fx, "foreman", Some(Lifecycle::Active));
    s.channel.thread_id = Some("old-managed".into());
    s.participation.seat_wide = vec!["external-old".into()];
    let (cloc, mut c) = clones_of(&fx, &s.id).remove(0);
    c.opt_outs = vec!["external-optout".into()];
    c.invitations = vec![Invitation {
        thread: "external-old".into(),
        constraint: InviteConstraint::Ordinary,
        state: InvitationState::Accepted,
        link: Some(ThreadsLink {
            seat: "old-seat".into(),
            occupant: Some("old-occupant".into()),
            invitation: Some("old-invitation".into()),
            requirement: None,
            revision: Some(7),
        }),
    }];
    let rq = ProcessingRequest {
        schema: 1,
        id: RequestId::new(),
        rev: 1,
        transcript: TranscriptId::new(),
        range: ByteRange { start: 3, end: 55 },
        status: RequestStatus::Dispatched,
        unresolved: None,
        undeliverable: None,
        created_by_op: OpId::new(),
        delivery: Delivery {
            message_id: Some("old-message".into()),
            dispatched_at: Some(t0()),
            attempts: vec![DeliveryAttempt {
                op_key: "old-delivery-key".into(),
                message_id: Some("old-message".into()),
                at: t0(),
                retry: false,
            }],
            reminded_at: Some(t0()),
        },
        result: None,
    };
    let mut done = rq.clone();
    done.id = RequestId::new();
    done.status = RequestStatus::Completed;
    let mut edits = crate::store::tree::EditSet::default();
    edits.put(
        loc.record_path.clone(),
        toml::to_string(&s).unwrap().into_bytes(),
    );
    edits.put(
        cloc.record_path.clone(),
        toml::to_string(&c).unwrap().into_bytes(),
    );
    edits.put(
        layout::request_record(&rq.id),
        toml::to_string(&rq).unwrap().into_bytes(),
    );
    let done_bytes = toml::to_string(&done).unwrap().into_bytes();
    edits.put(layout::request_record(&done.id), done_bytes.clone());
    let native = fx.root.join("native-history.jsonl");
    std::fs::write(&native, b"exact native conversation bytes\n").unwrap();
    reconnect_seed(&fx, edits);
    std::fs::create_dir_all(&intents).unwrap();
    std::fs::write(
        intents.join("pending.json"),
        b"exact unresolved old service envelope",
    )
    .unwrap();
    fx.w.journal()
        .meta_set("threads:old-provenance", "old-result")
        .unwrap();
    let before = fx.store.head().unwrap();
    let old_bytes = fx
        .store
        .read_file(&before, &loc.record_path)
        .unwrap()
        .unwrap();
    let sp = plan(
        &fx,
        &format!(
            "threads reconnect --from {old} --to {new} --head {}",
            before.0
        ),
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    // Commit-first crash point: binding is still old; restoring the exact transition finishes publication.
    assert_eq!(ns::bound(&intents).unwrap(), Some(old));
    assert!(ns::ensure(&intents, old, Some(&fx.root)).is_err());
    ns::ensure(&intents, new, Some(&fx.root)).unwrap();
    ns::ensure(&intents, new, Some(&fx.root)).unwrap();
    assert_eq!(ns::bound(&intents).unwrap(), Some(new));
    // Simulate interrupted publication: seal durable, previous binding still present.
    let seal = std::fs::read(ns::retired_path(&intents)).unwrap();
    std::fs::write(
        ns::binding_path(&intents),
        serde_json::to_vec(&serde_json::json!({"version":1,"node":old})).unwrap(),
    )
    .unwrap();
    assert!(ns::ensure(&intents, old, None).is_err());
    ns::ensure(&intents, new, Some(&fx.root)).unwrap();
    assert_eq!(std::fs::read(ns::retired_path(&intents)).unwrap(), seal);
    std::fs::write(ns::retired_path(&intents), b"corrupt").unwrap();
    assert!(ns::ensure(&intents, new, Some(&fx.root)).is_err());
    std::fs::write(ns::retired_path(&intents), &seal).unwrap();
    ns::ensure(&intents, new, Some(&fx.root)).unwrap();
    let current = view(&fx);
    let s2: SeatRecord = crate::store::record::read_toml(&current, &loc.record_path)
        .unwrap()
        .unwrap();
    assert!(s2.channel.thread_id.is_none() && s2.participation.seat_wide.is_empty());
    let c2: CloneRecord = crate::store::record::read_toml(&current, &cloc.record_path)
        .unwrap()
        .unwrap();
    assert!(c2.invitations.is_empty() && c2.opt_outs.is_empty());
    assert_eq!(c2.sessions, c.sessions);
    let r2: ProcessingRequest =
        crate::store::record::read_toml(&current, &layout::request_record(&rq.id))
            .unwrap()
            .unwrap();
    assert_eq!(r2.status, RequestStatus::Pending);
    assert_eq!(r2.delivery.attempts, rq.delivery.attempts);
    assert_eq!(r2.range, rq.range);
    assert!(r2.delivery.message_id.is_none());
    assert_eq!(
        current
            .read_file(&layout::request_record(&done.id))
            .unwrap()
            .unwrap(),
        done_bytes
    );
    assert_eq!(
        fx.store
            .read_file(&before, &loc.record_path)
            .unwrap()
            .unwrap(),
        old_bytes
    );
    assert_eq!(
        std::fs::read(native).unwrap(),
        b"exact native conversation bytes\n"
    );
    assert_eq!(
        std::fs::read(intents.join("pending.json")).unwrap(),
        b"exact unresolved old service envelope"
    );
    let artifact = current
        .read_file(
            &crate::ports::store::RepoPath::new(&format!(
                "mutations/threads-reconnect/{}.json",
                row.op
            ))
            .unwrap(),
        )
        .unwrap()
        .unwrap();
    let artifact = String::from_utf8(artifact).unwrap();
    for expected in [
        "old-managed",
        "external-old",
        "external-optout",
        "old-invitation",
        "old-delivery-key",
        "threads:old-provenance",
    ] {
        assert!(artifact.contains(expected), "{expected}");
    }
    assert!(
        ns::ensure(&intents, new, None).is_err(),
        "preserved original journal cannot be reopened under the new graph binding by a low-level caller"
    );
    let fresh = ns::intent_dir(&intents, &fx.root).unwrap();
    assert_ne!(fresh, intents);
    assert!(!fresh.exists());
    let epoch = ns::epoch(&current).unwrap();
    assert_ne!(ns::salt(&epoch, "deliver:request:1"), "deliver:request:1");
    let action = action_of(&fx, &row);
    assert_eq!(
        action.kind,
        crate::model::action::ActionKind::ThreadsReconnect
    );
}

#[test]
fn reconnect_rejects_wrong_from_same_node_noncanonical_nodes_and_stale_head() {
    use crate::threads::namespace as ns;
    let fx = fx();
    let old = herdr_threads::node::NodeUuid::from_bytes([1; 16]);
    let new = herdr_threads::node::NodeUuid::from_bytes([2; 16]);
    ns::ensure(&ns::default_intents(&fx.root), old, Some(&fx.root)).unwrap();
    let head = fx.store.head().unwrap();
    for cmd in [
        format!(
            "threads reconnect --from legacy --to {new} --head {}",
            head.0
        ),
        format!(
            "threads reconnect --from {old} --to {old} --head {}",
            head.0
        ),
        format!("threads reconnect --from {old} --to BAD --head {}", head.0),
        format!(
            "threads reconnect --from {old} --to {new} --head {} --to {new}",
            head.0
        ),
    ] {
        assert!(
            create_plan(&fx.deps, &CallerInfo::default(), words(&cmd)).is_err(),
            "{cmd}"
        );
    }
    let sp = plan(
        &fx,
        &format!(
            "threads reconnect --from {old} --to {new} --head {}",
            head.0
        ),
    );
    alpha(&fx);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Rejected);
    assert!(ns::read(&view(&fx)).unwrap().is_none());
    assert_eq!(
        ns::bound(&ns::default_intents(&fx.root)).unwrap(),
        Some(old)
    );
}

#[cfg(feature = "test-support")]
#[test]
fn reconnect_crash_fixture_preserves_parent_failpoints() {
    if !isolated_crash_test("plan::tests::reconnect_crash_fixture_preserves_parent_failpoints") {
        return;
    }
    // This sentinel is armed only in our private child, never in the parallel harness.
    let point = "writer.after_cas_before_journal";
    crate::failpoint::arm(point, crate::failpoint::FailAction::Panic);
    let fixture = std::panic::catch_unwind(
        reconnect_interrupted_before_and_after_commit_resumes_exact_transition,
    );
    let sentinel = std::panic::catch_unwind(|| crate::failpoint::trigger(point));
    crate::failpoint::disarm(point);
    assert!(fixture.is_ok(), "crash fixture hit its parent's failpoint");
    assert!(
        sentinel.is_err(),
        "crash fixture changed its parent's registry"
    );
}

#[cfg(feature = "test-support")]
#[test]
fn reconnect_interrupted_before_and_after_commit_resumes_exact_transition() {
    if !isolated_crash_test(
        "plan::tests::reconnect_interrupted_before_and_after_commit_resumes_exact_transition",
    ) {
        return;
    }
    use crate::threads::namespace as ns;
    for point in ["writer.after_tree_build", "writer.after_cas_before_journal"] {
        let fx = fx();
        let old = herdr_threads::node::NodeUuid::from_bytes([1; 16]);
        let new = herdr_threads::node::NodeUuid::from_bytes([2; 16]);
        let intents = ns::default_intents(&fx.root);
        ns::ensure(&intents, old, Some(&fx.root)).unwrap();
        let head = fx.store.head().unwrap();
        let sp = plan(
            &fx,
            &format!(
                "threads reconnect --from {old} --to {new} --head {}",
                head.0
            ),
        );
        let op = admit_apply(
            &fx.deps,
            &Default::default(),
            sp.plan.id.as_str(),
            Some(&sp.hash),
            "relay",
        )
        .unwrap();
        crate::failpoint::arm(point, crate::failpoint::FailAction::Panic);
        let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fx.w.step()));
        crate::failpoint::disarm(point);
        assert!(interrupted.is_err());
        assert_eq!(ns::bound(&intents).unwrap(), Some(old));
        if point == "writer.after_tree_build" {
            assert_eq!(fx.store.head().unwrap(), head);
            assert!(ns::ensure(&intents, new, Some(&fx.root)).is_err());
        }
        fx.w.recover().unwrap();
        fx.w.drain().unwrap();
        assert_eq!(
            fx.w.journal().get(&op).unwrap().unwrap().state,
            OpState::Committed
        );
        ns::ensure(&intents, new, Some(&fx.root)).unwrap();
        let marker = ns::committed(&fx.root).unwrap().unwrap();
        assert_eq!(marker.epoch, sp.plan.reserved.0["namespace_epoch"]);
        assert_eq!(marker.op, op.to_string());
    }
}

#[test]
fn reconnect_first_binding_serializes_with_first_graph_commit() {
    let fx = fx();
    let intents = crate::threads::namespace::default_intents(&fx.root);
    let guard = crate::threads::namespace::lock(&fx.root, "threads-binding.lock", true).unwrap();
    let root = fx.root.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let caller = std::thread::spawn(move || {
        tx.send(crate::threads::namespace::ensure(
            &intents,
            herdr_threads::node::NodeUuid::from_bytes([3; 16]),
            Some(&root),
        ))
        .unwrap();
    });
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(100))
            .is_err(),
        "binding may not publish while a writer owns the transaction boundary"
    );
    let mut edits = crate::store::tree::EditSet::default();
    edits.put(
        crate::ports::store::RepoPath::new("historical.toml").unwrap(),
        b"thread_id='old'".to_vec(),
    );
    reconnect_seed(&fx, edits);
    drop(guard);
    assert!(
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap()
            .is_err()
    );
    caller.join().unwrap();
    assert!(
        !crate::threads::namespace::binding_path(&crate::threads::namespace::default_intents(
            &fx.root
        ))
        .exists()
    );
}

#[test]
fn reconnect_rejects_stored_and_already_queued_preboundary_plans() {
    for queued in [false, true] {
        let fx = fx();
        alpha(&fx);
        commit(&fx, "seat create foreman --teamspace alpha");
        let old = plan(
            &fx,
            "participation join external-old --scope seat --seat foreman",
        );
        let change = format!(
            "threads reconnect --from legacy --to {} --head {}",
            "02".repeat(16),
            fx.store.head().unwrap().0
        );
        let reconnect = plan(&fx, &change);
        let admit = |sp: &StoredPlan| {
            admit_apply(
                &fx.deps,
                &CallerInfo::default(),
                sp.plan.id.as_str(),
                Some(&sp.hash),
                "relay",
            )
            .unwrap()
        };
        if queued {
            let boundary = admit(&reconnect);
            let stale = admit(&old);
            fx.w.drain().unwrap();
            assert_eq!(
                fx.w.journal().get(&boundary).unwrap().unwrap().state,
                OpState::Committed
            );
            let row = fx.w.journal().get(&stale).unwrap().unwrap();
            assert_eq!(
                row.state,
                OpState::Rejected,
                "queued old plan: {:?}",
                row.rejection
            );
            assert_eq!(row.rejection.unwrap().reason, "stale_namespace_plan");
        } else {
            assert_eq!(apply_plan(&fx, &reconnect).state, OpState::Committed);
            let row = apply_plan(&fx, &old);
            assert_eq!(
                row.state,
                OpState::Rejected,
                "stored old plan: {:?}",
                row.rejection
            );
            assert_eq!(row.rejection.unwrap().reason, "stale_namespace_plan");
        }
        assert_eq!(
            fx.deps.plans.get(&old.plan.id).unwrap().unwrap().hash,
            old.hash
        );
        assert!(
            seat(&fx, "foreman", None)
                .1
                .participation
                .seat_wide
                .is_empty()
        );
        commit(
            &fx,
            "participation join external-new --scope seat --seat foreman",
        );
    }
}

mod line_diff {
    use crate::plan::line_diff::unified;

    fn numbered(n: usize, changed: &[usize]) -> String {
        (1..=n)
            .map(|i| {
                if changed.contains(&i) {
                    format!("L{i}\n")
                } else {
                    format!("l{i}\n")
                }
            })
            .collect()
    }

    fn hunks(d: &str) -> usize {
        d.lines().filter(|l| l.starts_with("@@")).count()
    }

    #[test]
    fn identical_inputs_give_empty_diff() {
        assert_eq!(unified("a\nb\n", "a\nb\n"), "");
    }

    #[test]
    fn empty_before_is_one_add_hunk() {
        assert_eq!(unified("", "x\ny\n"), "@@ -0,0 +1,2 @@\n+x\n+y\n");
    }

    #[test]
    fn empty_after_is_one_remove_hunk() {
        assert_eq!(unified("x\ny\n", ""), "@@ -1,2 +0,0 @@\n-x\n-y\n");
    }

    #[test]
    fn change_in_the_middle_has_three_context_lines() {
        assert_eq!(
            unified(&numbered(10, &[]), &numbered(10, &[5])),
            "@@ -2,7 +2,7 @@\n l2\n l3\n l4\n-l5\n+L5\n l6\n l7\n l8\n"
        );
    }

    #[test]
    fn add_at_end() {
        assert_eq!(
            unified("a\nb\n", "a\nb\nc\n"),
            "@@ -1,2 +1,3 @@\n a\n b\n+c\n"
        );
    }

    #[test]
    fn remove_at_start() {
        assert_eq!(
            unified("a\nb\nc\n", "b\nc\n"),
            "@@ -1,3 +1,2 @@\n-a\n b\n c\n"
        );
    }

    #[test]
    fn distant_changes_make_two_hunks_close_ones_merge() {
        let before = numbered(20, &[]);
        assert_eq!(hunks(&unified(&before, &numbered(20, &[2, 18]))), 2);
        assert_eq!(hunks(&unified(&before, &numbered(20, &[2, 8]))), 1);
    }

    #[test]
    fn missing_final_newline_still_diffs_by_line() {
        assert_eq!(unified("a", "b"), "@@ -1 +1 @@\n-a\n+b\n");
    }
}

#[test]
fn render_prints_diff_block_under_its_effect() {
    let mut p = sample_plan();
    p.effects.push(PlanEffect::new(
        "instructions.set",
        SeatId::new(),
        json!({"file": "AGENTS.md", "before_sha": "absent", "after_sha": "abc", "diff": "@@ -0,0 +1 @@\n+hello\n"}),
    ));
    let text = super::commands::render(&p, "h");
    let lines: Vec<&str> = text.lines().collect();
    let i = lines
        .iter()
        .position(|l| l.contains("instructions.set"))
        .expect("effect line");
    assert!(lines[i].contains("file=AGENTS.md"));
    assert!(!lines[i].contains("diff="));
    assert_eq!(lines[i + 1], "      @@ -0,0 +1 @@");
    assert_eq!(lines[i + 2], "      +hello");
    assert!(text.contains("\n      @@ -0,0 +1 @@\n      +hello\n"));
}

#[test]
fn describe_omits_diff_detail() {
    let e = PlanEffect::new(
        "instructions.set",
        SeatId::new(),
        json!({"file": "AGENTS.md", "diff": "@@ -0,0 +1 @@\n+hello\n"}),
    );
    let d = e.describe();
    assert!(!d.contains("diff=") && !d.contains("+hello"));
    assert!(d.contains("file=AGENTS.md"));
    assert_eq!(e.diff(), Some("@@ -0,0 +1 @@\n+hello\n"));
    let plain = PlanEffect::new("seat.retire", SeatId::new(), json!({"name": "x"}));
    assert_eq!(plain.diff(), None);
    assert!(plain.describe().contains("name=x"));
}

mod instructions {
    use super::*;
    use crate::model::action::ActionKind;
    use crate::plan::commands::render;
    use crate::plan::line_diff::unified;
    use crate::ports::store::RepoPath;

    /// teamspace alpha with seats a1, a2; teamspace beta with b1.
    fn world(fx: &Fx) {
        commit(fx, "teamspace create alpha");
        commit(fx, "teamspace create beta");
        commit(fx, "seat create a1 --teamspace alpha");
        commit(fx, "seat create a2 --teamspace alpha");
        commit(fx, "seat create b1 --teamspace beta");
    }

    fn src(fx: &Fx, name: &str, text: &[u8]) -> String {
        let p = fx.root.parent().unwrap().join(name);
        std::fs::write(&p, text).unwrap();
        p.display().to_string()
    }

    fn err(fx: &Fx, change: &str) -> String {
        create_plan(&fx.deps, &CallerInfo::default(), words(change))
            .expect_err(change)
            .message
    }

    fn read(fx: &Fx, p: &RepoPath) -> Option<Vec<u8>> {
        view(fx).read_file(p).unwrap()
    }

    fn a1_agents(fx: &Fx) -> RepoPath {
        seat(fx, "a1", None).0.folder.join("AGENTS.md").unwrap()
    }

    const TAKES_EFFECT: &str = "takes effect at each affected seat's next /seat (start, clear, compaction); a live or resumed session may still hold the previous text until its context is reset:";

    #[test]
    fn set_plans_effect_diff_and_affected_warning_per_scope() {
        let fx = fx();
        world(&fx);
        let text = "one\ntwo\n";
        let f = src(&fx, "style.md", text.as_bytes());
        let graph = layout::graph_id(&view(&fx)).unwrap().to_any();
        let cases = [
            ("global rules/style.md", graph, "global", "a1, a2, b1"),
            (
                "teamspace alpha rules/style.md",
                teamspace(&fx, "alpha").1.id.to_any(),
                "teamspace",
                "a1, a2",
            ),
            (
                "seat a1 AGENTS.md",
                seat(&fx, "a1", None).1.id.to_any(),
                "seat",
                "a1",
            ),
        ];
        for (change, object, _scope, names) in cases {
            let sp = plan(&fx, &format!("instructions set {change} --from {f}"));
            assert_eq!(kinds_of(&sp), ["instructions.set"], "{change}");
            let e = &sp.plan.effects[0];
            assert_eq!(e.object, object, "{change}");
            assert_eq!(e.detail["file"], change.rsplit(' ').next().unwrap());
            assert_eq!(e.detail["before_sha"], "absent");
            assert_eq!(
                e.detail["after_sha"],
                git2::Oid::hash_object(git2::ObjectType::Blob, text.as_bytes())
                    .unwrap()
                    .to_string()
            );
            assert_eq!(e.detail["diff"], unified("", text));
            let shown = render(&sp.plan, &sp.hash);
            assert!(shown.contains("      +one\n      +two\n"), "{shown}");
            assert!(
                sp.plan
                    .warnings
                    .iter()
                    .any(|w| *w == format!("{TAKES_EFFECT} {names}")),
                "{change}: {:?}",
                sp.plan.warnings
            );
        }
    }

    #[test]
    fn apply_writes_file_and_action_record() {
        let fx = fx();
        world(&fx);
        let f = src(&fx, "a.md", b"hello\n");
        let row = commit(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {f}"),
        );
        let a1 = seat(&fx, "a1", None).1.id;
        assert_eq!(read(&fx, &a1_agents(&fx)).unwrap(), b"hello\n");
        let act = action_of(&fx, &row);
        assert_eq!(act.kind, ActionKind::InstructionsEdit);
        assert_eq!(act.affected[0].object, a1.to_any());
        assert_eq!(act.compensation["file"].as_str(), Some("AGENTS.md"));
        assert!(!act.compensation.contains_key("before"));
        assert_eq!(act.compensation["after"].as_str(), Some("hello\n"));

        let row = commit(&fx, "instructions clear seat a1 AGENTS.md");
        assert!(read(&fx, &a1_agents(&fx)).is_none());
        let act = action_of(&fx, &row);
        assert_eq!(act.kind, ActionKind::InstructionsEdit);
        assert_eq!(act.compensation["before"].as_str(), Some("hello\n"));
        assert!(!act.compensation.contains_key("after"));
    }

    #[test]
    fn edit_after_planning_is_stale() {
        let fx = fx();
        world(&fx);
        let a = src(&fx, "a.md", b"A\n");
        let b = src(&fx, "b.md", b"B\n");
        let stale = plan(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {a}"),
        );
        commit(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {b}"),
        );
        let row = apply_plan(&fx, &stale);
        assert_eq!(row.rejection.unwrap().reason, "stale_plan");
        assert_eq!(read(&fx, &a1_agents(&fx)).unwrap(), b"B\n");
    }

    #[test]
    fn plan_time_rejections() {
        let fx = fx();
        world(&fx);
        let f = src(&fx, "a.md", b"same\n");
        commit(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {f}"),
        );
        let e = err(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {f}"),
        );
        assert!(e.contains("no change"), "{e}");
        let e = err(&fx, "instructions clear seat a2 AGENTS.md");
        assert!(e.contains("no such instruction file"), "{e}");
        let bad = src(&fx, "bad.md", &[0xff, 0xfe]);
        let e = err(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {bad}"),
        );
        assert!(e.contains("UTF-8"), "{e}");
        let e = err(
            &fx,
            &format!("instructions set global AGENTS.md --from {f}"),
        );
        assert!(e.contains("AGENTS.md"), "{e}");
        let e = err(
            &fx,
            &format!("instructions set global rules/Bad.md --from {f}"),
        );
        assert!(e.contains("rules/Bad.md"), "{e}");
        let e = err(&fx, "instructions set seat a1 AGENTS.md");
        assert!(e.contains("--from"), "{e}");
        commit(&fx, "seat retire a2");
        let e = err(
            &fx,
            &format!("instructions set seat a2 AGENTS.md --from {f}"),
        );
        assert!(e.contains("retired_object"), "{e}");
    }

    #[test]
    fn inadmissible_content_rejected() {
        let fx = fx();
        world(&fx);
        let f = src(&fx, "tag.md", "ok\nhidden\u{E0041}\n".as_bytes());
        let e = err(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {f}"),
        );
        assert!(e.contains("U+E0041") && e.contains("line 2"), "{e}");
    }

    #[test]
    fn cap_warning_names_omitted_parts() {
        let fx = fx();
        world(&fx);
        let seat_text = format!("{}\n", "s".repeat(2000));
        let f = src(&fx, "seat.md", seat_text.as_bytes());
        commit(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {f}"),
        );
        let big = src(&fx, "big.md", format!("{}\n", "g".repeat(8000)).as_bytes());
        let sp = plan(
            &fx,
            &format!("instructions set global rules/big.md --from {big}"),
        );
        let w = sp
            .plan
            .warnings
            .iter()
            .find(|w| w.starts_with("hook output for a1 would exceed the cap"))
            .unwrap_or_else(|| panic!("no cap warning: {:?}", sp.plan.warnings));
        assert!(w.contains("global rules/big.md"), "{w}");
        assert!(!w.contains("seat AGENTS.md"), "{w}");
        let small = src(&fx, "small.md", b"tiny\n");
        let sp = plan(
            &fx,
            &format!("instructions set global rules/small.md --from {small}"),
        );
        assert!(
            !sp.plan
                .warnings
                .iter()
                .any(|w| w.contains("exceed the cap")),
            "{:?}",
            sp.plan.warnings
        );
    }

    fn seed_raw(fx: &Fx, path: &RepoPath, bytes: &[u8]) {
        let mut edits = crate::store::tree::EditSet::default();
        edits.put(path.clone(), bytes.to_vec());
        reconnect_seed(fx, edits);
    }

    #[test]
    fn before_side_placeholder_never_leaks_bytes() {
        use crate::plan::line_diff::instruction_diff;
        let p = "rules/x.md";
        let cases: [(&[u8], &str); 3] = [
            (b"a[31mb\n", "U+001B"),
            (b"a\rb\n", "bare carriage return"),
            (&[0xff, b'\n'], "UTF-8"),
        ];
        for (raw, reason) in cases {
            let d = instruction_diff(p, Some(raw), Some(b"new\n"));
            assert!(
                d.contains("-(rules/x.md: current content is not admissible instruction text"),
                "{d:?}"
            );
            assert!(d.contains(reason), "{reason}: {d:?}");
            assert!(d.contains("+new"), "{d:?}");
            assert!(!d.contains('\x1b') && !d.contains('\r'), "{d:?}");
            assert!(!d.contains('\u{FFFD}'), "{d:?}");
        }
    }

    #[test]
    fn line_ending_only_change_gets_a_note() {
        use crate::plan::line_diff::{LINE_ENDINGS_NOTE, instruction_diff};
        let p = "rules/x.md";
        let note = format!("{LINE_ENDINGS_NOTE}\n");
        assert_eq!(
            instruction_diff(p, Some(b"a\nb\n"), Some(b"a\r\nb\r\n")),
            note
        );
        assert_eq!(instruction_diff(p, Some(b"a\nb"), Some(b"a\nb\n")), note);
        assert_eq!(instruction_diff(p, Some(b"a\n"), Some(b"a\n")), "");
        assert_eq!(
            instruction_diff(p, Some(b"a\n"), Some(b"b\n")),
            unified("a\n", "b\n")
        );
    }

    #[test]
    fn set_over_non_utf8_file_plans_placeholder_and_applies() {
        use crate::model::b64::b64_encode;
        let fx = fx();
        world(&fx);
        let raw = [0xffu8, 0xfe, b'\n'];
        seed_raw(&fx, &a1_agents(&fx), &raw);
        let f = src(&fx, "ok.md", b"ok\n");
        let sp = plan(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {f}"),
        );
        let diff = sp.plan.effects[0].detail["diff"].as_str().unwrap();
        assert!(diff.contains("not admissible instruction text"), "{diff}");
        assert!(diff.contains("+ok"), "{diff}");
        let shown = render(&sp.plan, &sp.hash);
        assert!(!shown.contains('\u{FFFD}'), "{shown}");
        let row = apply_plan(&fx, &sp);
        assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
        assert_eq!(read(&fx, &a1_agents(&fx)).unwrap(), b"ok\n");
        let act = action_of(&fx, &row);
        assert_eq!(
            act.compensation["before_b64"].as_str(),
            Some(b64_encode(&raw).as_str())
        );
        assert!(!act.compensation.contains_key("before"));
        assert_eq!(act.compensation["after"].as_str(), Some("ok\n"));
    }

    #[test]
    fn clear_over_esc_file_plans_placeholder_and_applies() {
        let fx = fx();
        world(&fx);
        seed_raw(&fx, &a1_agents(&fx), b"x\x1b[2Jy\n");
        let sp = plan(&fx, "instructions clear seat a1 AGENTS.md");
        let diff = sp.plan.effects[0].detail["diff"].as_str().unwrap();
        assert!(diff.contains("not admissible instruction text"), "{diff}");
        assert!(!render(&sp.plan, &sp.hash).contains('\x1b'));
        let row = apply_plan(&fx, &sp);
        assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
        assert!(read(&fx, &a1_agents(&fx)).is_none());
        let act = action_of(&fx, &row);
        assert_eq!(act.compensation["before"].as_str(), Some("x\x1b[2Jy\n"));
        assert!(!act.compensation.contains_key("before_b64"));
    }

    #[test]
    fn crlf_only_set_shows_note() {
        use crate::plan::line_diff::LINE_ENDINGS_NOTE;
        let fx = fx();
        world(&fx);
        let lf = src(&fx, "lf.md", b"a\nb\n");
        commit(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {lf}"),
        );
        let note = format!("{LINE_ENDINGS_NOTE}\n");
        for (name, bytes) in [("crlf.md", &b"a\r\nb\r\n"[..]), ("nonl.md", &b"a\nb"[..])] {
            let f = src(&fx, name, bytes);
            let sp = plan(
                &fx,
                &format!("instructions set seat a1 AGENTS.md --from {f}"),
            );
            assert_eq!(sp.plan.effects[0].detail["diff"], note, "{name}");
            assert!(
                render(&sp.plan, &sp.hash).contains(LINE_ENDINGS_NOTE),
                "{name}"
            );
        }
    }

    #[test]
    fn cap_warning_names_the_cut_seat_agents_md() {
        let fx = fx();
        world(&fx);
        let f = src(
            &fx,
            "big.md",
            format!("{}\n", "s".repeat(90)).repeat(105).as_bytes(),
        );
        let sp = plan(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {f}"),
        );
        let w = sp
            .plan
            .warnings
            .iter()
            .find(|w| w.starts_with("hook output for a1 would exceed the cap"))
            .unwrap_or_else(|| panic!("{:?}", sp.plan.warnings));
        assert!(
            w.contains("at session start seat AGENTS.md will be cut"),
            "{w}"
        );
    }

    #[test]
    fn from_path_resolves_against_caller_cwd() {
        let fx = fx();
        world(&fx);
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("rel.md"), "from the caller cwd\n").unwrap();
        let caller = CallerInfo {
            cwd: Some(d.path().to_path_buf()),
            ..Default::default()
        };
        let change = "instructions set seat a1 rules/r.md --from rel.md";
        let v = create_plan(&fx.deps, &caller, words(change)).expect("resolved against cwd");
        let id: PlanId = v["plan_id"].as_str().unwrap().parse().unwrap();
        let sp = fx.deps.plans.get(&id).unwrap().unwrap();
        let diff = sp.plan.effects[0].detail["diff"].as_str().unwrap();
        assert!(diff.contains("+from the caller cwd"), "{diff}");

        let e = create_plan(&fx.deps, &CallerInfo::default(), words(change))
            .expect_err("no caller cwd: relative to the process cwd, where rel.md is absent")
            .message;
        assert!(e.contains("cannot read"), "{e}");
    }

    #[test]
    fn crlf_content_is_admissible_for_set() {
        let fx = fx();
        world(&fx);
        let f = src(&fx, "crlf.md", b"a\r\nb\r\n");
        commit(
            &fx,
            &format!("instructions set seat a1 AGENTS.md --from {f}"),
        );
        assert_eq!(read(&fx, &a1_agents(&fx)).unwrap(), b"a\r\nb\r\n");
    }
}

#[test]
fn seat_override_section_rejects_inadmissible_text() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create x --teamspace alpha");
    let dir = fx.root.join("sections");
    std::fs::create_dir_all(&dir).unwrap();
    for (text, needle) in [("ok\nx\u{E0041}y", "U+E0041"), ("a\rb", "U+000D")] {
        let f = dir.join("s.md");
        std::fs::write(&f, text).unwrap();
        let err = match create_plan(
            &fx.deps,
            &CallerInfo::default(),
            words(&format!("seat override x --section note={}", f.display())),
        ) {
            Ok(_) => panic!("expected rejection"),
            Err(e) => e.message,
        };
        assert!(
            err.contains(needle) && err.contains("at line") && err.contains("note"),
            "{err}"
        );
    }
}

#[test]
fn seat_override_section_cap_warning() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create x --teamspace alpha");
    let f = fx.root.join("big.md");
    std::fs::write(&f, "y".repeat(9500)).unwrap();
    let sp = plan(
        &fx,
        &format!("seat override x --section big={}", f.display()),
    );
    assert!(
        sp.plan
            .warnings
            .iter()
            .any(|w| w.starts_with("hook output for x would exceed the cap")),
        "{:?}",
        sp.plan.warnings
    );
    std::fs::write(&f, "small").unwrap();
    let sp = plan(
        &fx,
        &format!("seat override x --section big={}", f.display()),
    );
    assert!(sp.plan.warnings.is_empty(), "{:?}", sp.plan.warnings);
}

#[test]
fn seat_override_clear_sections_cap_warning() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "seat create x --teamspace alpha");
    commit(&fx, "seat create y --teamspace alpha");
    let big = fx.root.join("big.md");
    std::fs::write(&big, "y".repeat(9500)).unwrap();
    let small = fx.root.join("small.md");
    std::fs::write(&small, "small").unwrap();
    // x: a big seat AGENTS.md plus a small section; clearing sections cannot bring it under the cap.
    commit(
        &fx,
        &format!("instructions set seat x AGENTS.md --from {}", big.display()),
    );
    commit(
        &fx,
        &format!("seat override x --section note={}", small.display()),
    );
    let sp = plan(&fx, "seat override x --clear sections");
    assert!(
        sp.plan
            .warnings
            .iter()
            .any(|w| w.starts_with("hook output for x would exceed the cap")),
        "{:?}",
        sp.plan.warnings
    );
    // y: the only big part is the section; clearing it removes the warning.
    commit(
        &fx,
        &format!("seat override y --section big={}", big.display()),
    );
    let sp = plan(&fx, "seat override y --clear sections");
    assert!(sp.plan.warnings.is_empty(), "{:?}", sp.plan.warnings);
}

// ---------------------------------------------------------------------------------------------
// clone purge (spec §14.1-3)
// ---------------------------------------------------------------------------------------------

/// Bind `clone` to a threads seat the way production does: through the write-once mutation.
fn assign_seat(fx: &Fx, clone: &crate::model::CloneId, seat: &str) {
    crate::threads::assignment::admit_threads_seat(
        &*fx.w,
        clone,
        &crate::threads::assignment::SeatTransition::Assign { seat: seat.into() },
    )
    .unwrap();
    fx.w.drain().unwrap();
}

/// The `second` clone of seat `foreman`, optionally seated, retired.
fn retired_second(fx: &Fx, threads_seat: Option<&str>) -> CloneRecord {
    active_seat_with_two_clones(fx);
    let (_, rec) = seat(fx, "foreman", None);
    let second = clones_of(fx, &rec.id)
        .into_iter()
        .find(|(_, c)| c.name == "second")
        .unwrap()
        .1;
    if let Some(s) = threads_seat {
        assign_seat(fx, &second.id, s);
    }
    commit(fx, &format!("clone retire {}", second.id));
    layout::all_clones(&view(fx))
        .unwrap()
        .into_iter()
        .find(|(_, c)| c.id == second.id)
        .unwrap()
        .1
}

fn find_clone(fx: &Fx, id: &crate::model::CloneId) -> Option<CloneRecord> {
    layout::all_clones(&view(fx))
        .unwrap()
        .into_iter()
        .map(|(_, c)| c)
        .find(|c| &c.id == id)
}

fn plan_error(fx: &Fx, change: &str) -> String {
    match create_plan(&fx.deps, &CallerInfo::default(), words(change)) {
        Ok(_) => panic!("{change}: expected a planning error"),
        Err(e) => e.message,
    }
}

#[test]
fn restore_commit_clears_occupant_and_runtime() {
    use crate::model::clone::{SeatFact, SeatFactState, SeatIntent};
    use crate::model::common::{Availability, Binding, Occupant};
    let fx = fx();
    alpha(&fx);
    commit(
        &fx,
        "seat create foreman --teamspace alpha --active --harness claude",
    );
    let (_, rec) = seat(&fx, "foreman", None);
    let mut c = clones_of(&fx, &rec.id).remove(0).1;
    let dirty = |c: &mut CloneRecord| {
        c.occupant = Some(Occupant {
            native_session: crate::model::NsId::new(),
            harness: crate::model::harness::Harness::Claude,
            since: t0(),
        });
        c.runtime.availability = Availability::Present;
        c.runtime.bound = Some(Binding::default());
        c.runtime.observed_at = Some(t0());
        c.seat_fact = Some(SeatFact {
            seat: "seat-7".into(),
            state: SeatFactState::Retired {
                reversible: false,
                keyed: true,
                retired_at: None,
            },
            read_at: t0(),
        });
    };
    dirty(&mut c);
    c.threads_seat = Some("seat-7".into());
    let op = OpId::new();
    super::core_kinds::restore_commit(&mut c, &op);
    assert_eq!(c.occupant, None);
    assert_eq!(c.runtime, super::core_kinds::absent());
    assert_eq!(c.seat_fact, None);
    assert_eq!(
        c.seat_intent,
        Some(SeatIntent::Restore {
            seat: "seat-7".into(),
            epoch: op,
            threads_done: false,
            launched: None,
            last_refusal: None,
        })
    );

    // A seatless clone: the survivor is cleared, no intent is written.
    let mut plain = clones_of(&fx, &rec.id).remove(0).1;
    dirty(&mut plain);
    super::core_kinds::restore_commit(&mut plain, &OpId::new());
    assert_eq!(plain.occupant, None);
    assert_eq!(plain.runtime, super::core_kinds::absent());
    assert_eq!(plain.seat_intent, None);
}

#[test]
fn seat_activate_writes_a_restore_intent_for_seated_clones_only() {
    let fx = fx();
    alpha(&fx);
    commit(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    let (_, rec) = seat(&fx, "foreman", None);
    let only = clones_of(&fx, &rec.id).remove(0).1.id;
    assign_seat(&fx, &only, "seat-42");
    commit(&fx, "seat deactivate foreman");
    assert!(find_clone(&fx, &only).unwrap().seat_intent.is_none());
    let row = commit(&fx, "seat activate foreman");
    let c = find_clone(&fx, &only).unwrap();
    assert_eq!(c.lifecycle, CloneLifecycle::Active);
    assert_eq!(
        c.seat_intent,
        Some(crate::model::clone::SeatIntent::Restore {
            seat: "seat-42".into(),
            epoch: row.op.clone(),
            threads_done: false,
            launched: None,
            last_refusal: None,
        })
    );
    assert!(c.seat_fact.is_none());

    // A seatless clone gets no intent: the ordinary start rule applies.
    commit(
        &fx,
        "seat create plain --teamspace alpha --active --harness shell",
    );
    let (_, plain) = seat(&fx, "plain", None);
    let seatless = clones_of(&fx, &plain.id).remove(0).1.id;
    commit(&fx, "seat deactivate plain");
    commit(&fx, "seat activate plain");
    assert!(find_clone(&fx, &seatless).unwrap().seat_intent.is_none());
}

#[test]
fn purge_of_a_retired_seated_clone_keeps_a_finalize_tombstone() {
    let fx = fx();
    let c = retired_second(&fx, Some("seat-42"));
    let sp = plan(&fx, &format!("clone purge {}", c.id));
    assert_eq!(kinds_of(&sp), vec!["clone.purge"]);
    // A seated clone always keeps Finalize{seat}, whatever the seat's retirement kind (§14.2).
    assert_eq!(sp.plan.effects[0].detail["tombstone"], "finalize");
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let t = find_clone(&fx, &c.id).expect("the tombstone stays to drive the finalization");
    assert!(t.is_tombstone());
    assert_eq!(
        t.seat_intent,
        Some(crate::model::clone::SeatIntent::Finalize {
            seat: "seat-42".into()
        })
    );
}

#[test]
fn purge_of_a_retired_seatless_clone_removes_the_record() {
    let fx = fx();
    let c = retired_second(&fx, None);
    let sp = plan(&fx, &format!("clone purge {}", c.id));
    assert_eq!(sp.plan.effects[0].detail["tombstone"], "none");
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert!(find_clone(&fx, &c.id).is_none());
}

/// Record a key reservation on `clone` the way production does: through ThreadsSeatAssignment.
fn reserve_key(fx: &Fx, clone: &crate::model::CloneId, seat: Option<&str>) {
    crate::threads::assignment::admit_threads_seat(
        &*fx.w,
        clone,
        &crate::threads::assignment::SeatTransition::RecordReservation {
            key: clone.to_string(),
            seat: seat.map(str::to_owned),
        },
    )
    .unwrap();
    fx.w.drain().unwrap();
}

#[test]
fn purge_of_a_reserved_seatless_clone_writes_release_key() {
    let fx = fx();
    let c = retired_second(&fx, None);
    reserve_key(&fx, &c.id, None);
    let sp = plan(&fx, &format!("clone purge {}", c.id));
    assert_eq!(sp.plan.effects[0].detail["tombstone"], "release_key");
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let t = find_clone(&fx, &c.id).expect("a ReleaseKey tombstone stays to drive the release");
    assert!(t.is_tombstone());
    assert_eq!(
        t.seat_intent,
        Some(crate::model::clone::SeatIntent::ReleaseKey {
            key: c.id.to_string()
        })
    );
    assert_eq!(t.threads_seat, None);
    assert_eq!(
        t.key_reservation, None,
        "the tombstone carries no reservation"
    );
}

#[test]
fn purge_of_a_seated_clone_keeps_no_release_key() {
    // A seat holder's key is the seat's: threads deletes it at final retirement, so the tombstone is the
    // seat's Finalize, never a ReleaseKey, whatever reservation the clone recorded.
    let fx = fx();
    let c = retired_second(&fx, Some("seat-42"));
    reserve_key(&fx, &c.id, Some("seat-42"));
    let sp = plan(&fx, &format!("clone purge {}", c.id));
    assert_eq!(sp.plan.effects[0].detail["tombstone"], "finalize");
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let t = find_clone(&fx, &c.id).expect("the tombstone stays");
    assert_eq!(
        t.seat_intent,
        Some(crate::model::clone::SeatIntent::Finalize {
            seat: "seat-42".into()
        })
    );
}

#[test]
fn purge_of_an_unreserved_seatless_clone_deletes_the_record() {
    let fx = fx();
    let c = retired_second(&fx, None);
    assert_eq!(c.key_reservation, None);
    let sp = plan(&fx, &format!("clone purge {}", c.id));
    assert_eq!(sp.plan.effects[0].detail["tombstone"], "none");
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert!(find_clone(&fx, &c.id).is_none());
}

#[test]
fn purge_of_an_active_clone_is_refused() {
    let fx = fx();
    active_seat_with_two_clones(&fx);
    let (_, rec) = seat(&fx, "foreman", None);
    let active = clones_of(&fx, &rec.id).remove(0).1;
    let by_id = plan_error(&fx, &format!("clone purge {}", active.id));
    assert!(
        by_id.contains(active.id.as_str()) && by_id.contains("retire it first"),
        "{by_id}"
    );
    let by_name = plan_error(&fx, "clone purge second");
    assert!(by_name.contains("retire it first"), "{by_name}");
    assert_eq!(
        find_clone(&fx, &active.id).unwrap().lifecycle,
        CloneLifecycle::Active
    );
}

#[test]
fn purge_of_an_already_purged_clone_is_refused() {
    let fx = fx();
    let c = retired_second(&fx, Some("seat-42"));
    commit(&fx, &format!("clone purge {}", c.id));
    let e = plan_error(&fx, &format!("clone purge {}", c.id));
    assert!(e.contains(c.id.as_str()), "{e}");
}

#[test]
fn purged_seated_clone_is_not_revived_by_seat_resurrect() {
    let fx = fx();
    alpha(&fx);
    commit(
        &fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    let (_, rec) = seat(&fx, "foreman", None);
    let only = clones_of(&fx, &rec.id).remove(0).1.id;
    assign_seat(&fx, &only, "seat-42");
    commit(&fx, "seat retire foreman");
    assert_eq!(
        find_clone(&fx, &only).unwrap().lifecycle,
        CloneLifecycle::Retired
    );
    commit(&fx, &format!("clone purge {only}"));
    assert!(
        find_clone(&fx, &only).is_some_and(|t| t.is_tombstone()),
        "the purge leaves an inert Finalize tombstone"
    );
    // The seat has no clone left to bring back: the plan either lists nothing for the purged id or refuses.
    match create_plan(
        &fx.deps,
        &CallerInfo::default(),
        words(&format!("seat resurrect {} --active", rec.id)),
    ) {
        Ok(v) => {
            let id: PlanId = v["plan_id"].as_str().unwrap().parse().unwrap();
            let sp = fx.deps.plans.get(&id).unwrap().unwrap();
            for e in &sp.plan.effects {
                assert!(
                    !matches!(e.kind.as_str(), "clone.resurrect" | "open_pane")
                        || e.object != only.to_any(),
                    "purged clone planned: {e:?}"
                );
            }
            let row = apply_plan(&fx, &sp);
            assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
        }
        Err(_) => {}
    }
    assert!(
        find_clone(&fx, &only).is_some_and(|t| t.is_tombstone()
            && t.lifecycle == CloneLifecycle::Retired
            && t.occupant.is_none()),
        "the tombstone is not revived"
    );
}

#[test]
fn clone_status_lists_retired_unpurged_clones() {
    let fx = fx();
    let retired = retired_second(&fx, Some("seat-42"));
    // A second retired clone, purged (its record is gone), must not be listed.
    commit(&fx, "clone add foreman --name third");
    let (_, rec) = seat(&fx, "foreman", None);
    let third = clones_of(&fx, &rec.id)
        .into_iter()
        .find(|(_, c)| c.name == "third")
        .unwrap()
        .1;
    assign_seat(&fx, &third.id, "seat-43");
    commit(&fx, &format!("clone retire {}", third.id));
    commit(&fx, &format!("clone purge {}", third.id));

    let v = crate::daemon::clone_status::clone_status(&view(&fx));
    let listed = v["retired_unpurged"].as_array().unwrap();
    assert_eq!(listed.len(), 1, "{v}");
    assert_eq!(listed[0]["clone"], retired.id.to_string());
    assert_eq!(listed[0]["name"], "second");
    assert_eq!(listed[0]["seat"], "seat-42");
    assert!(listed[0]["retired_at"].is_string(), "{v}");
}

#[test]
fn seat_and_teamspace_resurrect_skip_a_purge_tombstone() {
    let fx = fx();
    alpha(&fx);
    commit(
        &fx,
        "seat create live --teamspace alpha --active --harness shell",
    );
    let (_, rec) = seat(&fx, "live", None);
    let only = clones_of(&fx, &rec.id).remove(0).1.id;
    assign_seat(&fx, &only, "seat-42");
    commit(&fx, "teamspace retire alpha");
    commit(&fx, &format!("clone purge {only}"));
    let (_, ts) = teamspace(&fx, "alpha");
    let sp = plan(&fx, &format!("teamspace resurrect {}", ts.id));
    assert_eq!(count(&sp, "seat.resurrect"), 1);
    assert_eq!(
        count(&sp, "clone.resurrect"),
        0,
        "the tombstone is not a clone to bring back: {:?}",
        kinds_of(&sp)
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let t = find_clone(&fx, &only).expect("the tombstone stays");
    assert!(t.is_tombstone());
    assert_eq!(t.lifecycle, CloneLifecycle::Retired);
}

#[test]
fn teamspace_resurrect_active_with_only_tombstone_creates_reserved_clone() {
    let fx = fx();
    alpha(&fx);
    commit(
        &fx,
        "seat create live --teamspace alpha --active --harness shell",
    );
    let (_, rec) = seat(&fx, "live", None);
    let only = clones_of(&fx, &rec.id).remove(0).1.id;
    assign_seat(&fx, &only, "seat-42");
    commit(&fx, "teamspace retire alpha");
    commit(&fx, &format!("clone purge {only}"));
    set_node_manager(&fx, None);
    let (_, ts) = teamspace(&fx, "alpha");
    let sp = plan(&fx, &format!("teamspace resurrect {}", ts.id));
    assert_eq!(count(&sp, "clone.resurrect"), 0, "{:?}", kinds_of(&sp));
    assert_eq!(count(&sp, "clone.add"), 1, "{:?}", kinds_of(&sp));
    let planned_clone: crate::model::CloneId = sp.plan.reserved.get("clone:0").unwrap();
    let add_eff = sp
        .plan
        .effects
        .iter()
        .find(|e| e.kind == "clone.add")
        .unwrap();
    assert_eq!(add_eff.object, planned_clone.to_any());

    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);

    let clones = clones_of(&fx, &rec.id);
    assert!(
        clones
            .iter()
            .any(|(_, c)| c.id == planned_clone && c.lifecycle == CloneLifecycle::Active),
        "mutate must create the reserved fresh clone {planned_clone}: {clones:?}"
    );
    let t = find_clone(&fx, &only).expect("the tombstone stays");
    assert!(t.is_tombstone());
    assert_eq!(t.lifecycle, CloneLifecycle::Retired);
}

// ---------------------------------------------------------------------------------------------
// node-manager set (hg-k4l.6)
// ---------------------------------------------------------------------------------------------

const TEST_POINTERS_KEY: &str = "bookkeeping.test_pointers";

/// Test-only mutation: args `{"sub": "test_pointers", "seat": "<st>", "manager": "<st>"|null}` or
/// `{"sub": "test_pointers", "teamspace": "<ts>", "default_manager": "<st>"}`.
struct TestPointers;
impl crate::writer::Mutation for TestPointers {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<crate::writer::Applied, MutationError> {
        use super::managers::{set_default_manager, set_seat_manager};
        let a = cx.request.args.clone();
        let id = |k: &str| -> Option<SeatId> { a[k].as_str().map(|s| s.parse().unwrap()) };
        if let Some(seat) = id("seat") {
            set_seat_manager(&mut cx.tree, &seat, id("manager"))?;
        } else {
            let ts = a["teamspace"].as_str().unwrap().parse().unwrap();
            set_default_manager(&mut cx.tree, &ts, id("default_manager"))?;
        }
        Ok(crate::writer::Applied {
            summary: "test pointers".into(),
            action: None,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Manager-chain cycle guard (hg-k4l.21)
// ---------------------------------------------------------------------------------------------

const SET_POINTERS_KEY: &str = "bookkeeping.set_pointers";

/// Test-only mutation writing raw pointers, out of band of any kind's own checks. Args:
/// `{"sub": "test_pointers", "seat_manager": [seat, manager|null]?, "default_manager": [teamspace, seat|null]?}`.
struct SetPointers;
impl crate::writer::Mutation for SetPointers {
    fn apply(&self, cx: &mut MutationCx<'_>) -> Result<crate::writer::Applied, MutationError> {
        let bug = |e: String| MutationError::Bug(format!("test_pointers: {e}"));
        let seat_id = |v: &serde_json::Value| -> Result<Option<SeatId>, MutationError> {
            serde_json::from_value(v.clone()).map_err(|e| bug(e.to_string()))
        };
        let args = cx.request.args.clone();
        if let Some(p) = args.get("seat_manager") {
            let seat = seat_id(&p[0])?.ok_or_else(|| bug("seat".into()))?;
            super::managers::set_seat_manager(&mut cx.tree, &seat, seat_id(&p[1])?)?;
        }
        if let Some(p) = args.get("default_manager") {
            let ts = serde_json::from_value(p[0].clone()).map_err(|e| bug(e.to_string()))?;
            super::managers::set_default_manager(&mut cx.tree, &ts, seat_id(&p[1])?)?;
        }
        Ok(crate::writer::Applied {
            summary: "set pointers".into(),
            action: None,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// manager set|clear
// ---------------------------------------------------------------------------------------------

/// Set (or clear with None) the node manager through the test-only bookkeeping mutation.
fn set_node_manager(fx: &Fx, seat: Option<&SeatId>) {
    let op = crate::ports::writer::Writer::admit(&*fx.w, super::managers::testing::request(seat))
        .unwrap();
    fx.w.drain().unwrap();
    assert_eq!(
        fx.w.journal().get(&op).unwrap().unwrap().state,
        OpState::Committed
    );
}

fn plan_err(fx: &Fx, change: &str) -> String {
    match create_plan(&fx.deps, &CallerInfo::default(), words(change)) {
        Ok(_) => panic!("{change}: expected a refusal"),
        Err(e) => e.message,
    }
}

/// alpha with seats a, b, c; beta with seats d, e. No node manager.
fn managers_fx() -> Fx {
    let fx = fx();
    commit(&fx, "teamspace create alpha");
    commit(&fx, "teamspace create beta");
    for s in ["a", "b", "c"] {
        commit(&fx, &format!("seat create {s} --teamspace alpha"));
    }
    for s in ["d", "e"] {
        commit(&fx, &format!("seat create {s} --teamspace beta"));
    }
    fx
}

fn set_pointers(fx: &Fx, args: serde_json::Value) {
    let mut args = args;
    args["sub"] = json!("set_pointers");
    let op = crate::ports::writer::Writer::admit(
        &*fx.w,
        ChangeRequest {
            kind: RequestKind::Bookkeeping,
            args,
            relied_on: vec![],
            requester: Requester::default(),
            supersedes: None,
            confirmed: None,
        },
    )
    .unwrap();
    fx.w.drain().unwrap();
    let row = fx.w.journal().get(&op).unwrap().unwrap();
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
}

fn seat_id(fx: &Fx, name: &str) -> SeatId {
    seat(fx, name, None).1.id
}

#[test]
fn manager_set_seat_writes_pointer() {
    let fx = managers_fx();
    let (a, boss) = (seat(&fx, "a", None).1, seat_id(&fx, "b"));
    let blob = super::managers::graph_relied_on(&view(&fx)).unwrap();
    let sp = plan(&fx, "manager set a b");
    assert_eq!(sp.plan.request.kind, RequestKind::ManagerEdit);
    assert_eq!(
        sp.plan.effects,
        vec![super::managers::seat_manager_effect(
            &a.id,
            None,
            Some(&boss)
        )]
    );
    let b_rev = seat(&fx, "b", None).1.rev;
    assert_eq!(
        sp.plan.relied_on,
        vec![
            core_rev(a.id.clone(), a.rev),
            core_rev(boss.clone(), b_rev),
            blob
        ]
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(row.action, None);
    assert_eq!(seat(&fx, "a", None).1.manager, Some(boss));
}

fn core_rev(id: impl Into<AnyId>, rev: u64) -> crate::model::change::ReliedOn {
    super::core_kinds::rev_of(id, rev)
}

#[test]
fn manager_set_teamspace_writes_default() {
    let fx = managers_fx();
    let boss = seat_id(&fx, "a");
    let ts = teamspace(&fx, "beta").1;
    let sp = plan(&fx, "manager set beta a");
    assert_eq!(
        sp.plan.effects,
        vec![super::managers::default_manager_effect(
            &ts.id,
            None,
            Some(&boss)
        )]
    );
    assert_eq!(sp.plan.relied_on.len(), 3);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(row.action, None);
    assert_eq!(teamspace(&fx, "beta").1.default_manager, Some(boss));
}

#[test]
fn manager_clear_seat() {
    let fx = managers_fx();
    let boss = seat_id(&fx, "b");
    commit(&fx, "manager set a b");
    let a = seat(&fx, "a", None).1;
    let sp = plan(&fx, "manager clear a");
    assert_eq!(
        sp.plan.effects,
        vec![super::managers::seat_manager_effect(
            &a.id,
            Some(&boss),
            None
        )]
    );
    // Subject rev and graph.toml blob only: a clear has no manager seat.
    assert_eq!(sp.plan.relied_on.len(), 2);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(row.action, None);
    assert_eq!(seat(&fx, "a", None).1.manager, None);
}

#[test]
fn manager_clear_teamspace() {
    let fx = managers_fx();
    commit(&fx, "manager set beta a");
    let row = commit(&fx, "manager clear beta");
    assert_eq!(row.action, None);
    assert_eq!(teamspace(&fx, "beta").1.default_manager, None);
}

#[test]
fn manager_set_rejects_missing_and_retired_manager() {
    let fx = managers_fx();
    let c = seat_id(&fx, "c");
    commit(&fx, "seat retire c");
    let err = plan_err(&fx, "manager set a nobody");
    assert!(err.contains("nobody"), "{err}");
    let err = plan_err(&fx, &format!("manager set a {c}"));
    assert!(err.contains("retired"), "{err}");
    let err = plan_err(&fx, &format!("manager set a {}", SeatId::new()));
    assert!(err.contains("no seat"), "{err}");
    assert_eq!(seat(&fx, "a", None).1.manager, None);
}

#[test]
fn manager_set_rejects_node_manager_subject() {
    let fx = managers_fx();
    set_node_manager(&fx, Some(&seat_id(&fx, "a")));
    let err = plan_err(&fx, "manager set a b");
    assert!(
        err.contains("node manager a has no manager (it is the root)"),
        "{err}"
    );
    let err = plan_err(&fx, "manager clear a");
    assert!(err.contains("it is the root"), "{err}");
    // Control: a non-node-manager subject is fine.
    plan(&fx, "manager set b a");
}

#[test]
fn manager_set_rejects_unchanged() {
    let fx = managers_fx();
    commit(&fx, "manager set a b");
    let err = plan_err(&fx, "manager set a b");
    assert!(err.contains("nothing to change"), "{err}");
    commit(&fx, "manager set beta a");
    let err = plan_err(&fx, "manager set beta a");
    assert!(err.contains("nothing to change"), "{err}");
}

#[test]
fn manager_clear_rejects_unchanged() {
    let fx = managers_fx();
    let err = plan_err(&fx, "manager clear a");
    assert!(err.contains("nothing to change"), "{err}");
    let err = plan_err(&fx, "manager clear beta");
    assert!(err.contains("nothing to change"), "{err}");
}

#[test]
fn manager_set_rejects_cycle() {
    let fx = managers_fx();
    commit(&fx, "manager set a b");
    let err = plan_err(&fx, "manager set b a");
    assert!(err.contains("manager cycle"), "{err}");
    assert!(
        err.contains("a") && err.contains("b") && err.contains(" -> "),
        "{err}"
    );
    let err = plan_err(&fx, "manager set c c");
    assert!(err.contains("manager cycle"), "{err}");
    assert_eq!(seat(&fx, "b", None).1.manager, None);
}

#[test]
fn manager_set_teamspace_default_rejects_cycle_for_any_member() {
    let fx = managers_fx();
    // d has no explicit manager, so it inherits beta's default; a sits under d.
    commit(&fx, "manager set a d");
    let err = plan_err(&fx, "manager set beta a");
    assert!(err.contains("manager cycle"), "{err}");
    assert!(err.contains("d -> a"), "{err}");
    assert_eq!(teamspace(&fx, "beta").1.default_manager, None);
}

#[test]
fn manager_ambiguous_name_is_usage_error() {
    let fx = managers_fx();
    commit(&fx, "teamspace create twin");
    commit(&fx, "seat create twin --teamspace alpha");
    let err = plan_err(&fx, "manager set twin a");
    assert!(
        err.contains("twin names both a seat and a teamspace; use the id"),
        "{err}"
    );
    // The id disambiguates.
    let ts = teamspace(&fx, "twin").1.id;
    plan(&fx, &format!("manager set {ts} a"));
}

#[test]
fn manager_usage_errors() {
    let fx = managers_fx();
    for bad in [
        "manager",
        "manager frob a b",
        "manager set a",
        "manager clear a b",
    ] {
        let err = plan_err(&fx, bad);
        assert!(err.contains("manager set <seat|teamspace>"), "{bad}: {err}");
    }
}

// ---------------------------------------------------------------------------------------------
// node manager retirement guard (hg-k4l.8)
// ---------------------------------------------------------------------------------------------

/// Make `seat` the node manager explicitly (independent of first-seat assignment).
fn make_node_manager(fx: &Fx, seat: &SeatId) {
    use crate::ports::writer::Writer;
    let op =
        fx.w.admit(super::managers::testing::request(Some(seat)))
            .unwrap();
    fx.w.drain().unwrap();
    assert_eq!(
        fx.w.journal().get(&op).unwrap().unwrap().state,
        OpState::Committed
    );
}

/// The refusal for `change`; it must name the node manager and the remedy.
fn guard_refusal(fx: &Fx, change: &str) -> String {
    let msg = match create_plan(&fx.deps, &CallerInfo::default(), words(change)) {
        Ok(_) => panic!("{change}: expected the node manager guard to refuse"),
        Err(e) => e.message,
    };
    assert!(msg.contains("cannot be"), "{msg}");
    assert!(
        msg.contains(super::managers::NODE_MANAGER_SET_USAGE),
        "{msg}"
    );
    msg
}

/// `alpha` with an active node manager `foreman` (one clone) and an active `other`.
fn guard_fixture(fx: &Fx) -> SeatRecord {
    alpha(fx);
    commit(
        fx,
        "seat create foreman --teamspace alpha --active --harness shell",
    );
    commit(
        fx,
        "seat create other --teamspace alpha --active --harness shell",
    );
    let rec = seat(fx, "foreman", None).1;
    make_node_manager(fx, &rec.id);
    rec
}

#[test]
fn guard_seat_retire() {
    let fx = fx();
    let nm = guard_fixture(&fx);
    let msg = guard_refusal(&fx, "seat retire foreman");
    assert!(
        msg.contains(&format!(
            "node manager foreman ({}) cannot be retired",
            nm.id
        )),
        "{msg}"
    );
}

#[test]
fn guard_teamspace_retire() {
    let fx = fx();
    guard_fixture(&fx);
    let msg = guard_refusal(&fx, "teamspace retire alpha");
    assert!(msg.contains("node manager foreman"), "{msg}");
}

#[test]
fn guard_clone_retire_last_clone() {
    let fx = fx();
    let nm = guard_fixture(&fx);
    commit(&fx, "clone add foreman --name second");
    let clones = clones_of(&fx, &nm.id);
    assert_eq!(clones.len(), 2);
    // One of two clones: allowed, and nothing about the seat changes.
    let sp = plan(&fx, &format!("clone retire {}", clones[0].1.id));
    assert_eq!(count(&sp, "seat.retire"), 0);
    assert_eq!(apply_plan(&fx, &sp).state, OpState::Committed);
    // The last live clone would retire the seat: refused.
    let last = clones
        .iter()
        .find(|(_, c)| c.id != clones[0].1.id)
        .unwrap()
        .1
        .id
        .clone();
    guard_refusal(&fx, &format!("clone retire {last}"));
}

#[test]
fn guard_seat_deactivate() {
    let fx = fx();
    guard_fixture(&fx);
    let msg = guard_refusal(&fx, "seat deactivate foreman");
    assert!(msg.contains("deactivated"), "{msg}");
}

#[test]
fn guard_unrelated_plans_pass() {
    let fx = fx();
    guard_fixture(&fx);
    commit(&fx, "seat retire other");
    assert_eq!(seat(&fx, "foreman", None).1.lifecycle, Lifecycle::Active);
    assert_eq!(clones_of(&fx, &seat(&fx, "foreman", None).1.id).len(), 1);
}

/// Synthetic effects exercise the rows of the guard table that no shipped kind reaches on its own.
#[test]
fn guard_effect_table() {
    let fx = fx();
    let nm = guard_fixture(&fx);
    let clone = clones_of(&fx, &nm.id).remove(0).1;
    let ts = teamspace(&fx, "alpha").1;
    let check =
        |e: PlanEffect| super::managers::retire::refuse_node_manager_retirement(&view(&fx), &[e]);
    let ef = |kind: &str, obj: AnyId| PlanEffect::new(kind, obj, json!({}));

    for (kind, obj, what) in [
        ("clone.retire", clone.id.to_any(), "retired"),
        ("runtime.close_pane", clone.id.to_any(), "deactivated"),
        ("runtime.close_tab", nm.id.to_any(), "moved or closed"),
        ("runtime.close_workspace", ts.id.to_any(), "moved or closed"),
        ("teamspace.retire", ts.id.to_any(), "moved or closed"),
    ] {
        let e = check(ef(kind, obj)).unwrap_err().to_string();
        assert!(e.contains(&format!("cannot be {what}")), "{kind}: {e}");
    }
    // A rebind repairs a stale binding without moving the seat; unrelated objects are untouched.
    check(ef("clone.rebind", clone.id.to_any())).unwrap();
    check(ef("runtime.close_tab", SeatId::new().to_any())).unwrap();
    check(ef(
        "runtime.close_pane",
        crate::model::CloneId::new().to_any(),
    ))
    .unwrap();
}

// ---------------------------------------------------------------------------------------------
// reparenting on retirement (hg-k4l.26): plan Retire route
// ---------------------------------------------------------------------------------------------

fn commit_request(fx: &Fx, req: ChangeRequest) {
    let op = crate::ports::writer::Writer::admit(&*fx.w, req).unwrap();
    fx.w.drain().unwrap();
    let row = fx.w.journal().get(&op).unwrap().unwrap();
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
}

/// Dormant seats `names` in `ts`, with the first one made the node manager.
fn dormant_seats(fx: &Fx, ts: &str, names: &[&str]) {
    for n in names {
        commit(fx, &format!("seat create {n} --teamspace {ts}"));
    }
}

fn point(fx: &Fx, seat_name: &str, manager: Option<&str>) {
    use super::managers::reparent::testing::seat_request;
    let m = manager.map(|m| seat_id(fx, m));
    commit_request(fx, seat_request(&seat_id(fx, seat_name), m.as_ref()));
}

fn set_nm(fx: &Fx, name: &str) {
    set_node_manager(fx, Some(&seat_id(fx, name)));
}

fn set_manager(fx: &Fx, seat: &SeatId, manager: &SeatId) {
    commit_request(
        fx,
        ChangeRequest {
            kind: RequestKind::Bookkeeping,
            args: json!({ "sub": "test_pointers", "seat": seat, "manager": manager }),
            relied_on: vec![],
            requester: Requester::default(),
            supersedes: None,
            confirmed: None,
        },
    );
}

// ---------------------------------------------------------------------------------------------
// First seat becomes the node manager (hg-k4l.23)
// ---------------------------------------------------------------------------------------------

fn node_manager(fx: &Fx) -> Option<SeatId> {
    layout::read_graph(&view(fx)).unwrap().node_manager_seat
}

fn manager_of(fx: &Fx, name: &str) -> Option<SeatId> {
    seat(fx, name, None).1.manager
}

#[test]
fn reparent_on_seat_retire_records_rewrites() {
    use super::managers::reparent::{Rewrite, testing::recorded};
    let fx = fx();
    alpha(&fx);
    dormant_seats(&fx, "alpha", &["nm", "boss", "r1", "r2"]);
    set_nm(&fx, "nm");
    point(&fx, "boss", Some("nm"));
    point(&fx, "r1", Some("boss"));
    point(&fx, "r2", Some("boss"));
    let (nm, boss) = (seat_id(&fx, "nm"), seat_id(&fx, "boss"));

    let row = commit(&fx, "seat retire boss");
    assert_eq!(manager_of(&fx, "r1"), Some(nm.clone()));
    assert_eq!(manager_of(&fx, "r2"), Some(nm.clone()));
    let mut got = recorded(&action_of(&fx, &row));
    got.sort_by(|a, b| a.holder.cmp(&b.holder));
    let mut want: Vec<Rewrite> = ["r1", "r2"]
        .iter()
        .map(|n| Rewrite {
            holder: seat_id(&fx, n).to_any(),
            field: "manager".into(),
            old: boss.clone(),
            new: Some(nm.clone()),
        })
        .collect();
    want.sort_by(|a, b| a.holder.cmp(&b.holder));
    assert_eq!(got, want);
}

/// A leaf seat (no reports) whose own chain dangles, or leads into a cycle it is not part of, retires cleanly: no
/// holder, so no chain walk (spec §4.11), and preview and apply agree on zero rewrites.
fn retire_leaf_with_broken_chain(cyclic: bool) {
    use super::managers::reparent::testing::{recorded, seat_request};
    let fx = fx();
    alpha(&fx);
    dormant_seats(&fx, "alpha", &["nm", "leaf", "x", "y"]);
    set_nm(&fx, "nm");
    let (leaf, x, y) = (seat_id(&fx, "leaf"), seat_id(&fx, "x"), seat_id(&fx, "y"));
    if cyclic {
        commit_request(&fx, seat_request(&leaf, Some(&x)));
        commit_request(&fx, seat_request(&x, Some(&y)));
        commit_request(&fx, seat_request(&y, Some(&x)));
    } else {
        commit_request(&fx, seat_request(&leaf, Some(&SeatId::new())));
    }
    let sp = plan(&fx, "seat retire leaf");
    assert!(
        pointer_effects(&sp).is_empty(),
        "{:?}",
        pointer_effects(&sp)
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert!(recorded(&action_of(&fx, &row)).is_empty());
}

#[test]
fn retire_leaf_with_dangling_chain_plans_and_applies() {
    retire_leaf_with_broken_chain(false);
}

#[test]
fn retire_leaf_with_cyclic_chain_plans_and_applies() {
    retire_leaf_with_broken_chain(true);
}

#[test]
fn reparent_teamspace_default_on_retire() {
    use super::managers::reparent::testing::{recorded, teamspace_request};
    let fx = fx();
    alpha(&fx);
    commit(&fx, "teamspace create beta");
    dormant_seats(&fx, "alpha", &["nm", "boss"]);
    set_nm(&fx, "nm");
    point(&fx, "boss", Some("nm"));
    let (nm, boss) = (seat_id(&fx, "nm"), seat_id(&fx, "boss"));
    let beta = teamspace(&fx, "beta").1.id;
    commit_request(&fx, teamspace_request(&beta, Some(&boss)));
    assert_eq!(teamspace(&fx, "beta").1.default_manager, Some(boss.clone()));

    let row = commit(&fx, "seat retire boss");
    assert_eq!(teamspace(&fx, "beta").1.default_manager, Some(nm.clone()));
    assert_eq!(
        recorded(&action_of(&fx, &row)),
        vec![super::managers::reparent::Rewrite {
            holder: beta.to_any(),
            field: "default_manager".into(),
            old: boss,
            new: Some(nm),
        }]
    );
}

#[test]
fn teamspace_retire_keeps_own_default_rewrite() {
    use super::managers::reparent::testing::{recorded, teamspace_request};
    let fx = fx();
    alpha(&fx);
    commit(&fx, "teamspace create beta");
    dormant_seats(&fx, "alpha", &["nm"]);
    dormant_seats(&fx, "beta", &["r"]);
    set_nm(&fx, "nm");
    let (nm, r) = (seat_id(&fx, "nm"), seat_id(&fx, "r"));
    let beta = teamspace(&fx, "beta").1.id;
    commit_request(&fx, teamspace_request(&beta, Some(&r)));
    assert_eq!(teamspace(&fx, "beta").1.default_manager, Some(r.clone()));

    let row = commit(&fx, "teamspace retire beta");
    let stored = teamspace(&fx, "beta").1;
    assert_eq!(stored.lifecycle, Lifecycle::Retired);
    assert_eq!(
        stored.default_manager,
        Some(nm.clone()),
        "the archived record keeps the reparented default"
    );
    let act = action_of(&fx, &row);
    assert_eq!(
        recorded(&act),
        vec![super::managers::reparent::Rewrite {
            holder: beta.to_any(),
            field: "default_manager".into(),
            old: r,
            new: Some(nm),
        }]
    );
}

/// Set (or clear) graph.toml's node manager through the test-only bookkeeping mutation.
fn set_role(fx: &Fx, seat: Option<&SeatId>) {
    let op = fx.w.admit(super::managers::testing::request(seat)).unwrap();
    fx.w.drain().unwrap();
    assert_eq!(
        fx.w.journal().get(&op).unwrap().unwrap().state,
        OpState::Committed
    );
}

#[test]
fn reparent_skips_seats_retired_in_same_mutation() {
    use super::managers::reparent::testing::recorded;
    let fx = fx();
    alpha(&fx);
    commit(&fx, "teamspace create beta");
    dormant_seats(&fx, "beta", &["nm", "r"]);
    dormant_seats(&fx, "alpha", &["mid", "boss"]);
    set_nm(&fx, "nm");
    point(&fx, "mid", Some("nm"));
    point(&fx, "boss", Some("mid"));
    point(&fx, "r", Some("boss"));
    let nm = seat_id(&fx, "nm");

    let row = commit(&fx, "teamspace retire alpha");
    // r ends at the nearest manager outside the teamspace, in one row whose old is its original pointer.
    assert_eq!(manager_of(&fx, "r"), Some(nm.clone()));
    let rewrites = recorded(&action_of(&fx, &row));
    let r = seat_id(&fx, "r").to_any();
    assert_eq!(
        rewrites,
        vec![super::managers::reparent::Rewrite {
            holder: r,
            field: "manager".into(),
            old: seat_id(&fx, "boss"),
            new: Some(nm),
        }]
    );
}

/// x -> a -> b -> nm with a listed before b in the retiring teamspace: one row for x, equal to the preview.
#[test]
fn reparent_two_hop_teamspace_retire_records_one_row() {
    use super::managers::reparent::{Rewrite, testing::recorded};
    let fx = fx();
    alpha(&fx);
    commit(&fx, "teamspace create beta");
    dormant_seats(&fx, "beta", &["nm", "x"]);
    dormant_seats(&fx, "alpha", &["a", "b"]);
    set_nm(&fx, "nm");
    point(&fx, "b", Some("nm"));
    point(&fx, "a", Some("b"));
    point(&fx, "x", Some("a"));

    let sp = plan(&fx, "teamspace retire alpha");
    assert_eq!(
        pointer_effects(&sp),
        vec![seat_pointer(&fx, "x", "a", "nm")]
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(manager_of(&fx, "x"), Some(seat_id(&fx, "nm")));
    assert_eq!(
        recorded(&action_of(&fx, &row)),
        vec![Rewrite {
            holder: seat_id(&fx, "x").to_any(),
            field: "manager".into(),
            old: seat_id(&fx, "a"),
            new: Some(seat_id(&fx, "nm")),
        }]
    );
}

/// A and B retire together (teamspace retire), B.manager = A, A's own chain dangling. B is a co-retiring seat, so
/// A has no live holder and A's chain is never walked (spec 4.11), whichever of the two the apply retires first.
/// `a_first` picks the seat slugs so `layout::list_seats` (slug order) retires A first or B first.
fn co_retiring_report_of_dangling_seat(a_first: bool) {
    use super::managers::reparent::testing::{recorded, seat_request};
    let (a_name, b_name) = if a_first {
        ("a-boss", "b-report")
    } else {
        ("b-boss", "a-report")
    };
    let fx = fx();
    alpha(&fx);
    commit(&fx, "teamspace create beta");
    dormant_seats(&fx, "beta", &["nm"]);
    dormant_seats(&fx, "alpha", &[a_name, b_name]);
    set_nm(&fx, "nm");
    let (a, b) = (seat_id(&fx, a_name), seat_id(&fx, b_name));
    commit_request(&fx, seat_request(&a, Some(&SeatId::new())));
    commit_request(&fx, seat_request(&b, Some(&a)));

    let sp = plan(&fx, "teamspace retire alpha");
    assert!(
        pointer_effects(&sp).is_empty(),
        "{:?}",
        pointer_effects(&sp)
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert!(recorded(&action_of(&fx, &row)).is_empty());
    // Same final pointers as the (empty) preview: B's archived record still names A.
    assert_eq!(manager_of(&fx, b_name), Some(a));
}

#[test]
fn co_retiring_report_of_dangling_seat_a_retired_first() {
    co_retiring_report_of_dangling_seat(true);
}

#[test]
fn co_retiring_report_of_dangling_seat_b_retired_first() {
    co_retiring_report_of_dangling_seat(false);
}

/// Active teamspace `alpha` with one active seat per name, node manager unset.
fn active_seats(fx: &Fx, names: &[&str]) {
    commit(fx, "teamspace create alpha --active");
    for n in names {
        commit(
            fx,
            &format!("seat create {n} --teamspace alpha --active --harness shell"),
        );
    }
    set_node_manager(fx, None);
}

fn effect_kinds_for(sp: &StoredPlan, kind: &str) -> Vec<AnyId> {
    sp.plan
        .effects
        .iter()
        .filter(|e| e.kind == kind)
        .map(|e| e.object.clone())
        .collect()
}

fn no_cycles(fx: &Fx) {
    for (_, s) in layout::all_seats(&view(fx)).unwrap() {
        crate::model::manager::manager_chain(&view(fx), &s.id)
            .unwrap_or_else(|e| panic!("chain of {}: {e}", s.name));
    }
    assert_eq!(
        crate::model::manager::would_create_cycle(
            &view(fx),
            &[],
            &layout::all_seats(&view(fx))
                .unwrap()
                .into_iter()
                .map(|(_, s)| s.id)
                .collect::<Vec<_>>()
        )
        .unwrap(),
        None
    );
}

#[test]
fn node_manager_set_assigns_on_unset_graph() {
    let fx = fx();
    active_seats(&fx, &["a"]);
    let a = seat_id(&fx, "a");
    let sp = plan(&fx, "node-manager set a");
    assert_eq!(kinds_of(&sp), vec!["graph.node_manager_seat"]);
    assert_eq!(
        sp.plan.effects[0].detail["to"],
        json!(a),
        "{:?}",
        sp.plan.effects
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(node_manager(&fx), Some(a));
    assert!(row.action.is_none(), "the op writes no action");
}

#[test]
fn node_manager_set_moves_role() {
    let fx = fx();
    active_seats(&fx, &["old", "new", "r1", "r2", "bystander"]);
    commit(&fx, "teamspace create beta --active");
    let (old, new) = (seat_id(&fx, "old"), seat_id(&fx, "new"));
    let (r1, r2) = (seat_id(&fx, "r1"), seat_id(&fx, "r2"));
    set_node_manager(&fx, Some(&old));
    set_manager(&fx, &r1, &old);
    set_manager(&fx, &r2, &old);
    let beta = teamspace(&fx, "beta").1.id;
    commit_request(
        &fx,
        ChangeRequest {
            kind: RequestKind::Bookkeeping,
            args: json!({ "sub": "test_pointers", "teamspace": beta, "default_manager": old }),
            relied_on: vec![],
            requester: Requester::default(),
            supersedes: None,
            confirmed: None,
        },
    );

    let sp = plan(&fx, "node-manager set new");
    assert_eq!(count(&sp, "graph.node_manager_seat"), 1);
    let mut seats = effect_kinds_for(&sp, "seat.manager");
    seats.sort();
    let mut want = vec![r1.to_any(), r2.to_any(), old.to_any()];
    want.sort();
    assert_eq!(
        seats, want,
        "reports and the old node manager, not bystander"
    );
    assert_eq!(
        effect_kinds_for(&sp, "teamspace.default_manager"),
        vec![beta.to_any()]
    );
    assert_eq!(sp.plan.effects.len(), 5, "{:?}", sp.plan.effects);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);

    assert_eq!(node_manager(&fx), Some(new.clone()));
    for n in ["r1", "r2", "old"] {
        assert_eq!(manager_of(&fx, n), Some(new.clone()), "{n}");
    }
    assert_eq!(manager_of(&fx, "new"), None);
    assert_eq!(manager_of(&fx, "bystander"), None);
    assert_eq!(teamspace(&fx, "beta").1.default_manager, Some(new.clone()));
    for n in ["old", "new", "r1", "r2", "bystander"] {
        let chain = crate::model::manager::manager_chain(&view(&fx), &seat_id(&fx, n)).unwrap();
        if n != "new" {
            assert_eq!(chain.last(), Some(&new), "{n}: {chain:?}");
        }
    }
    no_cycles(&fx);
}

#[test]
fn node_manager_set_from_descendant_has_no_cycle() {
    let fx = fx();
    active_seats(&fx, &["old", "mid", "new"]);
    let (old, mid, new) = (
        seat_id(&fx, "old"),
        seat_id(&fx, "mid"),
        seat_id(&fx, "new"),
    );
    set_node_manager(&fx, Some(&old));
    set_manager(&fx, &new, &mid);
    set_manager(&fx, &mid, &old);
    commit(&fx, "node-manager set new");
    assert_eq!(node_manager(&fx), Some(new.clone()));
    assert_eq!(
        manager_of(&fx, "new"),
        None,
        "the node manager's own manager is cleared"
    );
    assert_eq!(manager_of(&fx, "mid"), Some(new.clone()));
    assert_eq!(manager_of(&fx, "old"), Some(new));
    no_cycles(&fx);
}

#[test]
fn node_manager_set_dangling_behaves_as_assign() {
    let fx = fx();
    active_seats(&fx, &["a", "r"]);
    let (a, r) = (seat_id(&fx, "a"), seat_id(&fx, "r"));
    let ghost = SeatId::new();
    set_node_manager(&fx, Some(&ghost));
    set_manager(&fx, &r, &ghost);
    let sp = plan(&fx, "node-manager set a");
    assert_eq!(effect_kinds_for(&sp, "seat.manager"), vec![r.to_any()]);
    assert!(
        !sp.plan.effects.iter().any(|e| e.object == ghost.to_any()),
        "no effect on the ghost record"
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(node_manager(&fx), Some(a.clone()));
    assert_eq!(manager_of(&fx, "r"), Some(a));
}

#[test]
fn node_manager_set_rejects_missing_retired_unchanged() {
    let fx = fx();
    active_seats(&fx, &["a", "b", "gone"]);
    commit(&fx, "seat retire gone");
    let a = seat_id(&fx, "a");
    set_node_manager(&fx, Some(&a));
    let err = |change: &str| {
        create_plan(&fx.deps, &CallerInfo::default(), words(change))
            .expect_err(change)
            .message
    };
    err("node-manager set nobody");
    assert!(err("node-manager set gone").contains("retired"));
    assert!(err("node-manager set a").contains("already the node manager"));
    assert_eq!(node_manager(&fx), Some(a));
}

#[test]
fn node_manager_set_activates_dormant_target() {
    let fx = fx();
    commit(&fx, "teamspace create alpha");
    commit(&fx, "seat create d --teamspace alpha --harness shell");
    set_node_manager(&fx, None);
    let d = seat_id(&fx, "d");
    assert_eq!(seat(&fx, "d", None).1.lifecycle, Lifecycle::Dormant);
    let sp = plan(&fx, "node-manager set d");
    for k in [
        "seat.activate",
        "clone.add",
        "runtime.open_tab",
        "teamspace.activate",
        "graph.node_manager_seat",
    ] {
        assert_eq!(count(&sp, k), 1, "{k}: {:?}", kinds_of(&sp));
    }
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(seat(&fx, "d", None).1.lifecycle, Lifecycle::Active);
    assert_eq!(teamspace(&fx, "alpha").1.lifecycle, Lifecycle::Active);
    assert_eq!(clones_of(&fx, &d).len(), 1);
    assert_eq!(node_manager(&fx), Some(d));
}

#[test]
fn node_manager_set_stale_graph_is_rejected() {
    let fx = fx();
    active_seats(&fx, &["a", "b"]);
    let b = seat_id(&fx, "b");
    let sp = plan(&fx, "node-manager set a");
    set_node_manager(&fx, Some(&b));
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Rejected);
    assert_eq!(row.rejection.unwrap().reason, "stale_plan");
    assert_eq!(node_manager(&fx), Some(b));
}

#[test]
fn first_seat_create_assigns_node_manager() {
    let fx = fx_fresh();
    alpha(&fx);
    let sp = plan(
        &fx,
        "seat create one --teamspace alpha --active --harness shell",
    );
    let eff: Vec<_> = sp
        .plan
        .effects
        .iter()
        .filter(|e| e.kind == "graph.node_manager_seat")
        .collect();
    assert_eq!(eff.len(), 1, "{:?}", kinds_of(&sp));
    let seat_id: SeatId = sp
        .plan
        .effects
        .iter()
        .find(|e| e.kind == "seat.create")
        .unwrap()
        .object
        .clone()
        .try_into()
        .unwrap();
    assert_eq!(eff[0].detail["from"], json!(null));
    assert_eq!(eff[0].detail["to"], json!(seat_id));
    assert!(eff[0].detail["graph_sha"].is_string());
    let graph = layout::graph_id(&view(&fx)).unwrap().to_any();
    assert!(
        sp.plan
            .relied_on
            .iter()
            .any(|r| r.object == graph
                && matches!(r.version, crate::model::change::Version::Blob(_))),
        "{:?}",
        sp.plan.relied_on
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(node_manager(&fx), Some(seat_id));
}

#[test]
fn first_dormant_seat_is_created_active() {
    let fx = fx_fresh();
    alpha(&fx);
    let sp = plan(&fx, "seat create one --teamspace alpha");
    let seat_create = sp
        .plan
        .effects
        .iter()
        .find(|e| e.kind == "seat.create")
        .unwrap();
    assert_eq!(seat_create.detail["lifecycle"], json!("active"));
    assert_eq!(count(&sp, "clone.add"), 1);
    assert_eq!(count(&sp, "teamspace.activate"), 1);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let (_, s) = seat(&fx, "one", None);
    assert_eq!(s.lifecycle, Lifecycle::Active);
    assert_eq!(teamspace(&fx, "alpha").1.lifecycle, Lifecycle::Active);
    assert_eq!(clones_of(&fx, &s.id).len(), 1);
    assert_eq!(node_manager(&fx), Some(s.id));
}

#[test]
fn no_auto_assign_when_live_seats_exist() {
    let fx = fx_fresh();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    set_role(&fx, None);
    let sp = plan(&fx, "seat create two --teamspace alpha");
    assert_eq!(count(&sp, "graph.node_manager_seat"), 0);
    assert_eq!(
        sp.plan
            .effects
            .iter()
            .find(|e| e.kind == "seat.create")
            .unwrap()
            .detail["lifecycle"],
        json!("dormant")
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(node_manager(&fx), None);
    assert_eq!(seat(&fx, "two", None).1.lifecycle, Lifecycle::Dormant);
}

#[test]
fn first_seat_assigns_again_when_every_seat_is_retired() {
    let fx = fx_fresh();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    set_role(&fx, None);
    commit(&fx, "seat retire one");
    let sp = plan(&fx, "seat create two --teamspace alpha");
    assert_eq!(count(&sp, "graph.node_manager_seat"), 1);
}

#[test]
fn no_auto_assign_when_set_but_dangling() {
    let fx = fx_fresh();
    alpha(&fx);
    let ghost = SeatId::new();
    set_role(&fx, Some(&ghost));
    let sp = plan(&fx, "seat create one --teamspace alpha");
    assert_eq!(count(&sp, "graph.node_manager_seat"), 0);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(node_manager(&fx), Some(ghost));
}

#[test]
fn stale_graph_toml_rejects_first_seat_plan() {
    let fx = fx_fresh();
    alpha(&fx);
    let sp = plan(&fx, "seat create one --teamspace alpha");
    set_role(&fx, Some(&SeatId::new()));
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Rejected);
    assert_eq!(row.rejection.unwrap().reason, "stale_plan");
}

#[test]
fn seat_resurrect_first_seat_assigns() {
    let fx = fx_fresh();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    set_role(&fx, None);
    commit(&fx, "seat retire one");
    let sp = plan(&fx, "seat resurrect one");
    let (_, retired) = seat(&fx, "one", Some(Lifecycle::Retired));
    let eff: Vec<_> = sp
        .plan
        .effects
        .iter()
        .filter(|e| e.kind == "graph.node_manager_seat")
        .collect();
    assert_eq!(eff.len(), 1, "{:?}", kinds_of(&sp));
    assert_eq!(eff[0].detail["to"], json!(retired.id));
    let resurrect = sp
        .plan
        .effects
        .iter()
        .find(|e| e.kind == "seat.resurrect")
        .unwrap();
    assert_eq!(resurrect.detail["to"], json!("active"));
    assert_eq!(count(&sp, "runtime.open_tab"), 1);
    let graph = layout::graph_id(&view(&fx)).unwrap().to_any();
    assert!(
        sp.plan
            .relied_on
            .iter()
            .any(|r| r.object == graph
                && matches!(r.version, crate::model::change::Version::Blob(_)))
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let (_, back) = seat(&fx, "one", None);
    assert_eq!(back.lifecycle, Lifecycle::Active);
    assert_eq!(teamspace(&fx, "alpha").1.lifecycle, Lifecycle::Active);
    assert_eq!(node_manager(&fx), Some(back.id.clone()));
    assert!(
        clones_of(&fx, &back.id)
            .iter()
            .any(|(_, c)| c.lifecycle == CloneLifecycle::Active)
    );
}

#[test]
fn seat_resurrect_no_auto_assign_when_live_seats_exist() {
    let fx = fx_fresh();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    commit(&fx, "seat create two --teamspace alpha");
    set_role(&fx, None);
    commit(&fx, "seat retire two");
    let sp = plan(&fx, "seat resurrect two");
    assert_eq!(count(&sp, "graph.node_manager_seat"), 0);
    assert_eq!(
        sp.plan
            .effects
            .iter()
            .find(|e| e.kind == "seat.resurrect")
            .unwrap()
            .detail["to"],
        json!("dormant")
    );
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    assert_eq!(node_manager(&fx), None);
    assert_eq!(seat(&fx, "two", None).1.lifecycle, Lifecycle::Dormant);
}

#[test]
fn teamspace_resurrect_first_seat_assigns() {
    let fx = fx_fresh();
    alpha(&fx);
    commit(&fx, "seat create one --teamspace alpha");
    commit(&fx, "seat create two --teamspace alpha");
    set_role(&fx, None);
    commit(&fx, "teamspace retire alpha");
    let sp = plan(&fx, "teamspace resurrect alpha");
    let seats: Vec<_> = sp
        .plan
        .effects
        .iter()
        .filter(|e| e.kind == "seat.resurrect")
        .collect();
    assert_eq!(seats.len(), 2, "{:?}", kinds_of(&sp));
    let eff: Vec<_> = sp
        .plan
        .effects
        .iter()
        .filter(|e| e.kind == "graph.node_manager_seat")
        .collect();
    assert_eq!(eff.len(), 1);
    // Only the first listed seat is assigned and Active; the other stays dormant.
    assert_eq!(eff[0].detail["to"], json!(seats[0].object));
    assert_eq!(seats[0].detail["to"], json!("active"));
    assert_eq!(seats[1].detail["to"], json!("dormant"));
    assert_eq!(count(&sp, "runtime.open_tab"), 1);
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    let first: SeatId = seats[0].object.clone().try_into().unwrap();
    assert_eq!(node_manager(&fx), Some(first.clone()));
    let all = layout::all_seats(&view(&fx)).unwrap();
    let live = |id: &SeatId| all.iter().find(|(_, s)| &s.id == id).unwrap().1.lifecycle;
    assert_eq!(live(&first), Lifecycle::Active);
    let second: SeatId = seats[1].object.clone().try_into().unwrap();
    assert_eq!(live(&second), Lifecycle::Dormant);
    assert_eq!(teamspace(&fx, "alpha").1.lifecycle, Lifecycle::Active);
    assert!(
        clones_of(&fx, &first)
            .iter()
            .any(|(_, c)| c.lifecycle == CloneLifecycle::Active)
    );
}

fn point_manager_of(fx: &Fx, seat_name: &str, manager: &str) {
    set_pointers(
        fx,
        json!({ "seat_manager": [seat_id(fx, seat_name), seat_id(fx, manager)] }),
    );
}

fn default_of(fx: &Fx, ts: &str, seat_name: &str) {
    set_pointers(
        fx,
        json!({ "default_manager": [teamspace(fx, ts).1.id, seat_id(fx, seat_name)] }),
    );
}

fn refusal(fx: &Fx, change: &str) -> String {
    match create_plan(&fx.deps, &CallerInfo::default(), words(change)) {
        Ok(v) => panic!("{change} should be refused, got {v}"),
        Err(e) => e.message,
    }
}

#[test]
fn cycle_guard_seat_create_into_cyclic_default() {
    let fx = fx();
    commit(&fx, "teamspace create beta");
    commit(&fx, "seat create a --teamspace beta");
    commit(&fx, "seat create b --teamspace beta");
    default_of(&fx, "beta", "a");
    point_manager_of(&fx, "a", "b");
    point_manager_of(&fx, "b", "a");

    let msg = refusal(&fx, "seat create s --teamspace beta");
    assert!(msg.contains("would make a manager cycle"), "{msg}");
    assert!(msg.contains("a (st_") && msg.contains("b (st_"), "{msg}");
    assert!(!msg.contains("s (st_"), "s is not on the loop: {msg}");
}

#[test]
fn cycle_guard_default_change_closes_loop() {
    let fx = fx();
    commit(&fx, "teamspace create beta");
    commit(&fx, "seat create x --teamspace beta");
    commit(&fx, "seat create a --teamspace beta");
    point_manager_of(&fx, "a", "x");
    let (x, a) = (seat_id(&fx, "x"), seat_id(&fx, "a"));
    let ts = teamspace(&fx, "beta").1.id;

    let err = super::managers::cycle_guard::refuse_cyclic_chains(
        &view(&fx),
        &[super::managers::default_manager_effect(&ts, None, Some(&a))],
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains(&format!("x ({x}) -> a ({a})")),
        "walk order names both: {msg}"
    );

    // The same default pointing somewhere harmless is fine.
    super::managers::cycle_guard::refuse_cyclic_chains(
        &view(&fx),
        &[super::managers::default_manager_effect(&ts, None, Some(&x))],
    )
    .unwrap();
}

#[test]
fn cycle_guard_resurrection_closes_loop() {
    let fx = fx();
    commit(&fx, "teamspace create beta");
    commit(&fx, "seat create s --teamspace beta");
    commit(&fx, "seat create x --teamspace beta");
    commit(&fx, "seat retire s");
    // Stale pointer to the retired seat (retired seats are transparent), then a default that leads back.
    point_manager_of(&fx, "x", "s");
    default_of(&fx, "beta", "x");

    let msg = refusal(&fx, "seat resurrect s");
    assert!(msg.contains("would make a manager cycle"), "{msg}");
    assert!(msg.contains("s (st_") && msg.contains("x (st_"), "{msg}");
}

/// A.manager = R (A in u, R in t); A and R retired, A resurrected: the chain A -> (retired R) -> t's default.
fn retired_seat_default_world(fx: &Fx) {
    commit(fx, "teamspace create u");
    commit(fx, "teamspace create t");
    commit(fx, "seat create a --teamspace u");
    commit(fx, "seat create r --teamspace t");
    commit(fx, "manager set a r");
    commit(fx, "seat retire a");
    commit(fx, "seat retire r");
    commit(fx, "seat resurrect a");
}

#[test]
fn manager_set_default_refuses_cycle_through_retired_seat() {
    let fx = fx();
    retired_seat_default_world(&fx);
    let err = plan_err(&fx, "manager set t a");
    assert!(err.contains("manager cycle"), "{err}");
    assert_eq!(teamspace(&fx, "t").1.default_manager, None);
}

#[test]
fn cycle_guard_default_through_retired_seat() {
    let fx = fx();
    retired_seat_default_world(&fx);
    let a = seat_id(&fx, "a");
    let t = teamspace(&fx, "t").1.id;
    let err = super::managers::cycle_guard::refuse_cyclic_chains(
        &view(&fx),
        &[super::managers::default_manager_effect(&t, None, Some(&a))],
    )
    .unwrap_err()
    .to_string();
    assert!(err.contains("would make a manager cycle"), "{err}");
}

#[test]
fn cycle_guard_ignores_plans_without_pointer_impact() {
    let fx = fx();
    commit(&fx, "teamspace create beta");
    commit(&fx, "seat create a --teamspace beta");
    commit(&fx, "seat create b --teamspace beta");
    point_manager_of(&fx, "a", "b");
    point_manager_of(&fx, "b", "a");

    // An existing out-of-band cycle elsewhere does not block plans that touch no pointer.
    plan(&fx, "seat rename a c");
    plan(&fx, "teamspace create gamma");
}

// ---------------------------------------------------------------------------------------------
// reparent previews in the retire-effect builders (hg-k4l.27)
// ---------------------------------------------------------------------------------------------

/// `(kind, holder, from, to)` of every manager-pointer effect in the plan, in plan order.
fn pointer_effects(sp: &StoredPlan) -> Vec<(String, AnyId, Option<SeatId>, Option<SeatId>)> {
    let id = |v: &serde_json::Value| v.as_str().map(|s| s.parse::<SeatId>().unwrap());
    sp.plan
        .effects
        .iter()
        .filter(|e| e.kind == "seat.manager" || e.kind == "teamspace.default_manager")
        .map(|e| {
            (
                e.kind.clone(),
                e.object.clone(),
                id(&e.detail["from"]),
                id(&e.detail["to"]),
            )
        })
        .collect()
}

fn seat_pointer(
    fx: &Fx,
    holder: &str,
    from: &str,
    to: &str,
) -> (String, AnyId, Option<SeatId>, Option<SeatId>) {
    (
        "seat.manager".into(),
        seat_id(fx, holder).to_any(),
        Some(seat_id(fx, from)),
        Some(seat_id(fx, to)),
    )
}

/// nm <- boss <- {r1, r2}; boss is in alpha.
fn boss_fx() -> Fx {
    let fx = fx();
    alpha(&fx);
    dormant_seats(&fx, "alpha", &["nm", "boss", "r1", "r2"]);
    set_nm(&fx, "nm");
    point(&fx, "boss", Some("nm"));
    point(&fx, "r1", Some("boss"));
    point(&fx, "r2", Some("boss"));
    fx
}

fn sorted(
    mut v: Vec<(String, AnyId, Option<SeatId>, Option<SeatId>)>,
) -> Vec<(String, AnyId, Option<SeatId>, Option<SeatId>)> {
    v.sort_by(|a, b| a.1.cmp(&b.1));
    v
}

#[test]
fn reparent_preview_single_retire() {
    let fx = boss_fx();
    let sp = plan(&fx, "seat retire boss");
    let want = sorted(vec![
        seat_pointer(&fx, "r1", "boss", "nm"),
        seat_pointer(&fx, "r2", "boss", "nm"),
    ]);
    assert_eq!(sorted(pointer_effects(&sp)), want);
    // After the existing retire effects, not before.
    assert_eq!(sp.plan.effects[0].kind, "seat.retire");
}

#[test]
fn reparent_preview_teamspace_default() {
    use super::managers::reparent::testing::teamspace_request;
    let fx = boss_fx();
    commit(&fx, "teamspace create beta");
    let beta = teamspace(&fx, "beta").1.id;
    commit_request(&fx, teamspace_request(&beta, Some(&seat_id(&fx, "boss"))));
    let sp = plan(&fx, "seat retire boss");
    let got = pointer_effects(&sp);
    let beta_row = (
        "teamspace.default_manager".to_string(),
        beta.to_any(),
        Some(seat_id(&fx, "boss")),
        Some(seat_id(&fx, "nm")),
    );
    assert!(got.contains(&beta_row), "{got:?}");
    assert_eq!(got.len(), 3, "{got:?}");
}

#[test]
fn reparent_preview_last_clone_retire() {
    let fx = fx();
    alpha(&fx);
    dormant_seats(&fx, "alpha", &["nm", "r1", "r2"]);
    commit(
        &fx,
        "seat create boss --teamspace alpha --active --harness shell",
    );
    set_nm(&fx, "nm");
    point(&fx, "boss", Some("nm"));
    point(&fx, "r1", Some("boss"));
    point(&fx, "r2", Some("boss"));
    let only = clones_of(&fx, &seat_id(&fx, "boss")).remove(0).1;
    let sp = plan(&fx, &format!("clone retire {}", only.id));
    let want = sorted(vec![
        seat_pointer(&fx, "r1", "boss", "nm"),
        seat_pointer(&fx, "r2", "boss", "nm"),
    ]);
    assert_eq!(sorted(pointer_effects(&sp)), want);
}

#[test]
fn reparent_preview_not_last_clone_has_none() {
    let fx = fx();
    alpha(&fx);
    dormant_seats(&fx, "alpha", &["nm", "r1"]);
    commit(
        &fx,
        "seat create boss --teamspace alpha --active --harness shell",
    );
    set_nm(&fx, "nm");
    point(&fx, "boss", Some("nm"));
    point(&fx, "r1", Some("boss"));
    let boss = seat_id(&fx, "boss");
    commit(&fx, "clone add boss --name second");
    let first = clones_of(&fx, &boss).remove(0).1;
    let sp = plan(&fx, &format!("clone retire {}", first.id));
    assert_eq!(pointer_effects(&sp), vec![]);
}

#[test]
fn reparent_preview_teamspace_retire() {
    let fx = fx();
    alpha(&fx);
    commit(&fx, "teamspace create beta");
    dormant_seats(&fx, "beta", &["nm", "r"]);
    dormant_seats(&fx, "alpha", &["mid", "boss"]);
    set_nm(&fx, "nm");
    point(&fx, "mid", Some("nm"));
    point(&fx, "boss", Some("mid"));
    point(&fx, "r", Some("boss"));
    let sp = plan(&fx, "teamspace retire alpha");
    // mid and boss retire together: r skips both, and neither retiring seat gets a preview.
    assert_eq!(
        pointer_effects(&sp),
        vec![seat_pointer(&fx, "r", "boss", "nm")]
    );
}

#[test]
fn reparent_preview_matches_apply() {
    use super::managers::reparent::testing::teamspace_request;
    let fx = boss_fx();
    dormant_seats(&fx, "alpha", &["bystander"]);
    point(&fx, "bystander", Some("nm"));
    commit(&fx, "teamspace create beta");
    let beta = teamspace(&fx, "beta").1.id;
    commit_request(&fx, teamspace_request(&beta, Some(&seat_id(&fx, "boss"))));
    let sp = plan(&fx, "seat retire boss");
    let preview = pointer_effects(&sp);
    assert_eq!(preview.len(), 3, "{preview:?}");
    let before: Vec<(String, Option<SeatId>)> = ["nm", "bystander"]
        .iter()
        .map(|n| (n.to_string(), manager_of(&fx, n)))
        .collect();
    let row = apply_plan(&fx, &sp);
    assert_eq!(row.state, OpState::Committed, "{:?}", row.rejection);
    for (kind, holder, _, to) in &preview {
        let now = if kind == "seat.manager" {
            let id: SeatId = holder.to_string().parse().unwrap();
            layout::all_seats(&view(&fx))
                .unwrap()
                .into_iter()
                .find(|(_, s)| s.id == id)
                .unwrap()
                .1
                .manager
        } else {
            teamspace(&fx, "beta").1.default_manager
        };
        assert_eq!(&now, to, "{kind} {holder}");
    }
    // Holders the preview did not list are unchanged.
    for (n, m) in before {
        assert_eq!(manager_of(&fx, &n), m, "{n}");
    }
}
