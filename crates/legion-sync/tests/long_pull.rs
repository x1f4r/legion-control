//! What a long pull may cost: how long scans, status and serving wait for it, how much of a large
//! file is sent again after a break, and how much memory a large index takes.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use legion_sync::{
    FetchOptions, FsErrorKind, HandshakeHello, IndexRecord, IndexStore, MemberState, Peer,
    PeerHandshake, PullReport, RealFs, RecordProvenance, RecordsPage, RedbIndexStore,
    SYNC_PROTOCOL_VERSION, StoreBatch, SyncEngine, SyncError, SyncFs, SyncReader, VersionKey,
    VersionVector,
};
use legion_xfer::{EntryKind, Hash};

use crate::perf_scale::bench_real_disk_root;
use crate::safety_common::*;

const MIB: u64 = 1024 * 1024;

/// The bytes of a made-up file, readable from any offset without keeping them.
fn content(name: &str) -> blake3::OutputReader {
    blake3::Hasher::new().update(name.as_bytes()).finalize_xof()
}

fn hash_of(name: &str, size: u64) -> Hash {
    let mut hasher = blake3::Hasher::new();
    io::copy(&mut content(name).take(size), &mut hasher).unwrap();
    Hash::from_bytes(*hasher.finalize().as_bytes())
}

/// `tower` at the other end of a link: it offers made-up files and counts the bytes it sends.
struct Link {
    records: Vec<IndexRecord>,
    sent: Arc<AtomicU64>,
    /// MiB per second, or as fast as it goes.
    rate: Option<u64>,
    /// Runs before every piece, with the number of bytes sent so far.
    on_read: Arc<OnRead>,
    blamed: AtomicU64,
}

type OnRead = dyn Fn(u64) -> io::Result<()> + Send + Sync;

impl Link {
    fn new(files: &[(&str, u64)]) -> Self {
        let records = files
            .iter()
            .zip(1..)
            .map(|((path, size), seq)| IndexRecord {
                path: (*path).into(),
                kind: EntryKind::File,
                size: *size,
                mtime: ts(0),
                disk_mtime: None,
                disk_change_id: None,
                mode: Some(0o644),
                hash: Some(hash_of(path, *size)),
                link_target: None,
                deleted: false,
                provenance: RecordProvenance::Versioned(VersionVector::singleton(
                    VersionKey::new("tower", 1),
                    seq,
                )),
                base_hash: None,
                modified_by: "tower".into(),
                seq,
                recent_hashes: Vec::new(),
                edits: Vec::new(),
                conflict_of: None,
                conflict_dismissed: false,
            })
            .collect();
        Self {
            records,
            sent: Arc::default(),
            rate: None,
            on_read: Arc::new(|_| Ok(())),
            blamed: AtomicU64::new(0),
        }
    }

    /// Breaks every time another `each` bytes went through.
    fn breaking_after(mut self, each: u64) -> Self {
        let next = AtomicU64::new(each);
        self.on_read = Arc::new(move |sent| {
            if sent < next.load(Ordering::Relaxed) {
                return Ok(());
            }
            next.store(sent + each, Ordering::Relaxed);
            Err(io::ErrorKind::ConnectionReset.into())
        });
        self
    }

    fn sent(&self) -> u64 {
        self.sent.load(Ordering::Relaxed)
    }
}

impl Peer for Link {
    fn member_id(&self) -> &str {
        "tower"
    }

    fn handshake(&self, _: &HandshakeHello) -> legion_sync::Result<PeerHandshake> {
        Ok(PeerHandshake {
            folder_id: "docs".into(),
            member_id: "tower".into(),
            incarnation: 1,
            snapshot_seq: self.records.len() as u64,
            head_fingerprint: self.records.last().map(IndexRecord::head_fingerprint),
            protocol_version: SYNC_PROTOCOL_VERSION,
            caller_pulled: None,
            caller_acked: None,
            caller_pull_matches: None,
            caller_rejoining: false,
            refused_from_caller: None,
        })
    }

    fn records_since(
        &self,
        since_incarnation: u64,
        since_seq: u64,
        limit: legion_sync::PageLimit,
        _cancel: Option<&AtomicBool>,
    ) -> legion_sync::Result<RecordsPage> {
        let start = if since_incarnation == 1 { since_seq } else { 0 } as usize;
        let end = (start + limit.max_records).min(self.records.len());
        Ok(RecordsPage {
            incarnation: 1,
            records: self.records[start..end].to_vec(),
            snapshot_seq: self.records.len() as u64,
            has_more: end < self.records.len(),
            caller_acked: None,
            caller_acked_fingerprint: None,
            head_fingerprint: self.records.last().map(IndexRecord::head_fingerprint),
            chain_fingerprints: BTreeMap::new(),
        })
    }

    fn fetch_file(
        &self,
        path: &str,
        _expected_hash: Hash,
        options: &FetchOptions,
    ) -> legion_sync::Result<Box<dyn Read + Send>> {
        let size = self.records.iter().find(|r| r.path == path).unwrap().size;
        let mut bytes = content(path);
        bytes.seek(SeekFrom::Start(options.offset)).unwrap();
        Ok(Box::new(Sending {
            bytes: bytes.take(size.saturating_sub(options.offset)),
            sent: self.sent.clone(),
            rate: self.rate,
            on_read: self.on_read.clone(),
            started: Instant::now(),
            this_time: 0,
        }))
    }

    fn report_hash_mismatch(&self, _path: &str) {
        self.blamed.fetch_add(1, Ordering::Relaxed);
    }
}

struct Sending {
    bytes: io::Take<blake3::OutputReader>,
    sent: Arc<AtomicU64>,
    rate: Option<u64>,
    on_read: Arc<OnRead>,
    started: Instant,
    this_time: u64,
}

impl Read for Sending {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (self.on_read)(self.sent.load(Ordering::Relaxed))?;
        let n = self.bytes.read(buf)?;
        self.sent.fetch_add(n as u64, Ordering::Relaxed);
        self.this_time += n as u64;
        if let Some(rate) = self.rate {
            let due = Duration::from_secs_f64(self.this_time as f64 / (rate * MIB) as f64);
            std::thread::sleep(due.saturating_sub(self.started.elapsed()));
        }
        Ok(n)
    }
}

type Pi = SyncEngine<RealFs, RedbIndexStore>;

fn open_pi(root: &Path) -> Pi {
    open_folder(
        &root.join("pi"),
        &root.join("state"),
        "pi",
        &["tower", "pi", "laptop"],
    )
}

fn hello(member: &str) -> HandshakeHello {
    HandshakeHello {
        folder_id: "docs".into(),
        member_id: member.into(),
        incarnation: 7,
        snapshot_seq: 0,
        head_fingerprint: None,
        protocol_version: SYNC_PROTOCOL_VERSION,
        peer_pulled: None,
        peer_acked: None,
        peer_rejoining: false,
        refused_from_peer: None,
    }
}

fn serve_laptop(engine: &SyncReader<RealFs>) {
    engine.serve_handshake("laptop", &hello("laptop")).unwrap();
    let page = engine.serve_records_since("laptop", 0, 0, 100).unwrap();
    let small = page.records.iter().find(|r| r.path == "small").unwrap();
    let mut bytes = Vec::new();
    engine
        .serve_fetch_file_range("laptop", "small", small.hash.unwrap(), 0)
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    assert_eq!(bytes, b"small");
}

fn pull<F: SyncFs, S: IndexStore>(
    engine: &mut SyncEngine<F, S>,
    peer: &dyn Peer,
    options: &FetchOptions,
) -> legion_sync::Result<PullReport> {
    engine.pull_from_peer_with_options(peer, 1024, options, ts(1))
}

/// Options of a pull that somebody always waits for.
fn always_wanted() -> FetchOptions {
    FetchOptions {
        yield_requested: Some(Arc::new(AtomicBool::new(true))),
        ..FetchOptions::default()
    }
}

fn is_here(root: &Path, path: &str, size: u64) -> bool {
    fs::read(root.join("pi").join(path)).is_ok_and(|b| {
        b.len() as u64 == size && blake3::hash(&b).as_bytes() == hash_of(path, size).as_bytes()
    })
}

/// The large downloads that wait for their rest.
fn parts(root: &Path) -> Vec<(PathBuf, u64)> {
    let files = fs::read_dir(root.join("pi/.legion-sync/tmp"));
    let files = files.into_iter().flatten().flatten();
    files
        .map(|f| (f.path(), f.metadata().unwrap().len()))
        .collect()
}

#[test]
fn a_third_break_and_a_restart_keep_what_arrived() {
    let root = scratch();
    let tower = Link::new(&[("first", 2 * MIB), ("big", 20 * MIB)]).breaking_after(5 * MIB);
    let mut pi = open_pi(root.path());
    let err = pi.pull_from_peer(&tower, ts(1)).unwrap_err();
    assert!(matches!(err, SyncError::PeerUnavailable { .. }), "{err}");
    assert!(
        is_here(root.path(), "first", 2 * MIB),
        "a file that was complete before the break is placed"
    );
    assert_eq!(parts(root.path())[0].1, 13 * MIB);

    drop(pi);
    let mut pi = open_pi(root.path());
    pi.recover().unwrap();
    pi.pull_from_peer(&tower, ts(2)).unwrap();
    assert!(is_here(root.path(), "big", 20 * MIB));
    assert_eq!(tower.sent(), 22 * MIB, "nothing is sent twice");
    assert!(parts(root.path()).is_empty());
    assert!(pi.store().list_staged_tmps().unwrap().is_empty());
}

#[test]
#[ignore = "started by a_killed_pull_continues"]
fn child_dies_half_way() {
    let Ok(root) = std::env::var("LONG_PULL_ROOT") else {
        return;
    };
    let mut tower = Link::new(&[("big", 8 * MIB)]);
    // Ends the process without any cleaning up, as a kill does.
    tower.on_read = Arc::new(|sent| match sent {
        sent if sent < 5 * MIB => Ok(()),
        _ => std::process::exit(9),
    });
    let _ = open_pi(Path::new(&root)).pull_from_peer(&tower, ts(1));
}

#[test]
fn a_killed_pull_continues() {
    let root = scratch();
    let died = child("long_pull::child_dies_half_way", root.path())
        .output()
        .unwrap();
    assert_eq!(died.status.code(), Some(9));
    let tower = Link::new(&[("big", 8 * MIB)]);
    open_pi(root.path()).pull_from_peer(&tower, ts(2)).unwrap();
    assert!(is_here(root.path(), "big", 8 * MIB));
    assert_eq!(tower.sent(), 3 * MIB);
}

#[test]
fn a_crash_at_any_step_of_going_on_loses_nothing() {
    let size = 3 * MIB;
    let steps = [
        "stat_tmp",
        "open_tmp_append",
        "hash_tmp",
        "commit_tmp_to_live_no_replace_deferred",
    ];
    for step in steps {
        for when in [When::Before, When::After] {
            let root = scratch();
            let t = root.path();
            let open = || open_hook(&t.join("pi"), &t.join("pi.redb"), "pi", &["tower", "pi"]);
            let tower = Link::new(&[("big", size)]).breaking_after(MIB / 2);
            let mut pi = open();
            pi.pull_from_peer(&tower, ts(1)).unwrap_err();
            let sent = tower.sent();
            pi.fs().clear();
            pi.fs().add(step, when, 1, || Act::Crash);
            let tower = Link::new(&[("big", size)]);
            let crashed = pi.pull_from_peer(&tower, ts(2));
            assert!(crashed.is_err(), "{step} {when:?}: {:?}", pi.fs().log);
            assert!(pi.fs().all_fired(), "{step} {when:?} did not happen");
            drop(pi);

            let mut pi = open();
            pi.recover().unwrap();
            pi.pull_from_peer(&tower, ts(3)).unwrap();
            assert!(is_here(t, "big", size), "after a crash at {step} {when:?}");
            assert!(parts(t).is_empty(), "after a crash at {step} {when:?}");
            assert!(sent + tower.sent() <= 2 * size);
            assert_eq!(pi.scan(ts(4)).unwrap().deleted, 0);
        }
    }
}

#[test]
fn wrong_bytes_in_what_was_kept_cost_only_a_new_start() {
    let root = scratch();
    let tower = Link::new(&[("big", 4 * MIB)]).breaking_after(MIB);
    let mut pi = open_pi(root.path());
    pi.pull_from_peer(&tower, ts(1)).unwrap_err();
    let (part, had) = parts(root.path()).remove(0);
    // What a power cut may leave: the length is there, the bytes are not.
    fs::write(&part, vec![0; had as usize]).unwrap();
    let tower = Link::new(&[("big", 4 * MIB)]);
    pi.pull_from_peer(&tower, ts(2)).unwrap();
    assert!(is_here(root.path(), "big", 4 * MIB));
    assert_eq!(tower.sent(), 4 * MIB - had + 4 * MIB);
    assert_eq!(
        tower.blamed.load(Ordering::Relaxed),
        0,
        "the other side did nothing wrong"
    );
}

#[test]
fn a_part_goes_when_its_content_is_old_or_nobody_goes_on() {
    let root = scratch();
    let broken = || Link::new(&[("big", 4 * MIB)]).breaking_after(MIB);
    let mut pi = open_pi(root.path());
    pi.pull_from_peer(&broken(), ts(1)).unwrap_err();
    let (old, _) = parts(root.path()).remove(0);

    // The file changed at the other end.
    let mut tower = broken();
    tower.records[0].hash = Some(hash_of("other", 4 * MIB));
    pi.pull_from_peer(&tower, ts(2)).unwrap_err();
    // Two others could each have a version on the way, so two stay, but not a third.
    assert_eq!(parts(root.path()).len(), 2);
    tower.records[0].hash = Some(hash_of("a third", 4 * MIB));
    pi.pull_from_peer(&tower, ts(3)).unwrap_err();
    let left = parts(root.path());
    assert_eq!(left.len(), 2);
    assert!(left.iter().all(|(part, _)| *part != old));

    let written = fs::metadata(&left[0].0).unwrap().modified().unwrap();
    let days = |n: u64| {
        let at = written + Duration::from_secs(n * 24 * 60 * 60);
        legion_xfer::Timestamp::from_system_time(at)
    };
    pi.expire_bin(days(6)).unwrap();
    assert_eq!(parts(root.path()).len(), 2);
    pi.expire_bin(days(8)).unwrap();
    assert!(parts(root.path()).is_empty());
    assert!(pi.store().list_staged_tmps().unwrap().is_empty());
}

#[test]
fn a_file_that_only_has_the_name_of_a_part_is_left_alone() {
    let root = scratch();
    let tower = Link::new(&[("big", 4 * MIB)]).breaking_after(MIB);
    let mut pi = open_pi(root.path());
    pi.pull_from_peer(&tower, ts(1)).unwrap_err();
    let (part, _) = parts(root.path()).remove(0);
    let name = part.file_name().unwrap().to_str().unwrap().to_string();
    pi.store_mut()
        .apply_batch(StoreBatch {
            remove_staged_tmps: vec![name],
            ..StoreBatch::default()
        })
        .unwrap();
    fs::write(&part, b"written by a person").unwrap();
    pi.pull_from_peer(&Link::new(&[("big", 4 * MIB)]), ts(2))
        .unwrap();
    assert!(is_here(root.path(), "big", 4 * MIB));
    assert_eq!(fs::read(&part).unwrap(), b"written by a person");
}

#[test]
fn what_is_here_of_a_file_needs_no_space_again() {
    let root = scratch();
    let t = root.path();
    let mut pi = open_hook(&t.join("pi"), &t.join("pi.redb"), "pi", &["tower", "pi"]);
    let tower = Link::new(&[("big", 8 * MIB)]).breaking_after(2 * MIB);
    pi.pull_from_peer(&tower, ts(1)).unwrap_err();
    pi.fs_mut().free_space = Some(4 * MIB);
    pi.pull_from_peer(&tower, ts(2)).unwrap();
    assert!(is_here(t, "big", 8 * MIB));
}

/// The space can be gone between the two looks at it. What arrived is still known as a download then,
/// or it would be taken for a person's file after a restart.
#[test]
fn what_is_here_of_a_file_stays_known_when_the_space_runs_out() {
    let root = scratch();
    let t = root.path();
    let open = || open_hook(&t.join("pi"), &t.join("pi.redb"), "pi", &["tower", "pi"]);
    let mut pi = open();
    let tower = Link::new(&[("big", 8 * MIB)]).breaking_after(2 * MIB);
    pi.pull_from_peer(&tower, ts(1)).unwrap_err();
    let arrived = parts(t);
    assert_eq!(arrived.len(), 1);

    let hooks = pi.fs_mut();
    hooks.clear();
    hooks.add("available_space_for", When::Before, 2, || {
        Act::Err(FsErrorKind::NoSpace)
    });
    assert_eq!(pi.pull_from_peer(&tower, ts(2)).unwrap().held_back, 1);
    assert!(pi.fs_mut().all_fired());
    assert_eq!(parts(t), arrived);
    drop(pi);
    let mut pi = open();
    pi.recover().unwrap();
    pi.scan(ts(3)).unwrap();
    assert_eq!(parts(t), arrived, "{}", dump(&t.join("pi")));
    let tower = Link::new(&[("big", 8 * MIB)]);
    pi.pull_from_peer(&tower, ts(4)).unwrap();
    assert!(is_here(t, "big", 8 * MIB));
    assert!(tower.sent() < 7 * MIB, "{} sent", tower.sent());
    assert!(parts(t).is_empty());
}

#[test]
fn no_part_stays_when_the_file_is_whole() {
    let root = scratch();
    let mut pi = open_pi(root.path());
    let whole = Link::new(&[("big", 4 * MIB)]);
    let mut older = Link::new(&[("big", 4 * MIB)]).breaking_after(MIB);
    older.records[0].hash = Some(hash_of("other", 4 * MIB));
    pi.pull_from_peer(&older, ts(1)).unwrap_err();
    assert_eq!(parts(root.path()).len(), 1);
    pi.pull_from_peer(&whole, ts(2)).unwrap();
    assert!(is_here(root.path(), "big", 4 * MIB));
    assert!(parts(root.path()).is_empty());
    assert!(pi.store().list_staged_tmps().unwrap().is_empty());
}

/// What is here of an older content gives way before the new one is refused for want of space.
#[test]
fn the_part_of_an_older_content_does_not_take_the_space() {
    let root = scratch();
    let t = root.path();
    let mut pi = open_hook(&t.join("pi"), &t.join("pi.redb"), "pi", &["tower", "pi"]);
    let mut tower = Link::new(&[("big", 4 * MIB)]).breaking_after(MIB);
    tower.records[0].hash = Some(hash_of("other", 4 * MIB));
    pi.pull_from_peer(&tower, ts(1)).unwrap_err();
    let tmp = t.join("pi/.legion-sync/tmp");
    assert_eq!(fs::read_dir(&tmp).unwrap().count(), 1);

    pi.fs_mut().free_space = Some(MIB);
    let pulled = pi.pull_from_peer(&Link::new(&[("big", 4 * MIB)]), ts(2));
    assert_eq!(pulled.unwrap().held_back, 1);
    assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
}

#[test]
fn a_pull_that_is_always_asked_to_stop_still_arrives() {
    let root = scratch();
    let files: Vec<(String, u64)> = (0..40)
        .map(|n| (format!("dir/{n}"), if n % 10 == 0 { MIB } else { 100 }))
        .collect();
    let files: Vec<(&str, u64)> = files.iter().map(|(p, s)| (p.as_str(), *s)).collect();
    let tower = Link::new(&files);
    let mut pi = open_pi(root.path());
    let mut pulls = 0;
    while pull(&mut pi, &tower, &always_wanted()).unwrap().yielded {
        pulls += 1;
        assert!(pulls < 200, "no progress");
        // Whoever waited has the engine now.
        pi.scan(ts(1)).unwrap();
    }
    assert!(pulls >= 40, "{pulls} pulls are too few to have made way");
    for (path, size) in files {
        assert!(is_here(root.path(), path, size), "{path}");
    }
    assert_eq!(tower.sent(), 4 * MIB + 36 * 100, "nothing is sent twice");
}

/// A file that was there before the tower joined has no version, so an edited one here never counts
/// as newer. Each pull that started the page again would settle the two again and get no further.
#[test]
fn a_stopped_page_goes_on_where_it_was() {
    let root = scratch();
    let t = root.path();
    let all = ["tower", "pi"];
    fs::create_dir(t.join("tower")).unwrap();
    for n in 0..6 {
        fs::write(t.join(format!("tower/{n}")), format!("by tower {n}")).unwrap();
    }
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    tower.scan(ts(0)).unwrap();
    pi.scan(ts(0)).unwrap();
    for n in 0..6 {
        fs::write(t.join(format!("pi/{n}")), format!("by pi {n}")).unwrap();
    }
    pi.scan(ts(10)).unwrap();

    let peer = EnginePeer::new(&tower, "pi");
    let mut applied = 0;
    for pulls in 1.. {
        assert!(pulls < 30, "no progress");
        let report = pull(&mut pi, &peer, &always_wanted()).unwrap();
        applied += report.applied;
        if !report.yielded {
            break;
        }
    }
    assert_eq!(applied, 6, "every change is applied once");
    for n in 0..6 {
        let pi = t.join("pi");
        assert!(!where_is(&pi, format!("by pi {n}").as_bytes()).is_empty());
        assert!(!where_is(&pi, format!("by tower {n}").as_bytes()).is_empty());
    }
}

/// The number alone does not say that: a member restored from a backup gives it to another change.
#[test]
fn a_change_is_not_done_because_another_had_its_number() {
    let root = scratch();
    let mut pi = open_pi(root.path());
    let mut tower = Link::new(&[("a", 10), ("b", MIB), ("c", MIB)]);
    assert!(pull(&mut pi, &tower, &always_wanted()).unwrap().yielded);
    assert!(is_here(root.path(), "a", 10));

    tower.records[0] = Link::new(&[("instead of a", 20)]).records.remove(0);
    while pull(&mut pi, &tower, &always_wanted()).unwrap().yielded {}
    for (path, size) in [("instead of a", 20), ("b", MIB), ("c", MIB)] {
        assert!(is_here(root.path(), path, size), "{path}");
    }
}

#[test]
fn a_broken_link_is_not_taken_for_making_way() {
    let root = scratch();
    let mut tower = Link::new(&[("big", 2 * MIB)]);
    tower.on_read = Arc::new(|_| Err(io::ErrorKind::ConnectionReset.into()));
    let err = pull(&mut open_pi(root.path()), &tower, &always_wanted()).unwrap_err();
    assert!(matches!(err, SyncError::PeerUnavailable { .. }), "{err}");
}

#[test]
fn short_pulls_do_not_hide_a_mass_deletion() {
    let root = scratch();
    let t = root.path();
    let all = ["tower", "pi"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    for n in 0..100 {
        fs::write(t.join(format!("tower/{n}")), format!("body {n}")).unwrap();
    }
    tower.scan(ts(0)).unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(1))
        .unwrap();
    // Two lots of deletions, each too small for the brake, and a pull that stops in between.
    for (lot, at) in [(0..40, 10), (40..80, 100)] {
        for n in lot {
            fs::remove_file(t.join(format!("tower/{n}"))).unwrap();
        }
        fs::write(t.join(format!("tower/new {at}")), format!("new {at}")).unwrap();
        tower.set_deletion_brake(legion_sync::DeletionBrakeConfig::disabled());
        tower.scan(ts(at)).unwrap();
        let wanted = always_wanted();
        let peer = EnginePeer::new(&tower, "pi");
        while pi
            .pull_from_peer_with_options(&peer, 1024, &wanted, ts(at + 1))
            .is_ok_and(|r| r.yielded)
        {}
    }
    assert_eq!(pi.status().unwrap().inbound_brakes.len(), 1);
    assert!(t.join("pi/79").exists());
}

#[test]
fn status_and_serving_go_on_during_a_pull() {
    let root = scratch();
    fs::create_dir_all(root.path().join("pi")).unwrap();
    fs::write(root.path().join("pi/small"), b"small").unwrap();
    let mut pi = open_pi(root.path());
    pi.scan(ts(0)).unwrap();
    let reader = pi.reader();
    let mut tower = Link::new(&[("big", 2 * MIB)]);
    let answered = Arc::new(AtomicU64::new(0));
    let count = answered.clone();
    tower.on_read = Arc::new(move |_| {
        let status = reader.status_at(ts(1)).unwrap();
        let tower = status.members.iter().find(|m| m.member == "tower").unwrap();
        assert!(
            matches!(tower.state, MemberState::Syncing { files_left: 1, bytes_left } if bytes_left == 2 * MIB),
            "{:?}",
            tower.state
        );
        serve_laptop(&reader);
        count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    });
    pi.pull_from_peer(&tower, ts(1)).unwrap();
    assert!(answered.load(Ordering::Relaxed) > 0);
}

#[test]
fn a_reader_follows_the_engine_at_once() {
    let root = scratch();
    fs::create_dir_all(root.path().join("pi")).unwrap();
    fs::write(root.path().join("pi/small"), b"small").unwrap();
    let mut pi = open_pi(root.path());
    pi.scan(ts(0)).unwrap();
    let reader = pi.reader();
    serve_laptop(&reader);
    let small = hash_of_bytes(b"small");

    pi.update_ignore(vec!["small".into()]).unwrap();
    let served = reader.serve_fetch_file_range("laptop", "small", small, 0);
    assert!(matches!(served, Err(SyncError::Denied { .. })));
    pi.update_ignore(Vec::new()).unwrap();
    serve_laptop(&reader);

    // A mismatch that a member reports to the reader is looked at by the engine.
    reader.note_serve_hash_mismatch("small");
    assert_eq!(pi.pending_serve_rescan_hints(), ["small"]);

    pi.remove_member("laptop").unwrap();
    let denied = |r: legion_sync::Result<()>| assert!(matches!(r, Err(SyncError::Denied { .. })));
    denied(reader.serve_handshake("laptop", &hello("laptop")).map(drop));
    denied(reader.serve_records_since("laptop", 0, 0, 10).map(drop));
    denied(
        reader
            .serve_fetch_file_range("laptop", "small", small, 0)
            .map(drop),
    );

    // The disk is gone.
    fs::remove_file(root.path().join("pi/.legion-sync/marker.json")).unwrap();
    let gone = reader.serve_records_since("tower", 0, 0, 10);
    assert!(matches!(gone, Err(SyncError::FolderUnavailable { .. })));
}

fn hash_of_bytes(bytes: &[u8]) -> Hash {
    Hash::from_bytes(*blake3::hash(bytes).as_bytes())
}

/// A page says up to which change it goes. Were that newer than its records, a member would never
/// ask for the ones in between, and were it older, it would be told of changes that are not there.
#[test]
fn a_page_never_promises_more_than_it_holds() {
    let root = scratch();
    let mut pi = open_pi(root.path());
    pi.scan(ts(0)).unwrap();
    let reader = pi.reader();
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        // Several wait for each other, so that a write comes between more often.
        for _ in 0..8 {
            s.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    let page = reader.serve_records_since("laptop", 0, 0, 4096).unwrap();
                    let newest = page.records.iter().map(|r| r.seq).max().unwrap_or(0);
                    let (snapshot, more) = (page.snapshot_seq, page.has_more);
                    assert!(
                        newest == snapshot && !more,
                        "newest {newest}, snapshot_seq {snapshot}, has_more {more}"
                    );
                    // Or this member would look older than what it has just sent.
                    let now = reader.serve_handshake("laptop", &hello("laptop"));
                    let now = now.unwrap().snapshot_seq;
                    assert!(now >= snapshot, "snapshot_seq {snapshot}, then {now}");
                }
            });
        }
        let template = Link::new(&[("f", 1)]).records.remove(0);
        for n in 0..1500 {
            let mut meta = pi.meta().unwrap();
            let seq = meta.next_seq();
            assert_eq!(seq, n + 1, "a number was given out twice");
            let mut record = template.clone();
            record.seq = seq;
            record.path = format!("f{}", seq % 50);
            pi.store_mut()
                .apply_batch(StoreBatch {
                    folder_meta: Some(meta),
                    upsert_records: vec![record],
                    ..StoreBatch::default()
                })
                .unwrap();
        }
        done.store(true, Ordering::Relaxed);
    });
}

#[test]
#[ignore = "measures a gigabyte on a real disk; run in --release with --ignored --nocapture"]
fn waits_while_a_gigabyte_is_pulled() {
    let root = bench_real_disk_root();
    let mut engine = open_pi(root.path());
    fs::write(root.path().join("pi/small"), b"small").unwrap();
    engine.scan(ts(0)).unwrap();
    let reader = engine.reader();
    let engine = Mutex::new(engine);
    let wanted = Arc::new(AtomicBool::new(false));
    let options = FetchOptions {
        yield_requested: Some(wanted.clone()),
        ..FetchOptions::default()
    };
    let mut tower = Link::new(&[("big", 1024 * MIB)]);
    tower.rate = Some(128);
    let done = AtomicBool::new(false);
    let started = Instant::now();
    let longest = |what: &str, each: &(dyn Fn() + Sync)| {
        let mut waits = Vec::new();
        std::thread::sleep(Duration::from_secs(1));
        while !done.load(Ordering::Relaxed) {
            let asked = Instant::now();
            each();
            waits.push(asked.elapsed());
            std::thread::sleep(Duration::from_millis(200));
        }
        waits.sort();
        println!(
            "[waits] {what}: {} times, half within {:?}, longest {:?}",
            waits.len(),
            waits[waits.len() / 2],
            waits[waits.len() - 1]
        );
    };
    std::thread::scope(|s| {
        s.spawn(|| {
            longest("scan", &|| {
                wanted.store(true, Ordering::Relaxed);
                let mut engine = engine.lock().unwrap();
                wanted.store(false, Ordering::Relaxed);
                engine.scan(ts(2)).unwrap();
            });
        });
        s.spawn(|| {
            longest("status", &|| {
                reader.status_at(ts(2)).unwrap();
            });
        });
        s.spawn(|| longest("serving", &|| serve_laptop(&reader)));
        while pull(&mut engine.lock().unwrap(), &tower, &options)
            .unwrap()
            .yielded
        {
            // The lock is not fair: let whoever asked have it.
            while wanted.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        println!("[waits] pulled in {:?}", started.elapsed());
        done.store(true, Ordering::Relaxed);
    });
    assert_eq!(tower.sent(), 1024 * MIB);
}

#[test]
#[ignore = "started by killed_half_way"]
fn child_pulls_a_gigabyte() {
    let Ok(root) = std::env::var("LONG_PULL_ROOT") else {
        return;
    };
    let mut tower = Link::new(&[("big", 1024 * MIB)]);
    tower.rate = Some(256);
    open_pi(Path::new(&root))
        .pull_from_peer(&tower, ts(1))
        .unwrap();
}

fn child(name: &str, root: &Path) -> Command {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([name, "--ignored", "--exact", "--nocapture"])
        .env("LONG_PULL_ROOT", root);
    child
}

#[test]
#[ignore = "measures a gigabyte on a real disk; run in --release with --ignored --nocapture"]
fn killed_half_way() {
    let root = bench_real_disk_root();
    let tmp = root.path().join("pi/.legion-sync/tmp");
    let mut child = child("long_pull::child_pulls_a_gigabyte", root.path())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let had = || -> u64 {
        let files = fs::read_dir(&tmp).into_iter().flatten().flatten();
        files.map(|f| f.metadata().map_or(0, |m| m.len())).sum()
    };
    while had() < 512 * MIB {
        std::thread::sleep(Duration::from_millis(5));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    let had = had();
    let tower = Link::new(&[("big", 1024 * MIB)]);
    let started = Instant::now();
    let mut pi = open_pi(root.path());
    pi.pull_from_peer(&tower, ts(2)).unwrap();
    println!(
        "[kill] {} MiB were here, {} MiB sent after it, {} MiB of them again, in {:?}",
        had / MIB,
        tower.sent() / MIB,
        (had + tower.sent() - 1024 * MIB) / MIB,
        started.elapsed()
    );
}

fn memory(when: &str) {
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let of = |key: &str| {
        let line = status.lines().find(|l| l.starts_with(key));
        line.map_or("?".into(), |l| l[key.len() + 1..].trim().to_string())
    };
    println!(
        "[memory] {when}: {} now, {} at most",
        of("VmRSS"),
        of("VmHWM")
    );
}

#[test]
#[ignore = "started by memory_with_100k_files"]
fn child_opens_100k_files() {
    let Ok(root) = std::env::var("LONG_PULL_ROOT") else {
        return;
    };
    memory("before");
    let started = Instant::now();
    let mut pi = open_pi(Path::new(&root));
    println!("[memory] opened in {:?}", started.elapsed());
    memory("opened");
    for n in 0..3 {
        let started = Instant::now();
        pi.scan(ts(10 + n)).unwrap();
        println!("[memory] scanned in {:?}", started.elapsed());
    }
    memory("scanned");
    let started = Instant::now();
    let mut since = (0, 0);
    loop {
        let page = pi
            .serve_records_since("laptop", since.0, since.1, 1024)
            .unwrap();
        since = (page.incarnation, page.records.last().unwrap().seq);
        if !page.has_more {
            break;
        }
    }
    println!("[memory] listed in {:?}", started.elapsed());
    memory("listed for a new member");
}

#[test]
#[ignore = "measures 100,000 files on a real disk; run in --release with --ignored --nocapture"]
fn memory_with_100k_files() {
    let root = bench_real_disk_root();
    for d in 0..100 {
        let dir = root.path().join(format!("pi/d{d:02}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..1000 {
            fs::write(dir.join(format!("file-{f:03}.txt")), format!("{d}/{f}")).unwrap();
        }
    }
    let started = Instant::now();
    open_pi(root.path()).scan(ts(0)).unwrap();
    println!("[memory] first scan in {:?}", started.elapsed());
    memory("after the first scan");
    let out = child("long_pull::child_opens_100k_files", root.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    print!("{}", String::from_utf8_lossy(&out.stdout));
}
