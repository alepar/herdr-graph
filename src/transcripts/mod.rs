//! Native sessions, transcript coverage, processing requests (spec §8). Owned by hg-zmi.12.
//!
//! * `coverage` — order-independent byte-range arithmetic;
//! * `mutations` — the `bookkeeping.*` kinds for `tr_` / `rq_` records;
//! * `requests` — summarizer destination, file facts, `request list` rows;
//! * `delivery` — fallback / service-ACK adapters and the `DeliverRequest` effect family;
//! * `capture` — `session-report` and the `session.report` IPC command;
//! * `watcher` — daemon loop tracking transcript files (resume appends, replaced files);
//! * `liveness` — daemon-owned scan: redeliver, remind, retry (spec §8.2).
//!
//! This module is the `Transcripts` service that ties them to the writer, the reconciler and the threads port.
pub mod capture;
pub mod coverage;
pub mod delivery;
pub mod liveness;
pub mod mutations;
pub mod requests;
#[cfg(test)]
mod tests;
pub mod watcher;

pub use coverage::{align_end, gaps, merge_coverage};
pub use mutations::register_mutations;

use crate::daemon::registry::{CallerInfo, CommandCtx, CommandError, Registry, Shutdown};
use crate::journal::Journal;
use crate::model::change::ChangeRequest;
use crate::model::effective::resolve_in;
use crate::model::operation::OpState;
use crate::model::request::{ProcessingRequest, RequestStatus};
use crate::model::{AnyId, ByteRange, CloneId, NsId, OpId, RequestId, SeatId, TranscriptId};
use crate::observe::SessionEnded;
use crate::ports::clock::Clock;
use crate::ports::store::{Store, StoreError};
use crate::ports::threads::{OpKey, Severity, ThreadRef, ThreadsPort};
use crate::ports::writer::Writer;
use crate::reconcile::Reconciler;
use crate::store::layout;
use crate::store::tree::CommitView;
use crate::threads::PaneSeatMap;
use crate::threads::effects::Graph;
use delivery::{DeliveryCore, DeliveryExecutor, DeliverySource};
use mutations::{bookkeeping_request, is_merged};
#[cfg(test)]
use requests::resolve_destination;
use requests::{Destination, DestinationCache, ListFilter};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::broadcast;

/// Timers and thresholds of the daemon loops (spec §8.2); tests shrink the waits.
#[derive(Debug, Clone)]
pub struct Tuning {
    pub watch_interval: Duration,
    pub liveness_interval: Duration,
    /// Delivered but not ACKed this long: one reminder `Notify{Warn}`.
    pub remind_after: chrono::Duration,
    /// ACKed but not completed this long: a new delivery marked `retry` under a fresh op key.
    pub retry_after: chrono::Duration,
    /// How long a bookkeeping write may take to reach a terminal state.
    pub commit_timeout: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            watch_interval: Duration::from_secs(30),
            liveness_interval: Duration::from_secs(10 * 60),
            remind_after: chrono::Duration::minutes(30),
            retry_after: chrono::Duration::hours(6),
            commit_timeout: Duration::from_secs(30),
        }
    }
}

pub struct Transcripts {
    pub(crate) store: Arc<dyn Store>,
    pub(crate) writer: Arc<dyn Writer>,
    pub(crate) journal: Arc<Journal>,
    pub(crate) reconciler: Arc<Reconciler>,
    pub(crate) threads: Arc<dyn ThreadsPort>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) core: Arc<DeliveryCore>,
    session_ended: Mutex<Option<broadcast::Receiver<SessionEnded>>>,
    tuning: RwLock<Tuning>,
    /// Serializes spool ingestion (the loop and every live `session.report`) and remembers which spooled
    /// reports already have an admitted op.
    spool_lock: tokio::sync::Mutex<capture::SpoolState>,
}

/// Seat or clone that reported a result.
fn caller_object(g: &Graph, caller: &CallerInfo) -> Option<AnyId> {
    if let Some(c) = caller
        .graph_clone
        .as_deref()
        .and_then(|c| CloneId::parse(c).ok())
        .filter(|c| g.clones.contains_key(c))
    {
        return Some(c.to_any());
    }
    if let Some(s) = caller
        .graph_seat
        .as_deref()
        .and_then(|s| SeatId::parse(s).ok())
        .filter(|s| g.seats.contains_key(s))
    {
        return Some(s.to_any());
    }
    caller
        .pane_id
        .as_deref()
        .and_then(|p| g.clone_for_pane(p))
        .map(|c| c.id.to_any())
}

/// Journal meta: the launch export a check-in from `clone`'s pane lacked (spec §5).
pub(crate) fn export_rejected_key(clone: &CloneId) -> String {
    format!("export_rejected:{clone}")
}

const EXPORT_REMEDY: &str = "the pane's shell did not apply the graph's launch export; relaunch the agent from a shell that accepts \"export K=V\" (bash, zsh, sh or fish)";

impl Transcripts {
    pub fn new(
        store: Arc<dyn Store>,
        writer: Arc<dyn Writer>,
        reconciler: Arc<Reconciler>,
        threads: Arc<dyn ThreadsPort>,
        mapping: Arc<dyn PaneSeatMap>,
        clock: Arc<dyn Clock>,
        session_ended: Option<broadcast::Receiver<SessionEnded>>,
    ) -> Arc<Self> {
        let journal = reconciler.journal().clone();
        Arc::new(Self {
            store,
            writer,
            journal,
            reconciler,
            core: Arc::new(DeliveryCore::new(threads.clone(), mapping)),
            threads,
            clock,
            session_ended: Mutex::new(session_ended),
            tuning: RwLock::new(Tuning::default()),
            spool_lock: tokio::sync::Mutex::new(capture::SpoolState::default()),
        })
    }

    pub fn set_tuning(&self, t: Tuning) {
        *self.tuning.write().unwrap_or_else(|e| e.into_inner()) = t;
    }

    pub(crate) fn tuning(&self) -> Tuning {
        self.tuning
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(crate) fn view(&self) -> Result<CommitView<'_>, StoreError> {
        Ok(CommitView {
            store: &*self.store,
            at: self.store.head()?,
        })
    }

    /// Admit a bookkeeping write and wait for it to commit. A rejection is the caller's error.
    pub(crate) async fn commit(&self, request: ChangeRequest) -> Result<OpId, CommandError> {
        let op = self
            .writer
            .admit(request)
            .map_err(|e| CommandError::unavailable(e.to_string()))?;
        self.wait_committed(op).await
    }

    /// Wait for an admitted op to commit (see [`Self::commit`]).
    pub(crate) async fn wait_committed(&self, op: OpId) -> Result<OpId, CommandError> {
        // Inside a CLI request this is the request deadline; internal callers keep `commit_timeout`.
        const BACKOFF_MS: [u64; 4] = [5, 10, 25, 50];
        let deadline = crate::daemon::budget::wait_until(self.tuning().commit_timeout);
        let mut step = 0usize;
        loop {
            match self.writer.status(&op) {
                Ok(Some(OpState::Committed)) => return Ok(op),
                Ok(Some(state @ (OpState::Admitted | OpState::Applying))) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(CommandError::still_running(&op, state));
                    }
                }
                Ok(Some(state)) => {
                    let why = self
                        .journal
                        .get(&op)
                        .ok()
                        .flatten()
                        .and_then(|r| r.rejection)
                        .map(|r| format!("{}: {}", r.reason, r.explanation))
                        .unwrap_or_else(|| format!("{state:?}"));
                    return Err(CommandError::rejected(why));
                }
                Ok(None) => {
                    return Err(CommandError::internal(format!(
                        "{op} vanished from the journal"
                    )));
                }
                Err(e) => return Err(CommandError::unavailable(e.to_string())),
            }
            let delay = Duration::from_millis(BACKOFF_MS[step.min(BACKOFF_MS.len() - 1)]);
            step += 1;
            tokio::time::sleep(delay).await;
        }
    }

    // -----------------------------------------------------------------------------------------
    // request creation
    // -----------------------------------------------------------------------------------------

    /// A native session ended (or changed): create the request for the bytes nothing covers yet when the
    /// source seat's effective `summaries` is true (spec §8.2).
    pub async fn on_session_ended(&self, ev: SessionEnded) {
        if let Err(e) = self.session_ended_inner(&ev).await {
            eprintln!(
                "herdr-graph: transcripts: request for {} failed: {}",
                ev.ns, e.message
            );
        }
    }

    async fn session_ended_inner(&self, ev: &SessionEnded) -> Result<(), CommandError> {
        let (summaries, path) = {
            let view = self.view().map_err(internal)?;
            let g = Graph::load(&view).map_err(internal)?;
            let Some(seat) = g.seats.get(&ev.seat) else {
                return Ok(());
            };
            let summaries = resolve_in(&view, seat).map_err(internal)?.summaries;
            let from_record = g
                .clones
                .get(&ev.clone)
                .and_then(|c| c.sessions.iter().find(|s| s.id == ev.ns))
                .and_then(|s| s.transcript_path.clone());
            (summaries, ev.transcript_path.clone().or(from_record))
        };
        if !summaries {
            return Ok(());
        }
        self.request_for(&ev.clone, &ev.ns, path, None, false).await
    }

    /// Create the request for `[covered_end, current_size)` of the transcript at `path`. `tr` pins an existing
    /// transcript record (resume appends); `force_new` starts a fresh one (the file was replaced).
    pub(crate) async fn request_for(
        &self,
        clone: &CloneId,
        ns: &NsId,
        path: Option<PathBuf>,
        tr: Option<&TranscriptId>,
        force_new: bool,
    ) -> Result<(), CommandError> {
        let mut force_new = force_new;
        let mut size = None;
        if let Some(p) = &path
            && let Ok(state) = requests::stat_file(p)
        {
            force_new |= self.note_identity(p, &state);
            size = Some(state.aligned);
        }
        let args = json!({
            "clone": clone, "ns": ns, "path": path, "size": size, "summaries": true,
            "force_new": force_new, "tr": tr,
        });
        self.commit(bookkeeping_request("request_create", args))
            .await?;
        self.process_pending().await;
        Ok(())
    }

    /// Re-request an explicit byte range of a transcript (a gap): same dedup and merge rules.
    pub async fn create_request_for_range(
        &self,
        tr: &TranscriptId,
        range: ByteRange,
    ) -> Result<(), CommandError> {
        let (clone, ns, path) = {
            let view = self.view().map_err(internal)?;
            let loc = layout::locate(&view, &tr.to_any())
                .map_err(internal)?
                .ok_or_else(|| CommandError::bad_request(format!("unknown transcript {tr}")))?;
            let rec: crate::model::transcript::TranscriptRecord =
                crate::store::record::read_toml(&view, &loc.record_path)
                    .map_err(internal)?
                    .ok_or_else(|| CommandError::bad_request(format!("unknown transcript {tr}")))?;
            (rec.clone, rec.native_session, rec.transcript_path)
        };
        let args = json!({
            "clone": clone, "ns": ns, "path": path, "size": range.end, "summaries": true, "range": range, "tr": tr,
        });
        self.commit(bookkeeping_request("request_create", args))
            .await?;
        self.process_pending().await;
        Ok(())
    }

    /// Identity of the transcript file (device + inode) as last seen; true when it changed (replaced file).
    pub(crate) fn note_identity(&self, path: &Path, state: &requests::FileState) -> bool {
        let key = format!("transcripts:ident:{}", path.display());
        let now = state.identity();
        let last = match self.journal.meta_swap(&key, &now) {
            Ok(last) => last,
            Err(e) => {
                eprintln!(
                    "herdr-graph: transcripts: recording identity of {} failed: {e}",
                    path.display()
                );
                return false;
            }
        };
        last.is_some_and(|l| l != now)
    }

    // -----------------------------------------------------------------------------------------
    // routing of pending requests
    // -----------------------------------------------------------------------------------------

    /// For every pending request: an active summarizer without an occupant is relaunched through the
    /// reconciler (authority: the op that activated it); a request with no way to be delivered is flagged
    /// `undeliverable` and the teamspace channel is told once; a request that became deliverable loses the flag.
    pub async fn process_pending(&self) {
        if let Err(e) = self.process_pending_inner().await {
            eprintln!(
                "herdr-graph: transcripts: routing pending requests failed: {}",
                e.message
            );
        }
    }

    async fn process_pending_inner(&self) -> Result<(), CommandError> {
        struct Work {
            epoch: String,
            rq: ProcessingRequest,
            dest: Destination,
            teamspace_thread: Option<ThreadRef>,
        }
        let work: Vec<Work> = {
            let view = self.view().map_err(internal)?;
            let g = Graph::load(&view).map_err(internal)?;
            let transcripts: BTreeMap<TranscriptId, crate::model::transcript::TranscriptRecord> =
                layout::list_transcripts(&view)
                    .map_err(internal)?
                    .into_iter()
                    .map(|(_, t)| (t.id.clone(), t))
                    .collect();
            let mut dests = DestinationCache::new(&g, &view);
            let mut out = Vec::new();
            for (_, rq) in layout::list_requests(&view).map_err(internal)? {
                if rq.status != RequestStatus::Pending || is_merged(&rq) || rq.unresolved.is_some()
                {
                    continue;
                }
                let Some(tr) = transcripts.get(&rq.transcript) else {
                    continue;
                };
                let dest = dests.resolve(&tr.seat).map_err(internal)?;
                let teamspace_thread = g
                    .seats
                    .get(&tr.seat)
                    .and_then(|s| g.teamspaces.get(&s.teamspace))
                    .and_then(|t| t.channel.thread_id.clone())
                    .map(ThreadRef);
                out.push(Work {
                    epoch: g.epoch.clone(),
                    rq,
                    dest,
                    teamspace_thread,
                });
            }
            out
        };
        for w in work {
            crate::threads::namespace::EXPECTED_EPOCH
                .scope(w.epoch.clone(), async {
                    match &w.dest {
                        Destination::Ready { .. } | Destination::Relaunch { .. } => {
                            if w.rq.undeliverable.is_some() {
                                self.commit(bookkeeping_request(
                                    "request_delivery",
                                    json!({ "rq": w.rq.id, "clear_undeliverable": true }),
                                ))
                                .await?;
                            }
                            if let Destination::Relaunch {
                                clone, authority, ..
                            } = &w.dest
                                && let Err(e) = self.reconciler.request_relaunch(clone, authority)
                            {
                                eprintln!(
                                    "herdr-graph: transcripts: cannot relaunch summarizer clone {clone}: {e:#}"
                                );
                            }
                        }
                        Destination::Undeliverable { reason, .. } => {
                            if w.rq.undeliverable.as_deref() != Some(*reason) {
                                self.commit(bookkeeping_request(
                                    "request_delivery",
                                    json!({ "rq": w.rq.id, "undeliverable": reason }),
                                ))
                                .await?;
                            }
                            self.notify_undeliverable_once(&w.epoch, &w.rq.id, reason, w.teamspace_thread.as_ref())
                                .await;
                        }
                    }
                    Ok::<_, CommandError>(())
                })
                .await?;
        }
        Ok(())
    }

    async fn notify_undeliverable_once(
        &self,
        epoch: &str,
        rq: &RequestId,
        reason: &str,
        thread: Option<&ThreadRef>,
    ) {
        let key = crate::threads::namespace::salt(
            epoch,
            &format!("transcripts:undeliverable_notified:{rq}"),
        );
        if self.journal.meta_get(&key).ok().flatten().is_some() {
            return;
        }
        let Some(thread) = thread else { return };
        let body = format!(
            "transcript request {rq} is undeliverable ({reason}); it stays pending until a summarizer is available."
        );
        let op_key = OpKey(crate::threads::namespace::salt(
            epoch,
            &format!("undeliverable:{rq}"),
        ));
        match self
            .threads
            .notify(thread, Severity::Warn, &body, &op_key)
            .await
        {
            Ok(()) => {
                let _ = self.journal.meta_set(&key, "1");
            }
            Err(e) => eprintln!("herdr-graph: transcripts: cannot notify about {rq}: {e}"),
        }
    }

    // -----------------------------------------------------------------------------------------
    // registration
    // -----------------------------------------------------------------------------------------

    /// Delivery effect source and executor with the reconciler.
    pub fn register_with(&self, reconciler: &Reconciler) {
        reconciler.register_source(Arc::new(DeliverySource));
        reconciler.register_executor(Arc::new(DeliveryExecutor::new(self.core.clone())));
    }

    /// IPC commands `request.list|ack|complete` and `session.report`, and the `transcripts` status component.
    pub fn register_commands(self: &Arc<Self>, reg: &mut Registry) {
        let me = self.clone();
        reg.command(
            "request.list",
            move |_cx: CommandCtx, args: serde_json::Value| {
                let me = me.clone();
                async move { me.cmd_list(args) }
            },
        );
        let me = self.clone();
        reg.command(
            "request.ack",
            move |_cx: CommandCtx, args: serde_json::Value| {
                let me = me.clone();
                async move { me.cmd_ack(args).await }
            },
        );
        let me = self.clone();
        reg.command(
            "request.complete",
            move |cx: CommandCtx, args: serde_json::Value| {
                let me = me.clone();
                async move { me.cmd_complete(cx.caller, args).await }
            },
        );
        let me = self.clone();
        reg.command(
            "session.report",
            move |cx: CommandCtx, args: serde_json::Value| {
                let me = me.clone();
                async move { me.session_report_live(cx.caller, args).await }
            },
        );
        let me = self.clone();
        reg.status_provider("transcripts", Arc::new(move || me.status_json()));
    }

    /// Background loops: `SessionEnded` consumer, transcript watcher, liveness scan.
    pub fn register_loops(self: &Arc<Self>, reg: &mut Registry) {
        let me = self.clone();
        reg.background("transcripts.session_ended", move |sd| async move {
            me.run_session_ended(sd).await
        });
        let me = self.clone();
        reg.background("transcripts.watcher", move |sd| async move {
            me.run_watcher(sd).await
        });
        let me = self.clone();
        reg.background("transcripts.liveness", move |sd| async move {
            me.run_liveness(sd).await
        });
        let me = self.clone();
        reg.background("transcripts.spool", move |sd| async move {
            me.run_spool(sd).await
        });
    }

    async fn run_session_ended(self: Arc<Self>, mut sd: Shutdown) -> anyhow::Result<()> {
        let rx = self
            .session_ended
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(mut rx) = rx else {
            sd.wait().await;
            return Ok(());
        };
        loop {
            tokio::select! {
                _ = sd.wait() => return Ok(()),
                ev = rx.recv() => match ev {
                    Ok(ev) => self.on_session_ended(ev).await,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        eprintln!("herdr-graph: transcripts: missed {n} session-ended events; the watcher and liveness scans catch up");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        sd.wait().await;
                        return Ok(());
                    }
                },
            }
        }
    }

    async fn run_watcher(self: Arc<Self>, mut sd: Shutdown) -> anyhow::Result<()> {
        loop {
            tokio::select! {
                _ = sd.wait() => return Ok(()),
                _ = tokio::time::sleep(self.tuning().watch_interval) => {}
            }
            if let Err(e) = self.watch_once().await {
                eprintln!(
                    "herdr-graph: transcripts: watcher pass failed: {}",
                    e.message
                );
            }
        }
    }

    async fn run_liveness(self: Arc<Self>, mut sd: Shutdown) -> anyhow::Result<()> {
        // The "on daemon start" pass: the writer loop runs by now, so recovered requests can commit.
        if let Err(e) = self.recover_session_requests().await {
            eprintln!(
                "herdr-graph: transcripts: session-end recovery failed: {}",
                e.message
            );
        }
        loop {
            tokio::select! {
                _ = sd.wait() => return Ok(()),
                _ = tokio::time::sleep(self.tuning().liveness_interval) => {}
            }
            if let Err(e) = self.liveness_scan().await {
                eprintln!(
                    "herdr-graph: transcripts: liveness scan failed: {}",
                    e.message
                );
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // commands
    // -----------------------------------------------------------------------------------------

    fn cmd_list(&self, args: serde_json::Value) -> Result<serde_json::Value, CommandError> {
        let filter: ListFilter = serde_json::from_value(args).unwrap_or_default();
        let view = self.view().map_err(internal)?;
        let rows = requests::list_view(&view, filter).map_err(internal)?;
        Ok(json!({ "requests": rows }))
    }

    fn request_arg(args: &serde_json::Value) -> Result<RequestId, CommandError> {
        let raw = args
            .get("request")
            .and_then(|v| v.as_str())
            .ok_or_else(|| CommandError::bad_request("needs {request}"))?;
        RequestId::parse(raw).map_err(|e| CommandError::bad_request(e.to_string()))
    }

    async fn cmd_ack(&self, args: serde_json::Value) -> Result<serde_json::Value, CommandError> {
        let rq = Self::request_arg(&args)?;
        let at = self.clock.now();
        let epoch =
            crate::threads::namespace::epoch(&self.view().map_err(internal)?).map_err(internal)?;
        let mut request = bookkeeping_request("request_ack", json!({ "rq": rq, "at": at }));
        crate::threads::namespace::stamp(&mut request.args, &epoch);
        self.commit(request).await?;
        Ok(json!({ "request": rq, "status": "dispatched" }))
    }

    async fn cmd_complete(
        &self,
        caller: CallerInfo,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, CommandError> {
        let rq = Self::request_arg(&args)?;
        let (output, summary_b64) = (
            args.get("output").and_then(|v| v.as_str()),
            args.get("summary_b64").and_then(|v| v.as_str()),
        );
        if output.is_some() == summary_b64.is_some() {
            return Err(CommandError::bad_request(
                "needs exactly one of {output} or {summary_b64}",
            ));
        }
        if let Some(b64) = summary_b64 {
            crate::model::b64::b64_decode(b64)
                .map_err(|e| CommandError::bad_request(format!("summary_b64: {e}")))?;
        }
        let covered: ByteRange =
            serde_json::from_value(args.get("covered").cloned().unwrap_or_default())
                .map_err(|e| CommandError::bad_request(format!("covered: {e}")))?;
        if covered.start > covered.end {
            return Err(CommandError::bad_request(
                "covered start must not exceed its end",
            ));
        }
        let reported_by = {
            let view = self.view().map_err(internal)?;
            let g = Graph::load(&view).map_err(internal)?;
            match caller_object(&g, &caller) {
                Some(o) => o,
                // A human at a terminal: attribute to the source seat the request is about.
                None => {
                    let req_loc = layout::locate(&view, &rq.to_any())
                        .map_err(internal)?
                        .ok_or_else(|| CommandError::rejected(format!("{rq} does not exist")))?;
                    let req: ProcessingRequest =
                        crate::store::record::read_toml(&view, &req_loc.record_path)
                            .map_err(internal)?
                            .ok_or_else(|| {
                                CommandError::rejected(format!("{rq} does not exist"))
                            })?;
                    let tr_loc = layout::locate(&view, &req.transcript.to_any())
                        .map_err(internal)?
                        .ok_or_else(|| {
                            CommandError::rejected(format!("{} does not exist", req.transcript))
                        })?;
                    let tr: crate::model::transcript::TranscriptRecord =
                        crate::store::record::read_toml(&view, &tr_loc.record_path)
                            .map_err(internal)?
                            .ok_or_else(|| {
                                CommandError::rejected(format!("{} does not exist", req.transcript))
                            })?;
                    tr.seat.to_any()
                }
            }
        };
        let at = self.clock.now();
        let mut book =
            json!({ "rq": rq, "covered": covered, "reported_by": reported_by, "at": at });
        match (output, summary_b64) {
            (Some(o), _) => book["output_ref"] = json!(o),
            (_, Some(b)) => book["summary_b64"] = json!(b),
            _ => {}
        }
        self.commit(bookkeeping_request("request_complete", book))
            .await?;
        Ok(json!({ "request": rq, "status": "completed" }))
    }

    /// Each clone whose last check-in lacked a variable the launch exported, with the remedy.
    fn export_rejections(&self) -> Vec<serde_json::Value> {
        self.journal
            .meta_prefix("export_rejected:")
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(k, raw)| {
                let id = k.strip_prefix("export_rejected:")?;
                let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
                Some(json!({
                    "clone": id, "pane": v["pane"], "missing": v["missing"], "remedy": EXPORT_REMEDY,
                }))
            })
            .collect()
    }

    fn status_json(&self) -> serde_json::Value {
        let Ok(view) = self.view() else {
            return json!({ "error": "no committed head" });
        };
        let Ok(all) = layout::list_requests(&view) else {
            return json!({ "error": "cannot list requests" });
        };
        let (mut pending, mut dispatched, mut unresolved, mut completed) = (0, 0, 0, 0);
        let mut undeliverable = Vec::new();
        for (_, r) in all {
            match r.status {
                RequestStatus::Pending | RequestStatus::Delivered => pending += 1,
                RequestStatus::Dispatched => dispatched += 1,
                RequestStatus::Completed => completed += 1,
                RequestStatus::Unresolved if !is_merged(&r) => unresolved += 1,
                RequestStatus::Unresolved => {}
            }
            if let Some(why) = &r.undeliverable {
                undeliverable.push(json!({ "request": r.id, "reason": why }));
            }
        }
        let export_rejected = self.export_rejections();
        json!({
            "export_rejected": export_rejected,
            "delivery": "fallback: ACK lives in graph, not threads (unless the threads-service-ack path is active)",
            "pending": pending, "dispatched": dispatched, "unresolved": unresolved, "completed": completed,
            "undeliverable": undeliverable,
        })
    }
}

pub(crate) fn internal(e: impl std::fmt::Display) -> CommandError {
    CommandError::internal(e.to_string())
}
