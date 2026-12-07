//! Request delivery (spec §7.4, §8.2): the capability-chosen adapter, the `DeliverRequest` effect source and
//! executor, and the shared delivery routine the liveness scan reuses.
//!
//! `NotifyFallback` (default): `Notify{Warn}` on the summarizer seat channel naming the request; the summarizer
//! ACKs with `herdr-graph request ack`. `ServiceAck` (cargo feature `threads-service-ack`): an ACK-required
//! `send_request` whose receipts the liveness scan polls. Neither ever completes a request.
use super::mutations::{bookkeeping_request, is_merged};
use super::requests::{Destination, DestinationCache, resolve_destination};
use crate::model::effect::{EffectKind, EffectRecord, EffectStatus};
use crate::model::request::{DeliveryAttempt, ProcessingRequest, RequestStatus};
use crate::model::transcript::TranscriptRecord;
use crate::model::{ByteRange, HerdrPaneId, RequestId, Timestamp, TranscriptId};
use crate::ports::store::StoreError;
use crate::ports::threads::{DeliveryCapability, OpKey, Severity, ThreadRef, ThreadsPort};
use crate::ports::writer::Writer;
use crate::reconcile::{DiffCx, EffectExecutor, EffectSource, ExecCx, ExecOutcome, PlannedEffect};
use crate::store::layout;
use crate::store::tree::TreeRead;
use crate::threads::PaneSeatMap;
use crate::threads::effects::{Graph, port_outcome};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Everything a delivery needs, read from the committed tree before any await.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub epoch: String,
    pub rq: RequestId,
    /// Delivery attempts already recorded; the next attempt's number.
    pub n: usize,
    pub transcript: TranscriptId,
    pub path: PathBuf,
    pub range: ByteRange,
    pub source_seat: String,
    pub thread: Option<ThreadRef>,
    #[cfg_attr(not(feature = "threads-service-ack"), allow(dead_code))]
    pub panes: Vec<HerdrPaneId>,
}

impl Prepared {
    pub fn op_key(&self) -> OpKey {
        OpKey(crate::threads::namespace::salt(
            &self.epoch,
            &format!("deliver:{}:{}", self.rq, self.n),
        ))
    }

    /// The fallback notification text.
    pub fn body(&self, retry: bool) -> String {
        let (rq, ByteRange { start, end }) = (&self.rq, self.range);
        format!(
            "{}transcript request {rq}: {} bytes {start}-{end} from seat {}. Run: herdr-graph request ack {rq} when \
             dispatched; herdr-graph request complete {rq} --output <path> --covered {start}-{end} when done.",
            if retry { "RETRY " } else { "" },
            self.path.display(),
            self.source_seat,
        )
    }
}

/// Build `Prepared` from already-loaded graph, transcript and destination.
pub(crate) fn prepare_with(
    g: &Graph,
    tr: &TranscriptRecord,
    dest: Destination,
    rq: &ProcessingRequest,
) -> Result<Prepared, ExecOutcome> {
    let source_seat = tr
        .capture_attribution
        .as_ref()
        .map(|capture| capture.seat_name.clone())
        .unwrap_or_else(|| format!("{} (capture name unknown)", tr.seat));
    match dest {
        Destination::Ready { thread, panes, .. } => Ok(Prepared {
            epoch: g.epoch.clone(),
            rq: rq.id.clone(),
            n: rq.delivery.attempts.len(),
            transcript: tr.id.clone(),
            path: tr.transcript_path.clone(),
            range: rq.range,
            source_seat,
            thread,
            panes,
        }),
        Destination::Relaunch { .. } => Err(ExecOutcome::Deferred(
            "summarizer has no occupant yet".into(),
        )),
        Destination::Undeliverable { reason, .. } => Err(ExecOutcome::Deferred(reason.into())),
    }
}

/// Read what delivering `rq` needs. `Err` is the outcome when it cannot be delivered now.
pub fn prepare(tree: &dyn TreeRead, rq: &ProcessingRequest) -> Result<Prepared, ExecOutcome> {
    let read = |e: StoreError| ExecOutcome::Transient(format!("cannot read the graph: {e}"));
    let g = Graph::load(tree).map_err(read)?;
    let loc = layout::locate(tree, &rq.transcript.to_any())
        .map_err(read)?
        .ok_or(ExecOutcome::Obsolete)?;
    let tr = crate::store::record::read_toml::<TranscriptRecord>(tree, &loc.record_path)
        .map_err(read)?
        .ok_or(ExecOutcome::Obsolete)?;
    let dest = resolve_destination(&g, tree, &tr.seat).map_err(read)?;
    prepare_with(&g, &tr, dest, rq)
}

/// Sends requests through the threads port and records each attempt.
pub struct DeliveryCore {
    pub(crate) threads: Arc<dyn ThreadsPort>,
    #[cfg_attr(not(feature = "threads-service-ack"), allow(dead_code))]
    pub(crate) mapping: Arc<dyn PaneSeatMap>,
}

impl DeliveryCore {
    pub fn new(threads: Arc<dyn ThreadsPort>, mapping: Arc<dyn PaneSeatMap>) -> Self {
        Self { threads, mapping }
    }

    /// Deliver one attempt (fresh op key per attempt number) and record it as a bookkeeping write that only
    /// applies while the attempt count is still `p.n`, so a duplicate delivery of the same attempt is a no-op.
    pub async fn deliver(
        &self,
        p: &Prepared,
        writer: &dyn Writer,
        now: Timestamp,
        retry: bool,
    ) -> ExecOutcome {
        crate::threads::namespace::EXPECTED_EPOCH
            .scope(p.epoch.clone(), self.deliver_scoped(p, writer, now, retry))
            .await
    }
    async fn deliver_scoped(
        &self,
        p: &Prepared,
        writer: &dyn Writer,
        now: Timestamp,
        retry: bool,
    ) -> ExecOutcome {
        let Some(thread) = p.thread.clone() else {
            return ExecOutcome::Deferred("summarizer channel not created yet".into());
        };
        let capability = match self.threads.delivery_capability().await {
            Ok(c) => c,
            Err(e) => return port_outcome(e),
        };
        let op_key = p.op_key();
        let message_id = match self.send(capability, &thread, p, &op_key, retry).await {
            Ok(m) => m,
            Err(o) => return o,
        };
        let attempt = DeliveryAttempt {
            op_key: op_key.0.clone(),
            message_id,
            at: now,
            retry,
        };
        let request = bookkeeping_request(
            "request_delivery",
            serde_json::json!({ "rq": p.rq, "expect_attempts": p.n, "attempt": attempt }),
        );
        match writer.admit(request) {
            Ok(_) => ExecOutcome::Done,
            Err(e) => ExecOutcome::Transient(format!("bookkeeping write: {e}")),
        }
    }

    async fn send(
        &self,
        capability: DeliveryCapability,
        thread: &ThreadRef,
        p: &Prepared,
        op_key: &OpKey,
        retry: bool,
    ) -> Result<Option<String>, ExecOutcome> {
        match capability {
            #[cfg(feature = "threads-service-ack")]
            DeliveryCapability::ServiceAck => {
                let mut recipients = Vec::new();
                for pane in &p.panes {
                    match self.mapping.seat_for(pane).await {
                        Ok(Some(seat)) => recipients.push(seat),
                        Ok(None) => {}
                        Err(e) => return Err(port_outcome(e)),
                    }
                }
                if recipients.is_empty() {
                    return Err(ExecOutcome::Deferred(
                        "summarizer panes are not threads seats yet".into(),
                    ));
                }
                let id = self
                    .threads
                    .send_request(thread, &recipients, &p.body(retry), op_key)
                    .await
                    .map_err(port_outcome)?;
                Ok(Some(id.0))
            }
            _ => {
                self.threads
                    .notify(thread, Severity::Warn, &p.body(retry), op_key)
                    .await
                    .map_err(port_outcome)?;
                Ok(None)
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// reconciler effect family
// ---------------------------------------------------------------------------------------------

/// One `DeliverRequest` effect per request that is pending, undelivered and has a ready destination. The
/// effect identity folds in the attempt number, so a recorded attempt ends the want and a retry is a new one.
pub struct DeliverySource;

impl EffectSource for DeliverySource {
    fn effects(&self, cx: &DiffCx<'_>) -> Vec<PlannedEffect> {
        let requests = match layout::list_requests(cx.tree) {
            Ok(r) => r,
            Err(e) => {
                eprintln!(
                    "herdr-graph: transcripts: cannot list requests at {}: {e}",
                    cx.head.0
                );
                return Vec::new();
            }
        };
        let pending: Vec<ProcessingRequest> = requests
            .into_iter()
            .map(|(_, r)| r)
            .filter(|r| {
                r.status == RequestStatus::Pending && !is_merged(r) && r.unresolved.is_none()
            })
            .collect();
        if pending.is_empty() {
            return Vec::new();
        }
        let Ok(g) = Graph::load(cx.tree) else {
            return Vec::new();
        };
        let Ok(transcript_list) = layout::list_transcripts(cx.tree) else {
            return Vec::new();
        };
        let transcripts: BTreeMap<TranscriptId, TranscriptRecord> = transcript_list
            .into_iter()
            .map(|(_, t)| (t.id.clone(), t))
            .collect();
        let mut dests = DestinationCache::new(&g, cx.tree);
        let mut out = Vec::new();
        for rq in pending {
            let Some(tr) = transcripts.get(&rq.transcript) else {
                continue;
            };
            if !matches!(dests.resolve(&tr.seat), Ok(Destination::Ready { .. })) {
                continue;
            }
            let object = rq.id.to_any();
            let kind = EffectKind::DeliverRequest;
            let n = rq.delivery.attempts.len() as u64;
            out.push(PlannedEffect {
                record: EffectRecord {
                    id: EffectRecord::identity(
                        &rq.created_by_op,
                        &object,
                        &kind,
                        crate::threads::effects::epoch_rev(&g.epoch, n),
                    ),
                    op: rq.created_by_op.clone(),
                    object,
                    kind,
                    object_rev: n,
                    fencing_rev: n,
                    status: EffectStatus::Pending,
                    predicted: vec![],
                    nonce_label: crate::threads::effects::epoch_label(&g.epoch),
                    attempts: 0,
                    last_error: None,
                    updated_at: cx.now,
                    sched: Default::default(),
                },
                deps: vec![],
            });
        }
        out
    }
}

pub struct DeliveryExecutor {
    core: Arc<DeliveryCore>,
}

impl DeliveryExecutor {
    pub fn new(core: Arc<DeliveryCore>) -> Self {
        Self { core }
    }
}

#[async_trait::async_trait]
impl EffectExecutor for DeliveryExecutor {
    fn handles(&self, kind: &EffectKind) -> bool {
        *kind == EffectKind::DeliverRequest
    }

    async fn execute(&self, cx: &ExecCx<'_>, e: &EffectRecord) -> ExecOutcome {
        let epoch = match crate::threads::namespace::epoch(cx.tree) {
            Ok(e) => e,
            Err(e) => return ExecOutcome::Failed(e.to_string()),
        };
        if e.nonce_label != crate::threads::effects::epoch_label(&epoch) {
            return ExecOutcome::Obsolete;
        }
        let prepared = {
            let Ok(rq_id) = RequestId::parse(e.object.as_str()) else {
                return ExecOutcome::Failed(format!("{} is not a request id", e.object));
            };
            let path = match layout::locate(cx.tree, &rq_id.to_any()) {
                Ok(Some(loc)) => loc.record_path,
                Ok(None) => return ExecOutcome::Obsolete,
                Err(err) => return ExecOutcome::Transient(format!("cannot locate {rq_id}: {err}")),
            };
            let rq = match crate::store::record::read_toml::<ProcessingRequest>(cx.tree, &path) {
                Ok(Some(r)) => r,
                Ok(None) => return ExecOutcome::Obsolete,
                Err(err) => return ExecOutcome::Transient(format!("cannot read {rq_id}: {err}")),
            };
            if rq.status != RequestStatus::Pending
                || rq.unresolved.is_some()
                || rq.delivery.attempts.len() as u64 != e.object_rev
            {
                return ExecOutcome::Obsolete;
            }
            match prepare(cx.tree, &rq) {
                Ok(p) => p,
                Err(outcome) => return outcome,
            }
        };
        self.core.deliver(&prepared, cx.writer, cx.now, false).await
    }
}
