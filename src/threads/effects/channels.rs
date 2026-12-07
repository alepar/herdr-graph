//! Channel creation, topic maintenance, invitations, notifications, and membership polling.
use super::super::graph::Graph;
use super::super::namespace;
use super::{
    After, ExecCx, ExecOutcome, Journal, Payload, RELOAD_PREFIX, TOPIC_PREFIX, ThreadsExecutor,
    Want, port_outcome, short, want, want_payload,
};
use crate::model::change::{ChangeRequest, RequestKind, Requester};
use crate::model::clone::{
    CloneRecord, Invitation, InvitationState, InviteConstraint, ThreadsLink,
};
use crate::model::effect::{EffectKind, EffectRecord};
use crate::model::seat::SeatRecord;
use crate::model::{AnyId, CloneId, OpId};
use crate::ports::threads::{OpKey, Severity, ThreadRef, ThreadsSeatRef, thread_for_ensure_key};
use sha2::{Digest, Sha256};

pub(super) fn topic_generation(topic: &str) -> u64 {
    let d = Sha256::digest(topic.as_bytes());
    u64::from_be_bytes(d[..8].try_into().expect("8 bytes"))
}

fn constraint_name(c: InviteConstraint) -> &'static str {
    match c {
        InviteConstraint::Required => "required",
        InviteConstraint::Ordinary => "ordinary",
    }
}

/// Channel creation and topic maintenance wants for one teamspace or seat.
pub(super) fn channel_wants_for(g: &Graph, journal: &Journal, object: &AnyId, out: &mut Vec<Want>) {
    let Some((_, channel, topic, active)) = g.channel(object) else {
        return;
    };
    if !active {
        return;
    }
    let rev = g.rev_of(object).unwrap_or(0);
    if channel.thread_id.is_none() {
        out.push(want(
            g,
            EffectKind::EnsureThread,
            object.clone(),
            rev,
            Payload::None,
        ));
        return;
    }
    let last = journal
        .meta_get(&namespace::salt(
            &g.epoch,
            &format!("{TOPIC_PREFIX}{object}"),
        ))
        .ok()
        .flatten();
    if last.as_deref() != Some(topic.as_str()) {
        out.push(want(
            g,
            EffectKind::SetTopic,
            object.clone(),
            topic_generation(&topic),
            Payload::None,
        ));
    }
}

/// Channel creation and topic maintenance for every active seat and teamspace.
pub(super) fn channel_wants(g: &Graph, journal: &Journal, out: &mut Vec<Want>) {
    for t in g.teamspaces.keys() {
        channel_wants_for(g, journal, &t.to_any(), out);
    }
    for s in g.seats.keys() {
        channel_wants_for(g, journal, &s.to_any(), out);
    }
}

/// Required and ordinary invitations, requirement release and membership polling for one clone.
pub(super) fn membership_wants_for(g: &Graph, c: &CloneRecord, out: &mut Vec<Want>) {
    let object = c.id.to_any();
    let threads_seat = g.membership_seat(c);
    let seat = g.seats.get(&c.seat);

    // Desired memberships of the clone's threads seat. A released clone wants nothing: graph forgot it, so
    // its Required invitations are released below and everything else is left alone.
    let released = c.retired.as_ref().is_some_and(|r| r.released());
    let mut desired: Vec<(String, InviteConstraint, Option<AnyId>)> = Vec::new();
    if threads_seat.is_some()
        && !released
        && let Some(seat) = seat
    {
        for owner in [seat.id.to_any(), seat.teamspace.to_any()] {
            if let Some((_, channel, _, _)) = g.channel(&owner) {
                let ensure = channel.thread_id.is_none().then(|| owner.clone());
                let thread = channel.thread_id.clone().unwrap_or_else(|| {
                    thread_for_ensure_key(&OpKey(namespace::salt(
                        &g.epoch,
                        &format!("ensure:{owner}"),
                    )))
                    .0
                });
                desired.push((thread, InviteConstraint::Required, ensure));
            }
        }
        for t in &seat.participation.seat_wide {
            if !c.opt_outs.contains(t) {
                desired.push((t.clone(), InviteConstraint::Ordinary, None));
            }
        }
    }
    for (thread, constraint, ensure) in desired.iter().cloned() {
        let held = c
            .invitations
            .iter()
            .find(|i| i.thread == thread && i.constraint == constraint);
        let same_seat = |i: &Invitation| i.link.as_ref().map(|l| &l.seat) == threads_seat.as_ref();
        // Spec §3, every constraint: a link satisfies the want only on the recorded seat and Pending or
        // Accepted; a Released or Retired row there is unsatisfied, so an active clone's want re-invites it.
        let satisfied = held.is_some_and(|i| {
            same_seat(i)
                && matches!(
                    i.state,
                    InvitationState::Pending | InvitationState::Accepted
                )
        });
        // Invitations are for an active clone; a retired one keeps what it holds and gains nothing.
        if !satisfied && g.clone_active(c) {
            let mut w = want_payload(
                g,
                object.clone(),
                c.rev,
                Payload::Invite {
                    thread: thread.clone(),
                    constraint,
                },
            );
            w.after.extend(ensure.map(After::Ensure));
            w.after.push(After::Release(object.clone(), thread));
            out.push(w);
        }
    }

    for i in &c.invitations {
        let Some(link) = &i.link else { continue };
        // Seat-keyed cleanup: a requirement is released only when the seat it was issued for is no longer
        // the clone's (succession) or the want is gone (opt-out, channel removed). Occupancy and
        // retirement release nothing; a purge ends the memberships (threads finalizes the seat).
        let Some(current_seat) = &threads_seat else {
            continue;
        };
        let current = &link.seat == current_seat;
        let wanted = desired
            .iter()
            .any(|(t, k, _)| *t == i.thread && *k == i.constraint);
        if i.constraint == InviteConstraint::Required
            && matches!(
                i.state,
                InvitationState::Pending | InvitationState::Accepted
            )
            && (!current || !wanted)
        {
            out.push(want_payload(
                g,
                object.clone(),
                c.rev,
                Payload::Release {
                    thread: i.thread.clone(),
                    constraint: i.constraint,
                },
            ));
            continue;
        }
        if !current {
            continue;
        }
        let leaving = i.constraint == InviteConstraint::Ordinary
            && i.state == InvitationState::Accepted
            && !seat.is_some_and(|s| s.participation.seat_wide.contains(&i.thread));
        if i.state == InvitationState::Pending || leaving {
            out.push(want_payload(
                g,
                object.clone(),
                c.rev,
                Payload::Poll {
                    thread: i.thread.clone(),
                    constraint: i.constraint,
                    leaving,
                },
            ));
        }
    }
}

/// A notification want targeting one seat channel (ensuring the channel first if absent).
pub(super) fn seat_notify_want(
    seat: &SeatRecord,
    op: OpId,
    purpose: &str,
    severity: Severity,
    body: String,
    key: String,
) -> Want {
    Want {
        kind: EffectKind::Notify,
        object: seat.id.to_any(),
        op,
        identity_rev: 0,
        fencing_rev: seat.rev,
        payload: Payload::Notify {
            purpose: purpose.into(),
            severity,
            body,
            key,
        },
        after: seat
            .channel
            .thread_id
            .is_none()
            .then(|| After::Ensure(seat.id.to_any()))
            .into_iter()
            .collect(),
    }
}

fn admit_bookkeeping(cx: &ExecCx<'_>, mut args: serde_json::Value) -> Result<(), ExecOutcome> {
    namespace::scoped_stamp(&mut args);
    let request = ChangeRequest {
        kind: RequestKind::Bookkeeping,
        args,
        relied_on: vec![],
        requester: Requester::default(),
        supersedes: None,
        confirmed: None,
    };
    cx.writer
        .admit(request)
        .map(|_| ())
        .map_err(|e| ExecOutcome::Transient(format!("bookkeeping write: {e}")))
}

/// One invitation write-back. `expect_seat`: only apply while the stored invitation still belongs to the
/// threads seat the effect acted for, so a late write about a previous seat never overwrites the new one's.
struct InvWrite<'a> {
    clone: &'a CloneId,
    thread: &'a str,
    constraint: InviteConstraint,
    state: InvitationState,
    link: &'a ThreadsLink,
    expect_seat: Option<&'a str>,
}

impl ThreadsExecutor {
    fn record_invitation(&self, cx: &ExecCx<'_>, w: InvWrite<'_>) -> Result<(), ExecOutcome> {
        admit_bookkeeping(
            cx,
            serde_json::json!({
                "sub": "invitation", "clone": w.clone, "thread": w.thread, "constraint": w.constraint,
                "state": w.state, "link": w.link, "expect_seat": w.expect_seat,
            }),
        )
    }

    pub(super) async fn ensure(&self, cx: &ExecCx<'_>, g: &Graph, e: &EffectRecord) -> ExecOutcome {
        let Some((scope, channel, topic, active)) = g.channel(&e.object) else {
            return ExecOutcome::Obsolete;
        };
        if !active {
            return ExecOutcome::Obsolete;
        }
        if channel.thread_id.is_some() {
            return ExecOutcome::Done;
        }
        let key = OpKey(namespace::salt(&g.epoch, &format!("ensure:{}", e.object)));
        match self.threads.ensure_thread(scope, &topic, &key).await {
            Ok(thread) => {
                if let Err(o) = admit_bookkeeping(
                    cx,
                    serde_json::json!({ "sub": "channel", "object": e.object, "thread_id": thread.0 }),
                ) {
                    return o;
                }
                let _ = self.journal.meta_set(
                    &namespace::salt(&g.epoch, &format!("{TOPIC_PREFIX}{}", e.object)),
                    &topic,
                );
                ExecOutcome::Done
            }
            Err(err) => port_outcome(err),
        }
    }

    pub(super) async fn set_topic(&self, g: &Graph, e: &EffectRecord) -> ExecOutcome {
        let Some((_, channel, topic, active)) = g.channel(&e.object) else {
            return ExecOutcome::Obsolete;
        };
        if !active {
            return ExecOutcome::Obsolete;
        }
        let Some(thread) = channel.thread_id.clone() else {
            return ExecOutcome::Deferred("channel not created yet".into());
        };
        let key = OpKey(namespace::salt(
            &g.epoch,
            &format!("topic:{}:{:016x}", e.object, topic_generation(&topic)),
        ));
        match self
            .threads
            .set_topic(&ThreadRef(thread), &topic, &key)
            .await
        {
            Ok(()) => {
                let _ = self.journal.meta_set(
                    &namespace::salt(&g.epoch, &format!("{TOPIC_PREFIX}{}", e.object)),
                    &topic,
                );
                ExecOutcome::Done
            }
            Err(err) => port_outcome(err),
        }
    }

    pub(super) async fn invite(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        thread: &str,
        constraint: InviteConstraint,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        if clone.threads_seat.is_none() {
            return ExecOutcome::Deferred("no threads seat yet".into());
        }
        if !g.clone_active(clone) {
            return ExecOutcome::Obsolete;
        }
        let Some(seat) = g.membership_seat(clone).map(ThreadsSeatRef) else {
            return ExecOutcome::Obsolete;
        };
        let thread_ref = ThreadRef(thread.to_owned());
        let key = OpKey(format!(
            "invite:{thread}:{}:{}:{}",
            seat.0,
            constraint_name(constraint),
            short(&e.id)
        ));
        if let Err(err) = self
            .threads
            .invite(&thread_ref, &seat, constraint, &key)
            .await
        {
            return port_outcome(err);
        }
        // What threads reports now; a failed read only delays the ids, never invents a state.
        let detail = self
            .threads
            .membership_detail(&thread_ref, &seat)
            .await
            .ok()
            .flatten();
        let state = detail
            .as_ref()
            .map_or(InvitationState::Pending, |d| d.state);
        let link = ThreadsLink {
            seat: seat.0.clone(),
            occupant: clone
                .occupant
                .as_ref()
                .map(|o| o.native_session.to_string()),
            invitation: detail.as_ref().and_then(|d| d.invitation.clone()),
            requirement: detail.as_ref().and_then(|d| d.requirement.clone()),
            revision: detail.as_ref().and_then(|d| d.revision),
        };
        match self.record_invitation(
            cx,
            InvWrite {
                clone: &clone.id,
                thread,
                constraint,
                state,
                link: &link,
                expect_seat: None,
            },
        ) {
            Ok(()) => ExecOutcome::Done,
            Err(o) => o,
        }
    }

    pub(super) async fn release(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        thread: &str,
        constraint: InviteConstraint,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        let Some(inv) = clone
            .invitations
            .iter()
            .find(|i| i.thread == thread && i.constraint == constraint)
        else {
            return ExecOutcome::Obsolete;
        };
        let Some(link) = inv.link.clone() else {
            return ExecOutcome::Obsolete;
        };
        let key = OpKey(format!(
            "release:{thread}:{}:{}",
            link.seat,
            link.requirement.as_deref().unwrap_or("-")
        ));
        match self
            .threads
            .release_requirement(
                &ThreadRef(thread.to_owned()),
                &ThreadsSeatRef(link.seat.clone()),
                &key,
            )
            .await
        {
            Ok(()) => match self.record_invitation(
                cx,
                InvWrite {
                    clone: &clone.id,
                    thread,
                    constraint,
                    state: InvitationState::Released,
                    link: &link,
                    expect_seat: Some(link.seat.as_str()),
                },
            ) {
                Ok(()) => ExecOutcome::Done,
                Err(o) => o,
            },
            Err(err) => port_outcome(err),
        }
    }

    pub(super) async fn notify(
        &self,
        g: &Graph,
        e: &EffectRecord,
        purpose: &str,
        severity: Severity,
        body: &str,
        key: &str,
    ) -> ExecOutcome {
        let thread = g.notify_channel_owner(&e.object).and_then(|owner| {
            g.channel(&owner)
                .and_then(|(_, c, _, _)| c.thread_id.clone())
        });
        let Some(thread) = thread else {
            return ExecOutcome::Deferred("channel not created yet".into());
        };
        match self
            .threads
            .notify(&ThreadRef(thread), severity, body, &OpKey(key.to_owned()))
            .await
        {
            Ok(()) => {
                if purpose == "reload_required" {
                    let _ = self.journal.meta_set(
                        &namespace::salt(&g.epoch, &format!("{RELOAD_PREFIX}{}", e.object)),
                        "1",
                    );
                }
                ExecOutcome::Done
            }
            Err(err) => port_outcome(err),
        }
    }

    /// Membership polling: record what threads reports, and only that.
    pub(super) async fn poll(
        &self,
        cx: &ExecCx<'_>,
        g: &Graph,
        e: &EffectRecord,
        thread: &str,
        constraint: InviteConstraint,
        leaving: bool,
    ) -> ExecOutcome {
        let clone = match Self::require_clone(g, &e.object) {
            Ok(c) => c,
            Err(o) => return o,
        };
        let Some(inv) = clone
            .invitations
            .iter()
            .find(|i| i.thread == thread && i.constraint == constraint)
        else {
            return ExecOutcome::Obsolete;
        };
        let Some(link) = inv.link.clone() else {
            return ExecOutcome::Obsolete;
        };
        let detail = match self
            .threads
            .membership_detail(
                &ThreadRef(thread.to_owned()),
                &ThreadsSeatRef(link.seat.clone()),
            )
            .await
        {
            Ok(d) => d,
            Err(err) => return port_outcome(err),
        };
        // No membership yet: the invitation is still pending on the threads side.
        let read = detail
            .as_ref()
            .map_or(InvitationState::Pending, |d| d.state);
        // Threads reads every pending or accepted membership of a retired seat as Retired, reversible or final,
        // while the episode itself is untouched (an un-retire brings it back as it was). That is the seat's
        // retirement, which the seat fact carries, not an outcome of the invitation: record nothing for it and
        // stop polling. A reversible retirement keeps the memberships (D2); a final one is the succession's.
        let seat_retired = read == InvitationState::Retired;
        let state = if seat_retired { inv.state } else { read };
        let mut fresh = link.clone();
        if let Some(d) = &detail {
            fresh.invitation = d.invitation.clone().or(fresh.invitation);
            fresh.requirement = d.requirement.clone().or(fresh.requirement);
            fresh.revision = d.revision.or(fresh.revision);
        }
        if (state != inv.state || fresh != link)
            && let Err(o) = self.record_invitation(
                cx,
                InvWrite {
                    clone: &clone.id,
                    thread,
                    constraint,
                    state,
                    link: &fresh,
                    expect_seat: Some(link.seat.as_str()),
                },
            )
        {
            return o;
        }
        let settled = seat_retired
            || match state {
                InvitationState::Pending => false,
                InvitationState::Accepted => !leaving,
                InvitationState::Released | InvitationState::Retired => true,
            };
        if settled {
            ExecOutcome::Done
        } else {
            ExecOutcome::Transient(format!("{thread}: still {state:?}").to_lowercase())
        }
    }
}
