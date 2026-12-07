//! The composed daemon (hg-zmi.18): every component built by `compose_with` against FakeHerdr / FakeThreads /
//! ManualClock and a real temp instance, served over a real Unix socket. The subprocess group at the bottom runs
//! the real binary (feature `test-support`). Nothing here touches a live Herdr, live threads or the memory observer.
mod support;

use herdr_graph::config::InstancePaths;
use herdr_graph::daemon::DaemonCtx;
use herdr_graph::daemon::client::{Client, ClientError};
use herdr_graph::daemon::compose::{
    STARTUP_STEPS, Services, compose_with, mutation_registry, production_threads,
};
use herdr_graph::daemon::registry::{CallerInfo, Registry, Shutdown, shutdown_channel};
use herdr_graph::herdr::FakeHerdr;
use herdr_graph::herdr::fake::FakeCall;
use herdr_graph::journal::Journal;
use herdr_graph::model::change::ChangeRequest;
use herdr_graph::model::operation::OpState;
use herdr_graph::plan::commands::PlanDeps;
use herdr_graph::plan::store::PlanStore;
use herdr_graph::ports::clock::ManualClock;
use herdr_graph::ports::herdr::{AgentInfo, AgentSession, AgentStatus, HerdrApi};
use herdr_graph::ports::store::Store;
use herdr_graph::ports::threads::{SeatStatus, ThreadsSeatRef};
use herdr_graph::ports::writer::{Writer, WriterError};
use herdr_graph::store::GitStore;
use herdr_graph::store::init::init_instance;
use herdr_graph::store::instruction_source::{ScopeKind, resolve_scope};
use herdr_graph::store::layout;
use herdr_graph::store::tree::CommitView;
use herdr_graph::threads::discovery::DiscoveryInputs;
use herdr_graph::threads::{FakePaneSeatMap, FakeThreads, FakeThreadsSeatView};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(20);

async fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

fn ctx_for(root: &Path) -> DaemonCtx {
    DaemonCtx {
        paths: InstancePaths::new(root),
        herdr_socket: root.join("no-herdr.sock"),
        started_at: chrono::Utc::now(),
        claude_root: root.join("claude"),
    }
}

struct Fakes {
    herdr: Arc<FakeHerdr>,
    threads: Arc<FakeThreads>,
    panes: Arc<FakePaneSeatMap>,
    seat_view: Arc<FakeThreadsSeatView>,
    clock: Arc<ManualClock>,
}

fn fakes() -> (Fakes, Services) {
    let f = Fakes {
        herdr: FakeHerdr::new(),
        threads: Arc::new(FakeThreads::new()),
        panes: Arc::new(FakePaneSeatMap::new()),
        seat_view: Arc::new(FakeThreadsSeatView::new()),
        clock: Arc::new(ManualClock::new(chrono::Utc::now())),
    };
    let mut s = Services::new(
        f.herdr.clone(),
        f.threads.clone(),
        f.panes.clone(),
        f.clock.clone(),
    );
    s.seat_view = f.seat_view.clone();
    s.reminder_period = Duration::from_millis(40);
    (f, s)
}

/// A composed daemon serving on a temp socket, with its loops spawned.
struct Daemon {
    root: PathBuf,
    sock: PathBuf,
    registry: Arc<Registry>,
    fakes: Fakes,
    stop: Arc<tokio::sync::watch::Sender<bool>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Daemon {
    /// Compose against `root` (an initialised instance) without serving or spawning anything.
    async fn compose_only(root: &Path, services: Services) -> Registry {
        let mut reg = Registry::default();
        compose_with(&mut reg, &ctx_for(root), services)
            .await
            .expect("compose");
        reg
    }

    async fn start(root: &Path) -> Daemon {
        let (fakes, services) = fakes();
        Self::start_with(root, fakes, services).await
    }

    async fn start_with(root: &Path, fakes: Fakes, services: Services) -> Daemon {
        let mut reg = Self::compose_only(root, services).await;
        let (stop, shutdown): (_, Shutdown) = shutdown_channel();
        let tasks = reg.take_loops().into_iter().map(|(_, f)| {
            let fut = f(shutdown.clone());
            tokio::spawn(async move {
                let _ = fut.await;
            })
        });
        let tasks = tasks.collect();
        let sock = root.join("t.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        let registry = Arc::new(reg);
        let builtins = herdr_graph::daemon::server::Builtins {
            instance: root.to_path_buf(),
            herdr_socket: root.join("no-herdr.sock"),
            started_at: chrono::Utc::now(),
            shutdown_tx: stop.clone(),
        };
        let server = tokio::spawn(herdr_graph::daemon::server::serve(
            listener,
            registry.clone(),
            builtins,
            shutdown,
        ));
        let mut tasks: Vec<_> = tasks;
        tasks.push(server);
        Daemon {
            root: root.to_path_buf(),
            sock,
            registry,
            fakes,
            stop,
            tasks,
        }
    }

    async fn call(&self, kind: &str, args: Value) -> Result<Value, ClientError> {
        let (sock, kind) = (self.sock.clone(), kind.to_owned());
        tokio::task::spawn_blocking(move || {
            let mut c = Client::connect(&sock, Duration::from_secs(30))
                .map_err(|e| ClientError::Unavailable(e.to_string()))?;
            c.call(&kind, args)
        })
        .await
        .unwrap()
    }

    /// `plan.create` then `plan.apply` with the relay confirmation; returns the apply reply.
    async fn change(&self, words: &[&str], caller: Option<Value>) -> Value {
        let with_caller = |mut v: Value| {
            if let Some(c) = &caller {
                v["_caller"] = c.clone();
            }
            v
        };
        let plan = self
            .call("plan.create", with_caller(json!({ "words": words })))
            .await
            .unwrap_or_else(|e| panic!("plan {words:?}: {e}"));
        let apply = json!({ "plan": plan["plan_id"], "confirm": plan["hash"], "mode": "relay" });
        self.call("plan.apply", with_caller(apply))
            .await
            .unwrap_or_else(|e| panic!("apply {words:?}: {e}"))
    }

    async fn committed(&self, words: &[&str]) -> Value {
        let r = self.change(words, None).await;
        assert_eq!(r["state"], "committed", "{words:?}: {r}");
        r
    }

    fn store(&self) -> GitStore {
        GitStore::open(&self.root).unwrap()
    }

    fn with_view<T>(&self, f: impl FnOnce(&dyn herdr_graph::store::tree::TreeRead) -> T) -> T {
        let store = self.store();
        let at = store.head().unwrap();
        f(&CommitView { store: &store, at })
    }

    async fn stop(self) {
        let _ = self.stop.send(true);
        for t in self.tasks {
            let _ = tokio::time::timeout(Duration::from_secs(10), t).await;
        }
    }
}

fn new_instance() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("instance");
    init_instance(&root).unwrap();
    (dir, root)
}

// ---------------------------------------------------------------------------------------------
// in-process
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn composed_daemon_plan_apply_via_ipc_commits() {
    let (_dir, root) = new_instance();
    let d = Daemon::start(&root).await;

    let ts = d.committed(&["teamspace", "create", "t", "--active"]).await;
    assert!(ts["commit"].is_string(), "{ts}");
    let before = d.fakes.herdr.calls();
    assert!(before.len() <= 1, "{before:?}");

    d.committed(&[
        "seat",
        "create",
        "foreman",
        "--teamspace",
        "t",
        "--active",
        "--harness",
        "shell",
    ])
    .await;
    let herdr = d.fakes.herdr.clone();
    eventually("a CreateWorkspace and CreateTab from the loop step", || {
        let calls = herdr.calls();
        calls
            .iter()
            .any(|c| matches!(c, FakeCall::CreateWorkspace(_)))
            && calls.iter().any(|c| matches!(c, FakeCall::CreateTab(_)))
    })
    .await;
    let tabs = herdr
        .calls()
        .iter()
        .filter(|c| matches!(c, FakeCall::CreateTab(_)))
        .count();
    assert_eq!(tabs, 1, "one tab for one seat");

    // The op is in the journal as committed, and `ops.list` (a composed command) sees it.
    let ops = d.call("ops.list", json!({})).await.unwrap();
    assert!(
        ops["ops"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| o["state"] == "committed")
            .count()
            >= 2,
        "{ops}"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writer_resume_over_ipc_clears_halt() {
    let (_dir, root) = new_instance();
    let d = Daemon::start(&root).await;
    let journal = Journal::open(&InstancePaths::new(&root).journal).unwrap();
    journal
        .meta_set(
            herdr_graph::writer::WRITER_HALTED,
            "lock contention on main",
        )
        .unwrap();
    let status = d.call("status", json!({})).await.unwrap();
    assert_eq!(
        status["components"]["writer"]["writer_halted"],
        "lock contention on main"
    );

    let r = d.call("writer.resume", json!({})).await.unwrap();
    assert_eq!(r["was_halted"], true, "{r}");
    assert_eq!(r["reason"], "lock contention on main", "{r}");
    assert!(r["requeued"].as_array().unwrap().is_empty(), "{r}");
    let status = d.call("status", json!({})).await.unwrap();
    assert!(
        status["components"]["writer"]["writer_halted"].is_null(),
        "{status}"
    );
    assert_eq!(
        journal
            .meta_get(herdr_graph::writer::WRITER_HALTED)
            .unwrap(),
        None
    );

    d.committed(&["teamspace", "create", "after-resume"]).await;
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writer_resume_not_halted() {
    let (_dir, root) = new_instance();
    let d = Daemon::start(&root).await;
    let r = d.call("writer.resume", json!({})).await.unwrap();
    assert_eq!(r["was_halted"], false, "{r}");
    assert!(r["reason"].is_null(), "{r}");
    d.stop().await;
}

const ORG_KINDS: [&str; 23] = [
    "teamspace_create",
    "teamspace_rename",
    "teamspace_retire",
    "teamspace_resurrect",
    "seat_create",
    "seat_activate",
    "seat_deactivate",
    "seat_rename",
    "seat_retire",
    "seat_resurrect",
    "seat_override",
    "node_manager_set",
    "clone_add",
    "clone_retire",
    "participation_join",
    "participation_leave",
    "template_create",
    "template_edit",
    "template_copy",
    "application_apply",
    "application_retire",
    "instructions_edit",
    "undo",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_kind_and_command_registered() {
    let (_dir, root) = new_instance();
    let d = Daemon::start(&root).await;
    let have = d.registry.command_kinds();
    for want in [
        "plan.create",
        "plan.apply",
        "plan.show",
        "ops.list",
        "ops.get",
        "ops.cancel",
        "ops.reassign",
        "ops.check_instruction",
        "roster.live",
        "undo.list",
        "undo.apply",
        "seat.resolve",
        "request.list",
        "request.ack",
        "request.complete",
        "session.report",
        "who",
    ] {
        assert!(
            have.iter().any(|k| k == want),
            "command {want} not registered; have {have:?}"
        );
    }

    let (_kinds, muts) = mutation_registry(
        Arc::new(PlanStore::new(root.join(".graph-local/plans"))),
        Arc::new(Journal::open(&InstancePaths::new(&root).journal).unwrap()),
    );
    let keys = muts.keys();
    let mut want: Vec<String> = ORG_KINDS.iter().map(|s| s.to_string()).collect();
    want.extend(
        [
            "observed.cascade",
            "observed.rename",
            "observed.occupancy",
            "observed.move",
            "observed.availability",
            "bookkeeping.binding",
            "bookkeeping.runtime",
            "bookkeeping.channel",
            "bookkeeping.invitation",
            "bookkeeping.transcript",
            "bookkeeping.request_create",
            "bookkeeping.request_delivery",
            "bookkeeping.request_ack",
            "bookkeeping.request_complete",
            "bookkeeping.request_unresolved",
            "bookkeeping.reassign",
        ]
        .map(String::from),
    );
    for k in &want {
        assert!(
            keys.contains(k),
            "mutation {k} not registered; have {keys:?}"
        );
    }
    // `content write` was removed in H1: neither its daemon command nor its mutation is registered.
    assert!(
        !have.iter().any(|k| k == "content.write"),
        "content.write must not be registered; have {have:?}"
    );
    assert!(
        !keys.iter().any(|k| k.starts_with("content_write")),
        "content_write must not be registered; have {keys:?}"
    );
    // `clone rebind` was removed (hg-66u.15): no mutation is registered for it.
    assert!(
        !keys.iter().any(|k| k == "clone_rebind"),
        "clone_rebind must not be registered; have {keys:?}"
    );
    // The composed daemon's writer admits only registered kinds: its registry is this same function's output.
    d.stop().await;
}

/// A writer that only journals: admission leaves the op `applying`, as a crash mid-apply would.
struct JournalOnly(Arc<Journal>);

impl Writer for JournalOnly {
    fn admit(&self, request: ChangeRequest) -> Result<herdr_graph::model::OpId, WriterError> {
        let op = self
            .0
            .admit(&request, chrono::Utc::now())
            .map_err(|e| WriterError::Journal(e.to_string()))?;
        self.0
            .begin_applying(&op, chrono::Utc::now())
            .map_err(|e| WriterError::Journal(e.to_string()))?;
        Ok(op)
    }
    fn status(&self, op: &herdr_graph::model::OpId) -> Result<Option<OpState>, WriterError> {
        Ok(self
            .0
            .get(op)
            .map_err(|e| WriterError::Journal(e.to_string()))?
            .map(|r| r.state))
    }
}

fn startup_record(journal: &Journal) -> Vec<String> {
    (0..STARTUP_STEPS.len())
        .filter_map(|n| journal.meta_get(&format!("startup:{n}")).unwrap())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn startup_convergence_order() {
    let (_dir, root) = new_instance();
    let paths = InstancePaths::new(&root);
    std::fs::create_dir_all(&paths.local).unwrap();
    let journal = Arc::new(Journal::open(&paths.journal).unwrap());

    // Simulate a crash mid-apply: a confirmed plan whose op was admitted and left `applying`.
    let store: Arc<dyn Store> = Arc::new(GitStore::open(&root).unwrap());
    let plans = Arc::new(PlanStore::new(paths.plans.clone()));
    let (kinds, _) = mutation_registry(plans.clone(), journal.clone());
    let deps = PlanDeps {
        kinds,
        plans,
        store,
        journal: journal.clone(),
        writer: Arc::new(JournalOnly(journal.clone())),
        clock: Arc::new(ManualClock::new(chrono::Utc::now())),
        instance: root.clone(),
    };
    let caller = Default::default();
    let plan = herdr_graph::plan::commands::create_plan(
        &deps,
        &caller,
        vec!["teamspace".into(), "create".into(), "t".into()],
    )
    .unwrap();
    let op = herdr_graph::plan::commands::admit_apply(
        &deps,
        &caller,
        plan["plan_id"].as_str().unwrap(),
        plan["hash"].as_str(),
        "relay",
    )
    .unwrap();
    assert_eq!(journal.get(&op).unwrap().unwrap().state, OpState::Applying);
    drop(deps);

    // Stale record from an earlier boot must not survive into this one.
    journal.meta_set("startup:9", "stale").unwrap();
    journal.meta_set("startup:0", "stale").unwrap();

    let (f, services) = fakes();
    let mut reg = Daemon::compose_only(&root, services).await;

    // compose_with returned but no loop has been spawned: everything below was done by startup itself.
    assert_eq!(startup_record(&journal), STARTUP_STEPS.to_vec());
    assert_eq!(
        journal.meta_get("startup:9").unwrap(),
        None,
        "records of an earlier boot are cleared"
    );
    let row = journal.get(&op).unwrap().unwrap();
    assert_eq!(
        row.state,
        OpState::Committed,
        "recovery + drain commit the op before any loop exists"
    );
    let loops: Vec<String> = reg.take_loops().into_iter().map(|(n, _)| n).collect();
    for want in [
        "writer",
        "observer",
        "plan.reminders",
        "transcripts.session_ended",
        "transcripts.watcher",
        "transcripts.liveness",
        "threads.connection",
    ] {
        assert!(
            loops.iter().any(|n| n == want),
            "loop {want} missing from {loops:?}"
        );
    }
    drop(f);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recomposing_against_a_live_herdr_creates_nothing_twice() {
    // The daemon restarts while Herdr keeps running: the first pass finds everything it created before, in
    // the snapshot, and executes nothing again.
    let (_dir, root) = new_instance();
    let (fakes, services) = fakes();
    let (herdr, threads, clock) = (
        fakes.herdr.clone(),
        fakes.threads.clone(),
        fakes.clock.clone(),
    );
    let d = Daemon::start_with(&root, fakes, services).await;
    d.committed(&["teamspace", "create", "t", "--active"]).await;
    d.committed(&[
        "seat",
        "create",
        "foreman",
        "--teamspace",
        "t",
        "--active",
        "--harness",
        "shell",
    ])
    .await;
    eventually("the tab and its binding", || {
        herdr
            .calls()
            .iter()
            .any(|c| matches!(c, FakeCall::CreateTab(_)))
            && bound_pane(&d, "foreman").is_some()
    })
    .await;
    d.stop().await;

    herdr.clear_calls();
    let again = Services::new(
        herdr.clone(),
        threads,
        Arc::new(FakePaneSeatMap::new()),
        clock,
    );
    let _reg = Daemon::compose_only(&root, again).await;
    let creates = herdr
        .calls()
        .into_iter()
        .filter(|c| {
            matches!(
                c,
                FakeCall::CreateWorkspace(_) | FakeCall::CreateTab(_) | FakeCall::SplitPane(_)
            )
        })
        .count();
    assert_eq!(creates, 0, "{:?}", herdr.calls());
}

fn graph_seat(d: &Daemon, name: &str) -> herdr_graph::model::seat::SeatRecord {
    d.with_view(|v| {
        layout::all_seats(v)
            .unwrap()
            .into_iter()
            .map(|(_, s)| s)
            .find(|s| s.name == name)
    })
    .unwrap_or_else(|| panic!("no seat {name}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reminder_loop_fires_on_fake_clock() {
    let (_dir, root) = new_instance();
    let d = Daemon::start(&root).await;
    d.committed(&["teamspace", "create", "t", "--active"]).await;
    d.committed(&[
        "seat",
        "create",
        "foreman",
        "--teamspace",
        "t",
        "--active",
        "--harness",
        "shell",
    ])
    .await;
    eventually("the seat channel thread", || {
        graph_seat(&d, "foreman").channel.thread_id.is_some()
    })
    .await;
    let seat = graph_seat(&d, "foreman");
    let caller = serde_json::to_value(CallerInfo {
        graph_seat: Some(seat.id.to_string()),
        ..Default::default()
    })
    .unwrap();

    // Two plans against the same revision: the second one is stale once the first is applied, and is rejected.
    let plan = |new: &str| {
        let d = &d;
        let caller = caller.clone();
        let new = new.to_owned();
        async move {
            d.call(
                "plan.create",
                json!({ "words": ["seat", "rename", "foreman", new], "_caller": caller }),
            )
            .await
            .unwrap()
        }
    };
    let (a, b) = (plan("boss").await, plan("chief").await);
    let apply = |p: &Value| json!({ "plan": p["plan_id"], "confirm": p["hash"], "mode": "relay", "_caller": caller.clone() });
    assert_eq!(
        d.call("plan.apply", apply(&a)).await.unwrap()["state"],
        "committed"
    );
    let rejected = d.call("plan.apply", apply(&b)).await.unwrap();
    assert_eq!(rejected["state"], "rejected", "{rejected}");
    let op = rejected["op"].as_str().unwrap().to_owned();

    // The initial notice goes out at once; the +1 h reminder only after the fake clock moves.
    let thread = seat.channel.thread_id.clone().unwrap();
    let sent = |index: u32| {
        let want = format!("rem:{op}:{index}");
        let threads = d.fakes.threads.clone();
        let thread = thread.clone();
        move || {
            threads
                .notifications()
                .iter()
                .any(|n| n.thread.0 == thread && n.op_key.0 == want)
        }
    };
    eventually("the initial notice", sent(0)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!sent(1)(), "no reminder before an hour passed");
    d.fakes.clock.advance(chrono::Duration::hours(1));
    eventually("the +1 h reminder", sent(1)).await;
    assert!(!sent(2)(), "the +6 h reminder is not due");
    d.stop().await;
}

fn claude(session: AgentSession) -> Option<AgentInfo> {
    Some(AgentInfo {
        kind: "claude".into(),
        status: AgentStatus::Idle,
        session: Some(session),
    })
}

fn clone_of(d: &Daemon, seat: &str) -> herdr_graph::model::clone::CloneRecord {
    let id = graph_seat(d, seat).id;
    d.with_view(|v| {
        layout::all_clones(v)
            .unwrap()
            .into_iter()
            .map(|(_, c)| c)
            .find(|c| c.seat == id)
    })
    .unwrap_or_else(|| panic!("no clone of {seat}"))
}

fn bound_pane(d: &Daemon, seat: &str) -> Option<herdr_graph::model::HerdrPaneId> {
    clone_of(d, seat).runtime.bound.and_then(|b| b.pane_id)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn session_end_flows_to_transcripts() {
    let (dir, root) = new_instance();
    let d = Daemon::start(&root).await;
    d.committed(&["teamspace", "create", "alpha", "--active"])
        .await;
    d.committed(&[
        "seat",
        "create",
        "worker",
        "--teamspace",
        "alpha",
        "--active",
        "--harness",
        "claude",
    ])
    .await;
    d.committed(&[
        "seat",
        "create",
        "sum",
        "--teamspace",
        "alpha",
        "--active",
        "--harness",
        "claude",
        "--system-duty",
        "summarizer",
    ])
    .await;
    eventually("both panes bound", || {
        bound_pane(&d, "worker").is_some() && bound_pane(&d, "sum").is_some()
    })
    .await;
    eventually("channels", || {
        graph_seat(&d, "sum").channel.thread_id.is_some()
    })
    .await;
    let (worker_pane, sum_pane) = (
        bound_pane(&d, "worker").unwrap(),
        bound_pane(&d, "sum").unwrap(),
    );

    // The summarizer is staffed; the worker runs a session whose transcript is a real file.
    d.fakes
        .herdr
        .set_agent(&sum_pane, claude(AgentSession::Id("sum-session".into())));
    eventually("summarizer occupant", || {
        clone_of(&d, "sum").occupant.is_some()
    })
    .await;
    let transcript = dir.path().join("worker-session.jsonl");
    std::fs::write(&transcript, "{\"n\":1}\n{\"n\":2}\n").unwrap();
    d.fakes
        .herdr
        .set_agent(&worker_pane, claude(AgentSession::Path(transcript.clone())));
    eventually("worker occupant", || {
        clone_of(&d, "worker").occupant.is_some()
    })
    .await;

    // The agent exits: the observer commits the end, the hook reaches transcripts, a request is created and
    // delivered to the summarizer's channel (fallback Notify).
    d.fakes.herdr.set_agent(&worker_pane, None);
    let sum_thread = graph_seat(&d, "sum").channel.thread_id.clone().unwrap();
    let threads = d.fakes.threads.clone();
    eventually("a delivery notice naming the request", || {
        threads
            .notifications()
            .iter()
            .any(|n| n.thread.0 == sum_thread && n.body.contains("rq_"))
    })
    .await;
    let requests = d.with_view(|v| layout::list_requests(v).unwrap());
    assert_eq!(
        requests.len(),
        1,
        "exactly one request for the ended session"
    );
    d.stop().await;
}

// ---------------------------------------------------------------------------------------------
// undo from a pane leaves the caller's pane alone and reopens the clone's own (spec §6, §8)
// ---------------------------------------------------------------------------------------------

fn clones_of_seat(d: &Daemon, seat: &str) -> Vec<herdr_graph::model::clone::CloneRecord> {
    let id = graph_seat(d, seat).id;
    d.with_view(|v| {
        layout::all_clones(v)
            .unwrap()
            .into_iter()
            .map(|(_, c)| c)
            .filter(|c| c.seat == id)
            .collect()
    })
}

/// The newest undo candidate whose summary contains `what`.
async fn undo_act(d: &Daemon, what: &str) -> String {
    let list = d.call("undo.list", json!({})).await.unwrap();
    let c = list["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["summary"].as_str().is_some_and(|s| s.contains(what)));
    c.unwrap_or_else(|| panic!("no undo candidate containing {what:?}: {list}"))["act"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn herdr_creates(d: &Daemon) -> usize {
    d.fakes
        .herdr
        .calls()
        .iter()
        .filter(|c| {
            matches!(
                c,
                FakeCall::SplitPane(_) | FakeCall::CreateTab(_) | FakeCall::CreateWorkspace(_)
            )
        })
        .count()
}

/// plan.create `["undo", act]` from `caller_pane`, then `undo.apply` with the plan's hash.
async fn undo_from(d: &Daemon, act: &str, caller_pane: &herdr_graph::model::HerdrPaneId) -> Value {
    let caller = serde_json::to_value(CallerInfo {
        pane_id: Some(caller_pane.0.clone()),
        ..Default::default()
    })
    .unwrap();
    let plan = d
        .call(
            "plan.create",
            json!({ "words": ["undo", act], "_caller": caller }),
        )
        .await
        .unwrap();
    assert!(
        plan["plan"]["effects"]
            .as_array()
            .is_some_and(|e| e.iter().all(|e| e["kind"] != "undo.adopt_pane")),
        "the preview adopts nothing: {plan}"
    );
    let r = d.call("undo.apply", json!({ "plan": plan["plan_id"], "confirm": plan["hash"], "mode": "relay", "_caller": caller })).await.unwrap();
    assert_eq!(r["state"], "admitted", "{r}");
    let deadline = Instant::now() + WAIT;
    loop {
        let op = d.call("ops.get", json!({ "op": r["op"] })).await.unwrap();
        let state = op["state"]
            .as_str()
            .or(op["op"]["state"].as_str())
            .unwrap_or("")
            .to_owned();
        if !matches!(state.as_str(), "admitted" | "applying" | "") {
            assert_eq!(state, "committed", "{op}");
            return r;
        }
        assert!(Instant::now() < deadline, "the undo never finished: {op}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// plan.create `["undo", act]` then `undo.apply`, polled to `committed`.
async fn undo_plain(d: &Daemon, act: &str) {
    let plan = d
        .call("plan.create", json!({ "words": ["undo", act] }))
        .await
        .unwrap();
    let r = d
        .call(
            "undo.apply",
            json!({ "plan": plan["plan_id"], "confirm": plan["hash"], "mode": "relay" }),
        )
        .await
        .unwrap();
    assert_eq!(r["state"], "admitted", "{r}");
    let deadline = Instant::now() + WAIT;
    loop {
        let op = d.call("ops.get", json!({ "op": r["op"] })).await.unwrap();
        let state = op["state"]
            .as_str()
            .or(op["op"]["state"].as_str())
            .unwrap_or("")
            .to_owned();
        if !matches!(state.as_str(), "admitted" | "applying" | "") {
            assert_eq!(state, "committed", "{op}");
            return;
        }
        assert!(Instant::now() < deadline, "the undo never finished: {op}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The committed bytes of an instruction file, None when absent.
fn instruction_bytes(
    d: &Daemon,
    scope: InstructionScopeWord,
    target: Option<&str>,
    file: &str,
) -> Option<Vec<u8>> {
    use herdr_graph::store::instruction_source::{InstructionFile, InstructionTarget, path};
    d.with_view(|v| {
        let kind = match scope {
            InstructionScopeWord::Global => ScopeKind::Global,
            InstructionScopeWord::Teamspace => ScopeKind::Teamspace,
            InstructionScopeWord::Seat => ScopeKind::Seat,
        };
        let scope = resolve_scope(v, kind, target).unwrap();
        let file = InstructionFile::parse(kind, file).unwrap();
        let p = path(v, &InstructionTarget { scope, file }).unwrap();
        v.read_file(&p).unwrap()
    })
}

#[derive(Clone, Copy)]
enum InstructionScopeWord {
    Global,
    Teamspace,
    Seat,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn instructions_edit_apply_and_undo_each_scope() {
    let (dir, root) = new_instance();
    let d = Daemon::start(&root).await;
    d.committed(&["teamspace", "create", "t", "--active"]).await;
    d.committed(&[
        "seat",
        "create",
        "w",
        "--teamspace",
        "t",
        "--harness",
        "shell",
    ])
    .await;
    let src = dir.path().join("body.md");
    let body = b"# rule\nuse the thing\n";
    std::fs::write(&src, body).unwrap();
    let from = src.to_str().unwrap();

    let cases: [(InstructionScopeWord, Option<&str>, &str, Vec<&str>, &str); 3] = [
        (
            InstructionScopeWord::Global,
            None,
            "rules/g.md",
            vec!["global", "rules/g.md"],
            "edited instructions rules/g.md",
        ),
        (
            InstructionScopeWord::Teamspace,
            Some("t"),
            "rules/t.md",
            vec!["teamspace", "t", "rules/t.md"],
            "edited instructions rules/t.md",
        ),
        (
            InstructionScopeWord::Seat,
            Some("w"),
            "AGENTS.md",
            vec!["seat", "w", "AGENTS.md"],
            "edited instructions AGENTS.md",
        ),
    ];
    for (scope, target, file, words, label) in cases {
        let mut cmd = vec!["instructions", "set"];
        cmd.extend(words);
        cmd.extend(["--from", from]);
        d.committed(&cmd).await;
        assert_eq!(
            instruction_bytes(&d, scope, target, file).as_deref(),
            Some(&body[..]),
            "{label}: the committed file holds the source bytes"
        );
        let act = undo_act(&d, label).await;
        undo_plain(&d, &act).await;
        assert_eq!(
            instruction_bytes(&d, scope, target, file),
            None,
            "{label}: undo removes the file it created"
        );
    }

    // Two sets on one file: undoing the second restores the first.
    let (a, b) = (dir.path().join("a.md"), dir.path().join("b.md"));
    std::fs::write(&a, "first\n").unwrap();
    std::fs::write(&b, "second\n").unwrap();
    for f in [&a, &b] {
        d.committed(&[
            "instructions",
            "set",
            "global",
            "rules/g.md",
            "--from",
            f.to_str().unwrap(),
        ])
        .await;
    }
    let act = undo_act(&d, "edited instructions rules/g.md").await;
    undo_plain(&d, &act).await;
    assert_eq!(
        instruction_bytes(&d, InstructionScopeWord::Global, None, "rules/g.md").as_deref(),
        Some(&b"first\n"[..]),
        "undoing the second set puts the first back"
    );
    d.stop().await;
}

/// The daemon is quiet: no Herdr call for a while.
async fn settle(d: &Daemon) {
    let mut last = d.fakes.herdr.calls().len();
    let mut stable = 0;
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        let n = d.fakes.herdr.calls().len();
        if n == last {
            stable += 1;
            if stable >= 8 {
                return;
            }
        } else {
            stable = 0;
            last = n;
        }
    }
    panic!("the daemon never went quiet");
}

async fn two_clone_seat(d: &Daemon) {
    d.committed(&["teamspace", "create", "t", "--active"]).await;
    d.committed(&[
        "seat",
        "create",
        "foreman",
        "--teamspace",
        "t",
        "--active",
        "--harness",
        "shell",
    ])
    .await;
    eventually("the first clone's pane", || {
        bound_pane(d, "foreman").is_some()
    })
    .await;
    d.committed(&["clone", "add", "foreman"]).await;
    eventually("both clones' panes", || {
        let cs = clones_of_seat(d, "foreman");
        cs.len() == 2
            && cs.iter().all(|c| {
                c.runtime
                    .bound
                    .as_ref()
                    .is_some_and(|b| b.pane_id.is_some())
            })
    })
    .await;
    settle(d).await;
}

fn tab_of_pane(
    snap: &herdr_graph::ports::herdr::HerdrSnapshot,
    pane: &herdr_graph::model::HerdrPaneId,
) -> herdr_graph::model::HerdrTabId {
    snap.workspaces
        .iter()
        .flat_map(|w| w.tabs.iter())
        .find(|t| t.panes.iter().any(|p| &p.id == pane))
        .expect("pane in a tab")
        .id
        .clone()
}

fn seat_lifecycle(d: &Daemon, name: &str) -> herdr_graph::model::common::Lifecycle {
    d.with_view(|v| {
        layout::all_seats(v)
            .unwrap()
            .into_iter()
            .map(|(_, s)| s)
            .filter(|s| s.name == name)
            .max_by_key(|s| s.rev)
    })
    .map(|s| s.lifecycle)
    .unwrap_or_else(|| panic!("no seat {name}"))
}

/// The metadata value of `pane`'s `hg` token in the live snapshot, if the pane is listed.
async fn pane_token(d: &Daemon, pane: &herdr_graph::model::HerdrPaneId) -> Option<Option<String>> {
    let snap = d.fakes.herdr.snapshot().await.unwrap();
    snap.workspaces
        .iter()
        .flat_map(|w| w.tabs.iter())
        .flat_map(|t| t.panes.iter())
        .find(|p| &p.id == pane)
        .map(|p| p.metadata.get("hg").cloned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undo_from_pane_leaves_the_callers_pane_alone_and_reopens_the_clones_own_pane() {
    use herdr_graph::model::common::{Availability, CloneLifecycle};
    let (_dir, root) = new_instance();
    support::node_manager_opt_out(&root);
    let d = Daemon::start(&root).await;
    two_clone_seat(&d).await;
    let victim = clones_of_seat(&d, "foreman")
        .into_iter()
        .find(|c| {
            c.runtime.bound.as_ref().and_then(|b| b.pane_id.clone()) != bound_pane(&d, "foreman")
        })
        .unwrap();
    let victim_pane = victim
        .runtime
        .bound
        .as_ref()
        .and_then(|b| b.pane_id.clone())
        .unwrap();
    let tab = tab_of_pane(&d.fakes.herdr.snapshot().await.unwrap(), &victim_pane);

    d.fakes.herdr.user_close_pane(&victim_pane);
    eventually("the victim to retire", || {
        clones_of_seat(&d, "foreman")
            .iter()
            .any(|c| c.id == victim.id && c.retired.is_some())
    })
    .await;
    settle(&d).await;
    let act = undo_act(&d, "closure").await;
    let caller = d.fakes.herdr.add_user_pane(&tab, "caller");
    d.fakes.herdr.clear_calls();

    undo_from(&d, &act, &caller).await;
    eventually("the victim to be reopened in its own pane", || {
        clones_of_seat(&d, "foreman").iter().any(|c| {
            c.id == victim.id
                && c.retired.is_none()
                && c.runtime.availability == Availability::Present
        })
    })
    .await;
    settle(&d).await;

    let now = clones_of_seat(&d, "foreman")
        .into_iter()
        .find(|c| c.id == victim.id)
        .unwrap();
    assert_eq!(now.lifecycle, CloneLifecycle::Active);
    let own = now.runtime.bound.as_ref().and_then(|b| b.pane_id.clone());
    assert!(own.is_some() && own != Some(caller.clone()), "{own:?}");
    assert_eq!(
        herdr_creates(&d),
        1,
        "exactly one pane is created, for the restored clone: {:?}",
        d.fakes.herdr.calls()
    );
    assert_eq!(
        pane_token(&d, &caller).await,
        Some(None),
        "the caller's pane is untouched and never stamped"
    );
    assert_eq!(
        pane_token(&d, &own.unwrap()).await,
        Some(Some(format!("hg={}", victim.id))),
        "the new pane carries the clone's token"
    );
    d.stop().await;
}

/// F2 (hg-zmi.54), now without adoption: the caller pane is bound to another clone A. The undo restores B in
/// a pane of its own; A stays active in its pane and nothing ever closes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undo_from_pane_bound_to_other_clone_keeps_that_pane() {
    use herdr_graph::model::common::{Availability, CloneLifecycle};
    let (_dir, root) = new_instance();
    support::node_manager_opt_out(&root);
    let d = Daemon::start(&root).await;
    two_clone_seat(&d).await;
    let pane_of_clone = |c: &herdr_graph::model::clone::CloneRecord| {
        c.runtime
            .bound
            .as_ref()
            .and_then(|b| b.pane_id.clone())
            .unwrap()
    };
    let cs = clones_of_seat(&d, "foreman");
    let (a, b) = (cs[0].clone(), cs[1].clone());
    let (pa, pb) = (pane_of_clone(&a), pane_of_clone(&b));

    d.fakes.herdr.user_close_pane(&pb);
    eventually("B to retire", || {
        clones_of_seat(&d, "foreman")
            .iter()
            .any(|c| c.id == b.id && c.retired.is_some())
    })
    .await;
    settle(&d).await;
    let act = undo_act(&d, "closure").await;
    d.fakes.herdr.clear_calls();

    // The caller is A's own pane, bound to A.
    undo_from(&d, &act, &pa).await;
    eventually("B to be reopened", || {
        clones_of_seat(&d, "foreman").iter().any(|c| {
            c.id == b.id && c.retired.is_none() && c.runtime.availability == Availability::Present
        })
    })
    .await;
    settle(&d).await;

    let calls = d.fakes.herdr.calls();
    assert!(
        !calls
            .iter()
            .any(|c| matches!(c, FakeCall::ClosePane(p) if *p == pa)
                || matches!(c, FakeCall::CloseTab(_))),
        "{calls:?}"
    );
    assert_eq!(herdr_creates(&d), 1, "{calls:?}");
    let now = clones_of_seat(&d, "foreman");
    let (b_now, a_now) = (
        now.iter().find(|c| c.id == b.id).unwrap(),
        now.iter().find(|c| c.id == a.id).unwrap(),
    );
    assert_eq!(
        (
            a_now.lifecycle,
            a_now.retired.is_none(),
            pane_of_clone(a_now)
        ),
        (CloneLifecycle::Active, true, pa.clone()),
        "A is not displaced"
    );
    assert_eq!(b_now.lifecycle, CloneLifecycle::Active);
    let pb_new = pane_of_clone(b_now);
    assert!(pb_new != pa, "B has a pane of its own");
    assert_eq!(
        pane_token(&d, &pa).await,
        Some(Some(format!("hg={}", a.id))),
        "A's pane keeps A's token"
    );
    assert_eq!(
        pane_token(&d, &pb_new).await,
        Some(Some(format!("hg={}", b.id)))
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn undo_tab_close_from_pane_reopens_the_seats_own_tab() {
    use herdr_graph::model::common::Lifecycle;
    let (_dir, root) = new_instance();
    support::node_manager_opt_out(&root);
    let d = Daemon::start(&root).await;
    d.committed(&["teamspace", "create", "t", "--active"]).await;
    d.committed(&[
        "seat",
        "create",
        "foreman",
        "--teamspace",
        "t",
        "--active",
        "--harness",
        "shell",
    ])
    .await;
    eventually("the pane", || bound_pane(&d, "foreman").is_some()).await;
    settle(&d).await;
    let snap = d.fakes.herdr.snapshot().await.unwrap();
    let foreman_tab = tab_of_pane(&snap, &bound_pane(&d, "foreman").unwrap());
    // The caller's own tab: a plain tab of the same workspace that belongs to no seat.
    let ws = snap.workspaces[0].id.clone();
    let scratch = d
        .fakes
        .herdr
        .create_tab(herdr_graph::ports::herdr::CreateTab {
            workspace: ws,
            label: "scratch".into(),
            cwd: "/".into(),
            env: vec![],
        })
        .await
        .unwrap();
    let scratch_tab = scratch.tab.unwrap();
    let clone = clone_of(&d, "foreman");

    d.fakes.herdr.user_close_tab(&foreman_tab);
    eventually("the seat to retire", || {
        seat_lifecycle(&d, "foreman") == Lifecycle::Retired
    })
    .await;
    settle(&d).await;
    let act = undo_act(&d, "closure").await;
    let caller = d.fakes.herdr.add_user_pane(&scratch_tab, "caller");
    d.fakes.herdr.clear_calls();

    undo_from(&d, &act, &caller).await;
    eventually("the seat to be active again with its own pane", || {
        seat_lifecycle(&d, "foreman") == Lifecycle::Active
            && clone_of(&d, "foreman").runtime.availability
                == herdr_graph::model::common::Availability::Present
    })
    .await;
    settle(&d).await;

    assert!(
        herdr_creates(&d) >= 1,
        "the seat's own tab is reopened: {:?}",
        d.fakes.herdr.calls()
    );
    let now = clone_of(&d, "foreman");
    assert_eq!(now.id, clone.id);
    let own = now
        .runtime
        .bound
        .as_ref()
        .and_then(|b| b.pane_id.clone())
        .expect("a pane of its own");
    assert_ne!(own, caller);
    assert_eq!(
        pane_token(&d, &caller).await,
        Some(None),
        "the caller's pane is untouched and never stamped"
    );
    assert_eq!(
        pane_token(&d, &own).await,
        Some(Some(format!("hg={}", clone.id)))
    );
    d.stop().await;
}

// ---------------------------------------------------------------------------------------------
// subprocess: the real binary
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "test-support")]
mod subprocess {
    use super::*;
    use herdr_graph::daemon::lock;
    use std::os::unix::net::UnixListener;
    use std::process::{Command, Output, Stdio};
    use support::isolated::{ChildGuard, TestRoot};

    struct Fixture {
        /// Dropped first (it is the first field): shuts the daemon down and sweeps its marker.
        root: TestRoot,
        instance: PathBuf,
        _listener: UnixListener,
    }

    impl Fixture {
        fn new() -> Self {
            let root = TestRoot::new();
            let instance = root.instance();
            init_instance(&instance).unwrap();
            let listener = UnixListener::bind(root.herdr_socket()).unwrap();
            let l2 = listener.try_clone().unwrap();
            std::thread::spawn(move || for _conn in l2.incoming() {});
            Fixture {
                root,
                instance,
                _listener: listener,
            }
        }

        fn cmd(&self, args: &[&str]) -> Command {
            let mut c = self.root.command(env!("CARGO_BIN_EXE_herdr-graph"));
            c.args(args).env("HG_TEST_FAKE_SERVICES", "1");
            c
        }

        fn run(&self, args: &[&str]) -> Output {
            self.cmd(args).output().unwrap()
        }

        fn paths(&self) -> InstancePaths {
            InstancePaths::new(&self.instance)
        }

        fn client(&self) -> Client {
            Client::connect(&self.paths().socket, Duration::from_secs(30)).unwrap()
        }

        /// A foreground daemon child (so its exit status is observable), optionally with failpoints armed.
        fn spawn_daemon(&self, failpoints: Option<&str>) -> ChildGuard {
            let mut c = self.cmd(&["daemon"]);
            if let Some(fp) = failpoints {
                c.env("HG_FAILPOINTS", fp);
            }
            let log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(self.root.path().join("daemon.out"))
                .unwrap();
            let child = self.root.spawn(
                c.stdin(Stdio::null())
                    .stdout(log.try_clone().unwrap())
                    .stderr(log),
            );
            let deadline = Instant::now() + WAIT_SECS;
            while herdr_graph::daemon::client::hello(&self.paths().socket).is_none() {
                assert!(
                    Instant::now() < deadline,
                    "daemon did not come up; log: {}",
                    self.daemon_log()
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            self.wait_ready();
            child
        }

        /// Block until the daemon reports `state: "ready"`. At that point compose has finished: journal recovery and
        /// startup convergence are done and the loops run. `hello` answers "starting" as soon as the socket binds
        /// (hg-zmi.55), and `status` reports no components before ready.
        fn wait_ready(&self) {
            let deadline = Instant::now() + WAIT_SECS;
            loop {
                if let Some(h) = herdr_graph::daemon::client::hello(&self.paths().socket) {
                    match h["state"].as_str() {
                        Some("ready") => return,
                        Some("failed") => panic!(
                            "daemon failed to start: {h}; log: {}{}",
                            self.daemon_log(),
                            self.instance_log()
                        ),
                        _ => {}
                    }
                }
                assert!(
                    Instant::now() < deadline,
                    "daemon did not become ready; log: {}{}",
                    self.daemon_log(),
                    self.instance_log()
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }

        /// The detached daemon's log (`daemon --ensure` writes to `.graph-local/daemon.log`, not `daemon.out`).
        fn instance_log(&self) -> String {
            std::fs::read_to_string(&self.paths().log).unwrap_or_default()
        }

        fn daemon_log(&self) -> String {
            std::fs::read_to_string(self.root.path().join("daemon.out")).unwrap_or_default()
        }

        fn plan(&self, words: &[&str]) -> Value {
            let mut args = vec!["plan", "--json"];
            args.extend_from_slice(words);
            let out = self.run(&args);
            assert!(
                out.status.success(),
                "plan {words:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            serde_json::from_slice(&out.stdout).expect("plan --json prints JSON")
        }

        fn apply(&self, plan: &Value) -> Output {
            self.run(&[
                "apply",
                plan["plan_id"].as_str().unwrap(),
                "--confirm",
                plan["hash"].as_str().unwrap(),
                "--confirmed-by",
                "user-relay",
            ])
        }

        /// No Herdr-facing effect is pending or unknown. `threads.*` effects are left out: with the fake services
        /// a clone's seat is never resolved (the fake pane map has no entries), so its `threads.resolve_seat`
        /// effect waits for threads for as long as the daemon runs.
        fn herdr_effects_settled(&self) -> bool {
            use herdr_graph::model::effect::{EffectKind, EffectStatus};
            let journal = Journal::open(&self.paths().journal).unwrap();
            journal
                .effects_with_status(&[EffectStatus::Pending, EffectStatus::Unknown])
                .unwrap()
                .iter()
                .all(|e| matches!(e.kind, EffectKind::Custom(_)))
        }

        fn fake_log(&self) -> Vec<Value> {
            std::fs::read(self.paths().local.join("fake-herdr.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default()
        }

        fn fake_count(&self, op: &str) -> usize {
            self.fake_log().iter().filter(|e| e["op"] == op).count()
        }

        fn journal(&self) -> Journal {
            Journal::open(&self.paths().journal).unwrap()
        }
    }

    const WAIT_SECS: Duration = Duration::from_secs(30);

    fn wait_exit(child: &mut ChildGuard) -> std::process::ExitStatus {
        child.wait_timeout(WAIT_SECS).expect("daemon did not exit")
    }

    fn pid_alive(pid: u32) -> bool {
        // SAFETY: signal 0 only checks that the process exists.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    #[test]
    fn kill_and_restart_recovers_journal_before_loops() {
        let f = Fixture::new();
        let out = f.run(&["daemon", "--ensure"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        f.wait_ready();
        let plan = f.plan(&["teamspace", "create", "t"]);
        let applied = f.apply(&plan);
        assert!(
            applied.status.success(),
            "{}",
            String::from_utf8_lossy(&applied.stderr)
        );
        assert_eq!(startup_record(&f.journal()), STARTUP_STEPS.to_vec());

        // SIGKILL the daemon (pid from the lock info, argv-verified: never a stray process).
        let pid = lock::read_info(&f.paths().lock).expect("lock info").pid;
        let ps = Command::new("ps")
            .args(["-o", "command=", "-p", &pid.to_string()])
            .output()
            .unwrap();
        let cmdline = String::from_utf8_lossy(&ps.stdout).into_owned();
        assert!(
            cmdline.contains(env!("CARGO_BIN_EXE_herdr-graph")) && cmdline.contains(" daemon"),
            "not our daemon: {cmdline}"
        );
        // SAFETY: the pid was verified above to be this test's daemon.
        assert_eq!(unsafe { libc::kill(pid as i32, libc::SIGKILL) }, 0);
        let deadline = Instant::now() + WAIT_SECS;
        while pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!pid_alive(pid));

        let out = f.run(&["daemon", "--ensure"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        f.wait_ready();
        let status = f.client().call("status", json!({})).unwrap();
        assert_eq!(status["state"], "ready", "{status}");
        assert_eq!(
            status["components"]["writer"]["ops"]["committed"], 1,
            "{status}"
        );
        assert_ne!(status["pid"].as_u64().unwrap() as u32, pid);
        assert_eq!(
            startup_record(&f.journal()),
            STARTUP_STEPS.to_vec(),
            "the restart ran the startup order again"
        );
    }

    #[test]
    fn crash_between_commit_and_journal_is_recovered_before_loops() {
        let f = Fixture::new();
        let mut daemon = f.spawn_daemon(Some("writer.after_cas_before_journal=exit:43"));
        let plan = f.plan(&["teamspace", "create", "t"]);
        let applied = f.apply(&plan);
        assert!(
            !applied.status.success(),
            "the daemon died mid-commit; apply cannot succeed"
        );
        assert_eq!(
            wait_exit(&mut daemon).code(),
            Some(43),
            "{}",
            f.daemon_log()
        );
        // Git has the commit but the journal still shows the op unfinished.
        let journal = f.journal();
        assert!(
            !journal.counts().unwrap().contains_key("committed"),
            "{:?}",
            journal.counts()
        );
        drop(journal);

        let mut again = f.spawn_daemon(None);
        let status = f.client().call("status", json!({})).unwrap();
        assert_eq!(status["state"], "ready", "{status}");
        assert_eq!(
            status["components"]["writer"]["ops"]["committed"], 1,
            "{status}"
        );
        let store = GitStore::open(&f.instance).unwrap();
        let head = store.head().unwrap();
        let view = CommitView {
            store: &store,
            at: head,
        };
        assert_eq!(layout::list_teamspaces(&view).unwrap().len(), 1);
        f.client().call("shutdown", json!({})).unwrap();
        wait_exit(&mut again);
    }

    /// Block until no effect is pending or unknown and Herdr has stopped receiving calls: a leftover effect would
    /// run first in the next phase and take the armed failpoint instead of the one under test.
    fn wait_settled(f: &Fixture, what: &str) {
        let deadline = Instant::now() + WAIT_SECS;
        let mut last = (usize::MAX, 0);
        loop {
            let status = f.client().call("status", json!({})).unwrap();
            let calls = f.fake_log().len();
            if f.herdr_effects_settled() {
                // Quiet for two polls in a row: the effects planned by the last command have all run.
                if last.0 == calls {
                    last.1 += 1;
                    if last.1 >= 2 {
                        return;
                    }
                } else {
                    last = (calls, 0);
                }
            } else {
                last = (usize::MAX, 0);
            }
            assert!(
                Instant::now() < deadline,
                "{what}: effects never settled: {status}; log: {}",
                f.daemon_log()
            );
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    /// A crash after Herdr performed a non-idempotent call and before the graph recorded it: the daemon dies at
    /// `reconcile.after_call.<kind>` (the call is in Herdr, the effect row says only that it was dispatched), and the
    /// restarted daemon finds the effect in Herdr's snapshot instead of repeating the call or asking for a revision.
    fn crash_after_call(kind: &str, setup: &[&[&str]], trigger: &[&str], fake_op: &str) {
        let f = Fixture::new();
        // Phase 1: the setup, run to the end and shut down cleanly.
        let mut first = f.spawn_daemon(None);
        for words in setup {
            let out = f.apply(&f.plan(words));
            assert!(
                out.status.success(),
                "{words:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        wait_settled(&f, "phase 1");
        f.client().call("shutdown", json!({})).unwrap();
        wait_exit(&mut first);
        let before = f.fake_count(fake_op);

        // Phase 2: the trigger dispatches the effect and the daemon dies right after the Herdr call.
        let failpoint = format!("reconcile.after_call.{kind}=exit:42");
        let mut doomed = f.spawn_daemon(Some(&failpoint));
        let _ = f.apply(&f.plan(trigger));
        assert_eq!(
            wait_exit(&mut doomed).code(),
            Some(42),
            "{}",
            f.daemon_log()
        );
        assert_eq!(
            f.fake_count(fake_op),
            before + 1,
            "the {fake_op} reached Herdr before the crash: {:?}",
            f.fake_log()
        );

        // Phase 3: restart without failpoints: the effect is re-correlated from the snapshot, not re-executed.
        let mut third = f.spawn_daemon(None);
        let deadline = Instant::now() + WAIT_SECS;
        loop {
            let status = f.client().call("status", json!({})).unwrap();
            let r = &status["components"]["reconciler"];
            if f.herdr_effects_settled() {
                assert_eq!(
                    r["needs_revision_effects"], 0,
                    "a lost outcome must be adopted, not sent for revision: {status}"
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "effects never settled: {status}; log: {}",
                f.daemon_log()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(
            f.fake_count(fake_op),
            before + 1,
            "at most once: {:?}",
            f.fake_log()
        );
        f.client().call("shutdown", json!({})).unwrap();
        wait_exit(&mut third);
    }

    // One crash test per non-idempotent kind the subprocess fixture can drive. `replace_session` is covered
    // in-process (`cancelled_replacement_start_is_recovered`): the fake's agents never exit on keys, so this
    // fixture cannot reach the replacement's start.

    #[test]
    fn crash_after_create_tab_executes_at_most_once() {
        crash_after_call(
            "create_tab",
            &[
                &["teamspace", "create", "t", "--active"],
                &[
                    "seat",
                    "create",
                    "keeper",
                    "--teamspace",
                    "t",
                    "--active",
                    "--harness",
                    "shell",
                ],
                &[
                    "seat",
                    "create",
                    "worker",
                    "--teamspace",
                    "t",
                    "--harness",
                    "shell",
                ],
            ],
            &["seat", "activate", "worker"],
            "create_tab",
        );
    }

    #[test]
    fn crash_after_create_workspace_executes_at_most_once() {
        // A teamspace gets its workspace only when a seat tab goes into it, so the trigger is the first active seat.
        crash_after_call(
            "create_workspace",
            &[&["teamspace", "create", "t", "--active"]],
            &[
                "seat",
                "create",
                "keeper",
                "--teamspace",
                "t",
                "--active",
                "--harness",
                "shell",
            ],
            "create_workspace",
        );
    }

    #[test]
    fn crash_after_split_pane_executes_at_most_once() {
        crash_after_call(
            "split_pane",
            &[
                &["teamspace", "create", "t", "--active"],
                &[
                    "seat",
                    "create",
                    "keeper",
                    "--teamspace",
                    "t",
                    "--active",
                    "--harness",
                    "shell",
                ],
            ],
            &["clone", "add", "keeper"],
            "split_pane",
        );
    }

    #[test]
    fn crash_after_start_agent_executes_at_most_once() {
        crash_after_call(
            "start_agent",
            &[&["teamspace", "create", "t", "--active"]],
            &[
                "seat",
                "create",
                "worker",
                "--teamspace",
                "t",
                "--active",
                "--harness",
                "claude",
            ],
            "start_agent",
        );
    }
}

// ---------------------------------------------------------------------------------------------
// the threads port built exactly as production builds it (hg-zmi.46): no HERDR_GRAPH_THREADS_* variable
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_threads_port_finds_default_state_dir_without_env() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let threads_dir = home.join(".local/state/herdr/plugins/herdr-threads");
    std::fs::create_dir_all(&threads_dir).unwrap();
    let inputs = DiscoveryInputs {
        home: Some(home),
        ..Default::default()
    };
    let (threads, _map) = production_threads(&ctx_for(dir.path()), inputs);
    let err = threads
        .delivery_capability()
        .await
        .expect_err("no threads daemon runs in the empty state dir")
        .to_string();
    assert!(
        err.contains(&threads_dir.display().to_string()),
        "discovery must name the directory it found: {err}"
    );
    assert!(
        !err.contains("not found") && !err.contains("not configured"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn production_threads_port_reports_missing_install() {
    let dir = tempfile::tempdir().unwrap();
    let inputs = DiscoveryInputs {
        home: Some(dir.path().join("empty-home")),
        ..Default::default()
    };
    let (threads, _map) = production_threads(&ctx_for(dir.path()), inputs);
    let err = threads
        .delivery_capability()
        .await
        .expect_err("nothing installed")
        .to_string();
    assert!(
        err.contains("state directory not found") && err.contains("threads_state_dir"),
        "{err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn composed_daemon_status_shows_threads_discovery_error() {
    let (dir, root) = new_instance();
    let inputs = DiscoveryInputs {
        home: Some(dir.path().join("empty-home")),
        ..Default::default()
    };
    let (f, base) = fakes();
    let (threads, map) = production_threads(&ctx_for(&root), inputs);
    let mut services = Services::new(f.herdr.clone(), threads, map, f.clock.clone());
    services.reminder_period = base.reminder_period;
    let d = Daemon::start_with(&root, f, services).await;
    let mut shown = Value::Null;
    for _ in 0..800 {
        let status = d.call("status", json!({})).await.unwrap();
        shown = status["components"]["threads"].clone();
        if shown["error"].is_string() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(shown["connected"], false, "{shown}");
    let err = shown["error"].as_str().unwrap_or_default();
    assert!(
        err.contains("state directory not found") && err.contains("threads_state_dir"),
        "{shown}"
    );
    d.stop().await;
}

// ---------------------------------------------------------------------------------------------
// live handoff (`herdr update --handoff`): same ids, new incarnation, no operator step (hg-66u.25)
// ---------------------------------------------------------------------------------------------

/// Waits until the step that marked the clones Present has finished, reconcile and its effects included: two
/// more seat observations (the loop reads the seats once per step while seated clones exist, so read `r0 + 1`
/// starts after the Present step ended and `r0 + 2` after the next one did), no unknown effects, and no threads
/// or Herdr call for 8 polls 50 ms apart. Pending effects are not waited on: a membership effect stays pending
/// ("still pending") until the invitee accepts, which the fake never does.
async fn settle_after_step(d: &Daemon) {
    let r0 = d.fakes.seat_view.reads();
    eventually("two more observation steps", || {
        d.fakes.seat_view.reads() >= r0 + 2
    })
    .await;
    let mut last = (d.fakes.threads.calls().len(), d.fakes.herdr.calls().len());
    let mut stable = 0;
    let mut status = Value::Null;
    for _ in 0..200 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        status = d.call("status", json!({})).await.unwrap();
        let r = &status["components"]["reconciler"];
        let now = (d.fakes.threads.calls().len(), d.fakes.herdr.calls().len());
        if r["unknown_effects"] == 0 && now == last {
            stable += 1;
            if stable >= 8 {
                return;
            }
        } else {
            stable = 0;
            last = now;
        }
    }
    panic!("the daemon never settled after the step: {status}");
}

/// After a live handoff every seated clone is Present again on its preserved pane id, with no operator command
/// and no new invitation or membership release (B5). `before` is the (invite, release_requirement) call count
/// from before the handoff.
async fn assert_clones_recover(
    d: &Daemon,
    seated: &[(&str, &str, herdr_graph::model::HerdrPaneId)],
    before: (usize, usize),
) {
    use herdr_graph::model::common::Availability;
    eventually("every seated clone Present on its preserved pane", || {
        seated.iter().all(|(n, _, pane)| {
            let c = clone_of(d, n);
            c.runtime.availability == Availability::Present
                && c.runtime.bound.and_then(|b| b.pane_id).as_ref() == Some(pane)
        })
    })
    .await;
    settle_after_step(d).await;
    assert_eq!(
        d.fakes.threads.call_count("invite"),
        before.0,
        "no re-invite after the handoff"
    );
    assert_eq!(
        d.fakes.threads.call_count("release_requirement"),
        before.1,
        "no membership release after the handoff"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_handoff_under_a_running_loop_reconnects_and_creates_nothing() {
    use herdr_graph::model::common::{Availability, CloneLifecycle, Lifecycle};
    let (_dir, root) = new_instance();
    let d = Daemon::start(&root).await;
    d.committed(&["teamspace", "create", "t", "--active"]).await;
    for (name, harness) in [("sh", "shell"), ("cl", "claude")] {
        d.committed(&[
            "seat",
            "create",
            name,
            "--teamspace",
            "t",
            "--active",
            "--harness",
            harness,
        ])
        .await;
    }
    eventually("both panes bound and the claude agent started", || {
        bound_pane(&d, "sh").is_some()
            && bound_pane(&d, "cl").is_some()
            && d.fakes
                .herdr
                .calls()
                .iter()
                .any(|c| matches!(c, FakeCall::StartAgent(_)))
    })
    .await;
    // Seat both clones: threads maps each pane to its seat and reports the seat Resolved on that pane.
    let mut seated = Vec::new();
    for (name, seat) in [("sh", "seat-sh"), ("cl", "seat-cl")] {
        let pane = bound_pane(&d, name).unwrap();
        d.fakes.panes.set(&pane, seat);
        d.fakes.seat_view.set(
            &ThreadsSeatRef(seat.to_owned()),
            SeatStatus::Resolved { pane: pane.clone() },
        );
        seated.push((name, seat, pane));
    }
    eventually("both clones record their threads seat", || {
        seated
            .iter()
            .all(|(n, seat, _)| clone_of(&d, n).threads_seat.as_deref() == Some(*seat))
    })
    .await;
    eventually("both clones Present before the handoff", || {
        seated
            .iter()
            .all(|(n, _, _)| clone_of(&d, n).runtime.availability == Availability::Present)
    })
    .await;
    settle(&d).await;
    let invites_before = (
        d.fakes.threads.call_count("invite"),
        d.fakes.threads.call_count("release_requirement"),
    );

    let journal = Journal::open(&Journal::path_in(&root)).unwrap();
    let before = journal.meta_get("incarnation:changed_at").unwrap();
    let last_before = journal.meta_get("incarnation:last").unwrap();
    // The manual clock stamps `changed_at`: move it so a new stamp is distinguishable from the old one.
    d.fakes.clock.advance(chrono::Duration::seconds(5));
    d.fakes.herdr.clear_calls();

    d.fakes.herdr.live_handoff();

    eventually("the loop to see the new incarnation", || {
        journal.meta_get("incarnation:changed_at").unwrap() != before
            && journal.meta_get("incarnation:last").unwrap() != last_before
    })
    .await;
    assert_clones_recover(&d, &seated, invites_before).await;
    // The loop continues: it resubscribed to the new server, so a second swap is seen and recorded too.
    let second = journal.meta_get("incarnation:changed_at").unwrap();
    let last_after_first = journal.meta_get("incarnation:last").unwrap();
    d.fakes.clock.advance(chrono::Duration::seconds(5));
    d.fakes.herdr.live_handoff();
    eventually("the second swap", || {
        journal.meta_get("incarnation:changed_at").unwrap() != second
            && journal.meta_get("incarnation:last").unwrap() != last_after_first
    })
    .await;
    assert_clones_recover(&d, &seated, invites_before).await;
    // A change committed after the swaps is admitted and does not re-create anything that already exists.
    // (Whether its pane is created is hg-66u.28's rebind: tokens are dropped, so the workspace and the seat's
    // tab are `unknown` and get no create effects, spec §4.3.2.)
    d.committed(&["clone", "add", "sh"]).await;
    settle(&d).await;

    let calls = d.fakes.herdr.calls();
    let count = |f: fn(&FakeCall) -> bool| calls.iter().filter(|c| f(c)).count();
    assert!(
        count(|c| matches!(c, FakeCall::SplitPane(_))) <= 1,
        "at most the new clone's pane: {calls:?}"
    );
    assert_eq!(
        count(|c| matches!(
            c,
            FakeCall::CreateWorkspace(_) | FakeCall::CreateTab(_) | FakeCall::StartAgent(_)
        )),
        0,
        "nothing pre-existing is launched again: {calls:?}"
    );
    assert_eq!(
        count(|c| matches!(
            c,
            FakeCall::CloseWorkspace(_) | FakeCall::CloseTab(_) | FakeCall::ClosePane(_)
        )),
        0,
        "nothing is closed: {calls:?}"
    );
    d.with_view(|v| {
        assert!(
            layout::list_actions(v)
                .unwrap()
                .into_iter()
                .all(|(_, a)| a.kind != herdr_graph::model::action::ActionKind::ClosureCascade),
            "no closure cascade recorded"
        );
        assert!(
            layout::list_teamspaces(v)
                .unwrap()
                .into_iter()
                .all(|(_, t)| t.lifecycle != Lifecycle::Retired)
        );
        assert!(
            layout::all_clones(v)
                .unwrap()
                .into_iter()
                .all(|(_, c)| c.lifecycle != CloneLifecycle::Retired)
        );
    });
    for seat in ["sh", "cl"] {
        assert_ne!(seat_lifecycle(&d, seat), Lifecycle::Retired);
    }
    d.stop().await;
}

// ---------------------------------------------------------------------------------------------
// roster.live threads half: the observe loop's full read owns the snapshot (hg-blw.30)
// ---------------------------------------------------------------------------------------------

/// Polls `roster.live` until `done` holds on its roster, and returns that roster.
async fn roster_live_until(d: &Daemon, what: &str, done: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + WAIT;
    loop {
        let roster = d.call("roster.live", json!({})).await.unwrap()["roster"].clone();
        if done(&roster) {
            return roster;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {roster}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A teamspace with two shell seats whose clones are seated in threads (fake seat view), both bound.
async fn two_seated_seats(d: &Daemon) -> [ThreadsSeatRef; 2] {
    d.committed(&["teamspace", "create", "t", "--active"]).await;
    for name in ["sh", "sh2"] {
        d.committed(&[
            "seat",
            "create",
            name,
            "--teamspace",
            "t",
            "--active",
            "--harness",
            "shell",
        ])
        .await;
    }
    eventually("both panes bound", || {
        bound_pane(d, "sh").is_some() && bound_pane(d, "sh2").is_some()
    })
    .await;
    let seats = [
        ("sh", ThreadsSeatRef("seat-sh".into())),
        ("sh2", ThreadsSeatRef("seat-sh2".into())),
    ];
    for (name, seat) in &seats {
        let pane = bound_pane(d, name).unwrap();
        d.fakes.panes.set(&pane, &seat.0);
        d.fakes.seat_view.set(seat, SeatStatus::Resolved { pane });
    }
    eventually("both clones record their threads seat", || {
        seats
            .iter()
            .all(|(n, seat)| clone_of(d, n).threads_seat.as_deref() == Some(seat.0.as_str()))
    })
    .await;
    settle_after_step(d).await;
    seats.map(|(_, seat)| seat)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn roster_live_threads_healthy_on_an_instance_with_no_seated_clone() {
    let (_dir, root) = new_instance();
    let d = Daemon::start(&root).await;
    let roster = roster_live_until(&d, "the first observe step's seat read", |r| {
        r["live_unavailable"].is_null()
    })
    .await;
    assert_eq!(
        roster["threads_live"]["seat_refusals"],
        json!({}),
        "{roster}"
    );
    assert_eq!(roster["threads_live"]["seat_lost"], json!([]), "{roster}");
    assert_eq!(d.fakes.seat_view.reads(), 0, "nothing seated, nothing read");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn roster_live_reports_a_successful_seat_read_with_its_refusals() {
    let (_dir, root) = new_instance();
    let d = Daemon::start(&root).await;
    let [seat, _] = two_seated_seats(&d).await;
    d.fakes.seat_view.refuse(&seat, "nope");
    let roster = roster_live_until(&d, "the refusal to reach the roster", |r| {
        r["threads_live"]["seat_refusals"]
            .as_object()
            .is_some_and(|m| !m.is_empty())
    })
    .await;
    assert_eq!(roster["live_unavailable"], json!(null), "{roster}");
    let refusals = roster["threads_live"]["seat_refusals"].as_object().unwrap();
    assert_eq!(
        refusals.keys().collect::<Vec<_>>(),
        vec!["seat-sh"],
        "only the refused seat: {roster}"
    );
    assert_eq!(roster["threads_live"]["seat_lost"], json!([]), "{roster}");
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn roster_live_reports_a_failed_seat_read() {
    use herdr_graph::threads::FakeSeatViewError;
    let (_dir, root) = new_instance();
    let d = Daemon::start(&root).await;
    two_seated_seats(&d).await;
    roster_live_until(&d, "a healthy read of the seated set", |r| {
        r["live_unavailable"].is_null()
    })
    .await;
    d.fakes
        .seat_view
        .set_error(Some(FakeSeatViewError::Disconnected));
    let roster = roster_live_until(&d, "the failed read to reach the roster", |r| {
        r["live_unavailable"]["threads"].is_string()
    })
    .await;
    assert_eq!(roster["live_unavailable"]["herdr"], json!(null), "{roster}");
    assert_eq!(
        roster["threads_live"]["seat_refusals"],
        json!(null),
        "{roster}"
    );
    assert_eq!(roster["threads_live"]["seat_lost"], json!(null), "{roster}");
    let clones: Vec<&Value> = roster["teamspaces"][0]["seats"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["clones"].as_array().unwrap())
        .collect();
    assert_eq!(clones.len(), 2);
    assert!(
        clones.iter().all(|c| !c["live"].is_null()),
        "Herdr was read, so clone live stays populated: {roster}"
    );
    d.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn roster_live_threads_recovers_when_the_seated_set_empties() {
    use herdr_graph::threads::FakeSeatViewError;
    let (_dir, root) = new_instance();
    support::node_manager_opt_out(&root);
    let d = Daemon::start(&root).await;
    two_seated_seats(&d).await;
    d.fakes
        .seat_view
        .set_error(Some(FakeSeatViewError::Disconnected));
    roster_live_until(&d, "the failed read", |r| {
        r["live_unavailable"]["threads"].is_string()
    })
    .await;
    d.committed(&["teamspace", "retire", "t"]).await;
    let roster = roster_live_until(&d, "the empty seated set to clear the error", |r| {
        r["live_unavailable"].is_null()
    })
    .await;
    assert_eq!(
        roster["threads_live"]["seat_refusals"],
        json!({}),
        "{roster}"
    );
    assert_eq!(roster["threads_live"]["seat_lost"], json!([]), "{roster}");
    d.stop().await;
}

// ---------------------------------------------------------------------------------------------
// redesign-code-1 integration sweep (hg-k4l.67): the composed daemon wires CascadeMutation, the runtime loop
// and the reconciler together
// ---------------------------------------------------------------------------------------------

/// Clones holding an ended native session, each with its end reason.
fn ended_clones(
    d: &Daemon,
) -> std::collections::BTreeMap<String, herdr_graph::model::native_session::SessionEndReason> {
    d.with_view(|v| {
        layout::all_clones(v)
            .unwrap()
            .into_iter()
            .flat_map(|(_, c)| {
                c.sessions
                    .iter()
                    .filter(|s| s.ended.is_some())
                    .map(|s| (c.id.to_string(), s.end_reason.expect("end reason")))
                    .collect::<Vec<_>>()
            })
            .collect()
    })
}

fn team_default_manager(d: &Daemon, name: &str) -> Option<herdr_graph::model::SeatId> {
    d.with_view(|v| {
        layout::list_teamspaces(v)
            .unwrap()
            .into_iter()
            .map(|(_, t)| t)
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no teamspace {name}"))
            .default_manager
    })
}

fn team_workspace(d: &Daemon, name: &str) -> Option<herdr_graph::model::HerdrWorkspaceId> {
    d.with_view(|v| {
        layout::list_teamspaces(v)
            .unwrap()
            .into_iter()
            .map(|(_, t)| t)
            .find(|t| t.name == name)
            .unwrap_or_else(|| panic!("no teamspace {name}"))
            .runtime
            .bound
            .and_then(|b| b.workspace_id)
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redesign_sweep_composed() {
    use herdr_graph::model::common::{CloneLifecycle, Lifecycle};
    use herdr_graph::model::native_session::SessionEndReason;
    let (_dir, root) = new_instance();
    // Deliberately no `node_manager_opt_out`: the first seat becomes the node manager.
    let d = Daemon::start(&root).await;
    d.committed(&["teamspace", "create", "hq", "--active"])
        .await;
    d.committed(&[
        "seat",
        "create",
        "nm",
        "--teamspace",
        "hq",
        "--active",
        "--harness",
        "claude",
    ])
    .await;
    eventually("nm's pane", || bound_pane(&d, "nm").is_some()).await;
    let nm = graph_seat(&d, "nm").id;
    assert_eq!(
        d.with_view(|v| layout::read_graph(v).unwrap().node_manager_seat),
        Some(nm.clone()),
        "the first seat is the node manager"
    );
    d.committed(&["clone", "add", "nm"]).await;
    for (ts, seat) in [("hq", "sib"), ("other", "o"), ("away", "p")] {
        if ts != "hq" {
            d.committed(&["teamspace", "create", ts, "--active"]).await;
        }
        d.committed(&[
            "seat",
            "create",
            seat,
            "--teamspace",
            ts,
            "--active",
            "--harness",
            "claude",
        ])
        .await;
    }
    d.committed(&["manager", "set", "hq", "sib"]).await;
    eventually("every clone has a pane", || {
        ["nm", "sib", "o", "p"].iter().all(|s| {
            let cs = clones_of_seat(&d, s);
            cs.len() == if *s == "nm" { 2 } else { 1 }
                && cs.iter().all(|c| {
                    c.runtime
                        .bound
                        .as_ref()
                        .is_some_and(|b| b.pane_id.is_some())
                })
        })
    })
    .await;
    settle(&d).await;
    let sib = graph_seat(&d, "sib").id;
    assert_eq!(team_default_manager(&d, "hq"), Some(sib.clone()));

    // Every clone gets an occupant, so each end is a native session end.
    for s in ["nm", "sib", "o", "p"] {
        for (n, c) in clones_of_seat(&d, s).iter().enumerate() {
            let pane = c.runtime.bound.as_ref().unwrap().pane_id.clone().unwrap();
            d.fakes
                .herdr
                .set_agent(&pane, claude(AgentSession::Id(format!("sess-{s}-{n}"))));
        }
    }
    eventually("sessions captured", || {
        ["nm", "sib", "o", "p"]
            .iter()
            .all(|s| clones_of_seat(&d, s).iter().all(|c| c.sessions.len() == 1))
    })
    .await;
    assert!(ended_clones(&d).is_empty());

    let snap = d.fakes.herdr.snapshot().await.unwrap();
    let (hq_ws, other_ws, away_ws) = (
        team_workspace(&d, "hq").unwrap(),
        team_workspace(&d, "other").unwrap(),
        team_workspace(&d, "away").unwrap(),
    );
    let o_pane = bound_pane(&d, "o").unwrap();
    let o_tab = tab_of_pane(&snap, &o_pane);
    let nm_clones = clones_of_seat(&d, "nm");
    let (nm_home, nm_moved) = (nm_clones[0].clone(), nm_clones[1].clone());
    let pane_of = |c: &herdr_graph::model::clone::CloneRecord| {
        d.with_view(|v| {
            layout::all_clones(v)
                .unwrap()
                .into_iter()
                .map(|(_, x)| x)
                .find(|x| x.id == c.id)
                .and_then(|x| x.runtime.bound)
                .and_then(|b| b.pane_id)
        })
    };
    let (nm_home_pane, nm_moved_pane) = (pane_of(&nm_home).unwrap(), pane_of(&nm_moved).unwrap());
    let p_clone = clone_of(&d, "p");
    let p_pane = pane_of(&p_clone).unwrap();
    d.fakes.herdr.clear_calls();

    let other_untouched = |when: &str| {
        let all = d.fakes.herdr.calls();
        for c in &all {
            let hit = match c {
                FakeCall::RenameWorkspace(w, _)
                | FakeCall::ReportWorkspaceMetadata(w, ..)
                | FakeCall::CloseWorkspace(w) => *w == other_ws,
                FakeCall::CloseTab(t) | FakeCall::RenameTab(t, _) => *t == o_tab,
                FakeCall::CreateTab(ct) => ct.workspace == other_ws,
                FakeCall::SplitPane(sp) => sp.target == o_pane,
                FakeCall::ClosePane(p) => *p == o_pane,
                _ => false,
            };
            assert!(!hit, "{when}: {c:?} touches `other`: {all:?}");
        }
        assert_eq!(seat_lifecycle(&d, "o"), Lifecycle::Active, "{when}");
        assert_eq!(
            team_workspace(&d, "other"),
            Some(other_ws.clone()),
            "{when}"
        );
        assert_eq!(bound_pane(&d, "o"), Some(o_pane.clone()), "{when}");
    };

    // 1. Move.
    d.fakes.herdr.user_move_pane(&nm_moved_pane, &o_tab);
    d.fakes.herdr.user_move_pane(&p_pane, &o_tab);
    // A committed move sets reload_required on the clone; the binding alone is unchanged, so it proves nothing.
    let reloaded = |c: &herdr_graph::model::clone::CloneRecord| {
        d.with_view(|v| {
            layout::all_clones(v)
                .unwrap()
                .into_iter()
                .any(|(_, x)| x.id == c.id && x.reload_required)
        })
    };
    assert!(!reloaded(&nm_moved) && !reloaded(&p_clone));
    eventually("the moves are observed", || {
        reloaded(&nm_moved) && reloaded(&p_clone)
    })
    .await;
    assert_eq!(pane_of(&nm_moved), Some(nm_moved_pane.clone()));
    settle(&d).await;
    assert!(ended_clones(&d).is_empty());
    other_untouched("move");

    // 2. Two-clone node manager moved, then its home workspace closes; the default_manager rewrite survives.
    d.fakes.herdr.user_close_workspace(&hq_ws);
    eventually("nm's home clone is reopened", || {
        pane_of(&nm_home).is_some_and(|p| p != nm_home_pane)
    })
    .await;
    settle(&d).await;
    let all = d.fakes.herdr.calls();
    assert_eq!(seat_lifecycle(&d, "nm"), Lifecycle::Active, "{all:?}");
    assert_eq!(seat_lifecycle(&d, "sib"), Lifecycle::Retired, "{all:?}");
    assert_eq!(
        pane_of(&nm_moved),
        Some(nm_moved_pane.clone()),
        "the moved clone stays bound"
    );
    let fresh_ws = team_workspace(&d, "hq").expect("hq has a workspace");
    assert_ne!(fresh_ws, hq_ws, "a new home workspace");
    assert_ne!(fresh_ws, other_ws);
    let snap = d.fakes.herdr.snapshot().await.unwrap();
    let nm_home_tab = tab_of_pane(&snap, &pane_of(&nm_home).unwrap());
    assert_ne!(nm_home_tab, o_tab);
    assert!(
        snap.workspaces
            .iter()
            .find(|w| w.id == fresh_ws)
            .is_some_and(|w| w.tabs.iter().any(|t| t.id == nm_home_tab)),
        "the home clone lives in a tab of the fresh workspace"
    );
    assert_eq!(
        team_default_manager(&d, "hq"),
        Some(nm.clone()),
        "hq's default_manager was rewritten from sib to the node manager"
    );
    let ended = ended_clones(&d);
    assert_eq!(
        ended.keys().cloned().collect::<Vec<_>>(),
        {
            let mut want = vec![nm_home.id.to_string(), clone_of(&d, "sib").id.to_string()];
            want.sort();
            want
        },
        "nm's moved clone is not ended"
    );
    assert!(ended.values().all(|r| *r == SessionEndReason::PaneClosed));
    other_untouched("node manager workspace");

    // 3. Plain seat moved, then its home workspace closes.
    d.fakes.herdr.user_close_workspace(&away_ws);
    eventually("p is retired", || {
        seat_lifecycle(&d, "p") == Lifecycle::Retired
    })
    .await;
    settle(&d).await;
    let pc = clone_of(&d, "p");
    assert_eq!(pc.lifecycle, CloneLifecycle::Retired);
    assert_eq!(
        ended_clones(&d).get(&p_clone.id.to_string()),
        Some(&SessionEndReason::PaneClosed),
        "the retired seat's surviving clone has its session ended"
    );
    assert_eq!(ended_clones(&d).len(), 3);
    assert_eq!(seat_lifecycle(&d, "nm"), Lifecycle::Active);
    other_untouched("plain seat");

    // 4. The reopened home tab closes while the other clone is still in `other`'s tab.
    let before = pane_of(&nm_home).unwrap();
    d.fakes.herdr.user_close_tab(&nm_home_tab);
    eventually("nm's home clone is reopened again", || {
        pane_of(&nm_home).is_some_and(|p| p != before)
    })
    .await;
    settle(&d).await;
    assert_eq!(seat_lifecycle(&d, "nm"), Lifecycle::Active);
    let snap = d.fakes.herdr.snapshot().await.unwrap();
    let ws_of_pane = snap
        .workspaces
        .iter()
        .find(|w| {
            w.tabs.iter().any(|t| {
                t.panes
                    .iter()
                    .any(|p| Some(&p.id) == pane_of(&nm_home).as_ref())
            })
        })
        .expect("the reopened clone lives somewhere");
    assert_eq!(ws_of_pane.id, fresh_ws, "reopened in the hq home workspace");
    assert_eq!(pane_of(&nm_moved), Some(nm_moved_pane));
    assert_eq!(ended_clones(&d).len(), 3, "no further session ends");
    other_untouched("node manager tab");
    d.stop().await;
}
