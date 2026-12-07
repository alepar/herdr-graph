//! Seat lifecycle wants and execution: resolution, continuity keys, restore (succeed/unretire/resurrect),
//! restart rebinds, and purge tombstones.
use super::super::assignment::{SeatTransition, admit_threads_seat};
use super::super::graph::Graph;
use super::super::mapping::SeatResolution;
use super::super::namespace;
use super::{
    ExecCx, ExecOutcome, Journal, Payload, ThreadsExecutor, Want, port_outcome, want_payload,
};
use crate::model::clone::{CloneRecord, SeatIntent};
use crate::model::common::Availability;
use crate::model::effect::EffectRecord;
use crate::model::launch::graph_token;
use crate::model::{CloneId, HerdrPaneId, OpId, Timestamp};
use crate::ports::herdr::HerdrSnapshot;
use crate::ports::threads::{
    OpKey, ReserveOutcome, RetirementKind, SeatRestoreOutcome, SeatRestoreRefusal, SeatStatus,
    ThreadsError, ThreadsSeatRef,
};
use crate::reconcile::planner::{
    RebindRefusal, incarnation_changed_at, rebind_refused_in, rebind_refused_key,
    threads_answered_key,
};
use std::collections::HashSet;

/// The pane to resolve a threads seat for: the clone is active, has no `threads_seat` and no pending Restore
/// intent (the succession want owns that case), and its binding is verified (present, in a pane, stamped
/// with the clone's own token).
fn resolvable_pane(g: &Graph, c: &CloneRecord) -> Option<HerdrPaneId> {
    if c.threads_seat.is_some() || matches!(c.seat_intent, Some(SeatIntent::Restore { .. })) {
        return None;
    }
    verified_pane(g, c)
}

/// The key to resolve an unseated clone's seat from: the clone is active, has no `threads_seat` and no pending
/// Restore intent and holds a recorded key reservation. The key is the evidence, so no pane binding is needed
/// (spec §2 "Unseated clone after D1").
fn resolvable_key(g: &Graph, c: &CloneRecord) -> Option<String> {
    if c.threads_seat.is_some()
        || !g.clone_active(c)
        || c.is_tombstone()
        || matches!(c.seat_intent, Some(SeatIntent::Restore { .. }))
    {
        return None;
    }
    c.key_reservation.as_ref().map(|r| r.key.clone())
}

/// An unseated reserved clone with a verified pane (which keeps its pane want) still asks its key once after
/// each restart: the answer is how the restart trigger learns that threads is reachable.
fn awaiting_restart_answer(journal: &Journal, c: &CloneRecord) -> bool {
    let parse = |raw: Option<String>| {
        chrono::DateTime::parse_from_rfc3339(&raw?)
            .ok()
            .map(|t| t.to_utc())
    };
    let Some(changed) = incarnation_changed_at(journal) else {
        return false;
    };
    let answered = parse(
        journal
            .meta_get(&threads_answered_key(&c.id))
            .ok()
            .flatten(),
    );
    answered.is_none_or(|at| at <= changed)
}

/// The clone's pane when its binding is verified: the clone is active, present, and the pane carries the
/// clone's own token.
fn verified_pane(g: &Graph, c: &CloneRecord) -> Option<HerdrPaneId> {
    if !g.clone_active(c) || c.runtime.availability != Availability::Present {
        return None;
    }
    let bound = c.runtime.bound.as_ref()?;
    (bound.token.as_deref() == Some(graph_token(&c.id.to_any()).as_str()))
        .then(|| bound.pane_id.clone())
        .flatten()
}

/// An active, keyed clone with no recorded key reservation: the reserve-key want reserves its key, seatless
/// (§16.5). A keyless (adopted) clone is never reserved.
fn reservable(g: &Graph, c: &CloneRecord) -> bool {
    g.clone_active(c) && !c.is_tombstone() && !c.keyless && c.key_reservation.is_none()
}

/// The key-link want's `(key, target seat)` (spec §14.12): the clone is active, its reservation is recorded and
/// not bound to the target seat. The target is `Restore.seat` while a Restore intent is pending, else
/// `threads_seat`. A pending Restore whose threads step is not done has a retired seat, which threads refuses a
/// seat-bearing reserve; the succession or unretire want moves it first.
pub(crate) fn key_link_target(g: &Graph, c: &CloneRecord) -> Option<(String, String)> {
    if !g.clone_active(c) || c.is_tombstone() || c.keyless {
        return None;
    }
    let reservation = c.key_reservation.as_ref()?;
    let target = match &c.seat_intent {
        Some(SeatIntent::Restore {
            threads_done: false,
            ..
        }) => return None,
        Some(SeatIntent::Restore { seat, .. }) => seat,
        _ => c.threads_seat.as_ref()?,
    };
    (!reservation.bound_to(target)).then(|| (reservation.key.clone(), target.clone()))
}

pub(super) fn snapshot_has_pane_id(snap: &HerdrSnapshot, id: &HerdrPaneId) -> bool {
    snap.workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .flat_map(|t| &t.panes)
        .any(|p| &p.id == id)
}

/// The restart rebind a clone calls for (spec §4): the incarnation changed, the clone is active and seated, its
/// fact for that seat was read at or after the change and reads `Unresolved`, its last bound pane exists in the
/// live snapshot (an `Unresolved` read unbinds the clone, so the pane is the recorded one, not the verified
/// one) and threads has not definitively refused the rebind in this incarnation. A stale `Resolved` read, or one
/// read before the change, asks for nothing.
fn rebindable_with(
    g: &Graph,
    journal: &Journal,
    changed_at: Timestamp,
    is_live: impl FnOnce(&HerdrPaneId) -> bool,
    c: &CloneRecord,
) -> Option<(String, HerdrPaneId, Timestamp)> {
    use crate::model::clone::SeatFactState as F;
    if !g.clone_active(c) || c.is_tombstone() {
        return None;
    }
    let seat = c.threads_seat.as_ref()?;
    let fact = c.seat_fact.as_ref()?;
    if &fact.seat != seat || fact.state != F::Unresolved || fact.read_at < changed_at {
        return None;
    }
    let pane = c.runtime.bound.as_ref()?.pane_id.clone()?;
    (is_live(&pane) && rebind_refused_in(journal, &c.id, changed_at).is_none())
        .then(|| (seat.clone(), pane, changed_at))
}

pub(super) fn rebindable(
    g: &Graph,
    journal: &Journal,
    snap: &HerdrSnapshot,
    c: &CloneRecord,
) -> Option<(String, HerdrPaneId, Timestamp)> {
    let changed_at = incarnation_changed_at(journal)?;
    rebindable_with(g, journal, changed_at, |p| snapshot_has_pane_id(snap, p), c)
}

/// One rebind want per clone the restart left held (level-triggered: emitted every pass while `rebindable`).
pub(super) fn rebind_wants(g: &Graph, journal: &Journal, snap: &HerdrSnapshot) -> Vec<Want> {
    let Some(changed_at) = incarnation_changed_at(journal) else {
        return Vec::new();
    };
    let live: HashSet<&HerdrPaneId> = snap
        .workspaces
        .iter()
        .flat_map(|w| &w.tabs)
        .flat_map(|t| &t.panes)
        .map(|p| &p.id)
        .collect();
    g.clones
        .values()
        .filter_map(|c| {
            let (seat, pane, incarnation) =
                rebindable_with(g, journal, changed_at, |p| live.contains(p), c)?;
            Some(want_payload(
                g,
                c.id.to_any(),
                c.rev,
                Payload::RebindHeldSeat {
                    seat,
                    pane,
                    incarnation,
                },
            ))
        })
        .collect()
}

/// What an unacknowledged Restore intent asks of threads (spec §2 succession rule, §8 interim, §3 D2).
#[derive(Debug, PartialEq, Eq)]
enum RestoreAction {
    /// The Restore's seat is final-retired: resolve the reopened pane (`pane`) to a fresh seat.
    Succeed {
        pane: HerdrPaneId,
        from: String,
        epoch: OpId,
    },
    /// Threads reads the Restore's seat on the clone's own verified pane (Resolved there, or Unresolved once the
    /// pane is bound): nothing to succeed, record `threads_done`.
    Acknowledge { epoch: OpId },
    /// The Restore's seat is reversibly retired as a keyed seat: ask threads to un-retire it.
    Unretire { seat: String, epoch: OpId },
    /// The Restore's seat is reversibly retired as a keyless seat: resurrect it onto the reopened pane.
    Resurrect {
        seat: String,
        pane: HerdrPaneId,
        epoch: OpId,
    },
}

/// The threads action a clone's pending Restore calls for, read from the committed `seat_fact`.
fn restore_action(g: &Graph, c: &CloneRecord) -> Option<RestoreAction> {
    use crate::model::clone::SeatFactState as F;
    let Some(SeatIntent::Restore {
        seat,
        epoch,
        threads_done: false,
        ..
    }) = &c.seat_intent
    else {
        return None;
    };
    if !g.clone_active(c) || c.threads_seat.as_ref() != Some(seat) {
        return None;
    }
    let fact = c.seat_fact.as_ref().filter(|f| &f.seat == seat)?;
    match fact.state {
        F::Retired {
            reversible: false, ..
        } => Some(RestoreAction::Succeed {
            pane: verified_pane(g, c)?,
            from: seat.clone(),
            epoch: epoch.clone(),
        }),
        F::Retired {
            reversible: true,
            keyed: true,
            ..
        } => Some(RestoreAction::Unretire {
            seat: seat.clone(),
            epoch: epoch.clone(),
        }),
        F::Retired {
            reversible: true,
            keyed: false,
            ..
        } => Some(RestoreAction::Resurrect {
            seat: seat.clone(),
            pane: verified_pane(g, c)?,
            epoch: epoch.clone(),
        }),
        // The acknowledgement lost to a crash (§8 step 2, §16.4) is read on the clone's own reopened pane. A read
        // taken before threads has caught up with a close (the node manager's Restore is written by the closing
        // cascade itself) must not stand in for it: wait for Retired (succession/unretire) or for this pane.
        F::Resolved { ref pane } if verified_pane(g, c).as_ref() == Some(pane) => {
            Some(RestoreAction::Acknowledge {
                epoch: epoch.clone(),
            })
        }
        F::Unresolved if verified_pane(g, c).is_some() => Some(RestoreAction::Acknowledge {
            epoch: epoch.clone(),
        }),
        F::Unresolved | F::Resolved { .. } | F::KeyConflict { .. } => None,
    }
}

/// The epoch of a Restore intent that is finished: threads acknowledged it, threads reads the clone's seat
/// `Resolved` under the Restore's seat, and an agent occupies the pane again (it checked in).
fn reattached_restore(g: &Graph, c: &CloneRecord) -> Option<OpId> {
    let Some(SeatIntent::Restore {
        seat,
        epoch,
        threads_done: true,
        ..
    }) = &c.seat_intent
    else {
        return None;
    };
    let resolved = c.seat_fact.as_ref().is_some_and(|f| {
        &f.seat == seat && matches!(f.state, crate::model::clone::SeatFactState::Resolved { .. })
    });
    (g.clone_active(c) && c.threads_seat.as_ref() == Some(seat) && resolved && c.occupant.is_some())
        .then(|| epoch.clone())
}

pub(super) fn seat_lifecycle_wants_for(
    g: &Graph,
    journal: &Journal,
    c: &CloneRecord,
    out: &mut Vec<Want>,
) {
    let object = c.id.to_any();
    if let Some(pane) = resolvable_pane(g, c) {
        out.push(want_payload(
            g,
            object.clone(),
            c.rev,
            Payload::ResolveSeat { pane },
        ));
    }
    if let Some(key) = resolvable_key(g, c)
        .filter(|_| verified_pane(g, c).is_none() || awaiting_restart_answer(journal, c))
    {
        out.push(want_payload(
            g,
            object.clone(),
            c.rev,
            Payload::ResolveReserved { key },
        ));
    }
    match restore_action(g, c) {
        Some(RestoreAction::Succeed { pane, from, epoch }) => out.push(want_payload(
            g,
            object.clone(),
            c.rev,
            Payload::SucceedSeat { pane, from, epoch },
        )),
        Some(RestoreAction::Acknowledge { epoch }) => out.push(want_payload(
            g,
            object.clone(),
            c.rev,
            Payload::AckRestore { epoch },
        )),
        Some(RestoreAction::Unretire { seat, epoch }) => out.push(want_payload(
            g,
            object.clone(),
            c.rev,
            Payload::UnretireSeat { seat, epoch },
        )),
        Some(RestoreAction::Resurrect { seat, pane, epoch }) => out.push(want_payload(
            g,
            object.clone(),
            c.rev,
            Payload::ResurrectSeat { seat, pane, epoch },
        )),
        None => {}
    }
    match &c.seat_intent {
        Some(SeatIntent::Finalize { seat }) => out.push(want_payload(
            g,
            object.clone(),
            c.rev,
            Payload::FinalizeSeat { seat: seat.clone() },
        )),
        Some(SeatIntent::ReleaseKey { key }) => out.push(want_payload(
            g,
            object.clone(),
            c.rev,
            Payload::ReleaseKey { key: key.clone() },
        )),
        _ => {}
    }
    if reservable(g, c) {
        out.push(want_payload(g, object.clone(), c.rev, Payload::ReserveKey));
    }
    if let Some((key, seat)) = key_link_target(g, c) {
        out.push(want_payload(
            g,
            object.clone(),
            c.rev,
            Payload::KeyLink { key, seat },
        ));
    }
    if let Some(epoch) = reattached_restore(g, c) {
        out.push(want_payload(
            g,
            object,
            c.rev,
            Payload::ClearRestore { epoch },
        ));
    }
}

/// Remember the threads refusal of a pending Restore's step on the intent, for status (§14.7). Best effort:
/// a writer error changes nothing, and an unchanged reason is not written again.
fn record_refusal(cx: &ExecCx<'_>, clone: &CloneRecord, epoch: &OpId, reason: &str) {
    if matches!(
        &clone.seat_intent,
        Some(SeatIntent::Restore { last_refusal: Some(r), .. }) if r == reason
    ) {
        return;
    }
    let _ = admit_threads_seat(
        cx.writer,
        &clone.id,
        &SeatTransition::RecordRefusal {
            epoch: epoch.clone(),
            reason: reason.to_owned(),
        },
    );
}

/// Journal meta `{"epoch","first_at","reason","count","replace","pane"}`: the last definitive refusal of a
/// resurrect of `clone`'s seat. Cleared when the Restore is acknowledged or succeeded.
pub fn resurrect_refused_key(clone: &CloneId) -> String {
    format!("resurrect_refused:{clone}")
}

/// The refusal meta of `clone`, only while it names `epoch` (a meta of another Restore epoch is absent).
pub fn refused_meta(journal: &Journal, clone: &CloneId, epoch: &OpId) -> Option<serde_json::Value> {
    let raw = journal
        .meta_get(&resurrect_refused_key(clone))
        .ok()
        .flatten()?;
    serde_json::from_str::<serde_json::Value>(&raw)
        .ok()
        .filter(|m| m["epoch"] == epoch.to_string())
}

impl ThreadsExecutor {
    /// Resolve the clone's pane to its threads seat and record it write-once. A threads refusal defers (the
    /// operation key is stable, so a retry replays the same resolution); a rejected assignment is surfaced,
    /// never retried with another seat.
    pub(super) fn clear_restore(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        epoch: &OpId,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        if reattached_restore(g, clone).as_ref() != Some(epoch) {
            return ExecOutcome::Obsolete;
        }
        Self::admit_seat(
            cx,
            &clone.id,
            &SeatTransition::ClearOnReattach {
                epoch: epoch.clone(),
            },
            "seat intent write",
        )
    }

    pub(super) fn ack_restore(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        epoch: &OpId,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        if restore_action(g, clone)
            != Some(RestoreAction::Acknowledge {
                epoch: epoch.clone(),
            })
        {
            return ExecOutcome::Obsolete;
        }
        // A keyless Restore is acknowledged with its seat unchanged: the reset of graph's ordinary invitations
        // rides in the same write (spec §3).
        let transition = match (&clone.threads_seat, clone.keyless) {
            (Some(seat), true) => SeatTransition::AcknowledgeResurrected {
                epoch: epoch.clone(),
                seat: seat.clone(),
            },
            _ => SeatTransition::Acknowledge {
                epoch: epoch.clone(),
            },
        };
        let outcome = Self::admit_seat(cx, &clone.id, &transition, "seat intent write");
        if matches!(outcome, ExecOutcome::Done) {
            let _ = self.journal.meta_delete(&resurrect_refused_key(&clone.id));
        }
        outcome
    }

    /// The clone record of a purge tombstone effect, or None when the effect is no longer implied.
    fn tombstone<'g>(g: &'g Graph, e: &EffectRecord) -> Option<&'g CloneRecord> {
        g.clone_by_any(&e.object).filter(|c| c.is_tombstone())
    }

    fn drop_tombstone(&self, cx: &ExecCx<'_>, clone: &CloneId) -> ExecOutcome {
        Self::admit_seat(
            cx,
            clone,
            &SeatTransition::TombstoneDone,
            "tombstone delete",
        )
    }

    /// Ask threads to un-retire the reversibly retired seat of a pending Restore, then record `threads_done`. A
    /// refusal keeps the intent, remembers why for status and waits: the next read may show the seat final (the
    /// succession's), or threads may lift the refusal. The operation key is stable per (clone, epoch).
    pub(super) async fn unretire_seat(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        seat: &str,
        epoch: &OpId,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        if restore_action(g, clone)
            != Some(RestoreAction::Unretire {
                seat: seat.to_owned(),
                epoch: epoch.clone(),
            })
        {
            return ExecOutcome::Obsolete;
        }
        let op = OpKey(namespace::salt(
            &g.epoch,
            &format!("unretire:{}:{epoch}", clone.id),
        ));
        match self
            .threads
            .unretire_seat(&ThreadsSeatRef(seat.to_owned()), &op)
            .await
        {
            Ok(()) => Self::admit_seat(
                cx,
                &clone.id,
                &SeatTransition::Acknowledge {
                    epoch: epoch.clone(),
                },
                "seat intent write",
            ),
            Err(ThreadsError::Rejected(msg)) => {
                record_refusal(cx, clone, epoch, &msg);
                ExecOutcome::Deferred(msg)
            }
            Err(err) => port_outcome(err),
        }
    }

    /// Bring the reversibly retired keyless seat of a pending Restore back onto the reopened pane (spec §3), then
    /// acknowledge the Restore with the seat unchanged. `replace` is the bare seat threads minted for the pane,
    /// read now (threads retires it in the same decision).
    pub(super) async fn resurrect_seat(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        seat: &str,
        pane: &HerdrPaneId,
        epoch: &OpId,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        if restore_action(g, clone)
            != Some(RestoreAction::Resurrect {
                seat: seat.to_owned(),
                pane: pane.clone(),
                epoch: epoch.clone(),
            })
        {
            return ExecOutcome::Obsolete;
        }
        let replace = match self.mapping.seat_for(pane).await {
            Ok(Some(s)) if s.0 != seat => Some(s),
            Ok(_) | Err(ThreadsError::Rejected(_)) => None,
            Err(err) => return port_outcome(err),
        };
        let replace_name = replace.as_ref().map_or("none", |s| s.0.as_str());
        let refused = refused_meta(&self.journal, &clone.id, epoch);
        if let Some(m) = &refused
            && m["replace"] == replace_name
            && m["pane"] == pane.0.as_str()
        {
            return ExecOutcome::Deferred(format!(
                "refused: {}; waiting for the seat or the pane to change",
                m["reason"].as_str().unwrap_or("unknown")
            ));
        }
        let count = refused
            .as_ref()
            .and_then(|m| m["count"].as_u64())
            .unwrap_or(0);
        let op = OpKey(namespace::salt(
            &g.epoch,
            &format!("resurrect:{}:{epoch}:{replace_name}:{count}", clone.id),
        ));
        match self
            .threads
            .resurrect_seat(
                &ThreadsSeatRef(seat.to_owned()),
                pane,
                replace.as_ref(),
                &op,
            )
            .await
        {
            SeatRestoreOutcome::Done | SeatRestoreOutcome::AlreadyResolved => {
                let outcome = Self::admit_seat(
                    cx,
                    &clone.id,
                    &SeatTransition::AcknowledgeResurrected {
                        epoch: epoch.clone(),
                        seat: seat.to_owned(),
                    },
                    "seat intent write",
                );
                if matches!(outcome, ExecOutcome::Done) {
                    let _ = self.journal.meta_delete(&resurrect_refused_key(&clone.id));
                }
                outcome
            }
            SeatRestoreOutcome::Refused {
                reason: SeatRestoreRefusal::NotFound,
                ..
            } => ExecOutcome::Deferred("seat not found; waiting for the next seat read".into()),
            SeatRestoreOutcome::Refused {
                reason,
                retryable: true,
            } => ExecOutcome::Transient(format!("{reason:?}")),
            SeatRestoreOutcome::Refused {
                reason,
                retryable: false,
            } => {
                let first_at = refused
                    .as_ref()
                    .and_then(|m| m["first_at"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| cx.now.to_rfc3339());
                let meta = serde_json::json!({
                    "epoch": epoch.to_string(),
                    "first_at": first_at,
                    "reason": reason,
                    "count": count + 1,
                    "replace": replace_name,
                    "pane": pane.0,
                });
                if let Err(err) = self
                    .journal
                    .meta_set(&resurrect_refused_key(&clone.id), &meta.to_string())
                {
                    return ExecOutcome::Transient(format!("refusal meta write: {err}"));
                }
                let msg = format!("resurrect refused: {reason:?}");
                record_refusal(cx, clone, epoch, &msg);
                ExecOutcome::Deferred(msg)
            }
        }
    }

    /// The restart rebind (spec §4.2): place the held seat on its own saved pane.
    pub(super) async fn rebind_held_seat(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        seat: &str,
        pane: &HerdrPaneId,
        incarnation: Timestamp,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        if rebindable(g, &self.journal, cx.snapshot, clone)
            != Some((seat.to_owned(), pane.clone(), incarnation))
        {
            return ExecOutcome::Obsolete;
        }
        let op = OpKey(namespace::salt(
            &g.epoch,
            &format!("rebind:{}:{}", clone.id, incarnation.to_rfc3339()),
        ));
        match self
            .threads
            .rebind_held_seat(&ThreadsSeatRef(seat.to_owned()), pane, &op)
            .await
        {
            SeatRestoreOutcome::Done | SeatRestoreOutcome::AlreadyResolved => ExecOutcome::Done,
            SeatRestoreOutcome::Refused {
                reason,
                retryable: true,
            } => ExecOutcome::Transient(format!("rebind refused: {reason:?}").to_lowercase()),
            SeatRestoreOutcome::Refused { reason, .. } => {
                if rebind_refused_in(&self.journal, &clone.id, incarnation).is_none() {
                    let value = RebindRefusal {
                        incarnation: incarnation.to_rfc3339(),
                        reason: reason.as_str().to_owned(),
                    };
                    if let Ok(raw) = serde_json::to_string(&value)
                        && let Err(err) =
                            self.journal.meta_set(&rebind_refused_key(&clone.id), &raw)
                    {
                        return ExecOutcome::Transient(format!("rebind_refused write: {err}"));
                    }
                }
                ExecOutcome::Done
            }
        }
    }

    /// Finalize the retirement of the tombstone's seat (threads releases its key with it), then delete the
    /// tombstone.
    pub(super) async fn finalize_seat(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        seat: &str,
    ) -> ExecOutcome {
        let Some(clone) = Self::tombstone(g, e) else {
            return ExecOutcome::Obsolete;
        };
        if !matches!(&clone.seat_intent, Some(SeatIntent::Finalize { seat: s }) if s == seat) {
            return ExecOutcome::Obsolete;
        }
        let seat_ref = ThreadsSeatRef(seat.to_owned());
        let op = OpKey(namespace::salt(
            &g.epoch,
            &format!("finalize:{}:{seat}", clone.id),
        ));
        match self.threads.finalize_retirement(&seat_ref, &op).await {
            Ok(()) => self.drop_tombstone(cx, &clone.id),
            Err(ThreadsError::Rejected(msg)) => {
                match self
                    .seat_view
                    .inspect(std::slice::from_ref(&seat_ref))
                    .await
                {
                    Ok(read)
                        if matches!(
                            read.statuses.get(&seat_ref),
                            Some(SeatStatus::Retired {
                                kind: RetirementKind::Final,
                                ..
                            })
                        ) =>
                    {
                        self.drop_tombstone(cx, &clone.id)
                    }
                    // The read omits a seat only on a seat-scoped refusal (NotFound, mapping.rs SEAT_SCOPED): threads
                    // no longer knows the seat, so there is nothing left to finalize.
                    Ok(read) if !read.statuses.contains_key(&seat_ref) => {
                        self.drop_tombstone(cx, &clone.id)
                    }
                    Ok(_) => ExecOutcome::Deferred(msg),
                    Err(err) => port_outcome(err),
                }
            }
            Err(err) => port_outcome(err),
        }
    }

    /// Resolve a `ReleaseKey` tombstone's key to its binding: a key bound to a seat becomes that seat's
    /// `Finalize` tombstone (finalization releases it); an unbound key is released and the tombstone deleted.
    pub(super) async fn release_key_tombstone(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        key: &str,
    ) -> ExecOutcome {
        let Some(clone) = Self::tombstone(g, e) else {
            return ExecOutcome::Obsolete;
        };
        if !matches!(&clone.seat_intent, Some(SeatIntent::ReleaseKey { key: k }) if k == key) {
            return ExecOutcome::Obsolete;
        }
        // A fresh key per attempt: threads replays the stored answer for a repeated key, and the first answer
        // can predate the keyed check-in (spec §2, the ResolveSeat discipline). `release:{clone}` below is the
        // mutation and keeps its stable key.
        let ask = OpKey(namespace::salt(
            &g.epoch,
            &format!("release-ask:{}:{}", clone.id, uuid::Uuid::new_v4()),
        ));
        match self.threads.reserve_continuity_key(key, None, &ask).await {
            Ok(ReserveOutcome::Reserved { seat: Some(seat) }) => Self::admit_seat(
                cx,
                &clone.id,
                &SeatTransition::TombstoneFinalize { seat: seat.0 },
                "tombstone rewrite",
            ),
            Ok(ReserveOutcome::Reserved { seat: None }) => {
                let op = OpKey(namespace::salt(&g.epoch, &format!("release:{}", clone.id)));
                match self.threads.release_continuity_key(key, &op).await {
                    Ok(()) => self.drop_tombstone(cx, &clone.id),
                    Err(err) => port_outcome(err),
                }
            }
            Ok(ReserveOutcome::Conflict) => {
                ExecOutcome::Deferred("threads reports a continuity key conflict".into())
            }
            Err(err) => port_outcome(err),
        }
    }

    /// Resolve the reopened pane to a fresh seat and succeed the final-retired one with it. The operation key
    /// is stable per (clone, epoch), so a retry replays the same resolution; a refusal defers and is never
    /// retried as a fresh allocation.
    pub(super) async fn succeed_seat(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        pane: &HerdrPaneId,
        from: &str,
        epoch: &OpId,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        let wanted = RestoreAction::Succeed {
            pane: pane.clone(),
            from: from.to_owned(),
            epoch: epoch.clone(),
        };
        if restore_action(g, clone).as_ref() != Some(&wanted) {
            return ExecOutcome::Obsolete;
        }
        let key = OpKey(namespace::salt(
            &g.epoch,
            &format!("succeed:{}:{epoch}", clone.id),
        ));
        let seat = match self.mapping.resolve_seat(pane, &key).await {
            Ok(SeatResolution::Seat(seat)) => seat,
            Ok(SeatResolution::NotYet(reason)) => {
                record_refusal(cx, clone, epoch, &reason);
                return ExecOutcome::Deferred(reason);
            }
            Err(err) => {
                if let ThreadsError::Rejected(msg) = &err {
                    record_refusal(cx, clone, epoch, msg);
                }
                return port_outcome(err);
            }
        };
        if seat.0 == from {
            return ExecOutcome::NeedsRevision(format!(
                "threads resolved the retired seat {from} again for {}",
                clone.id
            ));
        }
        if let Err(o) = Self::check_seat_free(g, &clone.id, &seat.0) {
            return o;
        }
        let outcome = Self::admit_seat(
            cx,
            &clone.id,
            &SeatTransition::Succeed {
                seat: seat.0,
                from: from.to_owned(),
                epoch: epoch.clone(),
            },
            "threads_seat write",
        );
        if matches!(outcome, ExecOutcome::Done) {
            let _ = self.journal.meta_delete(&resurrect_refused_key(&clone.id));
        }
        outcome
    }

    /// Reserve the clone's continuity key (its id) with threads, bound to no seat, and record the answer.
    pub(super) async fn reserve_key(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        if !reservable(g, clone) {
            return ExecOutcome::Obsolete;
        }
        let key = clone.id.to_string();
        let op = OpKey(namespace::salt(&g.epoch, &format!("reserve:{}", clone.id)));
        match self.threads.reserve_continuity_key(&key, None, &op).await {
            Ok(ReserveOutcome::Reserved { seat }) => Self::admit_seat(
                cx,
                &clone.id,
                &SeatTransition::RecordReservation {
                    key,
                    seat: seat.map(|s| s.0),
                },
                "key reservation write",
            ),
            Ok(ReserveOutcome::Conflict) => {
                ExecOutcome::Deferred("threads reports a continuity key conflict".into())
            }
            Err(err) => port_outcome(err),
        }
    }

    /// Bind the clone's reserved key to `seat`.
    pub(super) async fn key_link(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        key: &str,
        seat: &str,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        if key_link_target(g, clone).as_ref() != Some(&(key.to_owned(), seat.to_owned())) {
            return ExecOutcome::Obsolete;
        }
        let op = OpKey(namespace::salt(
            &g.epoch,
            &format!("key_link:{}:{seat}", clone.id),
        ));
        match self
            .threads
            .reserve_continuity_key(key, Some(&ThreadsSeatRef(seat.to_owned())), &op)
            .await
        {
            Ok(ReserveOutcome::Reserved { seat: Some(bound) }) if bound.0 == seat => {
                Self::admit_seat(
                    cx,
                    &clone.id,
                    &SeatTransition::RecordReservation {
                        key: key.to_owned(),
                        seat: Some(seat.to_owned()),
                    },
                    "key binding write",
                )
            }
            Ok(ReserveOutcome::Reserved { seat: other }) => ExecOutcome::Deferred(format!(
                "continuity key {key} bound to {:?}, not {seat}",
                other.map(|s| s.0)
            )),
            Ok(ReserveOutcome::Conflict) => {
                ExecOutcome::Deferred(format!("continuity key conflict on seat {seat}"))
            }
            Err(err) => port_outcome(err),
        }
    }

    pub(super) async fn resolve_seat(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        pane: &HerdrPaneId,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        if resolvable_pane(g, clone).as_ref() != Some(pane) {
            return ExecOutcome::Obsolete;
        }
        let key = OpKey(namespace::salt(
            &g.epoch,
            &format!("resolve:{}:{pane}", clone.id),
        ));
        let seat = match self.mapping.resolve_seat(pane, &key).await {
            Ok(SeatResolution::Seat(seat)) => seat,
            Ok(SeatResolution::NotYet(reason)) => return ExecOutcome::Deferred(reason),
            Err(err) => return port_outcome(err),
        };
        if let Err(o) = Self::check_seat_free(g, &clone.id, &seat.0) {
            return o;
        }
        Self::admit_seat(
            cx,
            &clone.id,
            &SeatTransition::Assign { seat: seat.0 },
            "threads_seat write",
        )
    }

    /// Resolve an unseated clone's seat from its key reservation: re-ask the reservation and admit the seat the
    /// answer carries.
    pub(super) async fn resolve_reserved(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        key: &str,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        if resolvable_key(g, clone).as_deref() != Some(key) {
            return ExecOutcome::Obsolete;
        }
        let op = OpKey(namespace::salt(
            &g.epoch,
            &format!("reserve:{}:none:{}", clone.id, uuid::Uuid::new_v4()),
        ));
        let answer = self.threads.reserve_continuity_key(key, None, &op).await;
        if matches!(answer, Ok(ReserveOutcome::Reserved { .. })) {
            let _ = self
                .journal
                .meta_set(&threads_answered_key(&clone.id), &cx.now.to_rfc3339());
        }
        let seat = match answer {
            Ok(ReserveOutcome::Reserved { seat: Some(seat) }) => seat,
            Ok(ReserveOutcome::Reserved { seat: None }) => {
                return ExecOutcome::Deferred("continuity key not bound to a seat yet".into());
            }
            Ok(ReserveOutcome::Conflict) => {
                return ExecOutcome::Deferred("threads reports a continuity key conflict".into());
            }
            Err(err) => return port_outcome(err),
        };
        if let Err(o) = Self::check_seat_free(g, &clone.id, &seat.0) {
            return o;
        }
        Self::admit_seat(
            cx,
            &clone.id,
            &SeatTransition::Assign { seat: seat.0 },
            "threads_seat write",
        )
    }
}
