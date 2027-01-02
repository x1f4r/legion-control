//! Real-disk safety tests for lying-peer defenses, symlink containment, durable problems,
//! and forced-rotation rate limiting (Items 4 & 9).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Read};
use std::sync::atomic::AtomicBool;

use crate::histories::{back_up, restore};
use crate::safety_common::*;
use legion_sync::{
    Edit, FORCED_ROTATION_COOLDOWN_SECS, FetchOptions, HandshakeHello, IndexRecord, IndexStore,
    MAX_VERSION_COUNTER, MemberState, Peer, PeerAckView, PeerHandshake, PeerRollbackClaimDecision,
    ProblemKind, RealFs, RecordsPage, RedbIndexStore, SYNC_PROTOCOL_VERSION, SyncEngine, SyncError,
    VersionKey, VersionVector,
};
use legion_xfer::hash::hash_bytes;
use legion_xfer::{EntryKind, Hash, Timestamp};

struct LyingPeer {
    id: String,
    incarnation: u64,
    snapshot_seq: u64,
    caller_pulled: Option<PeerAckView>,
    caller_acked: Option<PeerAckView>,
    pages: RefCell<Vec<RecordsPage>>,
    payloads: BTreeMap<String, Vec<u8>>,
}

impl Peer for LyingPeer {
    fn member_id(&self) -> &str {
        &self.id
    }

    fn handshake(&self, _caller: &HandshakeHello) -> legion_sync::Result<PeerHandshake> {
        Ok(PeerHandshake {
            folder_id: "docs".to_string(),
            member_id: self.id.clone(),
            incarnation: self.incarnation,
            snapshot_seq: self.snapshot_seq,
            head_fingerprint: None,
            protocol_version: SYNC_PROTOCOL_VERSION,
            caller_pulled: self.caller_pulled,
            caller_acked: self.caller_acked,
            caller_pull_matches: Some(true),
            caller_rejoining: false,
            refused_from_caller: None,
        })
    }

    fn records_since(
        &self,
        _since_incarnation: u64,
        _since_seq: u64,
        _limit: legion_sync::PageLimit,
        _cancel: Option<&AtomicBool>,
    ) -> legion_sync::Result<RecordsPage> {
        let mut p = self.pages.borrow_mut();
        if p.is_empty() {
            Ok(RecordsPage {
                incarnation: self.incarnation,
                records: Vec::new(),
                snapshot_seq: self.snapshot_seq,
                has_more: false,
                caller_acked: self.caller_acked.map(|v| (v.incarnation, v.seq)),
                caller_acked_fingerprint: self.caller_acked.and_then(|v| v.fingerprint),
                head_fingerprint: None,
                chain_fingerprints: BTreeMap::new(),
            })
        } else {
            Ok(p.remove(0))
        }
    }

    fn fetch_file(
        &self,
        path: &str,
        _expected_hash: Hash,
        options: &FetchOptions,
    ) -> legion_sync::Result<Box<dyn Read + Send>> {
        let bytes = self
            .payloads
            .get(path)
            .cloned()
            .ok_or_else(|| SyncError::NotFound {
                what: path.to_string(),
            })?;
        let start = (options.offset as usize).min(bytes.len());
        Ok(Box::new(Cursor::new(bytes[start..].to_vec())))
    }
}

fn file_record(
    path: &str,
    data: &[u8],
    version: VersionVector,
    modified_by: &str,
    seq: u64,
    mtime: Timestamp,
) -> IndexRecord {
    IndexRecord {
        path: path.to_string(),
        kind: EntryKind::File,
        size: data.len() as u64,
        mtime,
        disk_mtime: None,
        disk_change_id: None,
        mode: Some(0o644),
        hash: Some(hash_bytes(data)),
        link_target: None,
        deleted: false,
        provenance: legion_sync::RecordProvenance::Versioned(version),
        base_hash: None,
        modified_by: modified_by.to_string(),
        seq,
        recent_hashes: Vec::new(),
        edits: Vec::new(),
        conflict_of: None,
        conflict_dismissed: false,
    }
}

#[test]
fn forged_own_counter_and_huge_counter_are_refused_unacked_and_durable() {
    let tmp = scratch();
    let t = tmp.path();
    let all = ["tower", "evil"];
    fs::create_dir_all(t.join("tower")).unwrap();
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    tower.scan(ts(0)).unwrap();
    fs::write(t.join("tower/doc.txt"), b"tower original").unwrap();
    tower.scan(ts(1)).unwrap();

    // It can look as if Tower was restored from a backup, once a day. Tower counts anew then, and
    // loses nothing.
    let meta = tower.meta().unwrap();
    let (inc, clock) = (meta.incarnation, meta.local_clock);
    let forged = |inc: u64, clock: u64, text: &[u8], seq: u64| {
        let mut version = VersionVector::new();
        version.set(VersionKey::new("tower", inc), clock);
        version.set(VersionKey::new("evil", 7), seq);
        file_record("doc.txt", text, version, "evil", seq, ts(5))
    };
    let page = |records: Vec<IndexRecord>, snapshot_seq: u64| RecordsPage {
        incarnation: 7,
        records,
        snapshot_seq,
        has_more: false,
        caller_acked: None,
        caller_acked_fingerprint: None,
        head_fingerprint: None,
        chain_fingerprints: BTreeMap::new(),
    };
    let peer = |pages: Vec<RecordsPage>, snapshot_seq: u64, files: &[(&str, &[u8])]| LyingPeer {
        id: "evil".into(),
        incarnation: 7,
        snapshot_seq,
        caller_pulled: None,
        caller_acked: None,
        pages: RefCell::new(pages),
        payloads: files
            .iter()
            .map(|(path, bytes)| (path.to_string(), bytes.to_vec()))
            .collect(),
    };
    let claim = page(vec![forged(inc, clock + 50, b"first claim", 1)], 1);
    let claims = peer(
        vec![claim.clone(), claim],
        1,
        &[("doc.txt", b"first claim")],
    );
    tower.pull_from_peer(&claims, ts(9)).unwrap();
    let both_here = |t: &std::path::Path| {
        for text in [&b"tower original"[..], b"first claim"] {
            let places = where_is(&t.join("tower"), text);
            let live = places.iter().any(|p| !p.starts_with(".legion-sync"));
            assert!(live, "{places:?}");
        }
    };
    both_here(t);

    let tower_meta = tower.meta().unwrap();
    let tower_inc = tower_meta.incarnation;
    let tower_clock = tower_meta.local_clock;
    assert_ne!(tower_inc, inc);
    assert!(tower_clock >= 1);
    let doc_before = fs::read(t.join("tower/doc.txt")).unwrap();

    // 1. Lying peer tries to raise tower's own `(tower, tower_inc)` counter above `tower_clock`
    //    (e.g. `tower_clock + 1` and `u64::MAX`).
    let mut forged_own_vv = VersionVector::new();
    forged_own_vv.set(VersionKey::new("tower", tower_inc), tower_clock + 50);
    forged_own_vv.set(VersionKey::new("evil", 7), 2);
    let rec1 = file_record(
        "doc.txt",
        b"poisoned own clock",
        forged_own_vv,
        "evil",
        2,
        ts(5),
    );

    // 2. Lying peer sends a counter above `2^62` for its own key.
    let mut huge_vv = VersionVector::new();
    huge_vv.set(VersionKey::new("evil", 7), MAX_VERSION_COUNTER + 1);
    let rec2 = file_record("huge.txt", b"huge counter", huge_vv, "evil", 3, ts(5));

    // 3. Honest file after the two forged records must still apply!
    let mut good_vv = VersionVector::new();
    good_vv.set(VersionKey::new("evil", 7), 4);
    let rec3 = file_record("good.txt", b"valid bytes", good_vv, "evil", 4, ts(5));

    let files: [(&str, &[u8]); 3] = [
        ("doc.txt", b"poisoned own clock"),
        ("huge.txt", b"huge counter"),
        ("good.txt", b"valid bytes"),
    ];
    let forger = peer(vec![page(vec![rec1, rec2, rec3], 4)], 4, &files);
    let rep = tower.pull_from_peer(&forger, ts(10)).unwrap();
    assert_eq!(tower.meta().unwrap().incarnation, tower_inc, "once a day");
    assert_eq!(rep.invalid_skipped, 2);
    assert_eq!(fs::read(t.join("tower/doc.txt")).unwrap(), doc_before);
    both_here(t);
    assert!(!t.join("tower/huge.txt").exists());
    assert_eq!(fs::read(t.join("tower/good.txt")).unwrap(), b"valid bytes");

    // Pull position advanced to 4, but applied acknowledgement MUST remain 1 (before seq 2)!
    let cursor = tower
        .store()
        .load_peer_cursors()
        .unwrap()
        .remove("evil")
        .unwrap();
    assert_eq!(cursor.seq, 4);
    assert_eq!(cursor.applied_ack_seq, 1);

    // Problems persist across restart!
    drop(tower);
    let tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    match tower.status().unwrap().state {
        MemberState::Problem { problems, .. } => {
            let invalid: Vec<_> = problems
                .iter()
                .filter(|p| p.kind == ProblemKind::InvalidPeerRecord)
                .collect();
            assert_eq!(
                invalid.len(),
                2,
                "both forged records must stay reported after restart"
            );
        }
        other => panic!("expected durable InvalidPeerRecord problems after restart, got {other:?}"),
    }
}

/// A member that claims later changes of Tower every day has it count anew three times, until a
/// person says whether that is right. Every other file still arrives.
#[test]
fn forged_changes_of_ours_have_us_rotate_three_times_at_most() {
    let root = scratch();
    let t = root.path();
    let all = ["tower", "evil"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    fs::write(t.join("tower/doc.txt"), "original").unwrap();
    tower.scan(ts(0)).unwrap();
    let mut seen = vec![tower.meta().unwrap().incarnation];
    for day in 1..=6u64 {
        let meta = tower.meta().unwrap();
        let mut version = VersionVector::new();
        let counter = meta.local_clock + 5;
        version.set(VersionKey::new("tower", meta.incarnation), counter);
        let good = VersionVector::singleton(VersionKey::new("evil", 7), day);
        let text = format!("claim {day}");
        let (claimed, other) = (format!("claimed {day}"), format!("good {day}"));
        let at = ts(day as i64);
        let records = vec![
            file_record(&claimed, text.as_bytes(), version, "evil", 2 * day - 1, at),
            file_record(&other, text.as_bytes(), good, "evil", 2 * day, at),
        ];
        let page = RecordsPage {
            incarnation: 7,
            records,
            snapshot_seq: 2 * day,
            has_more: false,
            caller_acked: None,
            caller_acked_fingerprint: None,
            head_fingerprint: None,
            chain_fingerprints: BTreeMap::new(),
        };
        let peer = LyingPeer {
            id: "evil".into(),
            incarnation: 7,
            snapshot_seq: 2 * day,
            caller_pulled: None,
            caller_acked: None,
            pages: RefCell::new(vec![page.clone(), page]),
            payloads: [(claimed, text.clone().into()), (other.clone(), text.into())].into(),
        };
        let now = ts(day as i64 * 2 * FORCED_ROTATION_COOLDOWN_SECS as i64);
        tower.pull_from_peer(&peer, now).unwrap();
        assert!(t.join("tower").join(other).exists(), "day {day}");
        seen.push(tower.meta().unwrap().incarnation);
    }
    seen.dedup();
    assert_eq!(seen.len(), 1 + 3);
    assert_eq!(fs::read(t.join("tower/doc.txt")).unwrap(), b"original");
}

/// Pi passes on what Evil made up, and is not blamed for it when it reports a real restore.
#[test]
fn forged_changes_that_an_honest_member_passes_on_do_not_cost_it_its_report() {
    let root = scratch();
    let t = root.path();
    let all = ["tower", "pi", "evil"];
    let open = |member: &str| {
        open_real(
            &t.join(member),
            &t.join(format!("{member}.redb")),
            member,
            &all,
        )
    };
    let day = |n: u64| ts(n as i64 * 2 * FORCED_ROTATION_COOLDOWN_SECS as i64);
    let pull = |to: &mut SyncEngine<RealFs, RedbIndexStore>, from: &_, at: Timestamp| {
        let caller = to.meta().unwrap().local_member;
        to.pull_from_peer(&EnginePeer::new(from, &caller), at)
    };
    let mut tower = open("tower");
    let mut pi = open("pi");
    fs::write(t.join("tower/doc.txt"), "original").unwrap();
    tower.scan(day(0)).unwrap();
    for n in 1..=4 {
        let meta = tower.meta().unwrap();
        let key = VersionKey::new("tower", meta.incarnation);
        let version = VersionVector::singleton(key, meta.local_clock + 5);
        let path = format!("forged {n}");
        let record = file_record(&path, path.as_bytes(), version, "evil", n, day(n));
        let page = RecordsPage {
            incarnation: 7,
            records: vec![record],
            snapshot_seq: n,
            has_more: false,
            caller_acked: None,
            caller_acked_fingerprint: None,
            head_fingerprint: None,
            chain_fingerprints: BTreeMap::new(),
        };
        let evil = LyingPeer {
            id: "evil".into(),
            incarnation: 7,
            snapshot_seq: n,
            caller_pulled: None,
            caller_acked: None,
            pages: RefCell::new(vec![page.clone(), page]),
            payloads: [(path.clone(), path.into_bytes())].into(),
        };
        pi.pull_from_peer(&evil, day(n)).unwrap();
        pull(&mut tower, &pi, day(n)).unwrap();
        pull(&mut pi, &tower, day(n)).unwrap();
        let rotated = tower.meta().unwrap().incarnation != meta.incarnation;
        assert_eq!(rotated, n <= 3, "{n}");
    }
    drop(tower);
    back_up(t, "tower");
    let mut tower = open("tower");
    fs::write(t.join("tower/doc.txt"), "lost week").unwrap();
    tower.scan(day(6)).unwrap();
    pull(&mut pi, &tower, day(6)).unwrap();
    drop(tower);
    restore(t, "tower");
    let mut tower = open("tower");
    pull(&mut tower, &pi, day(7)).unwrap();
    let text = fs::read(t.join("tower/doc.txt")).unwrap();
    assert_eq!(String::from_utf8(text).unwrap(), "lost week");
}

/// Nobody can have seen a change that we did not make yet, or names more than are ever kept.
#[test]
fn a_record_that_claims_our_next_changes_or_too_many_is_refused() {
    for (ahead, names, refused) in [(0, 16, false), (1, 1, true), (0, 17, true)] {
        let root = scratch();
        let t = root.path();
        let mut tower = open_real(
            &t.join("tower"),
            &t.join("tower.redb"),
            "tower",
            &["tower", "evil"],
        );
        fs::write(t.join("tower/doc.txt"), "original").unwrap();
        tower.scan(ts(0)).unwrap();
        let meta = tower.meta().unwrap();
        let version = VersionVector::singleton(VersionKey::new("evil", 7), 1);
        let mut record = file_record("new.txt", b"new", version, "evil", 1, ts(1));
        record.edits = vec![
            Edit {
                session: 1,
                counter: 1
            };
            names - 1
        ];
        for (n, edit) in record.edits.iter_mut().enumerate() {
            edit.session += n as u64;
        }
        record.edits.push(Edit {
            session: meta.session,
            counter: meta.local_clock + ahead,
        });
        let page = RecordsPage {
            incarnation: 7,
            records: vec![record],
            snapshot_seq: 1,
            has_more: false,
            caller_acked: None,
            caller_acked_fingerprint: None,
            head_fingerprint: None,
            chain_fingerprints: BTreeMap::new(),
        };
        let evil = LyingPeer {
            id: "evil".into(),
            incarnation: 7,
            snapshot_seq: 1,
            caller_pulled: None,
            caller_acked: None,
            pages: RefCell::new(vec![page]),
            payloads: [("new.txt".to_string(), b"new".to_vec())].into(),
        };
        let report = tower.pull_from_peer(&evil, ts(2)).unwrap();
        assert_eq!(report.invalid_skipped, usize::from(refused));
        assert_eq!(t.join("tower/new.txt").exists(), !refused);
    }
}

#[test]
fn peer_forced_rotation_is_rate_limited_and_requires_confirmation_after_three() {
    let tmp = scratch();
    let t = tmp.path();
    let all = ["tower", "evil1", "honest"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);

    fs::create_dir_all(t.join("tower")).unwrap();
    fs::write(t.join("tower/keep.txt"), b"keep").unwrap();
    tower.scan(ts(0)).unwrap();
    let inc1 = tower.meta().unwrap().incarnation;

    // 1. A peer reporting a received seq > local_seq triggers self-detected rollback rotation once
    //    and reports the honest backup-restore sentence.
    let liar_ahead = |id: &str, peer_inc: u64, target_inc: u64, seq: u64, tag: &[u8]| LyingPeer {
        id: id.into(),
        incarnation: peer_inc,
        snapshot_seq: 0,
        caller_pulled: Some(PeerAckView {
            incarnation: target_inc,
            seq,
            fingerprint: Some(hash_bytes(tag)),
        }),
        caller_acked: None,
        pages: RefCell::new(Vec::new()),
        payloads: BTreeMap::new(),
    };
    tower
        .pull_from_peer(&liar_ahead("evil1", 10, inc1, 999, b"fp-1"), ts(100))
        .unwrap();
    let inc2 = tower.meta().unwrap().incarnation;
    assert_ne!(
        inc2, inc1,
        "first rollback claim (peer seq > local_seq) should rotate incarnation"
    );
    match tower.status().unwrap().state {
        MemberState::Problem { problems, .. } => {
            assert!(
                problems.iter().any(|p| {
                    p.kind == ProblemKind::PeerForcedRotation
                        && p.sentence
                            == "This machine's copy of the folder is older than what evil1 has already received from it; it looks like it was restored from a backup. Legion is joining the folder again. Nothing is deleted."
                }),
                "forced rotation must be reported with exact backup-restore sentence, got {problems:?}"
            );
        }
        other => panic!("expected PeerForcedRotation problem, got {other:?}"),
    }

    // 2. Second claim 2 hours later (< 1 day) from evil1: refused and rate-limited (no rotation!).
    let err = tower.pull_from_peer(&liar_ahead("evil1", 10, inc2, 1, b"fp-2"), ts(100 + 7200));
    assert!(matches!(err, Err(SyncError::Conflict { .. })));
    assert_eq!(
        tower.meta().unwrap().incarnation,
        inc2,
        "second forced rotation within 1 day must be refused"
    );
    match tower.status().unwrap().state {
        MemberState::Problem { problems, .. } => {
            let rl = problems
                .iter()
                .find(|p| p.kind == ProblemKind::PeerRollbackRateLimited)
                .expect("rate-limited rotation attempt must be reported");
            assert!(
                rl.sentence.contains("evil1 reported again within a day"),
                "unexpected rate-limit sentence: {}",
                rl.sentence
            );
        }
        other => panic!("expected PeerRollbackRateLimited problem, got {other:?}"),
    }

    // 3. evil1 triggers its 2nd and 3rd rotations on days 2 and 3.
    let day = FORCED_ROTATION_COOLDOWN_SECS as i64;
    tower
        .pull_from_peer(
            &liar_ahead("evil1", 10, inc2, 1, b"fp-d2"),
            ts(100 + day + 1),
        )
        .unwrap();
    let inc3 = tower.meta().unwrap().incarnation;
    assert_ne!(inc3, inc2);

    tower
        .pull_from_peer(
            &liar_ahead("evil1", 10, inc3, 1, b"fp-d3"),
            ts(100 + 2 * day + 2),
        )
        .unwrap();
    let inc4 = tower.meta().unwrap().incarnation;
    assert_ne!(inc4, inc3);

    // After the 3rd rotation, status surfaces the exact confirmation prompt and pending peer.
    let st3 = tower.status().unwrap();
    assert_eq!(
        st3.pending_rollback_confirmations,
        vec!["evil1".to_string()]
    );
    match st3.state {
        MemberState::Problem { problems, .. } => {
            assert!(
                problems.iter().any(|p| {
                    p.kind == ProblemKind::PeerRollbackRateLimited
                        && p.sentence
                            == "evil1 has reported three times that this machine's copy went back in time. If you restored this machine from a backup, that is expected. Otherwise evil1 may be faulty."
                }),
                "expected exact 3-rotation confirmation sentence, got {problems:?}"
            );
        }
        other => panic!("expected PeerRollbackRateLimited confirmation problem, got {other:?}"),
    }

    // 4. Fourth claim from evil1 (even weeks later!) changes nothing until confirmed.
    assert!(matches!(
        tower.pull_from_peer(
            &liar_ahead("evil1", 10, inc4, 1, b"fp-d30"),
            ts(100 + 30 * day)
        ),
        Err(SyncError::Conflict { .. })
    ));
    assert_eq!(
        tower.meta().unwrap().incarnation,
        inc4,
        "4th rotation from evil1 must remain blocked until user confirms"
    );

    // 5. Limits are strictly per claimant: honest peer can STILL recover immediately!
    tower
        .pull_from_peer(
            &liar_ahead("honest", 20, inc4, 1, b"honest-fp"),
            ts(100 + 30 * day + 10),
        )
        .unwrap();
    let inc5 = tower.meta().unwrap().incarnation;
    assert_ne!(
        inc5, inc4,
        "evil1 hitting 3-rotation stop must never block honest peer recovery"
    );

    // 6. User chooses KeepHonouring -> resets counter and allows evil1 to trigger again next day.
    tower
        .confirm_peer_rollback_claims("evil1", PeerRollbackClaimDecision::KeepHonouring)
        .unwrap();
    assert!(
        tower
            .status()
            .unwrap()
            .pending_rollback_confirmations
            .is_empty()
    );
    tower
        .pull_from_peer(
            &liar_ahead("evil1", 10, inc5, 999, b"fp-after-keep"),
            ts(100 + 31 * day + 20),
        )
        .unwrap();
    let inc6 = tower.meta().unwrap().incarnation;
    assert_ne!(inc6, inc5, "KeepHonouring must allow evil1 claims again");

    // 7. User chooses IgnoreReports -> further claims from evil1 change nothing (no rotation, no error).
    tower
        .confirm_peer_rollback_claims("evil1", PeerRollbackClaimDecision::IgnoreReports)
        .unwrap();
    tower
        .pull_from_peer(
            &liar_ahead("evil1", 10, inc6, 999, b"fp-ignored"),
            ts(100 + 33 * day),
        )
        .unwrap();
    assert_eq!(
        tower.meta().unwrap().incarnation,
        inc6,
        "IgnoreReports must make future rollback claims from evil1 change nothing"
    );
}

#[cfg(unix)]
#[test]
fn inbound_escaping_and_absolute_symlinks_are_held_back_unacked() {
    let tmp = scratch();
    let t = tmp.path();
    let all = ["tower", "evil"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);

    let mk_sym = |path: &str, target: &str, seq: u64| IndexRecord {
        path: path.to_string(),
        kind: EntryKind::Symlink,
        size: 0,
        mtime: ts(5),
        disk_mtime: None,
        disk_change_id: None,
        mode: None,
        hash: None,
        link_target: Some(target.to_string()),
        deleted: false,
        provenance: legion_sync::RecordProvenance::Versioned(VersionVector::singleton(
            VersionKey::new("evil", 42),
            seq,
        )),
        base_hash: None,
        modified_by: "evil".to_string(),
        seq,
        recent_hashes: Vec::new(),
        edits: Vec::new(),
        conflict_of: None,
        conflict_dismissed: false,
    };

    let peer = LyingPeer {
        id: "evil".into(),
        incarnation: 42,
        snapshot_seq: 4,
        caller_pulled: None,
        caller_acked: None,
        pages: RefCell::new(vec![RecordsPage {
            incarnation: 42,
            records: vec![
                mk_sym("abs_link", "/etc/passwd", 1),
                mk_sym("sub/esc_link", "../../outside.txt", 2),
                mk_sym("meta_link", ".legion-sync/marker.json", 3),
                mk_sym("sub/safe_link", "../inside.txt", 4),
            ],
            snapshot_seq: 4,
            has_more: false,
            caller_acked: None,
            caller_acked_fingerprint: None,
            head_fingerprint: None,
            chain_fingerprints: BTreeMap::new(),
        }]),
        payloads: BTreeMap::new(),
    };

    let rep = tower.pull_from_peer(&peer, ts(10)).unwrap();
    assert_eq!(rep.held_back, 3);
    assert_eq!(rep.applied, 1);

    // Only the safe relative in-folder symlink was created on disk!
    assert!(fs::symlink_metadata(t.join("tower/abs_link")).is_err());
    assert!(fs::symlink_metadata(t.join("tower/sub/esc_link")).is_err());
    assert!(fs::symlink_metadata(t.join("tower/meta_link")).is_err());
    assert_eq!(
        fs::read_link(t.join("tower/sub/safe_link")).unwrap(),
        std::path::PathBuf::from("../inside.txt")
    );

    // Applied ack must stay at 0 because seq 1 is held back!
    let cursor = tower
        .store()
        .load_peer_cursors()
        .unwrap()
        .remove("evil")
        .unwrap();
    assert_eq!(cursor.seq, 4);
    assert_eq!(cursor.applied_ack_seq, 0);

    // Problems persist durably across restart.
    drop(tower);
    let tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    match tower.status().unwrap().state {
        MemberState::Problem { problems, .. } => {
            let sym_probs: Vec<_> = problems
                .iter()
                .filter(|p| p.kind == ProblemKind::UnsupportedSymlink)
                .collect();
            assert_eq!(sym_probs.len(), 3);
        }
        other => panic!("expected 3 durable UnsupportedSymlink problems, got {other:?}"),
    }
}
