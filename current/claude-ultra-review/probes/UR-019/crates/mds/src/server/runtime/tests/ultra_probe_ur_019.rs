//! UR-019 probe at daemon level: the production pump with the production
//! engine. Client 43 locks /f by inode number without a cap, client 42
//! unlinks /f so the engine purges it, then client 43 sends REQUEST_CLOSE.
//! The test asserts the correct behaviour, so it fails at HEAD.
use super::*;

fn reply(peer: &Peer, tid: u64) -> Option<MClientReply> {
    peer.output
        .lock()
        .unwrap()
        .iter()
        .filter(|raw| raw.msg_type == proto::msg_type::CLIENT_REPLY)
        .map(|raw| MClientReply::from_raw(raw.clone()).unwrap())
        .find(|r| r.tid == tid)
}

fn closed(peer: &Peer) -> bool {
    peer.output.lock().unwrap().iter().any(|raw| {
        raw.msg_type == proto::msg_type::CLIENT_SESSION
            && MClientSession::from_raw(raw.clone()).unwrap().op == SessionOp::CLOSE
    })
}

/// Control: f is not unlinked. The close and the GETATTR must finish.
#[test]
fn ur019_daemon_control_close_with_live_locked_inode_keeps_serving() {
    scenario(false);
}

/// Defect: f is purged before 43's REQUEST_CLOSE.
#[test]
fn ur019_daemon_close_after_purged_lock_inode_keeps_serving() {
    scenario(true);
}

fn scenario(purge: bool) {
    let mut f = Fixture::new();
    let creator = Peer::new(10);
    let holder = Peer::new(11);
    let other = Peer::new(12);
    f.open(42, &creator);
    f.open(43, &holder);
    f.open(44, &other);
    // 42 creates /f. MKNOD gives the creator a cap.
    let mut mknod = proto::MClientRequest::new(1, MdsOp::MKNOD);
    mknod.path = WireFilePath::new(1, "f");
    mknod.head.flags = proto::request::request_flags::WANT_DENTRY;
    mknod.head.oldest_client_tid = 1;
    mknod.head.args = proto::request::MknodArgs {
        mode: 0o100644,
        rdev: 0,
    }
    .to_args();
    f.send(42, &creator, mknod);
    f.drain();
    let ino = reply(&creator, 1).unwrap().trace.target.unwrap().ino;
    // 43 locks f by inode number. It holds no cap on f.
    let mut lock = proto::MClientRequest::new(1, MdsOp::SETFILELOCK);
    lock.path = WireFilePath::new(ino, "");
    lock.head.args = proto::request::FilelockArgs {
        rule: proto::types::filelock::RULE_FLOCK,
        lock_type: proto::types::filelock::EXCL,
        owner: 77,
        length: 0,
        ..Default::default()
    }
    .to_args();
    f.send(43, &holder, lock);
    f.drain();
    assert_eq!(reply(&holder, 1).map(|r| r.result), Some(0), "lock granted");
    assert!(
        f.server.engine.cap(ino, 43).is_none(),
        "43 holds no cap on f"
    );
    // 42 releases its cap and unlinks /f; its floor retires the MKNOD
    // retry reference, so the engine purges f.
    let cap = f.server.engine.cap(ino, 42).expect("creator cap").clone();
    f.send(
        42,
        &creator,
        proto::MClientCapRelease {
            caps: vec![proto::CapItem {
                ino,
                cap_id: cap.cap_id,
                migrate_seq: cap.mseq,
                issue_seq: cap.last_issue,
            }],
            osd_epoch_barrier: 0,
        },
    );
    f.drain();
    if purge {
        let mut unlink = proto::MClientRequest::new(2, MdsOp::UNLINK);
        unlink.path = WireFilePath::new(1, "f");
        unlink.head.oldest_client_tid = 2;
        f.send(42, &creator, unlink);
        f.drain();
        assert_eq!(reply(&creator, 2).map(|r| r.result), Some(0), "unlink /f");
        assert!(
            f.server.engine.inode(ino).is_none(),
            "precondition: f is purged"
        );
    } else {
        assert!(f.server.engine.inode(ino).is_some(), "control: f exists");
    }
    assert!(
        f.server
            .engine
            .session(43)
            .unwrap()
            .lock_inos
            .contains(&ino),
        "precondition: 43's lock index still names f"
    );
    // 43 closes. 44 then sends an ordinary GETATTR on the root.
    let seq = f.sessions.get(43).unwrap().push_seq();
    f.send(
        43,
        &holder,
        MClientSession::new(SessionOp::REQUEST_CLOSE, seq),
    );
    let mut getattr = proto::MClientRequest::new(1, MdsOp::GETATTR);
    getattr.path = WireFilePath::new(1, "");
    getattr.head.oldest_client_tid = 1;
    f.send(44, &other, getattr);
    // Fixture::drain with a bound and no panic.
    let mut iterations = 0;
    let mut settled = false;
    for _ in 0..4096 {
        iterations += 1;
        f.server.pump(&mut f.sessions, 32);
        if let Ok(command) = f.commands.try_recv() {
            f.complete(command);
        } else if !f.server.has_work() {
            settled = true;
            break;
        }
    }
    let state = f.server.runtime.as_ref().map(|r| r.state);
    let diag = format!(
        "iterations={iterations} settled={settled} has_work={} runtime_state={state:?} \
         fatal={:?} close_reply_to_43={} getattr_reply_to_44={:?} 43_session_present={} \
         43_lock_inos={:?} engine_quiescent={} engine_replay_quiescent={}",
        f.server.has_work(),
        f.server.fatal_error(),
        closed(&holder),
        reply(&other, 1).map(|r| r.result),
        f.sessions.get(43).is_some(),
        f.server.engine.session(43).map(|s| s.lock_inos.clone()),
        f.server.engine.is_quiescent(),
        f.server.engine.replay_quiescent(),
    );
    eprintln!("UR-019 daemon purge={purge}: {diag}");
    assert!(
        settled && closed(&holder) && reply(&other, 1).is_some(),
        "the rank must finish 43's close and serve 44's GETATTR (purge={purge}): {diag}"
    );
}
