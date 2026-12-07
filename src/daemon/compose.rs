//! Daemon composition root (spec §1): the one place that builds every component, registers every mutation kind,
//! command handler and background loop, and wires the hooks between them. Owned by hg-zmi.18.
//!
//! Startup convergence order (normative): open store + journal → build registries → journal recovery
//! (`WriterCore::recover`) → drain re-queued ops → first observer/reconciler pass (a rebind pass against a fresh
//! complete snapshot: in-flight effects are re-correlated by token/nonce, then the committed intent is reconciled)
//! → only then register the background loops and command handlers. Each step is recorded in the journal meta as
//! `startup:<n>` so a restart test can assert the order.
use super::threads_lazy::{Endpoint, LazyMap, LazyThreads};
use crate::daemon::{DaemonCtx, registry::Registry};
use crate::journal::Journal;
use crate::observe::RuntimeLoop;
use crate::plan::commands::PlanDeps;
use crate::plan::kind::KindRegistry;
use crate::plan::ops::OpsDeps;
use crate::plan::reminders::ReminderScheduler;
use crate::plan::store::PlanStore;
use crate::ports::clock::{Clock, SystemClock};
use crate::ports::herdr::HerdrApi;
use crate::ports::store::Store;
use crate::ports::threads::*;
use crate::ports::writer::{Writer, WriterError};
use crate::reconcile::{Reconciler, ReconcilerConfig, ThreadsNotifier};
use crate::store::GitStore;
use crate::threads::PaneSeatMap;
use crate::threads::discovery::DiscoveryInputs;
use crate::transcripts::Transcripts;
use crate::writer::{MutationRegistry, WRITER_HALTED, WriterConfig, WriterCore};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The reminder scheduler's tick in the daemon (spec §3.7).
pub const REMINDER_PERIOD: Duration = Duration::from_secs(60);
/// How often the threads connection loop re-probes the service.
const THREADS_PROBE_PERIOD: Duration = Duration::from_secs(30);
/// A silent Herdr must not keep the daemon from serving: the first pass gives up after this long.
pub const FIRST_PASS_LIMIT: Duration = Duration::from_secs(20);

/// Startup steps, recorded in journal meta `startup:<n>` in this order.
pub const STARTUP_STEPS: [&str; 6] = [
    "open",
    "registries",
    "recover",
    "drain",
    "first_pass",
    "loops",
];

/// The last Rejected/Unsupported answer to a seat read, kept until the next successful read so `status` can show
/// that threads refuses the seat contract (an older service) instead of the graph silently recording nothing.
pub type SeatViewError = Arc<Mutex<Option<String>>>;

/// Seats the last seat read refused one by one (seat -> message), shown by `status` as `seat_refusals`.
pub use crate::threads::mapping::SeatRefusals;

pub use crate::observe::step::{SeatReadSnapshot, SeatReadState};

/// Services the composition needs; production builds them from the environment, tests inject fakes.
pub struct Services {
    pub herdr: Arc<dyn HerdrApi>,
    pub threads: Arc<dyn ThreadsPort>,
    pub pane_seat_map: Arc<dyn crate::threads::mapping::PaneSeatMap>,
    /// Read-only seat inspection for the observer; unused until SeatObservation.
    pub seat_view: Arc<dyn ThreadsSeatView>,
    /// Last Rejected/Unsupported seat-view message, shown by the `threads` status component.
    pub seat_view_error: SeatViewError,
    /// Seats the last seat read omitted as refused, shown by the `threads` status component.
    pub seat_refusals: SeatRefusals,
    pub clock: Arc<dyn Clock>,
    /// Period of the reminder loop (`REMINDER_PERIOD` in the daemon; tests shrink it).
    pub reminder_period: Duration,
}

impl Services {
    pub fn new(
        herdr: Arc<dyn HerdrApi>,
        threads: Arc<dyn ThreadsPort>,
        pane_seat_map: Arc<dyn PaneSeatMap>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            herdr,
            threads,
            pane_seat_map,
            seat_view: Arc::new(crate::threads::FakeThreadsSeatView::new()),
            seat_view_error: SeatViewError::default(),
            seat_refusals: SeatRefusals::default(),
            clock,
            reminder_period: REMINDER_PERIOD,
        }
    }

    /// Production services: the Herdr socket from the context, the threads service located by the default
    /// discovery chain (`crate::threads::discovery`: `HERDR_GRAPH_THREADS_STATE_DIR`, `threads_state_dir` in
    /// config.toml, the herdr-threads sibling of the plugin state dir, then the XDG / HOME defaults), or the
    /// explicit `HERDR_GRAPH_THREADS_SOCKET` + `HERDR_GRAPH_THREADS_INSTANCE` pair.
    /// A missing or stopped threads service never blocks startup: its calls fail and the effects retry.
    pub fn from_env(ctx: &DaemonCtx) -> anyhow::Result<Self> {
        #[cfg(feature = "test-support")]
        if std::env::var("HG_TEST_FAKE_SERVICES").as_deref() == Ok("1") {
            return Ok(super::fakes::services(ctx));
        }
        let herdr = Arc::new(crate::herdr::HerdrClient::new(ctx.herdr_socket.clone()));
        let env = crate::config::Env::from_process();
        let configured = crate::config::read_threads_state_dir(
            &env,
            &crate::config::plugin_config_dir_via_herdr,
        );
        let ports = production_ports(ctx, DiscoveryInputs::from_process(configured));
        let mut services = Self::new(
            herdr,
            ports.threads,
            ports.pane_seat_map,
            Arc::new(SystemClock),
        );
        services.seat_view = ports.seat_view;
        services.seat_view_error = ports.seat_view_error;
        services.seat_refusals = ports.seat_refusals;
        Ok(services)
    }
}

/// The production threads port and pane-seat map over one lazily located endpoint. `inputs` drive the state
/// directory discovery, re-run on every call (the threads daemon may be installed or started after graph).
pub fn production_threads(
    ctx: &DaemonCtx,
    inputs: DiscoveryInputs,
) -> (Arc<dyn ThreadsPort>, Arc<dyn PaneSeatMap>) {
    let ports = production_ports(ctx, inputs);
    (ports.threads, ports.pane_seat_map)
}

/// Production threads ports built over one shared lazy endpoint.
pub struct ThreadsPorts {
    pub threads: Arc<dyn ThreadsPort>,
    pub pane_seat_map: Arc<dyn PaneSeatMap>,
    pub seat_view: Arc<dyn ThreadsSeatView>,
    pub seat_view_error: SeatViewError,
    pub seat_refusals: SeatRefusals,
}

/// `production_threads` plus the seat view over the same lazily located endpoint and its rejection slot.
pub fn production_ports(ctx: &DaemonCtx, inputs: DiscoveryInputs) -> ThreadsPorts {
    let endpoint = Arc::new(Endpoint::from_env(ctx, inputs));
    // Bind a genuinely unused graph before its first writer commit. Discovery failure remains
    // a visible per-call error, not a startup failure or permission to adopt legacy records.
    let _ = endpoint.locate();
    let map = Arc::new(LazyMap::new(endpoint.clone()));
    let seat_view_error = map.seat_view_error();
    let seat_refusals = map.seat_refusals();
    ThreadsPorts {
        threads: Arc::new(LazyThreads::new(endpoint)),
        pane_seat_map: map.clone(),
        seat_view: map,
        seat_view_error,
        seat_refusals,
    }
}

/// Every organizational and internal mutation, registered once. Returns the kind registry (shared with the
/// plan, undo and bootstrap commands) next to the writer's mutation registry.
pub fn mutation_registry(plans: Arc<PlanStore>) -> (Arc<KindRegistry>, MutationRegistry) {
    let mut kinds = KindRegistry::default();
    crate::plan::core_kinds::register_core_kinds(&mut kinds);
    crate::templates::register_kinds(&mut kinds);
    crate::undo::register_kinds(&mut kinds);
    crate::plan::kinds_extra::register_kinds(&mut kinds);
    let kinds = Arc::new(kinds);

    let mut muts = MutationRegistry::default();
    kinds.register_mutations(&mut muts, plans);
    crate::reconcile::bookkeeping::register_mutations(&mut muts);
    crate::observe::register_mutations(&mut muts);
    crate::threads::register_mutations(&mut muts);
    crate::transcripts::register_mutations(&mut muts);
    crate::plan::ops::register_mutations(&mut muts);
    (kinds, muts)
}

/// Registers every component. Production entry point.
pub async fn compose(reg: &mut Registry, ctx: &DaemonCtx) -> anyhow::Result<()> {
    #[cfg(feature = "test-support")]
    if let Some(ms) = std::env::var("HG_TEST_COMPOSE_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        tokio::time::sleep(Duration::from_millis(ms)).await;
    }
    compose_with(reg, ctx, Services::from_env(ctx)?).await
}

/// Journal meta recorder for the startup order.
struct Startup<'a> {
    journal: &'a Journal,
    next: usize,
}

impl<'a> Startup<'a> {
    fn begin(journal: &'a Journal) -> anyhow::Result<Self> {
        // The previous boot's record must not mask this one.
        for n in 0..STARTUP_STEPS.len() + 4 {
            journal.meta_delete(&format!("startup:{n}"))?;
        }
        Ok(Self { journal, next: 0 })
    }
    fn step(&mut self, name: &str) -> anyhow::Result<()> {
        self.journal
            .meta_set(&format!("startup:{}", self.next), name)?;
        self.next += 1;
        Ok(())
    }
}

/// See the module docs for the normative startup order.
pub async fn compose_with(
    reg: &mut Registry,
    ctx: &DaemonCtx,
    services: Services,
) -> anyhow::Result<()> {
    let paths = &ctx.paths;
    let Services {
        herdr,
        threads,
        pane_seat_map,
        seat_view,
        seat_view_error,
        seat_refusals,
        clock,
        reminder_period,
    } = services;
    std::fs::create_dir_all(&paths.local)?;

    // 1. Store and journal.
    let git = Arc::new(GitStore::open(&paths.root)?);
    let journal = Arc::new(Journal::open(&paths.journal)?);
    let mut startup = Startup::begin(&journal)?;
    startup.step("open")?;
    let store: Arc<dyn Store> = git.clone();

    // 2. Registries.
    let plans = Arc::new(PlanStore::new(paths.plans.clone()));
    let (kinds, muts) = mutation_registry(plans.clone());
    let writer = WriterCore::new(
        git.clone(),
        journal.clone(),
        Arc::new(muts),
        clock.clone(),
        WriterConfig::default(),
    );
    let writer_port: Arc<dyn Writer> = writer.clone();
    let reconciler = Reconciler::new(
        store.clone(),
        journal.clone(),
        writer_port.clone(),
        herdr.clone(),
        clock.clone(),
        Arc::new(ThreadsNotifier {
            threads: threads.clone(),
            journal: journal.clone(),
            store: store.clone(),
        }),
        ReconcilerConfig::new(paths.root.clone()),
    );
    crate::threads::register_with(
        &reconciler,
        threads.clone(),
        pane_seat_map.clone(),
        seat_view.clone(),
    );
    let runtime = RuntimeLoop::new(
        herdr.clone(),
        store.clone(),
        writer_port.clone(),
        journal.clone(),
        reconciler.clone(),
        clock.clone(),
        paths.clone(),
        Duration::from_secs(60),
        Some(writer.subscribe()),
        ctx.claude_root.clone(),
        seat_view.clone(),
    );
    runtime.set_seat_refusals(seat_refusals.clone());
    let transcripts = Transcripts::new(
        store.clone(),
        writer_port.clone(),
        reconciler.clone(),
        threads.clone(),
        pane_seat_map.clone(),
        clock.clone(),
        Some(runtime.subscribe_session_ended()),
    );
    transcripts.register_with(&reconciler);
    startup.step("registries")?;

    // 3. Journal recovery and worktree fast-forward, before anything can run.
    let w = writer.clone();
    let report = tokio::task::spawn_blocking(move || w.recover()).await??;
    if !report.requeued.is_empty() || !report.marked_committed.is_empty() {
        eprintln!(
            "herdr-graph daemon: recovery marked {} op(s) committed and requeued {}",
            report.marked_committed.len(),
            report.requeued.len()
        );
    }
    startup.step("recover")?;

    // 4. Drain what recovery re-queued (and anything admitted while the daemon was down).
    let w = writer.clone();
    match tokio::task::spawn_blocking(move || w.drain()).await? {
        Ok(_) => {}
        Err(WriterError::Halted(why)) => eprintln!("herdr-graph daemon: writer is halted: {why}"),
        Err(e) => eprintln!("herdr-graph daemon: drain failed: {e}"),
    }
    startup.step("drain")?;

    // 5. First rebind pass: a fresh complete snapshot re-correlates in-flight effects, then the reconciler
    // drives Herdr to the latest committed intent. Observed ops need a running writer to commit, so a
    // temporary one serves this pass; the real writer loop is registered below.
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let temp_writer = tokio::spawn(writer.clone().run(stop_rx));
    match tokio::time::timeout(FIRST_PASS_LIMIT, runtime.step_once()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => eprintln!("herdr-graph daemon: first observer pass failed: {e:#}"),
        Err(_) => eprintln!(
            "herdr-graph daemon: first observer pass did not finish in {FIRST_PASS_LIMIT:?}"
        ),
    }
    let _ = stop_tx.send(true);
    let _ = temp_writer.await;
    startup.step("first_pass")?;

    // 6. Loops, commands and status providers.
    register_commands(
        reg,
        &CommandDeps {
            kinds: &kinds,
            plans: &plans,
            store: &store,
            writer: &writer_port,
            clock: &clock,
            journal: &journal,
            herdr: &herdr,
            pane_seat_map: &pane_seat_map,
            instance: &paths.root,
        },
    );
    transcripts.register_commands(reg);
    register_writer_commands(reg, &writer);

    let w = writer.clone();
    reg.background("writer", move |sd| async move {
        w.run(sd.receiver()).await;
        Ok(())
    });
    let rt = runtime.clone();
    reg.background("observer", move |sd| async move {
        rt.run(sd.receiver()).await;
        Ok(())
    });
    transcripts.register_loops(reg);
    let sched = Arc::new(ReminderScheduler {
        journal: journal.clone(),
        store: store.clone(),
        threads: threads.clone(),
        clock: clock.clone(),
    });
    crate::plan::reminders::register_loop(reg, sched, reminder_period);
    crate::daemon::roster_live::register(
        reg,
        crate::daemon::roster_live::RosterLiveDeps {
            git: git.clone(),
            herdr: Some(herdr.clone()),
            seat_read: runtime.seat_read(),
            lost: runtime.seat_lost(),
        },
    );
    crate::daemon::adopt_inspect::register(
        reg,
        crate::daemon::adopt_inspect::AdoptInspectDeps {
            herdr: Some(herdr.clone()),
            seats: pane_seat_map.clone(),
            seat_view,
            claude_root: ctx.claude_root.clone(),
            store: Some(store.clone()),
        },
    );
    register_threads_connection_with(
        reg,
        threads.clone(),
        paths.root.clone(),
        SeatSlots {
            error: seat_view_error,
            refusals: seat_refusals,
            lost: runtime.seat_lost(),
        },
    );
    register_status(reg, &journal, &store);
    startup.step("loops")?;
    Ok(())
}

struct CommandDeps<'a> {
    kinds: &'a Arc<KindRegistry>,
    plans: &'a Arc<PlanStore>,
    store: &'a Arc<dyn Store>,
    writer: &'a Arc<dyn Writer>,
    clock: &'a Arc<dyn Clock>,
    journal: &'a Arc<Journal>,
    herdr: &'a Arc<dyn HerdrApi>,
    pane_seat_map: &'a Arc<dyn PaneSeatMap>,
    instance: &'a Path,
}

fn register_commands(reg: &mut Registry, d: &CommandDeps<'_>) {
    let plan_deps = || PlanDeps {
        kinds: d.kinds.clone(),
        plans: d.plans.clone(),
        store: d.store.clone(),
        writer: d.writer.clone(),
        clock: d.clock.clone(),
        instance: d.instance.to_path_buf(),
    };
    crate::plan::commands::register_commands_live(
        reg,
        plan_deps(),
        crate::plan::commands::LiveSources {
            herdr: Some(d.herdr.clone()),
            seats: Some(d.pane_seat_map.clone()),
        },
    );
    crate::plan::ops::register_commands(
        reg,
        OpsDeps {
            journal: d.journal.clone(),
            store: d.store.clone(),
            clock: d.clock.clone(),
        },
    );
    crate::undo::register_commands(
        reg,
        crate::undo::UndoDeps {
            store: d.store.clone(),
            kinds: d.kinds.clone(),
            plans: d.plans.clone(),
            writer: d.writer.clone(),
            clock: d.clock.clone(),
            instance: d.instance.to_path_buf(),
            herdr: d.herdr.clone(),
        },
    );
    crate::threads::register_commands(reg, d.store.clone());
    crate::bootstrap::register_commands(
        reg,
        crate::bootstrap::BootstrapDeps {
            plan: Arc::new(plan_deps()),
            journal: d.journal.clone(),
            herdr: Some(d.herdr.clone()),
            seats: Some(d.pane_seat_map.clone()),
        },
    );
}

/// Registers the threads connection: a loop that keeps the service registration warm and records what the
/// connection supports, shown by `status` as `components.threads`.
pub fn register_threads_connection(
    reg: &mut Registry,
    threads: Arc<dyn ThreadsPort>,
    root: PathBuf,
) {
    register_threads_connection_with(reg, threads, root, SeatSlots::default());
}

/// The seat-read slots the `threads` status component shows.
#[derive(Default, Clone)]
pub struct SeatSlots {
    /// The whole read's last Rejected/Unsupported answer, shown as `seat_view_error`.
    pub error: SeatViewError,
    /// Per-seat refusals of the last read, shown as `seat_refusals` (seat -> message).
    pub refusals: SeatRefusals,
    /// Seats refused beyond the staleness window, shown as `seat_lost`; filled by the observe step.
    pub lost: crate::observe::step::SeatLost,
}

/// `register_threads_connection` that also shows the seat read's refusals: `seat_view_error` (the whole read),
/// `seat_refusals` (per seat) and `seat_lost` (per seat, past the staleness window).
pub fn register_threads_connection_with(
    reg: &mut Registry,
    threads: Arc<dyn ThreadsPort>,
    root: PathBuf,
    slots: SeatSlots,
) {
    let state = Arc::new(Mutex::new(
        json!({ "connected": false, "note": "not probed yet" }),
    ));
    let shown = state.clone();
    reg.status_provider(
        "threads",
        Arc::new(move || {
            let mut v = shown.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let Some(map) = v.as_object_mut() else {
                return v;
            };
            if let Some(message) = slots
                .error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
            {
                map.insert("seat_view_error".into(), json!(message));
            }
            let refusals = slots.refusals.lock().unwrap_or_else(|e| e.into_inner());
            if !refusals.is_empty() {
                let shown: serde_json::Map<String, serde_json::Value> = refusals
                    .iter()
                    .map(|(seat, message)| (seat.0.clone(), json!(message)))
                    .collect();
                map.insert("seat_refusals".into(), shown.into());
            }
            let lost = slots.lost.lock().unwrap_or_else(|e| e.into_inner());
            if !lost.is_empty() {
                map.insert("seat_lost".into(), json!(*lost));
            }
            v
        }),
    );
    reg.background("threads.connection", move |mut sd| async move {
        loop {
            // This probe carries no reference-bearing payload; capture the current epoch.
            // The production call guard rejects any transition that races this capture.
            let result = match crate::threads::namespace::committed(&root) {
                Ok(marker) => {
                    crate::threads::namespace::EXPECTED_EPOCH
                        .scope(
                            marker.map(|m| m.epoch).unwrap_or_default(),
                            threads.delivery_capability(),
                        )
                        .await
                }
                Err(e) => Err(crate::ports::threads::ThreadsError::Disconnected(format!(
                    "graph-local: {e}"
                ))),
            };
            let v = match result {
                Ok(c) => json!({ "connected": true, "capability": c }),
                Err(e) => json!({ "connected": false, "error": e.to_string() }),
            };
            *state.lock().unwrap_or_else(|e| e.into_inner()) = v;
            tokio::select! {
                _ = sd.wait() => return Ok(()),
                _ = tokio::time::sleep(THREADS_PROBE_PERIOD) => {}
            }
        }
    });
}

/// `writer.resume`: clear a halted writer after a successful probe (recovery plus a journal round-trip).
fn register_writer_commands(reg: &mut Registry, writer: &Arc<WriterCore>) {
    let w = writer.clone();
    reg.command(
        "writer.resume",
        move |_cx: crate::daemon::registry::CommandCtx, _args: serde_json::Value| {
            let w = w.clone();
            async move {
                use crate::daemon::registry::CommandError;
                let report = tokio::task::spawn_blocking(move || w.resume())
                    .await
                    .map_err(|e| CommandError::internal(format!("writer.resume task failed: {e}")))?
                    .map_err(|e| {
                        CommandError::unavailable(format!("probe failed, writer stays halted: {e}"))
                    })?;
                Ok(json!({
                    "was_halted": report.was_halted,
                    "reason": report.reason,
                    "requeued": report.recovery.map(|r| r.requeued).unwrap_or_default(),
                }))
            }
        },
    );
}

/// Status components owned by the composition: `writer`, `reconciler` and `clones` (`transcripts` and `threads` come
/// from their own registrations).
fn register_status(reg: &mut Registry, journal: &Arc<Journal>, store: &Arc<dyn Store>) {
    let j = journal.clone();
    reg.status_provider(
        "writer",
        Arc::new(move || {
            json!({
                "writer_halted": j.meta_get(WRITER_HALTED).ok().flatten(),
                "ops": j.counts().unwrap_or_default(),
            })
        }),
    );
    let j = journal.clone();
    reg.status_provider("reconciler", Arc::new(move || reconciler_status(&j)));
    let store = store.clone();
    let j = journal.clone();
    reg.status_provider(
        "clones",
        Arc::new(move || match store.head() {
            Ok(at) => super::clone_status::clone_status_with_journal(
                &crate::store::tree::CommitView { store: &*store, at },
                &j,
            ),
            Err(e) => json!({ "error": e.to_string() }),
        }),
    );
}

/// The `reconciler` status component: open effects, and every effect that needs a human with its last error.
pub(crate) fn reconciler_status(j: &Journal) -> serde_json::Value {
    use crate::model::effect::EffectStatus::{
        BlockedNeedsHuman, Failed, NeedsRevision, Pending, Unknown,
    };
    let counts = j.effect_status_counts().unwrap_or_default();
    let n = |s| counts.get(&s).copied().unwrap_or(0);
    let needs_rev = n(NeedsRevision);
    let blocked = n(BlockedNeedsHuman);
    let failed = n(Failed);
    let mut attention = if needs_rev + blocked + failed > 0 {
        j.effects_with_status(&[NeedsRevision, BlockedNeedsHuman, Failed])
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    attention.reverse();
    let attention: Vec<_> = attention
        .iter()
        .take(10)
        .map(|e| {
            json!({
                "effect": e.id.to_string(),
                "kind": e.kind.as_str(),
                "object": e.object.to_string(),
                "status": e.status,
                "last_error": e.last_error,
            })
        })
        .collect();
    let pending_notices = j
        .notice_counts()
        .ok()
        .and_then(|c| c.get("pending").copied())
        .unwrap_or(0);
    json!({
        "pending_effects": n(Pending),
        "unknown_effects": n(Unknown),
        "needs_revision_effects": needs_rev,
        "blocked_effects": blocked,
        "failed_effects": failed,
        "pending_notices": pending_notices,
        "attention": attention,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::Notice;
    use crate::model::effect::{EffectKind, EffectRecord, EffectStatus};
    use crate::model::{OpId, SeatId};
    use chrono::TimeZone;

    #[test]
    fn reconciler_status_counts_attention_effects() {
        let t = tempfile::tempdir().unwrap();
        let j = Journal::open(&t.path().join("j.sqlite3")).unwrap();
        let now = chrono::Utc.with_ymd_and_hms(2026, 10, 2, 12, 0, 0).unwrap();
        let op = OpId::new();
        let mut first = None;
        for (i, (status, err)) in [
            (EffectStatus::Failed, Some("boom")),
            (EffectStatus::BlockedNeedsHuman, None),
            (EffectStatus::NeedsRevision, Some("occupant busy")),
        ]
        .into_iter()
        .enumerate()
        {
            let object = SeatId::new().to_any();
            let e = EffectRecord {
                id: EffectRecord::identity(&op, &object, &EffectKind::CreateTab, 1),
                op: op.clone(),
                object,
                kind: EffectKind::CreateTab,
                object_rev: 1,
                fencing_rev: 1,
                status,
                predicted: vec![],
                nonce_label: None,
                attempts: 1,
                last_error: err.map(str::to_owned),
                updated_at: now + chrono::Duration::seconds(i as i64),
                sched: Default::default(),
            };
            let n = Notice {
                key: format!("k{i}"),
                effect: e.id.clone(),
                op: op.clone(),
                severity: crate::ports::threads::Severity::Warn,
                text: "t".into(),
                state: "pending".into(),
                attempts: 0,
                last_error: None,
                next_at: None,
            };
            j.upsert_effect_with_notice(&e, &n).unwrap();
            if i == 0 {
                first = Some(n.key);
            }
        }
        j.notice_done(&first.unwrap(), "delivered", now).unwrap();
        j.notice_done("k1", "delivered", now).unwrap();
        let v = reconciler_status(&j);
        assert_eq!(v["failed_effects"], 1);
        assert_eq!(v["blocked_effects"], 1);
        assert_eq!(v["needs_revision_effects"], 1);
        assert_eq!(v["pending_notices"], 1);
        let a = v["attention"].as_array().unwrap();
        let rows: Vec<_> = a
            .iter()
            .map(|r| (r["status"].as_str().unwrap(), r["last_error"].as_str()))
            .collect();
        assert_eq!(
            rows,
            [
                ("needs_revision", Some("occupant busy")),
                ("blocked_needs_human", None),
                ("failed", Some("boom"))
            ],
            "newest first, with last_error"
        );
    }
}
