//! Daemon-owned liveness scan (spec §8.2), every 10 minutes and driven by the injected `Clock`:
//!
//! * pending and undelivered: deliver;
//! * delivered but not ACKed after 30 min: one reminder `Notify{Warn}` naming the request and its original
//!   message id; the exactly-once `Send` is never repeated under the same key;
//! * ACKed (dispatched) but not completed after 6 h: a new delivery marked `retry` under a fresh op key that
//!   records its own message id;
//! * `Unresolved` requests stay visible and are never touched;
//! * recovery first: an ended session of a `summaries = true` seat whose transcript end no request or coverage
//!   reaches gets its request re-derived from committed state (the in-memory `SessionEnded` can be lost).
//!
//! The summarizer system_duty's own `/loop` scan is a convenience; this scan is the recovery mechanism.
use super::delivery::{Prepared, prepare_with};
use super::mutations::{bookkeeping_request, is_merged};
use super::requests::{DestinationCache, stat_file};
use super::{Transcripts, internal};
use crate::daemon::registry::CommandError;
use crate::model::Timestamp;
use crate::model::effective::resolve_in;
use crate::model::request::{ProcessingRequest, RequestStatus};
use crate::model::transcript::TranscriptRecord;
use crate::model::{CloneId, NsId, RequestId, SeatId, TranscriptId};
use crate::ports::threads::{MessageRef, OpKey, ReceiptState, Severity};
use crate::reconcile::ExecOutcome;
use crate::store::layout;
use crate::threads::effects::Graph;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

enum Action {
    Deliver { p: Prepared, retry: bool },
    PollReceipt { rq: RequestId, msg_id: String },
    Remind { p: Prepared, rq: ProcessingRequest },
}

/// A recovery candidate; `gate` is the transcript record whose tail grew and the file's aligned size, `None` for a
/// file the graph never recorded.
struct Candidate {
    clone: CloneId,
    ns: NsId,
    path: Option<PathBuf>,
    gate: Option<(TranscriptId, u64)>,
}

fn last_attempt(rq: &ProcessingRequest) -> Option<Timestamp> {
    rq.delivery.attempts.last().map(|a| a.at)
}

impl Transcripts {
    /// One scan: route pending requests, then act on every open request by its age.
    pub async fn liveness_scan(&self) -> Result<(), CommandError> {
        if let Err(e) = self.recover_session_requests().await {
            eprintln!(
                "herdr-graph: transcripts: session-end recovery failed: {}",
                e.message
            );
        }
        self.process_pending().await;
        let epoch =
            crate::threads::namespace::epoch(&self.view().map_err(internal)?).map_err(internal)?;
        crate::threads::namespace::EXPECTED_EPOCH
            .scope(epoch, self.liveness_external())
            .await
    }
    async fn liveness_external(&self) -> Result<(), CommandError> {
        let now = self.clock.now();
        let tuning = self.tuning();
        let actions: Vec<Action> = {
            let view = self.view().map_err(internal)?;
            let requests = layout::list_requests(&view).map_err(internal)?;
            let mut out = Vec::new();
            if !requests.is_empty() {
                let g = Graph::load(&view).map_err(internal)?;
                let transcripts: BTreeMap<TranscriptId, TranscriptRecord> =
                    layout::list_transcripts(&view)
                        .map_err(internal)?
                        .into_iter()
                        .map(|(_, t)| (t.id.clone(), t))
                        .collect();
                let mut dests = DestinationCache::new(&g, &view);
                for (_, rq) in requests {
                    if is_merged(&rq) {
                        continue;
                    }
                    let mut prepare_rq = |rq: &ProcessingRequest| -> Option<Prepared> {
                        let tr = transcripts.get(&rq.transcript)?;
                        let dest = dests.resolve(&tr.seat).ok()?;
                        prepare_with(&g, tr, dest, rq).ok()
                    };
                    match rq.status {
                        RequestStatus::Pending if rq.unresolved.is_none() => {
                            if let Some(p) = prepare_rq(&rq) {
                                out.push(Action::Deliver { p, retry: false });
                            }
                        }
                        RequestStatus::Delivered => {
                            if let Some(msg_id) = rq.delivery.message_id.clone() {
                                out.push(Action::PollReceipt {
                                    rq: rq.id.clone(),
                                    msg_id,
                                });
                            }
                            let Some(last) = last_attempt(&rq) else {
                                continue;
                            };
                            let reminded = rq.delivery.reminded_at.is_some_and(|r| r >= last);
                            if !reminded
                                && now - last >= tuning.remind_after
                                && let Some(p) = prepare_rq(&rq)
                            {
                                out.push(Action::Remind { p, rq });
                            }
                        }
                        RequestStatus::Dispatched => {
                            let base = [rq.delivery.dispatched_at, last_attempt(&rq)]
                                .into_iter()
                                .flatten()
                                .max();
                            if base.is_some_and(|b| now - b >= tuning.retry_after)
                                && let Some(p) = prepare_rq(&rq)
                            {
                                out.push(Action::Deliver { p, retry: true });
                            }
                        }
                        _ => {}
                    }
                }
            }
            out
        };
        let mut poll_rqs: Vec<(RequestId, String)> = Vec::new();
        for action in actions {
            match action {
                Action::Deliver { p, retry } => {
                    match self.core.deliver(&p, &*self.writer, now, retry).await {
                        ExecOutcome::Done
                        | ExecOutcome::Deferred(_)
                        | ExecOutcome::DeferredUntil(_, _)
                        | ExecOutcome::Obsolete
                        | ExecOutcome::Unknown
                        | ExecOutcome::BlockedNeedsHuman => {}
                        ExecOutcome::Transient(m)
                        | ExecOutcome::Failed(m)
                        | ExecOutcome::NeedsRevision(m) => {
                            eprintln!("herdr-graph: transcripts: delivery of {} failed: {m}", p.rq);
                        }
                    }
                }
                Action::PollReceipt { rq, msg_id } => poll_rqs.push((rq, msg_id)),
                Action::Remind { p, rq } => self.remind(&p, &rq, now).await,
            }
        }
        if !poll_rqs.is_empty() {
            self.poll_receipts(&poll_rqs).await;
        }
        Ok(())
    }

    /// Spec §8.2 / §3.6 recovery: the request a session end implies is derived from committed state, not from the
    /// in-memory `SessionEnded` event (which a crash, SIGTERM, halted writer or timeout can lose). Returns how many
    /// requests it asked for.
    pub async fn recover_session_requests(&self) -> Result<usize, CommandError> {
        // (clone, session, path, record to extend, aligned size to settle-gate); the last two are None when the
        // graph never recorded the file
        let candidates: Vec<Candidate> = {
            let view = self.view().map_err(internal)?;
            let g = Graph::load(&view).map_err(internal)?;
            let transcripts: Vec<_> = layout::list_transcripts(&view)
                .map_err(internal)?
                .into_iter()
                .map(|(_, t)| t)
                .collect();
            let mut max_req_end: BTreeMap<TranscriptId, u64> = BTreeMap::new();
            for (_, r) in layout::list_requests(&view).map_err(internal)? {
                if r.status != RequestStatus::Unresolved {
                    let e = max_req_end.entry(r.transcript).or_insert(0);
                    *e = (*e).max(r.range.end);
                }
            }
            // The watcher owns every file a clone's current occupant is writing.
            let live: HashSet<PathBuf> = g
                .clones
                .values()
                .filter_map(|c| {
                    let o = c.occupant.as_ref()?;
                    c.sessions
                        .iter()
                        .find(|s| s.id == o.native_session)?
                        .transcript_path
                        .clone()
                })
                .collect();
            let mut summaries: BTreeMap<SeatId, bool> = BTreeMap::new();
            let mut out: Vec<Candidate> = Vec::new();
            for clone in g.clones.values() {
                for s in clone.sessions.iter().filter(|s| s.ended.is_some()) {
                    if s.transcript_path.as_ref().is_some_and(|p| live.contains(p)) {
                        continue;
                    }
                    let Some(seat) = g.seats.get(&clone.seat) else {
                        continue;
                    };
                    let enabled = match summaries.get(&seat.id) {
                        Some(&v) => v,
                        None => {
                            let v = resolve_in(&view, seat).map_err(internal)?.summaries;
                            summaries.insert(seat.id.clone(), v);
                            v
                        }
                    };
                    if !enabled {
                        continue;
                    }
                    // A resumed session has the native id of the first but its own `NsId`: fall back to the
                    // latest record on the same file and seat, as the watcher does.
                    let tr = transcripts
                        .iter()
                        .filter(|t| t.native_session == s.id)
                        .max_by(|a, b| a.id.cmp(&b.id))
                        .or_else(|| {
                            let p = s.transcript_path.as_ref()?;
                            transcripts
                                .iter()
                                .filter(|t| &t.transcript_path == p && t.seat == clone.seat)
                                .max_by(|a, b| a.id.cmp(&b.id))
                        });
                    let gate = match (tr, &s.transcript_path) {
                        (None, _) => Some(None),
                        (Some(tr), Some(p)) => stat_file(p).ok().and_then(|state| {
                            let cov = tr
                                .coverage
                                .iter()
                                .map(|r| r.end)
                                .chain(max_req_end.get(&tr.id).copied())
                                .max()
                                .unwrap_or(0);
                            (state.aligned > cov).then_some(Some((tr.id.clone(), state.aligned)))
                        }),
                        (Some(_), None) => None,
                    };
                    let Some(gate) = gate else { continue };
                    let cand = Candidate {
                        clone: clone.id.clone(),
                        ns: s.id.clone(),
                        path: s.transcript_path.clone(),
                        gate,
                    };
                    // One candidate per file: the latest ended session on it.
                    match out.iter().position(|o| {
                        o.clone == cand.clone && o.path.is_some() && o.path == cand.path
                    }) {
                        Some(i) => out[i] = cand,
                        None => out.push(cand),
                    }
                }
            }
            out
        };
        let mut asked = 0;
        for Candidate {
            clone,
            ns,
            path,
            gate,
        } in candidates
        {
            if let (Some(p), Some((_, aligned))) = (&path, &gate)
                && !self.observe_size(p, *aligned)
            {
                continue;
            }
            let tr = gate.map(|(id, _)| id);
            match self
                .request_for(&clone, &ns, path, tr.as_ref(), false)
                .await
            {
                Ok(()) => asked += 1,
                Err(e) => eprintln!(
                    "herdr-graph: transcripts: recovery request for {ns} failed: {}",
                    e.message
                ),
            }
        }
        Ok(asked)
    }

    /// Batch-poll service receipts and record `dispatched_at` (still not success) for acknowledged ones.
    async fn poll_receipts(&self, rqs: &[(RequestId, String)]) {
        let ids: Vec<MessageRef> = rqs
            .iter()
            .map(|(_, id)| id.as_str())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|id| MessageRef(id.to_owned()))
            .collect();
        let Ok(receipts) = self.threads.receipt_state(&ids).await else {
            return;
        };
        let acked_by_msg: HashMap<String, Timestamp> = receipts
            .into_iter()
            .filter_map(|m| {
                let at = m.recipients.iter().find_map(|r| match &r.state {
                    ReceiptState::Acknowledged { at } => Some(*at),
                    _ => None,
                })?;
                Some((m.message.0, at))
            })
            .collect();
        for (rq_id, msg_id) in rqs {
            let Some(&at) = acked_by_msg.get(msg_id) else {
                continue;
            };
            if let Err(e) = self
                .commit(bookkeeping_request(
                    "request_ack",
                    json!({ "rq": rq_id, "at": at }),
                ))
                .await
            {
                eprintln!(
                    "herdr-graph: transcripts: cannot record receipt of {rq_id}: {}",
                    e.message
                );
            }
        }
    }

    /// A reminder, never a re-send: the original message stays the only one under its key.
    async fn remind(&self, p: &Prepared, rq: &ProcessingRequest, now: Timestamp) {
        let Some(thread) = p.thread.clone() else {
            return;
        };
        let original = rq
            .delivery
            .message_id
            .as_deref()
            .map(|m| format!(" (message {m})"))
            .unwrap_or_default();
        let body = format!(
            "reminder: transcript request {}{original} was delivered and has not been acknowledged. Run: herdr-graph \
             request ack {} when you have dispatched it.",
            rq.id, rq.id
        );
        let key = OpKey(crate::threads::namespace::salt(
            &p.epoch,
            &format!("remind:{}:{}", rq.id, rq.delivery.attempts.len()),
        ));
        if let Err(e) = self
            .threads
            .notify(&thread, Severity::Warn, &body, &key)
            .await
        {
            eprintln!(
                "herdr-graph: transcripts: cannot remind about {}: {e}",
                rq.id
            );
            return;
        }
        if let Err(e) = self
            .commit(bookkeeping_request(
                "request_delivery",
                json!({ "rq": rq.id, "reminded_at": now }),
            ))
            .await
        {
            eprintln!(
                "herdr-graph: transcripts: cannot record reminder of {}: {}",
                rq.id, e.message
            );
        }
    }
}
