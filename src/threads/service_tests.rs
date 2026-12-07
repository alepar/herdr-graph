//! The real adapter against an in-process stand-in for the threads service socket: framing, registration,
//! busy handling, replay of an unresolved mutation, and the membership mapping. (The real daemon is exercised
//! by the opt-in `tests/threads_real.rs`.)
use super::adapter::ServiceThreads;
use crate::model::HerdrPaneId;
use crate::model::clone::{InvitationState, InviteConstraint};
use crate::ports::threads::*;
use herdr_threads::daemon::transport::{read_frame, write_frame};
use herdr_threads::protocol::ids::{
    InvitationId, RequirementId, SeatId, ServiceAuthorId, ThreadId,
};
use herdr_threads::protocol::results::{ApiError, ErrorCode};
use herdr_threads::protocol::service::{
    ContinuityKeyReservation, ManagedThread, RequiredMembership, RequirementState, ResurrectSeat,
    ServiceInvitation, ServiceMembership, ServiceOperation, ServiceRegistration, ServiceRequest,
    ServiceResult, ServiceWireRequest, ServiceWireResponse, VoluntaryMembershipState,
};
use herdr_threads::protocol::time::UtcMillis;
use herdr_threads::protocol::wire::PROTOCOL_VERSION;
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const BOOT: &str = "123e4567-e89b-12d3-a456-426614174001";

#[derive(Default)]
struct Service {
    busy: AtomicBool,
    no_send_time_receipts: AtomicBool,
    drop_capability_probe: AtomicBool,
    /// Close the connection on the next mutation without answering (an unknown outcome).
    drop_next_mutation: AtomicBool,
    registers: AtomicUsize,
    /// `(operation key, request id)` of every mutation frame received.
    mutations: Mutex<Vec<(String, String)>>,
    members: Mutex<Vec<ServiceMembership>>,
    /// `(thread, explicit recipients)` of every Send.
    sent: Mutex<Vec<(String, Vec<String>)>>,
    /// Seats whose receipt for the sent message is acknowledged (others stay pending).
    acked: Mutex<Vec<String>>,
    /// Answer every `ReserveContinuityKey` with this error code instead of a reservation.
    reserve_error: Mutex<Option<ErrorCode>>,
    /// `(key, seat)` of every `ReserveContinuityKey` received.
    reserved: Mutex<Vec<(String, Option<String>)>>,
    /// The capability named by every registration.
    capabilities: Mutex<Vec<String>>,
    /// Every `ResurrectSeat` received.
    resurrects: Mutex<Vec<ResurrectSeat>>,
    /// Answers for the next `ResurrectSeat`s, in order; `SeatResurrected` once they run out.
    resurrect_answers: Mutex<std::collections::VecDeque<Result<ServiceResult, ApiError>>>,
}

fn api_error(code: ErrorCode) -> ApiError {
    let detail = format!("{code:?}");
    ApiError::constructor_for(code)(&detail)
}

fn requirement(thread: &ThreadId, seat: &SeatId, state: RequirementState) -> RequiredMembership {
    RequiredMembership {
        requirement: RequirementId::new("requirement-1"),
        revision: 3,
        invitation: InvitationId::new("inv-1"),
        thread: thread.clone(),
        seat: seat.clone(),
        issuer: ServiceAuthorId::new("graph"),
        state,
        accepted_by: None,
        accepted_at: None,
    }
}

impl Service {
    fn answer(&self, request: &ServiceWireRequest) -> Option<Result<ServiceResult, ApiError>> {
        let author = ServiceAuthorId::new("graph");
        match &request.service {
            ServiceRequest::Register(r) => {
                self.registers.fetch_add(1, Ordering::SeqCst);
                self.capabilities.lock().unwrap().push(r.capability.clone());
                if self.busy.load(Ordering::SeqCst) {
                    return Some(Err(api_error(ErrorCode::ServiceBusy)));
                }
                Some(Ok(ServiceResult::Registered(ServiceRegistration {
                    author,
                    daemon_boot: BOOT.into(),
                    connection_generation: 1,
                })))
            }
            ServiceRequest::Operation(op) => {
                if let Some(key) = op.operation_key() {
                    self.mutations
                        .lock()
                        .unwrap()
                        .push((key.as_str().to_owned(), request.request_id.clone()));
                    if self.drop_next_mutation.swap(false, Ordering::SeqCst) {
                        return None;
                    }
                }
                Some(Ok(match op {
                    ServiceOperation::EnsureThread(e) => {
                        ServiceResult::ThreadEnsured(ManagedThread { thread: e.thread.clone(), owner: author, archived: false })
                    }
                    ServiceOperation::SetTopic(t) => {
                        ServiceResult::TopicChanged(ManagedThread { thread: t.thread.clone(), owner: author, archived: false })
                    }
                    ServiceOperation::Invite(i) => {
                        let required = i.constraint == herdr_threads::protocol::service::InvitationConstraint::Required;
                        let req = required.then(|| requirement(&i.thread, &i.seat, RequirementState::Pending));
                        self.members.lock().unwrap().push(ServiceMembership {
                            thread: i.thread.clone(),
                            seat: i.seat.clone(),
                            voluntary_state: VoluntaryMembershipState::Invited,
                            requirement: req.clone(),
                        });
                        ServiceResult::Invitation(ServiceInvitation { invitation: InvitationId::new("inv-1"), requirement: req })
                    }
                    ServiceOperation::Notify(_) => serde_json::from_value(json!({
                        "kind": "notification", "data": { "summary": {
                            "message": "notify-1", "thread": "t", "author": null, "kind": "info", "sequence": 1,
                            "created_at": 1, "actor_label": "graph", "preview_data": "x", "preview_omitted": false,
                            "preview_detail_argv": null }, "author": "graph" }
                    }))
                    .unwrap(),
                    ServiceOperation::Membership(q) => {
                        let items: Vec<_> = self
                            .members
                            .lock()
                            .unwrap()
                            .iter()
                            .filter(|m| m.thread == q.thread && q.seat.as_ref().is_none_or(|s| s == &m.seat))
                            .cloned()
                            .collect();
                        serde_json::from_value(json!({
                            "kind": "membership", "data": { "items": items, "next_cursor": null, "next_argv": null,
                                "high_water_ordinal": 0, "scope_revision": null, "has_more": false,
                                "stop_reason": "complete", "consistency": "bounded_live" }
                        }))
                        .unwrap()
                    }
                    ServiceOperation::ReleaseRequirement(r) => {
                        let mut members = self.members.lock().unwrap();
                        let m = members.iter_mut().find(|m| m.thread == r.thread && m.seat == r.seat).unwrap();
                        m.requirement = Some(requirement(&r.thread, &r.seat, RequirementState::Released));
                        ServiceResult::RequirementReleased(m.requirement.clone().unwrap())
                    }
                    ServiceOperation::Archive(_) | ServiceOperation::Reopen(_) => return Some(Err(api_error(ErrorCode::Unsupported))),
                    ServiceOperation::Send(m) => {
                        let recipients: Vec<String> = m.recipients.iter().map(|r| r.as_str().to_owned()).collect();
                        let n = recipients.len();
                        self.sent.lock().unwrap().push((m.thread.as_str().to_owned(), recipients));
                        serde_json::from_value(json!({
                            "kind": "message_sent", "data": { "summary": {
                                "message": "msg-1", "thread": m.thread.as_str(), "author": null, "kind": "ordinary",
                                "sequence": 7, "created_at": 1, "actor_label": "graph", "preview_data": "x",
                                "preview_omitted": false, "preview_detail_argv": null },
                              "author": "graph", "recipient_count": n.max(1), "receipt_duration_millis": 600000 }
                        }))
                        .unwrap()
                    }
                    ServiceOperation::History(_) => return Some(Err(api_error(ErrorCode::Unsupported))),
                    ServiceOperation::ReserveContinuityKey(r) => {
                        self.reserved
                            .lock()
                            .unwrap()
                            .push((r.key.as_str().to_owned(), r.seat.as_ref().map(|s| s.as_str().to_owned())));
                        let code = self.reserve_error.lock().unwrap().clone();
                        if let Some(code) = code {
                            return Some(Err(api_error(code)));
                        }
                        ServiceResult::ContinuityKeyReserved(ContinuityKeyReservation {
                            key: r.key.clone(),
                            owner: author,
                            seat: r.seat.clone(),
                            reserved_at: UtcMillis(1),
                        })
                    }
                    ServiceOperation::ResurrectSeat(r) => {
                        self.resurrects.lock().unwrap().push(r.clone());
                        match self.resurrect_answers.lock().unwrap().pop_front() {
                            Some(answer) => return Some(answer),
                            None => ServiceResult::SeatResurrected(r.seat.clone()),
                        }
                    }
                    ServiceOperation::ReleaseContinuityKey(_)
                    | ServiceOperation::UnretireSeat(_)
                    | ServiceOperation::FinalizeRetirement(_)
                    | ServiceOperation::ContinuityAlerts(_) => {
                        return Some(Err(api_error(ErrorCode::Unsupported)));
                    }
                    ServiceOperation::Receipts(q) => {
                        let acked = self.acked.lock().unwrap().clone();
                        let seats: Vec<String> =
                            self.sent.lock().unwrap().last().map(|(_, r)| r.clone()).unwrap_or_default();
                        let items: Vec<_> = seats
                            .iter()
                            .map(|seat| {
                                let done = acked.contains(seat);
                                let st = if done { "acknowledged" } else { "pending" };
                                json!({ "seat": seat, "status": st, "physical_status": st, "effective_status": st,
                                        "retirement_cutover": null, "cleanup_state": null,
                                        "ack_provenance": done.then(|| json!({ "actor": seat, "generation": 1,
                                            "native_observation": "ack", "decided_at": 1_700_000_000_000i64 })) })
                            })
                            .collect();
                        let n_acked = items.iter().filter(|i| i["effective_status"] == "acknowledged").count();
                        serde_json::from_value(json!({
                            "kind": "receipts", "data": {
                                "message": { "message": q.message.as_str(), "thread": "t", "author": null, "kind": "ordinary",
                                    "sequence": 7, "created_at": 1, "actor_label": "graph", "preview_data": "x",
                                    "preview_omitted": false, "preview_detail_argv": null },
                                "delivery": { "committed": seats.len(), "attempted": null, "submitted": null, "read": null,
                                              "acknowledged": n_acked },
                                "recipients": { "items": items, "next_cursor": null, "next_argv": null,
                                    "high_water_ordinal": 0, "scope_revision": null, "has_more": false,
                                    "stop_reason": "complete", "consistency": "bounded_live" } }
                        }))
                        .unwrap()
                    }
                }))
            }
        }
    }
}

async fn serve(listener: tokio::net::UnixListener, svc: Arc<Service>) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let svc = svc.clone();
        tokio::spawn(async move {
            while let Ok(bytes) = read_frame(&mut stream).await {
                if let Ok(request) =
                    serde_json::from_slice::<herdr_threads::protocol::wire::WireRequest>(&bytes)
                {
                    assert!(matches!(
                        request.command,
                        herdr_threads::protocol::commands::Command::Capabilities
                    ));
                    if svc.drop_capability_probe.load(Ordering::SeqCst) {
                        return;
                    }
                    let capabilities = if svc.no_send_time_receipts.load(Ordering::SeqCst) {
                        vec![]
                    } else {
                        vec!["messages.send_time_receipts_v1".into()]
                    };
                    let response = herdr_threads::protocol::wire::WireResponse {
                        version: PROTOCOL_VERSION,
                        request_id: request.request_id,
                        instance: request.expected_instance,
                        daemon_boot: BOOT.into(),
                        result: Ok(
                            herdr_threads::protocol::results::CommandResult::Capabilities(
                                herdr_threads::protocol::results::CapabilityList { capabilities },
                            ),
                        ),
                    };
                    write_frame(&mut stream, &serde_json::to_vec(&response).unwrap())
                        .await
                        .unwrap();
                    return;
                }
                let Ok(request) = serde_json::from_slice::<ServiceWireRequest>(&bytes) else {
                    return;
                };
                let Some(result) = svc.answer(&request) else {
                    return;
                };
                let response = ServiceWireResponse {
                    version: PROTOCOL_VERSION,
                    request_id: request.request_id.clone(),
                    instance: request.expected_instance.clone(),
                    daemon_boot: BOOT.into(),
                    result,
                };
                if write_frame(&mut stream, &serde_json::to_vec(&response).unwrap())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    svc: Arc<Service>,
    threads: ServiceThreads,
    intents: PathBuf,
    instance: herdr_threads::node::NodeUuid,
}

async fn fx() -> Fx {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("t.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let svc = Arc::new(Service::default());
    tokio::spawn(serve(listener, svc.clone()));
    let intents = ServiceThreads::intents_dir_in(dir.path());
    let instance = herdr_threads::node::NodeUuid::from_bytes(*uuid::Uuid::new_v4().as_bytes());
    let threads =
        ServiceThreads::with_system_clock(socket, intents.clone(), instance, host()).unwrap();
    Fx {
        _dir: dir,
        svc,
        threads,
        intents,
        instance,
    }
}

fn host() -> herdr_threads::protocol::ids::HostLocator {
    herdr_threads::protocol::ids::HostLocator::parse("/host.sock").unwrap()
}

fn seat(s: &str) -> ThreadsSeatRef {
    ThreadsSeatRef(s.into())
}

#[tokio::test]
async fn ensure_invite_membership_release_round_trip() {
    let fx = fx().await;
    let key = OpKey("ensure:st_01ABC".into());
    let thread = fx
        .threads
        .ensure_thread(ChannelScope::Seat, "alpha/foreman", &key)
        .await
        .unwrap();
    assert_eq!(
        thread,
        ThreadRef("hg-st_01abc".into()),
        "thread id derived from the object id"
    );
    assert!(
        fx.threads
            .membership(&thread, &seat("seat-A"))
            .await
            .unwrap()
            .is_none(),
        "no invitation yet"
    );

    fx.threads
        .invite(
            &thread,
            &seat("seat-A"),
            InviteConstraint::Required,
            &OpKey("invite:1".into()),
        )
        .await
        .unwrap();
    let d = fx
        .threads
        .membership_detail(&thread, &seat("seat-A"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        d.state,
        InvitationState::Pending,
        "never accepted by anyone"
    );
    assert_eq!(d.invitation.as_deref(), Some("inv-1"));
    assert_eq!(d.requirement.as_deref(), Some("requirement-1"));
    assert_eq!(d.revision, Some(3));
    assert_eq!(
        fx.threads
            .membership(&thread, &seat("seat-A"))
            .await
            .unwrap(),
        Some(InvitationState::Pending)
    );

    fx.threads
        .set_topic(&thread, "alpha/boss", &OpKey("topic:1".into()))
        .await
        .unwrap();
    fx.threads
        .notify(&thread, Severity::Info, "hello", &OpKey("notify:1".into()))
        .await
        .unwrap();

    fx.threads
        .release_requirement(&thread, &seat("seat-A"), &OpKey("release:1".into()))
        .await
        .unwrap();
    assert_eq!(
        fx.threads
            .membership(&thread, &seat("seat-A"))
            .await
            .unwrap(),
        Some(InvitationState::Released)
    );
    // Releasing an already-released requirement is clean and sends nothing.
    let before = fx.svc.mutations.lock().unwrap().len();
    fx.threads
        .release_requirement(&thread, &seat("seat-A"), &OpKey("release:2".into()))
        .await
        .unwrap();
    fx.threads
        .release_requirement(&thread, &seat("seat-B"), &OpKey("release:3".into()))
        .await
        .unwrap();
    assert_eq!(fx.svc.mutations.lock().unwrap().len(), before);

    assert_eq!(
        fx.svc.registers.load(Ordering::SeqCst),
        1,
        "one registration for the whole session"
    );
    let keys: Vec<String> = fx
        .svc
        .mutations
        .lock()
        .unwrap()
        .iter()
        .map(|m| m.0.clone())
        .collect();
    assert_eq!(keys.len(), 5);
    assert!(keys.contains(&"ensure:st_01ABC".to_owned()));
    assert!(
        keys.iter()
            .any(|k| k.starts_with("release:1:requirement-1")),
        "release key carries the queried requirement: {keys:?}"
    );
    assert!(
        std::fs::read_dir(&fx.intents).unwrap().next().is_none(),
        "completed intents are cleaned up"
    );
}

#[tokio::test]
async fn ordinary_membership_maps_voluntary_state() {
    let fx = fx().await;
    let thread = fx
        .threads
        .ensure_thread(ChannelScope::Teamspace, "t", &OpKey("ensure:ts_X".into()))
        .await
        .unwrap();
    fx.threads
        .invite(
            &thread,
            &seat("seat-A"),
            InviteConstraint::Ordinary,
            &OpKey("invite:o".into()),
        )
        .await
        .unwrap();
    let d = fx
        .threads
        .membership_detail(&thread, &seat("seat-A"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((d.state, d.requirement), (InvitationState::Pending, None));
    for (voluntary, want) in [
        (
            VoluntaryMembershipState::Joined,
            Some(InvitationState::Accepted),
        ),
        (
            VoluntaryMembershipState::Left,
            Some(InvitationState::Released),
        ),
        (
            VoluntaryMembershipState::Retired,
            Some(InvitationState::Retired),
        ),
        (VoluntaryMembershipState::Absent, None),
    ] {
        fx.svc.members.lock().unwrap()[0].voluntary_state = voluntary;
        assert_eq!(
            fx.threads
                .membership(&thread, &seat("seat-A"))
                .await
                .unwrap(),
            want,
            "{voluntary:?}"
        );
    }
}

#[tokio::test]
async fn busy_service_is_reported_once_per_call_never_forced() {
    let fx = fx().await;
    fx.svc.busy.store(true, Ordering::SeqCst);
    for n in 1..=3 {
        let r = fx
            .threads
            .ensure_thread(ChannelScope::Seat, "t", &OpKey("ensure:st_B".into()))
            .await;
        assert!(matches!(r, Err(ThreadsError::ServiceBusy)), "{r:?}");
        assert_eq!(
            fx.svc.registers.load(Ordering::SeqCst),
            n,
            "exactly one registration attempt per call"
        );
    }
    assert!(fx.svc.mutations.lock().unwrap().is_empty());
    fx.svc.busy.store(false, Ordering::SeqCst);
    fx.threads
        .ensure_thread(ChannelScope::Seat, "t", &OpKey("ensure:st_B".into()))
        .await
        .unwrap();
}

#[tokio::test]
async fn no_daemon_is_a_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let t = ServiceThreads::with_system_clock(
        dir.path().join("absent.sock"),
        dir.path().join("i/intents"),
        herdr_threads::node::NodeUuid::from_bytes(*uuid::Uuid::new_v4().as_bytes()),
        host(),
    )
    .unwrap();
    let r = t
        .ensure_thread(ChannelScope::Seat, "t", &OpKey("ensure:st_X".into()))
        .await;
    assert!(matches!(r, Err(ThreadsError::Disconnected(_))), "{r:?}");
    assert!(matches!(
        t.membership(&ThreadRef("t".into()), &seat("s")).await,
        Err(ThreadsError::Disconnected(_))
    ));
}

#[tokio::test]
async fn unresolved_mutation_is_replayed_with_its_original_envelope() {
    let fx = fx().await;
    fx.svc.drop_next_mutation.store(true, Ordering::SeqCst);
    let key = OpKey("ensure:st_R".into());
    let first = fx
        .threads
        .ensure_thread(ChannelScope::Seat, "t", &key)
        .await;
    assert!(
        matches!(first, Err(ThreadsError::Disconnected(_))),
        "outcome unknown: {first:?}"
    );
    // The next attempt registers again and replays the saved intent instead of building a new one.
    let thread = fx
        .threads
        .ensure_thread(ChannelScope::Seat, "t", &key)
        .await
        .unwrap();
    assert_eq!(thread, ThreadRef("hg-st_r".into()));
    let seen = fx.svc.mutations.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(
        seen[0], seen[1],
        "same operation key and the same request id: an exact replay"
    );
    assert_eq!(fx.svc.registers.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn unresolved_intents_survive_a_restart_of_the_adapter() {
    let fx = fx().await;
    fx.svc.drop_next_mutation.store(true, Ordering::SeqCst);
    let key = OpKey("ensure:st_P".into());
    assert!(
        fx.threads
            .ensure_thread(ChannelScope::Seat, "t", &key)
            .await
            .is_err()
    );
    // A new adapter over the same intents directory (the daemon restarted) replays it before anything new.
    let socket = fx._dir.path().join("t.sock");
    let again =
        ServiceThreads::with_system_clock(socket, fx.intents.clone(), fx.instance, host()).unwrap();
    again
        .ensure_thread(ChannelScope::Seat, "t", &OpKey("ensure:st_Q".into()))
        .await
        .unwrap();
    let keys: Vec<String> = fx
        .svc
        .mutations
        .lock()
        .unwrap()
        .iter()
        .map(|m| m.0.clone())
        .collect();
    assert_eq!(
        keys,
        vec!["ensure:st_P", "ensure:st_P", "ensure:st_Q"],
        "the old intent first, then the new operation"
    );
}

#[cfg(feature = "threads-service-ack")]
mod ack {
    use super::*;

    /// Send posts an ACK-required request to the given threads seats; Receipts maps each recipient's effective
    /// status, with the ACK time from its provenance.
    #[tokio::test]
    async fn send_request_and_receipt_state_round_trip() {
        let fx = fx().await;
        let thread = fx
            .threads
            .ensure_thread(ChannelScope::Seat, "t", &OpKey("ensure:st_S".into()))
            .await
            .unwrap();
        let seats = [
            ThreadsSeatRef("seat-a".into()),
            ThreadsSeatRef("seat-b".into()),
        ];
        let msg = fx
            .threads
            .send_request(
                &thread,
                &seats,
                "process rq_1",
                &OpKey("deliver:rq_1".into()),
            )
            .await
            .unwrap();
        assert_eq!(msg, MessageRef("msg-1".into()));
        let sent = fx.svc.sent.lock().unwrap().clone();
        assert_eq!(
            sent,
            vec![(
                thread.0.clone(),
                vec!["seat-a".to_owned(), "seat-b".to_owned()]
            )]
        );
        fx.svc.acked.lock().unwrap().push("seat-a".into());
        let r = fx
            .threads
            .receipt_state(std::slice::from_ref(&msg))
            .await
            .unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].message, msg);
        assert_eq!(r[0].recipients.len(), 2);
        assert!(
            matches!(r[0].recipients[0].state, ReceiptState::Acknowledged { at } if at.timestamp_millis() == 1_700_000_000_000)
        );
        assert_eq!(r[0].recipients[1].state, ReceiptState::Pending);
        // The same delivery key again carries the same operation key, which the daemon deduplicates
        // (journaled exactly-once server side; this stand-in does not model that).
        fx.threads
            .send_request(
                &thread,
                &seats,
                "process rq_1",
                &OpKey("deliver:rq_1".into()),
            )
            .await
            .unwrap();
        let keys: Vec<String> = fx
            .svc
            .mutations
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.0.clone())
            .collect();
        assert_eq!(
            keys.iter().filter(|k| k.as_str() == "deliver:rq_1").count(),
            2,
            "{keys:?}"
        );
    }

    /// A daemon that refuses graph's `service_session_v4` registration as unsupported (older than threads
    /// 3.5.0) is a named error on the `threads` status probe, not a silent Notify fallback; a registration the
    /// daemon serves selects ServiceAck.
    #[tokio::test]
    async fn old_daemon_refusing_v4_is_an_error_not_a_notify_fallback() {
        let fx = fx().await;
        // The stand-in's Register ignores the capability and succeeds, i.e. it serves v4.
        assert_eq!(
            fx.threads.delivery_capability().await.unwrap(),
            DeliveryCapability::ServiceAck
        );
        let dir = tempfile::tempdir().unwrap();
        let old = super::old_daemon(dir.path());
        for _ in 0..2 {
            match old.delivery_capability().await {
                Err(ThreadsError::Rejected(m)) => assert!(
                    m.contains("service_session_v4") && m.contains(">= 3.6.0"),
                    "{m}"
                ),
                other => panic!("expected the named v4 refusal, got {other:?}"),
            }
        }
        let none = ServiceThreads::with_system_clock(
            dir.path().join("none.sock"),
            dir.path().join("j/intents"),
            herdr_threads::node::NodeUuid::from_bytes(*uuid::Uuid::new_v4().as_bytes()),
            host(),
        )
        .unwrap();
        assert!(matches!(
            none.delivery_capability().await,
            Err(ThreadsError::Disconnected(_))
        ));
    }
}

/// A threads daemon that refuses every registration as an unsupported capability (one older than 3.5.0, which
/// does not serve `service_session_v4`).
fn old_daemon(dir: &std::path::Path) -> ServiceThreads {
    let socket = dir.join("old.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let Ok(bytes) = read_frame(&mut s).await else {
                    return;
                };
                let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                let response = json!({
                    "version": PROTOCOL_VERSION, "request_id": v["request_id"], "instance": v["expected_instance"],
                    "daemon_boot": BOOT,
                    "result": { "Err": { "code": "unsupported", "detail": "unsupported service capability",
                                          "restart_argv": null, "required_minimum_bytes": null } }
                });
                let _ = write_frame(&mut s, &serde_json::to_vec(&response).unwrap()).await;
            });
        }
    });
    ServiceThreads::with_system_clock(
        socket,
        dir.join("i/intents"),
        herdr_threads::node::NodeUuid::from_bytes(*uuid::Uuid::new_v4().as_bytes()),
        host(),
    )
    .unwrap()
}

/// Graph registers `service_session_v4`, the level `ResurrectSeat` needs, and nothing lower.
#[tokio::test]
async fn graph_registers_service_session_v4() {
    let fx = fx().await;
    fx.threads
        .ensure_thread(ChannelScope::Seat, "t", &OpKey("ensure:st_V4".into()))
        .await
        .unwrap();
    assert_eq!(
        *fx.svc.capabilities.lock().unwrap(),
        vec!["service_session_v4".to_owned()]
    );
    assert_eq!(
        super::adapter::GRAPH_SERVICE_LEVEL.capability(),
        "service_session_v4"
    );
}

/// An older daemon's refusal of the v4 registration is a named error with the upgrade step on every call,
/// never a fallback to v3; the restore calls read it as a definitive `Unsupported` refusal.
#[tokio::test]
async fn v4_registration_refused_is_a_named_error() {
    let dir = tempfile::tempdir().unwrap();
    let old = old_daemon(dir.path());
    match old
        .ensure_thread(ChannelScope::Seat, "t", &OpKey("ensure:st_OLD".into()))
        .await
    {
        Err(ThreadsError::Rejected(m)) => assert_eq!(
            m,
            "herdr-threads daemon refused service_session_v4 (unsupported service capability); \
             upgrade the herdr-threads daemon to >= 3.6.0"
        ),
        other => panic!("expected the named v4 refusal, got {other:?}"),
    }
    let pane = HerdrPaneId("w1:p1".into());
    assert_eq!(
        old.rebind_held_seat(&seat("s"), &pane, &OpKey("rebind:old".into()))
            .await,
        SeatRestoreOutcome::refused(SeatRestoreRefusal::Unsupported)
    );
    assert_eq!(
        old.resurrect_seat(&seat("s"), &pane, None, &OpKey("resurrect:old".into()))
            .await,
        SeatRestoreOutcome::refused(SeatRestoreRefusal::Unsupported)
    );
}

/// `rebind_held_seat` is `ResurrectSeat` with no `replace`, on graph's host and the seat's own pane.
#[tokio::test]
async fn rebind_held_seat_sends_resurrect_with_no_replace() {
    let fx = fx().await;
    let pane = HerdrPaneId("w1:p7".into());
    fx.svc
        .resurrect_answers
        .lock()
        .unwrap()
        .push_back(Ok(ServiceResult::SeatAlreadyResolved(SeatId::new(
            "seat-h",
        ))));
    assert_eq!(
        fx.threads
            .rebind_held_seat(&seat("seat-h"), &pane, &OpKey("rebind:c1:t1".into()))
            .await,
        SeatRestoreOutcome::AlreadyResolved
    );
    assert_eq!(
        fx.threads
            .rebind_held_seat(&seat("seat-h"), &pane, &OpKey("rebind:c1:t2".into()))
            .await,
        SeatRestoreOutcome::Done
    );
    let got = fx.svc.resurrects.lock().unwrap().clone();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].seat.as_str(), "seat-h");
    assert_eq!(got[0].target.as_str(), "w1:p7");
    assert_eq!(got[0].host, host());
    assert_eq!(got[0].replace, None);
    assert_eq!(got[0].operation.as_str(), "rebind:c1:t1");
}

/// `resurrect_seat` names the bare seat to replace and graph's host.
#[tokio::test]
async fn resurrect_seat_sends_replace_and_host() {
    let fx = fx().await;
    let pane = HerdrPaneId("w2:p3".into());
    assert_eq!(
        fx.threads
            .resurrect_seat(
                &seat("seat-old"),
                &pane,
                Some(&seat("seat-bare")),
                &OpKey("resurrect:c1:e1:seat-bare:0".into()),
            )
            .await,
        SeatRestoreOutcome::Done
    );
    let got = fx.svc.resurrects.lock().unwrap().clone();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].seat.as_str(), "seat-old");
    assert_eq!(got[0].target.as_str(), "w2:p3");
    assert_eq!(got[0].host, host());
    assert_eq!(got[0].replace, Some(SeatId::new("seat-bare")));
    assert_eq!(got[0].operation.as_str(), "resurrect:c1:e1:seat-bare:0");
}

/// A refusal is never replayed from the intent journal: a retry under the same key (a `NotFound` re-read or a
/// stale observation) reaches threads again and gets a fresh decision. A busy answer stays pending and is
/// replayed with its original envelope.
#[tokio::test]
async fn restore_retry_under_the_same_key_is_a_fresh_decision() {
    let fx = fx().await;
    let pane = HerdrPaneId("w1:p1".into());
    let key = OpKey("resurrect:c1:e1:none:0".into());
    {
        let mut answers = fx.svc.resurrect_answers.lock().unwrap();
        answers.push_back(Err(api_error(ErrorCode::NotFound)));
        answers.push_back(Err(api_error(ErrorCode::StaleHostObservation)));
        answers.push_back(Err(api_error(ErrorCode::ServiceBusy)));
    }
    let s = seat("s");
    let call = || fx.threads.resurrect_seat(&s, &pane, None, &key);
    assert_eq!(
        call().await,
        SeatRestoreOutcome::refused(SeatRestoreRefusal::NotFound)
    );
    assert_eq!(
        call().await,
        SeatRestoreOutcome::refused(SeatRestoreRefusal::StaleHostObservation)
    );
    assert_eq!(
        call().await,
        SeatRestoreOutcome::refused(SeatRestoreRefusal::ServiceBusy)
    );
    assert_eq!(call().await, SeatRestoreOutcome::Done);
    let seen = fx.svc.mutations.lock().unwrap().clone();
    assert_eq!(seen.len(), 4, "every retry reached threads: {seen:?}");
    assert!(seen.iter().all(|(k, _)| k == "resurrect:c1:e1:none:0"));
    assert_eq!(
        seen[2], seen[3],
        "the busy intent is replayed with its original envelope"
    );
    assert_ne!(seen[0].1, seen[1].1, "a refused intent is not replayed");
}

/// Every answer threads can give a `ResurrectSeat` maps to one port outcome, with the transient/definitive split
/// of the resurrect and rebind executors.
#[test]
fn restore_outcome_maps_every_variant() {
    use super::adapter::{MutateError, restore_outcome};
    use SeatRestoreRefusal as R;
    let api = |code: ErrorCode, pending: bool| {
        Err(MutateError::Api {
            error: api_error(code),
            pending,
        })
    };
    let s = SeatId::new("s");
    assert_eq!(
        restore_outcome(Ok(ServiceResult::SeatResurrected(s.clone()))),
        SeatRestoreOutcome::Done
    );
    assert_eq!(
        restore_outcome(Ok(ServiceResult::SeatAlreadyResolved(s))),
        SeatRestoreOutcome::AlreadyResolved
    );
    assert_eq!(
        restore_outcome(Ok(ServiceResult::TopicChanged(ManagedThread {
            thread: ThreadId::new("t"),
            owner: ServiceAuthorId::new("graph"),
            archived: false,
        }))),
        SeatRestoreOutcome::refused(R::InvalidRequest)
    );
    let table = [
        (ErrorCode::NotFound, R::NotFound, false),
        (ErrorCode::Unauthorized, R::Unauthorized, false),
        (ErrorCode::CallerUnverified, R::Unauthorized, false),
        (ErrorCode::TargetAlreadyOwned, R::TargetAlreadyOwned, false),
        (ErrorCode::InvalidRequest, R::InvalidRequest, false),
        (
            ErrorCode::OperationPayloadMismatch,
            R::InvalidRequest,
            false,
        ),
        (ErrorCode::StoreCorrupt, R::InvalidRequest, false),
        (ErrorCode::Unsupported, R::Unsupported, false),
        (ErrorCode::UnsupportedHarness, R::Unsupported, false),
        (ErrorCode::InstanceMismatch, R::InstanceMismatch, false),
        (ErrorCode::ServiceBusy, R::ServiceBusy, true),
        (ErrorCode::StoreBusy, R::ServiceBusy, true),
        (
            ErrorCode::StaleHostObservation,
            R::StaleHostObservation,
            true,
        ),
        (ErrorCode::UnknownOutcome, R::OutcomeUnknown, true),
        (ErrorCode::HostUnavailable, R::Unreachable, true),
        (ErrorCode::TransportDenied, R::Unreachable, true),
        (ErrorCode::DeadlineExceeded, R::Unreachable, true),
        (ErrorCode::Cancelled, R::Unreachable, true),
        (ErrorCode::StaleServiceGeneration, R::Unreachable, true),
        (ErrorCode::ServiceNotRegistered, R::Unreachable, true),
        (ErrorCode::DaemonBootChanged, R::Unreachable, true),
    ];
    for (code, reason, retryable) in table {
        let got = restore_outcome(api(code.clone(), false));
        assert_eq!(got, SeatRestoreOutcome::refused(reason), "{code:?}");
        assert_eq!(reason.retryable(), retryable, "{code:?}");
    }
    // An intent left pending: busy stays busy, anything else is an unknown outcome (replayed).
    assert_eq!(
        restore_outcome(api(ErrorCode::ServiceBusy, true)),
        SeatRestoreOutcome::refused(R::ServiceBusy)
    );
    for code in [
        ErrorCode::HostUnavailable,
        ErrorCode::UnknownOutcome,
        ErrorCode::NotFound,
    ] {
        assert_eq!(
            restore_outcome(api(code.clone(), true)),
            SeatRestoreOutcome::refused(R::OutcomeUnknown),
            "{code:?}"
        );
    }
    // Local failures: the v4 registration refusal (threads' answer to the registration) is Unsupported; the
    // others keep the transport mapping.
    let local = |e| restore_outcome(Err(MutateError::Local(e)));
    assert_eq!(
        restore_outcome(Err(MutateError::LevelRefused(
            "unsupported service capability".into()
        ))),
        SeatRestoreOutcome::refused(R::Unsupported)
    );
    assert!(!R::Unsupported.retryable());
    assert_eq!(
        local(ThreadsError::Disconnected("gone".into())),
        SeatRestoreOutcome::refused(R::Unreachable)
    );
    // A graph-local failure (intent journal, namespace guard, host claim) is `Disconnected`: retryable.
    for m in [
        "intent journal: permission denied",
        "graph-local: stale external call snapshot; retry from the current committed namespace",
        "graph-local: host claim: no such file or directory",
    ] {
        assert_eq!(
            local(ThreadsError::Disconnected(m.into())),
            SeatRestoreOutcome::Refused {
                reason: R::Unreachable,
                retryable: true
            },
            "{m}"
        );
    }
    assert_eq!(
        local(ThreadsError::ServiceBusy),
        SeatRestoreOutcome::refused(R::ServiceBusy)
    );
    // `Rejected` carries only threads' own answers: definitive.
    assert_eq!(
        local(ThreadsError::Rejected("other".into())),
        SeatRestoreOutcome::refused(R::InvalidRequest)
    );
    assert!(!R::InvalidRequest.retryable());
    // The transport-error mapping the lazy production port uses before any call reaches threads.
    assert_eq!(
        SeatRestoreOutcome::from_error(&ThreadsError::Disconnected("graph-local: x".into())),
        SeatRestoreOutcome::Refused {
            reason: R::Unreachable,
            retryable: true
        }
    );
    assert_eq!(
        SeatRestoreOutcome::from_error(&ThreadsError::Rejected("threads said no".into())),
        SeatRestoreOutcome::Refused {
            reason: R::InvalidRequest,
            retryable: false
        }
    );
}

/// Replacing a node must never reinterpret the old journal under the new identity.
#[tokio::test]
async fn node_change_refuses_old_pending_journal_without_modifying_it() {
    let f = fx().await;
    f.svc.drop_next_mutation.store(true, Ordering::SeqCst);
    let key = OpKey("ensure:old-node-pending".into());
    assert!(
        f.threads
            .ensure_thread(ChannelScope::Seat, "old", &key)
            .await
            .is_err()
    );
    let journal = herdr_threads::client::service::ServiceIntentJournal::open(&f.intents).unwrap();
    let pending = journal.pending().unwrap();
    assert_eq!(pending.len(), 1);
    let before = journal.inspect(&pending[0]).unwrap();
    let new_node = herdr_threads::node::NodeUuid::from_bytes([0x77; 16]);
    assert_ne!(f.instance, new_node);
    let reopened = ServiceThreads::with_system_clock(
        f._dir.path().join("t.sock"),
        f.intents.clone(),
        new_node,
        host(),
    );
    assert!(
        reopened.is_err(),
        "fresh node must require explicit recovery"
    );
    assert_eq!(journal.pending().unwrap(), pending);
    assert_eq!(
        serde_json::to_value(journal.inspect(&pending[0]).unwrap()).unwrap(),
        serde_json::to_value(before).unwrap()
    );
}

#[tokio::test]
async fn pane_resolution_uses_host_guard_and_never_claimless_seats() {
    use crate::model::HerdrPaneId;
    use crate::threads::{PaneSeatMap, ThreadsSeatMap};
    use herdr_threads::protocol::commands::Command;
    use herdr_threads::protocol::results::CommandResult;
    use herdr_threads::protocol::wire::{WireRequest, WireResponse};
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("map.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let peer = tokio::spawn(async move {
        let mut operations = Vec::new();
        for call in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request: WireRequest =
                serde_json::from_slice(&read_frame(&mut stream).await.unwrap()).unwrap();
            let result = match request.command {
                Command::ResolveSeat(q) => {
                    assert_eq!(q.host.as_str(), "/host-a.sock");
                    assert_eq!(q.target.as_str(), "w1:p1");
                    operations.push(q.operation);
                    if call == 2 {
                        Err(api_error(ErrorCode::TargetUnresolved))
                    } else {
                        Ok(CommandResult::SeatResolved(SeatId::new("host-a-seat")))
                    }
                }
                _ => Err(api_error(ErrorCode::InvalidRequest)),
            };
            let response = WireResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                instance: request.expected_instance,
                daemon_boot: BOOT.into(),
                result,
            };
            write_frame(&mut stream, &serde_json::to_vec(&response).unwrap())
                .await
                .unwrap();
        }
        assert_ne!(
            operations[0], operations[1],
            "a cached operation could return a stale seat after rebind"
        );
    });
    let map = ThreadsSeatMap::new(
        socket,
        herdr_threads::node::NodeUuid::from_bytes([1; 16]),
        Arc::new(herdr_threads::app::SystemClock::new()),
        herdr_threads::protocol::ids::HostLocator::parse("/host-a.sock").unwrap(),
    );
    for _ in 0..2 {
        assert_eq!(
            map.seat_for(&HerdrPaneId("w1:p1".into())).await.unwrap(),
            Some(seat("host-a-seat"))
        );
    }
    assert!(
        matches!(
            map.seat_for(&HerdrPaneId("w1:p1".into())).await,
            Err(ThreadsError::Rejected(_))
        ),
        "restore holds must be returned, with no claimless fallback"
    );
    peer.await.unwrap();
}

#[tokio::test]
async fn seat_view_reads_resolved_and_reports_transport_errors() {
    use crate::model::HerdrPaneId;
    use crate::threads::ThreadsSeatMap;
    use herdr_threads::protocol::commands::Command;
    use herdr_threads::protocol::results::{CommandResult, SeatInspection};
    use herdr_threads::protocol::wire::{WireRequest, WireResponse};
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("view.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let inspection: SeatInspection = serde_json::from_value(json!({
        "summary": { "seat": "seat-a", "continuity": "resolved", "target": "w1:p1",
                     "generation": 1, "created_at": 1, "retired_at": null },
        "mapping": { "state": "resolved", "target": "w1:p1", "detail_argv": null },
        "hold": null, "retirement": null,
        "history": { "items": [], "next_cursor": null, "next_argv": null, "high_water_ordinal": 0,
                     "scope_revision": null, "has_more": false, "stop_reason": "complete",
                     "consistency": "bounded_live" },
    }))
    .unwrap();
    let peer = tokio::spawn(async move {
        // Reads: resolved ok; then a refusal (unsupported); then the service goes away.
        for call in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request: WireRequest =
                serde_json::from_slice(&read_frame(&mut stream).await.unwrap()).unwrap();
            let result = match request.command {
                Command::SeatInspect(q) => {
                    assert_eq!(q.seat.as_str(), "seat-a");
                    if call == 0 {
                        Ok(CommandResult::SeatInspect(inspection.clone()))
                    } else {
                        Err(api_error(ErrorCode::Unsupported))
                    }
                }
                _ => Err(api_error(ErrorCode::InvalidRequest)),
            };
            let response = WireResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                instance: request.expected_instance,
                daemon_boot: BOOT.into(),
                result,
            };
            write_frame(&mut stream, &serde_json::to_vec(&response).unwrap())
                .await
                .unwrap();
        }
        drop(listener);
    });
    let map = ThreadsSeatMap::new(
        socket,
        herdr_threads::node::NodeUuid::from_bytes([1; 16]),
        Arc::new(herdr_threads::app::SystemClock::new()),
        herdr_threads::protocol::ids::HostLocator::parse("/host-a.sock").unwrap(),
    );
    let read = map.inspect(&[seat("seat-a")]).await.unwrap();
    assert_eq!(
        read.statuses[&seat("seat-a")],
        SeatStatus::Resolved {
            pane: HerdrPaneId("w1:p1".into())
        }
    );
    assert!(matches!(
        map.inspect(&[seat("seat-a")]).await,
        Err(ThreadsError::Unsupported)
    ));
    peer.await.unwrap();
    assert!(matches!(
        map.inspect(&[seat("seat-a")]).await,
        Err(ThreadsError::Disconnected(_))
    ));
}

#[cfg(feature = "threads-service-ack")]
#[tokio::test]
async fn send_time_receipt_capability_absence_falls_back_but_disconnect_does_not() {
    let f = fx().await;
    f.svc.no_send_time_receipts.store(true, Ordering::SeqCst);
    assert_eq!(
        f.threads.delivery_capability().await.unwrap(),
        DeliveryCapability::NotifyFallback
    );
    let g = fx().await;
    g.svc.drop_capability_probe.store(true, Ordering::SeqCst);
    assert!(matches!(
        g.threads.delivery_capability().await,
        Err(ThreadsError::Disconnected(_))
    ));
}

#[tokio::test]
async fn reserve_outcome_maps_reserved_conflict_and_refusal() {
    let fx = fx().await;
    // Seatless: reserved, bound to nothing; the wire request carries no seat.
    assert_eq!(
        fx.threads
            .reserve_continuity_key("cl_1", None, &OpKey("reserve:cl_1".into()))
            .await
            .unwrap(),
        ReserveOutcome::Reserved { seat: None }
    );
    // Seat-bearing: the answer's binding comes back.
    assert_eq!(
        fx.threads
            .reserve_continuity_key(
                "cl_1",
                Some(&seat("seat-A")),
                &OpKey("reserve:cl_1:A".into())
            )
            .await
            .unwrap(),
        ReserveOutcome::Reserved {
            seat: Some(seat("seat-A"))
        }
    );
    assert_eq!(
        *fx.svc.reserved.lock().unwrap(),
        vec![
            ("cl_1".to_owned(), None),
            ("cl_1".to_owned(), Some("seat-A".to_owned()))
        ]
    );
    // Conflict is a value, not an error.
    *fx.svc.reserve_error.lock().unwrap() = Some(ErrorCode::Conflict);
    assert_eq!(
        fx.threads
            .reserve_continuity_key("cl_2", None, &OpKey("reserve:cl_2".into()))
            .await
            .unwrap(),
        ReserveOutcome::Conflict
    );
    // A refusal (retired, named or hc seat) stays an error.
    *fx.svc.reserve_error.lock().unwrap() = Some(ErrorCode::InvalidRequest);
    let refusal = fx
        .threads
        .reserve_continuity_key("cl_3", Some(&seat("seat-B")), &OpKey("reserve:cl_3".into()))
        .await
        .unwrap_err();
    assert!(
        matches!(&refusal, ThreadsError::Rejected(m) if m.starts_with("InvalidRequest")),
        "{refusal:?}"
    );
    // A busy service is retryable, never a Conflict.
    *fx.svc.reserve_error.lock().unwrap() = Some(ErrorCode::ServiceBusy);
    assert!(matches!(
        fx.threads
            .reserve_continuity_key("cl_4", None, &OpKey("reserve:cl_4".into()))
            .await,
        Err(ThreadsError::ServiceBusy)
    ));
}

#[tokio::test]
async fn resolve_maps_continuity_key_pending_to_not_yet() {
    use crate::model::HerdrPaneId;
    use crate::threads::mapping::SeatResolution;
    use crate::threads::{PaneSeatMap, ThreadsSeatMap};
    use herdr_threads::protocol::commands::Command;
    use herdr_threads::protocol::results::CommandResult;
    use herdr_threads::protocol::wire::{WireRequest, WireResponse};
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("map.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let peer = tokio::spawn(async move {
        for call in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request: WireRequest =
                serde_json::from_slice(&read_frame(&mut stream).await.unwrap()).unwrap();
            let result = match request.command {
                Command::ResolveSeat(q) => {
                    assert_eq!(q.continuity_key, None, "resolve passes no key (hg-66u.44)");
                    match call {
                        0 => Err(api_error(ErrorCode::ContinuityKeyPending)),
                        1 => Err(api_error(ErrorCode::InvalidRequest)),
                        _ => Ok(CommandResult::SeatResolved(SeatId::new("seat-late"))),
                    }
                }
                _ => Err(api_error(ErrorCode::InvalidRequest)),
            };
            let response = WireResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                instance: request.expected_instance,
                daemon_boot: BOOT.into(),
                result,
            };
            write_frame(&mut stream, &serde_json::to_vec(&response).unwrap())
                .await
                .unwrap();
        }
    });
    let map = ThreadsSeatMap::new(
        socket,
        herdr_threads::node::NodeUuid::from_bytes([1; 16]),
        Arc::new(herdr_threads::app::SystemClock::new()),
        herdr_threads::protocol::ids::HostLocator::parse("/host-a.sock").unwrap(),
    );
    let pane = HerdrPaneId("w1:p1".into());
    let op = OpKey("resolve:cl_1:w1:p1".into());
    assert!(
        matches!(
            map.resolve_seat(&pane, &op).await.unwrap(),
            SeatResolution::NotYet(_)
        ),
        "a key bound to an unresolved seat defers; it is not an error"
    );
    assert!(
        matches!(
            map.resolve_seat(&pane, &op).await,
            Err(ThreadsError::Rejected(_))
        ),
        "any other refusal stays an error"
    );
    assert_eq!(
        map.resolve_seat(&pane, &op).await.unwrap(),
        SeatResolution::Seat(seat("seat-late"))
    );
    peer.await.unwrap();
}

#[test]
fn daemon_floor_refuses_below_3_6_0_by_name() {
    use super::adapter::daemon_floor;
    for old in ["3.5.0", "3.5.9", "3.4.1", "3.5.9-rc.1"] {
        let msg = daemon_floor(old).unwrap_err();
        assert!(
            msg.contains("herdr-threads daemon must be at least 3.6.0") && msg.contains(old),
            "{old}: {msg}"
        );
    }
    for ok in ["3.6.0", "3.6.1", "4.0.0", "3.6.0+build.7", "3.10.0"] {
        assert_eq!(daemon_floor(ok), Ok(()), "{ok}");
    }
    // A format graph does not understand is not refused.
    for odd in ["", "dev", "3.6", "3.x.0", "3.5.0.1"] {
        assert_eq!(daemon_floor(odd), Ok(()), "{odd:?}");
    }
}

/// A published descriptor naming `software_version`, next to a bound socket, under a fresh state dir.
fn publish_descriptor(
    state: &std::path::Path,
    software_version: &str,
) -> (
    std::os::unix::net::UnixListener,
    herdr_threads::node::NodeUuid,
) {
    use herdr_threads::daemon::paths::NodePaths;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let paths = NodePaths::resolve(state).unwrap();
    paths.prepare_node_dir().unwrap();
    let socket = std::os::unix::net::UnixListener::bind(&paths.socket_path).unwrap();
    let meta = std::fs::metadata(&paths.socket_path).unwrap();
    let node = herdr_threads::node::NodeUuid::from_bytes([7; 16]);
    std::fs::write(
        &paths.node_json_path,
        serde_json::to_vec(&json!({
            "format": 1, "node_uuid": node, "tag": "abc", "tag_k": 0, "created_at": 1
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        &paths.descriptor_path,
        serde_json::to_vec(&herdr_threads::daemon::ownership::EndpointDescriptor {
            software_version: software_version.into(),
            protocol_version: PROTOCOL_VERSION,
            node_uuid: node,
            boot_id: uuid::Uuid::new_v4(),
            endpoint: paths.socket_path.clone(),
            pid: std::process::id(),
            socket_device: meta.dev(),
            socket_inode: meta.ino(),
        })
        .unwrap(),
    )
    .unwrap();
    for path in [
        &paths.node_json_path,
        &paths.descriptor_path,
        &paths.socket_path,
    ] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    (socket, node)
}

#[test]
fn discover_refuses_a_3_5_daemon_by_name_and_accepts_3_6() {
    for (version, refused) in [("3.5.0", true), ("3.6.0", false)] {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let state = state.canonicalize().unwrap();
        let (_socket, node) = publish_descriptor(&state, version);
        let found = super::discover(&state, &dir.path().join("host.sock"));
        if refused {
            let e = found.unwrap_err();
            assert_eq!(e.kind(), std::io::ErrorKind::Unsupported, "{e}");
            assert!(
                e.to_string()
                    .contains("herdr-threads daemon must be at least 3.6.0 (found 3.5.0)"),
                "{e}"
            );
        } else {
            assert_eq!(found.unwrap().instance, node);
        }
    }
}
