//! UR-026 probe. One malformed retry identity in one MClientRequest must not
//! fail-stop the rank. The tests use the production runtime, the wire decode
//! boundary (`dispatch_client_raw`) and the production engine. They are
//! offline and are not native RADOS evidence.
//!
//! Each probe test asserts the CORRECT behaviour: the rank stays live and a
//! second session is still served. At HEAD the defect makes them fail with
//! `fatal_error = Some("invalid retry identity; exact returned input retained")`.
use super::*;

fn getattr(tid: u64, floor: u64) -> proto::MClientRequest {
    let mut req = proto::MClientRequest::new(tid, MdsOp::GETATTR);
    req.path = WireFilePath::new(1, "");
    req.head.oldest_client_tid = floor;
    req
}

fn reply(peer: &Peer, tid: u64) -> Option<i32> {
    peer.output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
        .map(|raw| MClientReply::from_raw(raw.clone()).unwrap())
        .find(|r| r.tid == tid)
        .map(|r| r.result)
}

/// Client 42 (peer `a`) and client 43 (peer `b`) hold open sessions. `setup`
/// runs for client 42 before client 43 opens. Client 43 is served once first:
/// the request shape and the path grants are valid.
fn two_sessions_with(setup: impl FnOnce(&mut Fixture, &Peer)) -> (Fixture, Peer, Peer) {
    let mut f = Fixture::new();
    let (a, b) = (Peer::new(10), Peer::new(11));
    f.open(42, &a);
    setup(&mut f, &a);
    f.open(43, &b);
    f.send(43, &b, getattr(1, 1));
    f.drain();
    assert_eq!(reply(&b, 1), Some(0), "precondition: well-formed GETATTR");
    (f, a, b)
}

fn two_sessions() -> (Fixture, Peer, Peer) {
    two_sessions_with(|_, _| {})
}

struct Outcome {
    fatal: Option<String>,
    bad_reply: Option<i32>,
    other_reply: Option<i32>,
    has_work: bool,
}

/// Client 42 sends `bad`. Then client 43 sends one well-formed GETATTR (tid 2).
fn probe(f: &mut Fixture, a: &Peer, b: &Peer, bad: proto::MClientRequest) -> Outcome {
    let tid = bad.tid;
    f.send(42, a, bad);
    f.server.pump(&mut f.sessions, 32);
    let fatal = f.server.fatal_error().map(str::to_owned);
    f.send(43, b, getattr(2, 2));
    f.server.pump(&mut f.sessions, 32);
    Outcome {
        fatal,
        bad_reply: reply(a, tid),
        other_reply: reply(b, 2),
        has_work: f.server.has_work(),
    }
}

fn check(case: &str, o: &Outcome) {
    eprintln!(
        "UR-026 {case}: fatal_error={:?} reply_to_offender={:?} other_session_reply={:?} has_work={}",
        o.fatal, o.bad_reply, o.other_reply, o.has_work
    );
    assert!(
        o.fatal.is_none() && o.other_reply == Some(0),
        "UR-026 {case}: one MClientRequest from client 42 fail-stopped the rank. \
         fatal_error={:?}; well-formed GETATTR of client 43 got reply {:?}",
        o.fatal,
        o.other_reply
    );
}

/// Control: the same request with a well-formed floor (oldest_client_tid == tid).
/// It passes at HEAD, so the only variable in the next test is the floor.
#[test]
fn ur026_control_well_formed_floor_keeps_rank_serving() {
    let (mut f, a, b) = two_sessions();
    let o = probe(&mut f, &a, &b, getattr(10, 10));
    check("control tid=10 oldest_client_tid=10 GETATTR", &o);
    assert_eq!(o.bad_reply, Some(0));
}

/// Canonical sub-case (a): a new tid with oldest_client_tid above tid.
#[test]
fn ur026_floor_above_tid_must_not_fail_stop_rank() {
    let (mut f, a, b) = two_sessions();
    let o = probe(&mut f, &a, &b, getattr(10, 11));
    check("(a) tid=10 oldest_client_tid=11 GETATTR", &o);
}

/// Sub-case (b): a new tid below a floor that the same session advertised earlier.
#[test]
fn ur026_new_tid_below_observed_floor_must_not_fail_stop_rank() {
    let (mut f, a, b) = two_sessions();
    f.send(42, &a, getattr(20, 20));
    f.drain();
    assert_eq!(reply(&a, 20), Some(0), "precondition: floor 20 observed");
    let o = probe(&mut f, &a, &b, getattr(15, 15));
    check("(b) floor 20 then tid=15 oldest_client_tid=15 GETATTR", &o);
}

/// Sub-case (c): a completed tid (CREATE, tid 1) resent with another op code.
/// The CREATE runs before client 43 holds a root cap, so no revoke waits.
#[test]
fn ur026_completed_tid_resent_with_other_op_must_not_fail_stop_rank() {
    let (mut f, a, b) = two_sessions_with(|f, a| {
        f.create(42, a);
    });
    assert!(
        f.server
            .engine
            .session(42)
            .unwrap()
            .completed_requests
            .contains_key(&1),
        "precondition: CREATE tid 1 is a completed request"
    );
    a.clear();
    let mut resend = getattr(1, 1);
    resend.head.num_retry = 1;
    let o = probe(&mut f, &a, &b, resend);
    check("(c) completed CREATE tid=1 resent as GETATTR", &o);
}

/// `Fixture::drain` without its no-fatal assertion. It stops at the first fatal
/// error, also when the error appears inside a storage callback.
fn drain_to_fatal(f: &mut Fixture) {
    for _ in 0..4096 {
        f.server.pump(&mut f.sessions, 32);
        if f.server.fatal_error().is_some() {
            return;
        }
        let Ok(command) = f.commands.try_recv() else {
            if !f.server.has_work() {
                return;
            }
            continue;
        };
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f.complete(command)));
        if done.is_err() {
            assert!(
                f.server.fatal_error().is_some(),
                "fixture panic without fatal error"
            );
            return;
        }
    }
    panic!("runtime did not drain");
}

/// Old rank: client 42 opens, creates a file and runs `setup`. A cold restore
/// makes the replacement. Client 42 reconnects on a new connection (d5.rs).
fn takeover(setup: impl FnOnce(&mut Fixture, &Peer)) -> (Fixture, Peer) {
    let mut f = Fixture::new();
    let old = Peer::new(10);
    f.open(42, &old);
    let ino = f.create(42, &old);
    setup(&mut f, &old);
    let cap_id = f.server.engine.cap(ino, 42).unwrap().cap_id;
    f.cold_restore();
    let peer = Peer::new(20);
    let mut message = proto::MClientReconnect::default();
    message.caps.insert(
        ino,
        proto::CapReconnect {
            cap_id,
            wanted: engine::consts::CEPH_CAP_FILE_RD,
            issued: 0,
            snaprealm: 1,
            ..Default::default()
        },
    );
    f.send(42, &peer, message);
    f.drain();
    (f, peer)
}

/// d5.rs `finish`, then confirmed ACTIVE, with drains that tolerate a fatal error.
/// Returns (recovery finished, fatal error before ACTIVE, fatal error after ACTIVE).
fn finish_and_activate(f: &mut Fixture) -> (bool, Option<String>, Option<String>) {
    let _ = f.server.try_finish_recovery(&mut f.sessions); // Reconstruction -> Controls
    f.server.allow_recovery_finalization(true); // confirmed REJOIN
    f.server.allow_recovery_requests(true); // confirmed CLIENTREPLAY
    drain_to_fatal(f);
    let finished = f.server.try_finish_recovery(&mut f.sessions);
    let before_active = f.server.fatal_error().map(str::to_owned);
    f.server.set_runtime_permissions(true, true, true); // confirmed ACTIVE
    drain_to_fatal(f);
    (
        finished,
        before_active,
        f.server.fatal_error().map(str::to_owned),
    )
}

/// Takeover control: a well-formed floor (oldest_client_tid == tid). It passes at
/// HEAD: the held request is served after ACTIVE and the replacement stays live.
#[test]
fn ur026_control_takeover_well_formed_floor_is_served() {
    let (mut f, peer) = takeover(|_, _| {});
    f.send(42, &peer, getattr(10, 10));
    let (finished, before_active, fatal) = finish_and_activate(&mut f);
    eprintln!(
        "UR-026 (takeover control) tid=10 oldest_client_tid=10 GETATTR held in reconnect: \
         recovery_finished={finished} fatal_before_active={before_active:?} fatal_after_active={fatal:?} \
         reply_to_offender={:?}",
        reply(&peer, 10)
    );
    assert!(finished && fatal.is_none());
    assert_eq!(reply(&peer, 10), Some(0));
}

/// Takeover T1: the replacement receives the (a)-shape request during reconnect.
/// The request is held as fresh input and enters the engine after ACTIVE.
#[test]
fn ur026_floor_above_tid_must_not_fail_stop_replacement_after_takeover() {
    let (mut f, peer) = takeover(|_, _| {});
    let floor = f.server.engine.session(42).map(|s| s.oldest_client_tid);
    f.send(42, &peer, getattr(10, 11));
    let (finished, before_active, fatal) = finish_and_activate(&mut f);
    eprintln!(
        "UR-026 (takeover T1) restored floor={floor:?}; tid=10 oldest_client_tid=11 GETATTR held in reconnect: \
         recovery_finished={finished} fatal_before_active={before_active:?} fatal_after_active={fatal:?} \
         reply_to_offender={:?} has_work={}",
        reply(&peer, 10),
        f.server.has_work()
    );
    assert!(
        finished && fatal.is_none(),
        "UR-026 (takeover T1): the replacement fail-stopped on the same MClientRequest. \
         recovery_finished={finished}; fatal_error={fatal:?}"
    );
}

/// Takeover T2: the old rank committed MKDIR tid=5 with oldest_client_tid=5, so the
/// restored durable floor is 5. A GETATTR tid=3 takes the committed-retry route
/// (recovery.rs:1285-1288) into the engine during CLIENTREPLAY.
#[test]
fn ur026_tid_below_restored_floor_must_not_stop_recovery() {
    let (mut f, peer) = takeover(|f, old| {
        let mut mkdir = proto::MClientRequest::new(5, MdsOp::MKDIR);
        mkdir.path = WireFilePath::new(1, "dir");
        mkdir.head.oldest_client_tid = 5;
        f.send(42, old, mkdir);
        f.drain();
        assert_eq!(
            reply(old, 5),
            Some(0),
            "precondition: MKDIR tid 5 committed"
        );
    });
    let floor = f.server.engine.session(42).map(|s| s.oldest_client_tid);
    f.send(42, &peer, getattr(3, 3));
    let (finished, before_active, fatal) = finish_and_activate(&mut f);
    eprintln!(
        "UR-026 (takeover T2) restored floor={floor:?}; tid=3 oldest_client_tid=3 GETATTR in reconnect: \
         recovery_finished={finished} fatal_before_active={before_active:?} fatal_after_active={fatal:?} \
         recovered={} reply_to_offender={:?}",
        f.server.recovered(),
        reply(&peer, 3)
    );
    assert!(
        finished && fatal.is_none(),
        "UR-026 (takeover T2): one held MClientRequest stopped the replacement. \
         recovery_finished={finished}; fatal_before_active={before_active:?}; fatal_error={fatal:?}"
    );
}
