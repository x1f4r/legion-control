//! A folder that loses everything: small ones ask too, and what is gone comes back from the others.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use legion_sync::DeletionBrakeDecision::{BringBack, ConfirmDeleted};
use legion_sync::{
    FetchOptions, FileInstanceTokenStore, FolderMarker, FsErrorKind, HandshakeHello,
    InboundDeletionBrakeDecision, IndexStore, InstanceTokenStore, MemberState, PageLimit, Peer,
    PeerHandshake, ProblemKind, PullReport, RealFs, RecordProvenance, RecordsPage, RedbIndexStore,
    Result, SyncEngine, SyncError, SyncFs, VersionKey,
};
use legion_xfer::Hash;

use crate::histories::{back_up, restore};
use crate::safety_common::*;

const ALL: [&str; 3] = ["tower", "studio", "pi"];

type Real = SyncEngine<RealFs, RedbIndexStore>;

fn open(t: &Path, member: &str) -> Real {
    let db = t.join(format!("{member}.redb"));
    open_real(&t.join(member), &db, member, &ALL)
}

fn pull<F: SyncFs, S: IndexStore, G: SyncFs, T: IndexStore>(
    to: &mut SyncEngine<F, S>,
    from: &SyncEngine<G, T>,
    at: i64,
) -> Result<PullReport> {
    let caller = to.meta()?.local_member;
    to.pull_from_peer(&EnginePeer::new(from, &caller), ts(at))
}

fn write(t: &Path, path: &str, text: &str) {
    fs::create_dir_all(t.join(path).parent().unwrap()).unwrap();
    fs::write(t.join(path), text).unwrap();
}

fn read(t: &Path, path: &str) -> Option<String> {
    fs::read_to_string(t.join(path)).ok()
}

fn taken_away(t: &Path, member: &str) {
    fs::rename(t.join(member), t.join("the drive")).unwrap();
    fs::create_dir(t.join(member)).unwrap();
}

/// Three members that have the same `n` files, one of them in a folder.
fn three_with(t: &Path, n: usize) -> [Real; 3] {
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    for i in 1..n {
        write(t, &format!("tower/{i}"), &format!("file {i}"));
    }
    write(t, "tower/dir/deep", "deep");
    tower.scan(ts(0)).unwrap();
    pull(&mut studio, &tower, 1).unwrap();
    pull(&mut pi, &tower, 1).unwrap();
    for _ in 0..2 {
        pull(&mut studio, &pi, 2).unwrap();
        pull(&mut pi, &studio, 2).unwrap();
        pull(&mut tower, &pi, 2).unwrap();
        pull(&mut tower, &studio, 2).unwrap();
        pull(&mut studio, &tower, 2).unwrap();
        pull(&mut pi, &tower, 2).unwrap();
    }
    [tower, studio, pi]
}

fn wipe(folder: &Path) {
    for entry in fs::read_dir(folder).unwrap().map(|e| e.unwrap()) {
        if entry.file_type().unwrap().is_file() {
            fs::remove_file(entry.path()).unwrap();
        } else if entry.file_name() != ".legion-sync" {
            fs::remove_dir_all(entry.path()).unwrap();
        }
    }
}

fn deletions<F: SyncFs, S: IndexStore>(engine: &SyncEngine<F, S>) -> usize {
    let mut n = 0;
    let mut count = |r: legion_sync::IndexRecord| {
        n += usize::from(r.deleted);
        Ok(true)
    };
    engine.store().scan_records_in_order(&mut count).unwrap();
    n
}

#[test]
fn a_small_folder_that_loses_everything_asks_first() {
    let root = scratch();
    let t = root.path();
    let [mut tower, _, mut pi] = three_with(t, 5);
    wipe(&t.join("tower"));
    assert!(tower.scan(ts(10)).unwrap().brake_tripped);
    assert!(tower.is_paused().unwrap());
    pull(&mut pi, &tower, 11).unwrap();
    assert_eq!(read(t, "pi/dir/deep").unwrap(), "deep");

    // It was meant. Each of the others asks as well before it loses its last file.
    let confirmed = tower.resolve_deletion_brake(ConfirmDeleted, ts(12));
    assert_eq!(confirmed.unwrap().deleted, 6, "five files and a folder");
    let paused = pull(&mut pi, &tower, 13);
    assert!(
        matches!(paused, Err(SyncError::Paused { .. })),
        "{paused:?}"
    );
    assert_eq!(read(t, "pi/1").unwrap(), "file 1");
    pi.resolve_inbound_deletion_brake(
        "tower",
        InboundDeletionBrakeDecision::ApplyDeletions,
        ts(14),
    )
    .unwrap();
    pull(&mut pi, &tower, 15).unwrap();
    assert!(!t.join("pi/1").exists() && !t.join("pi/dir").exists());
}

#[test]
fn a_small_folder_emptied_bit_by_bit_asks_before_the_last() {
    let root = scratch();
    let t = root.path();
    let [mut tower, _, mut pi] = three_with(t, 6);
    for i in 1..=3 {
        fs::remove_file(t.join(format!("tower/{i}"))).unwrap();
    }
    // Part of a small folder goes at once, as before.
    assert_eq!(tower.scan(ts(10)).unwrap().deleted, 3);
    assert_eq!(pull(&mut pi, &tower, 11).unwrap().applied, 3);
    wipe(&t.join("tower"));
    assert!(tower.scan(ts(40)).unwrap().brake_tripped);
    assert_eq!(
        tower.status().unwrap().pending_brake.unwrap().deleted_count,
        6
    );
    pull(&mut pi, &tower, 41).unwrap();
    assert!(t.join("pi/4").exists() && t.join("pi/dir/deep").exists());
}

#[test]
fn a_small_folder_does_not_ask_when_files_move_or_take_turns() {
    let root = scratch();
    let t = root.path();
    let [mut tower, _, mut pi] = three_with(t, 5);
    for i in 1..5 {
        write(t, "tower/new/x", "");
        fs::rename(
            t.join(format!("tower/{i}")),
            t.join(format!("tower/new/{i}")),
        )
        .unwrap();
    }
    fs::rename(t.join("tower/dir/deep"), t.join("tower/new/deep")).unwrap();
    assert!(!tower.scan(ts(10)).unwrap().brake_tripped);
    pull(&mut pi, &tower, 11).unwrap();
    // One goes and another comes, until none of the first is left.
    for (i, old) in ["1", "2", "3", "4", "deep", "x"].into_iter().enumerate() {
        fs::remove_file(t.join("tower/new").join(old)).unwrap();
        write(t, &format!("tower/turn {i}"), old);
        assert!(!tower.scan(ts(20 + i as i64)).unwrap().brake_tripped);
        pull(&mut pi, &tower, 20 + i as i64).unwrap();
    }

    let four = scratch();
    let [mut tower, ..] = three_with(four.path(), 4);
    wipe(&four.path().join("tower"));
    assert!(!tower.scan(ts(10)).unwrap().brake_tripped, "too few to ask");
}

#[test]
fn what_is_gone_comes_back_from_the_others() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = three_with(t, 60);
    // Since they last met: one file edited at the studio, one deleted there, one only here.
    write(t, "studio/1", "edited meanwhile");
    fs::remove_file(t.join("studio/2")).unwrap();
    studio.scan(ts(10)).unwrap();
    studio.scan(ts(50)).unwrap();
    write(t, "tower/only here", "nobody else has it");
    tower.scan(ts(50)).unwrap();

    wipe(&t.join("tower"));
    write(t, "tower/3", "already put back by hand");
    assert!(tower.scan(ts(60)).unwrap().brake_tripped);
    let asked = tower.status().unwrap();
    let MemberState::Problem { problems, .. } = &asked.state else {
        panic!("{:?}", asked.state)
    };
    assert_eq!(problems[0].kind, ProblemKind::DeletionBrakeTripped);
    assert!(problems[0].sentence.contains("bring them back"));

    let received = |tower: &Real| {
        let cursors = tower.store().load_peer_cursors().unwrap();
        cursors.into_values().map(|c| c.seq).collect::<Vec<_>>()
    };
    let before = received(&tower);
    let scan = tower.resolve_deletion_brake(BringBack, ts(61)).unwrap();
    assert_eq!(
        received(&tower),
        before,
        "or a restored member stays unnoticed"
    );
    let state = tower.status_at(ts(61)).unwrap().state;
    assert!(matches!(state, MemberState::Syncing { .. }), "{state:?}");
    assert!(!scan.brake_tripped && !tower.is_paused().unwrap());
    assert_eq!(scan.deleted, 0);
    assert_eq!(tower.scan(ts(600)).unwrap().deleted, 0, "nor later");

    // The others lose nothing, whoever asks whom first.
    pull(&mut pi, &tower, 601).unwrap();
    assert_eq!(read(t, "pi/4").unwrap(), "file 4");
    // Read again in several pages.
    let peer = EnginePeer::new(&studio, "tower");
    tower.pull_from_peer_with_limit(&peer, 9, ts(601)).unwrap();
    for at in [602, 603, 604] {
        pull(&mut tower, &studio, at).unwrap();
        pull(&mut tower, &pi, at).unwrap();
        pull(&mut studio, &tower, at).unwrap();
        pull(&mut studio, &pi, at).unwrap();
        pull(&mut pi, &tower, at).unwrap();
        pull(&mut pi, &studio, at).unwrap();
    }
    for member in ALL {
        let f = t.join(member);
        assert_eq!(read(&f, "1").unwrap(), "edited meanwhile", "{member}");
        assert_eq!(read(&f, "2"), None, "{member}: deleted on purpose");
        assert_eq!(read(&f, "3").unwrap(), "already put back by hand");
        for i in 4..60 {
            assert_eq!(read(&f, &i.to_string()).unwrap(), format!("file {i}"));
        }
        assert_eq!(read(&f, "dir/deep").unwrap(), "deep");
        assert_eq!(read(&f, "only here"), None);
    }
    for engine in [&tower, &studio, &pi] {
        assert_eq!(deletions(engine), 1, "only the one on purpose");
        let status = engine.status_at(ts(605)).unwrap();
        assert!(matches!(status.state, MemberState::UpToDate), "{status:?}");
    }
}

/// Until a file is back, a change at its place knows nothing of it.
#[test]
fn a_change_does_not_replace_what_is_not_back_yet() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = three_with(t, 6);
    // Only the studio gets these, pi is away.
    write(t, "tower/1", "newer 1");
    write(t, "tower/2", "newer 2");
    tower.scan(ts(10)).unwrap();
    pull(&mut studio, &tower, 11).unwrap();
    wipe(&t.join("tower"));
    assert!(tower.scan(ts(20)).unwrap().brake_tripped);
    tower.resolve_deletion_brake(BringBack, ts(21)).unwrap();

    // One is written anew, and one is deleted after the old version of it came from pi.
    write(t, "tower/1", "begun again");
    tower.scan(ts(22)).unwrap();
    pull(&mut tower, &pi, 23).unwrap();
    assert_eq!(read(t, "tower/2").unwrap(), "file 2");
    fs::remove_file(t.join("tower/2")).unwrap();
    assert_eq!(tower.scan(ts(24)).unwrap().deleted, 1);

    for at in 25..28 {
        pull(&mut studio, &tower, at).unwrap();
        pull(&mut tower, &studio, at).unwrap();
        pull(&mut pi, &studio, at).unwrap();
    }
    for member in ALL {
        let all = all_bytes(&t.join(member)).into_iter();
        let live: Vec<_> = all
            .filter(|(p, _)| !p.starts_with(".legion-sync"))
            .collect();
        for text in ["newer 1", "begun again", "newer 2"] {
            let here = live.iter().any(|(_, bytes)| bytes == text.as_bytes());
            assert!(here, "{text:?} at {member}: {}", dump(&t.join(member)));
        }
    }
}

/// Counters under the identity from before are still this member's own. Someone who raises them has
/// it count anew once, and then is refused.
#[test]
fn nobody_raises_the_counters_from_before_it_brought_back() {
    struct Forger<'a>(EnginePeer<'a, RealFs, RedbIndexStore>, VersionKey);
    impl Peer for Forger<'_> {
        fn member_id(&self) -> &str {
            self.0.member_id()
        }
        fn handshake(&self, hello: &HandshakeHello) -> Result<PeerHandshake> {
            self.0.handshake(hello)
        }
        fn records_since(
            &self,
            incarnation: u64,
            seq: u64,
            limit: PageLimit,
            cancel: Option<&AtomicBool>,
        ) -> Result<RecordsPage> {
            let mut page = self.0.records_since(incarnation, seq, limit, cancel)?;
            for record in page.records.iter_mut().filter(|r| r.path == "forged") {
                if let RecordProvenance::Versioned(version) = &mut record.provenance {
                    version.set(self.1.clone(), 1_000_000);
                }
            }
            Ok(page)
        }
        fn fetch_file(
            &self,
            path: &str,
            hash: Hash,
            options: &FetchOptions,
        ) -> Result<Box<dyn Read + Send>> {
            self.0.fetch_file(path, hash, options)
        }
    }

    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, _] = three_with(t, 6);
    let before = tower.meta().unwrap().version_key();
    wipe(&t.join("tower"));
    assert!(tower.scan(ts(10)).unwrap().brake_tripped);
    tower.resolve_deletion_brake(BringBack, ts(11)).unwrap();
    let since = tower.meta().unwrap();
    assert_ne!(since.version_key(), before);
    write(t, "studio/forged", "forged");
    studio.scan(ts(12)).unwrap();
    let _ = tower.pull_from_peer(&Forger(EnginePeer::new(&studio, "tower"), before), ts(13));
    assert!(t.join("tower/1").exists());
    let anew = tower.meta().unwrap();
    assert_ne!(anew.incarnation, since.incarnation);

    write(t, "studio/forged", "and again");
    studio.scan(ts(14)).unwrap();
    let forger = Forger(EnginePeer::new(&studio, "tower"), anew.version_key());
    let _ = tower.pull_from_peer(&forger, ts(15));
    assert_eq!(tower.meta().unwrap().incarnation, anew.incarnation);
    assert_ne!(read(t, "tower/forged").as_deref(), Some("and again"));
}

/// Whoever is asked first may have been away for long. The versions decide, not the order.
#[test]
fn what_comes_back_is_the_newest_that_anyone_has() {
    for first in ["pi", "studio"] {
        let root = scratch();
        let t = root.path();
        let [mut tower, mut studio, mut pi] = three_with(t, 12);
        write(t, "studio/1", "edited while pi was away");
        fs::remove_file(t.join("studio/2")).unwrap();
        studio.scan(ts(10)).unwrap();
        studio.scan(ts(50)).unwrap();
        pull(&mut tower, &studio, 51).unwrap();
        pull(&mut studio, &tower, 51).unwrap();
        assert!(!t.join("tower/2").exists());

        wipe(&t.join("tower"));
        assert!(tower.scan(ts(60)).unwrap().brake_tripped);
        tower.resolve_deletion_brake(BringBack, ts(61)).unwrap();
        // Studio deleted one more that tower never heard of.
        fs::remove_file(t.join("studio/3")).unwrap();
        studio.scan(ts(62)).unwrap();
        studio.scan(ts(100)).unwrap();
        for from in [first, if first == "pi" { "studio" } else { "pi" }] {
            let from = if from == "pi" { &pi } else { &studio };
            pull(&mut tower, from, 101).unwrap();
        }
        let f = t.join("tower");
        assert_eq!(read(&f, "1").unwrap(), "edited while pi was away");
        assert_eq!(read(&f, "2"), None, "deleted on purpose");
        assert_eq!(read(&f, "3"), None, "deleted on purpose");
        assert_eq!(read(&f, "4").unwrap(), "file 4");

        for at in [102, 103] {
            pull(&mut pi, &tower, at).unwrap();
            pull(&mut pi, &studio, at).unwrap();
            pull(&mut studio, &tower, at).unwrap();
            pull(&mut studio, &pi, at).unwrap();
            pull(&mut tower, &pi, at).unwrap();
            pull(&mut tower, &studio, at).unwrap();
        }
        for member in ALL {
            let f = t.join(member);
            assert_eq!(fs::read_dir(&f).unwrap().count(), 11, "{}", dump(&f));
            assert_eq!(read(&f, "1").unwrap(), "edited while pi was away");
        }
    }
}

/// The list is empty until the files are back. That does not make the folder a new one.
#[test]
fn nothing_is_brought_back_into_the_place_of_a_drive_that_is_gone() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, pi] = three_with(t, 5);
    wipe(&t.join("tower"));
    assert!(tower.scan(ts(10)).unwrap().brake_tripped);
    tower.resolve_deletion_brake(BringBack, ts(11)).unwrap();
    assert_eq!(tower.store().record_count().unwrap(), 0);

    taken_away(t, "tower");
    let nothing_there = |what: &str| {
        let there = fs::read_dir(t.join("tower")).unwrap().count();
        assert_eq!(there, 0, "{what}: {}", dump(&t.join("tower")));
    };
    let refused = |result: Result<PullReport>| {
        let gone = matches!(result, Err(SyncError::FolderUnavailable { .. }));
        assert!(gone, "{result:?}");
    };
    refused(pull(&mut studio, &tower, 12));
    refused(pull(&mut tower, &pi, 12));
    nothing_there("after a pull");
    refused(pull(&mut studio, &tower, 13));
    drop(tower);
    let mut tower = open(t, "tower");
    refused(pull(&mut tower, &pi, 14));
    nothing_there("after a restart");

    fs::remove_dir(t.join("tower")).unwrap();
    fs::rename(t.join("the drive"), t.join("tower")).unwrap();
    pull(&mut tower, &pi, 15).unwrap();
    assert_eq!(read(t, "tower/1").unwrap(), "file 1");
}

/// A scanner's folder: files come and go, and there are never many.
#[test]
fn a_folder_that_files_pass_through_does_not_ask() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut pi] = ["tower", "pi"].map(|m| open(t, m));
    for n in 0..12 {
        let at = n * 20;
        write(t, &format!("tower/scan {n}"), &format!("{n}"));
        tower.scan(ts(at)).unwrap();
        pull(&mut pi, &tower, at + 1).unwrap();
        fs::remove_file(t.join(format!("tower/scan {n}"))).unwrap();
        let scan = tower.scan(ts(at + 5)).unwrap();
        assert!(!scan.brake_tripped, "file {n}");
        pull(&mut pi, &tower, at + 6).unwrap();
        assert!(!t.join(format!("pi/scan {n}")).exists());
    }
}

#[test]
fn files_with_the_same_content_did_not_move_when_all_of_them_go() {
    let root = scratch();
    let t = root.path();
    let mut tower = open(t, "tower");
    for n in 0..5 {
        write(t, &format!("tower/{n}"), "the same");
    }
    tower.scan(ts(0)).unwrap();
    wipe(&t.join("tower"));
    let scan = tower.scan(ts(10)).unwrap();
    assert!(scan.brake_tripped && scan.deleted == 0, "{scan:?}");

    // One by one, each noticed by a scan of its own path only.
    let root = scratch();
    let t = root.path();
    let mut tower = open(t, "tower");
    for n in 0..5 {
        write(t, &format!("tower/{n}"), "the same");
    }
    tower.scan(ts(0)).unwrap();
    wipe(&t.join("tower"));
    let asked = (0..5).any(|n| {
        let path = n.to_string();
        tower
            .scan_subtree(&path, ts(10), Default::default())
            .unwrap()
            .brake_tripped
    });
    assert!(asked);
}

/// Each of two members deletes too little to ask about.
#[test]
fn deletions_of_several_members_count_together() {
    for (files, each) in [(5, 3), (60, 26)] {
        let root = scratch();
        let t = root.path();
        let [mut tower, mut studio, mut pi] = three_with(t, files);
        for n in 1..=each {
            fs::remove_file(t.join(format!("tower/{n}"))).unwrap();
        }
        for n in each + 1..files.min(2 * each + 1) {
            fs::remove_file(t.join(format!("studio/{n}"))).unwrap();
        }
        if files == 5 {
            fs::remove_file(t.join("studio/dir/deep")).unwrap();
        }
        for member in [&mut tower, &mut studio] {
            assert!(!member.scan(ts(10)).unwrap().brake_tripped);
            member.scan(ts(50)).unwrap();
        }
        pull(&mut pi, &tower, 51).unwrap();
        let asked = pull(&mut pi, &studio, 52);
        assert!(matches!(asked, Err(SyncError::Paused { .. })), "{asked:?}");
        assert!(t.join(format!("pi/{}", each + 1)).exists());

        // The answer is for both, and what comes later counts anew.
        pi.resolve_inbound_deletion_brake(
            "studio",
            InboundDeletionBrakeDecision::ApplyDeletions,
            ts(53),
        )
        .unwrap();
        pull(&mut pi, &studio, 54).unwrap();
        assert!(!t.join(format!("pi/{}", each + 1)).exists());
    }
}

/// Three files go because Tower deleted them, and two here. Neither is many, and together it is all.
#[test]
fn deletions_here_and_elsewhere_count_together() {
    for here_first in [false, true] {
        let root = scratch();
        let t = root.path();
        let [mut tower, _, mut pi] = three_with(t, 5);
        for n in 1..=3 {
            fs::remove_file(t.join(format!("tower/{n}"))).unwrap();
        }
        assert!(!tower.scan(ts(10)).unwrap().brake_tripped);
        let lose_two = |pi: &mut Real, at: i64| {
            fs::remove_file(t.join("pi/4")).unwrap();
            fs::remove_file(t.join("pi/dir/deep")).unwrap();
            pi.scan(ts(at)).unwrap().brake_tripped
        };
        if here_first {
            assert!(!lose_two(&mut pi, 11));
            let asked = pull(&mut pi, &tower, 12);
            assert!(matches!(asked, Err(SyncError::Paused { .. })), "{asked:?}");
            assert!(t.join("pi/1").exists());
            let apply = InboundDeletionBrakeDecision::ApplyDeletions;
            pi.resolve_inbound_deletion_brake("tower", apply, ts(13))
                .unwrap();
            pull(&mut pi, &tower, 14).unwrap();
            assert!(!t.join("pi/1").exists());
        } else {
            pull(&mut pi, &tower, 11).unwrap();
            assert!(!t.join("pi/1").exists());
            assert!(lose_two(&mut pi, 12), "nothing would be left");
            let asked = pi.status().unwrap().pending_brake.unwrap();
            assert_eq!((asked.deleted_count, asked.total_live_files), (5, 5));
            pi.resolve_deletion_brake(ConfirmDeleted, ts(13)).unwrap();
        }

        // That was the answer for all of them, so the next small ones are not asked about.
        for n in 0..3 {
            write(t, &format!("pi/new {n}"), "new");
        }
        pi.scan(ts(20)).unwrap();
        // Tower loses its last two to Pi, and asks for itself.
        let asked = pull(&mut tower, &pi, 21);
        assert!(matches!(asked, Err(SyncError::Paused { .. })), "{asked:?}");
        tower
            .resolve_inbound_deletion_brake(
                "pi",
                InboundDeletionBrakeDecision::ApplyDeletions,
                ts(21),
            )
            .unwrap();
        pull(&mut tower, &pi, 21).unwrap();
        fs::remove_file(t.join("tower/new 0")).unwrap();
        tower.scan(ts(22)).unwrap();
        pull(&mut pi, &tower, 23).unwrap();
        for n in 1..3 {
            fs::remove_file(t.join(format!("pi/new {n}"))).unwrap();
        }
        assert!(!pi.scan(ts(24)).unwrap().brake_tripped);
    }
}

/// The same in a larger folder, where deletions wait until they are passed on.
#[test]
fn what_waits_to_be_passed_on_counts_with_the_deletions_of_others() {
    let root = scratch();
    let t = root.path();
    let [mut tower, _, mut pi] = three_with(t, 90);
    for n in 1..=30 {
        fs::remove_file(t.join(format!("tower/{n}"))).unwrap();
    }
    tower.scan(ts(10)).unwrap();
    assert_eq!(tower.scan(ts(50)).unwrap().deleted, 30);
    for n in 31..=60 {
        fs::remove_file(t.join(format!("pi/{n}"))).unwrap();
    }
    assert!(!pi.scan(ts(51)).unwrap().brake_tripped);
    let asked = pull(&mut pi, &tower, 52);
    assert!(matches!(asked, Err(SyncError::Paused { .. })), "{asked:?}");
    assert!(t.join("pi/1").exists());
}

/// The answer about the deletions of two members is for both, and what came back is not gone.
#[test]
fn neither_what_was_confirmed_nor_what_is_back_counts() {
    for (confirmed, then_here) in [(true, true), (false, true), (false, false)] {
        let root = scratch();
        let t = root.path();
        let [mut tower, mut studio, mut pi] = three_with(t, 90);
        let lose = |engine: &mut Real, files: std::ops::RangeInclusive<i32>, at: i64| {
            let member = engine.meta().unwrap().local_member;
            for n in files {
                fs::remove_file(t.join(format!("{member}/{n}"))).unwrap();
            }
            engine.scan(ts(at)).unwrap();
            engine.scan(ts(at + 40)).unwrap().brake_tripped
        };
        assert!(!lose(&mut tower, 1..=30, 10));
        pull(&mut pi, &tower, 51).unwrap();
        assert!(!t.join("pi/1").exists());
        if confirmed {
            assert!(!lose(&mut studio, 31..=60, 52));
            let asked = pull(&mut pi, &studio, 93);
            assert!(matches!(asked, Err(SyncError::Paused { .. })), "{asked:?}");
            let apply = InboundDeletionBrakeDecision::ApplyDeletions;
            pi.resolve_inbound_deletion_brake("studio", apply, ts(94))
                .unwrap();
            pull(&mut pi, &studio, 95).unwrap();
            assert!(!t.join("pi/31").exists());
        } else {
            for n in 1..=30 {
                write(t, &format!("pi/{n}"), "back again");
            }
        }
        if then_here {
            assert!(!lose(&mut pi, 61..=85, 100), "{confirmed}");
        } else {
            pi.scan(ts(100)).unwrap();
            assert!(!lose(&mut studio, 61..=85, 100));
            pull(&mut pi, &studio, 141).unwrap();
        }
        assert!(!t.join("pi/61").exists());
    }
}

/// Some go here and some elsewhere, but files are left, or come back.
#[test]
fn a_few_deletions_here_and_elsewhere_do_not_ask() {
    let root = scratch();
    let t = root.path();
    let [mut tower, _, mut pi] = three_with(t, 6);
    for (n, at) in [(1, 10), (2, 20), (3, 30)] {
        fs::remove_file(t.join(format!("tower/{n}"))).unwrap();
        tower.scan(ts(at)).unwrap();
        pull(&mut pi, &tower, at + 1).unwrap();
        write(t, &format!("pi/{n}"), "back again");
        pi.scan(ts(at + 2)).unwrap();
        pull(&mut tower, &pi, at + 3).unwrap();
    }
    for n in 1..=3 {
        fs::remove_file(t.join(format!("tower/{n}"))).unwrap();
    }
    tower.scan(ts(40)).unwrap();
    pull(&mut pi, &tower, 41).unwrap();
    fs::remove_file(t.join("pi/4")).unwrap();
    assert!(!pi.scan(ts(42)).unwrap().brake_tripped);
    fs::remove_file(t.join("pi/5")).unwrap();
    assert!(!pi.scan(ts(43)).unwrap().brake_tripped, "one is left");
}

/// An install that is not known rotates, and counts from nothing. That folder is no new one either,
/// and neither is one that never held a file.
#[test]
fn no_folder_without_its_marker_is_taken_for_a_new_one() {
    for had_files in [true, false] {
        let root = scratch();
        let t = root.path();
        let [mut tower, _, pi] = three_with(t, 5);
        if had_files {
            wipe(&t.join("tower"));
            assert!(tower.scan(ts(10)).unwrap().brake_tripped);
            tower.resolve_deletion_brake(BringBack, ts(11)).unwrap();
            drop(tower);
            fs::remove_dir_all(token_store_dir(&t.join("tower"), "tower")).unwrap();
        } else {
            drop(tower);
            fs::remove_dir_all(t.join("tower")).unwrap();
            fs::remove_file(t.join("tower.redb")).unwrap();
            fs::remove_dir_all(token_store_dir(&t.join("tower"), "tower")).unwrap();
        }
        let mut tower = open(t, "tower");
        let meta = tower.meta().unwrap();
        assert_eq!((meta.local_seq, tower.is_paused().unwrap()), (0, false));
        taken_away(t, "tower");
        for at in [12, 13] {
            let refused = pull(&mut tower, &pi, at);
            let gone = matches!(refused, Err(SyncError::FolderUnavailable { .. }));
            assert!(gone, "{had_files}: {refused:?}");
            let there = fs::read_dir(t.join("tower")).unwrap().count();
            assert_eq!(there, 0, "{had_files}: {}", dump(&t.join("tower")));
            drop(tower);
            tower = open(t, "tower");
        }
        fs::remove_dir(t.join("tower")).unwrap();
        fs::rename(t.join("the drive"), t.join("tower")).unwrap();
        pull(&mut tower, &pi, 15).unwrap();
        assert_eq!(read(t, "tower/1").unwrap(), "file 1");
    }
}

/// Nor is one where something else was put in the meantime. All that it had would seem deleted.
#[test]
fn another_file_in_the_place_of_a_folder_deletes_nothing() {
    for (files, token_lost) in [(3, true), (12, true), (12, false)] {
        let root = scratch();
        let t = root.path();
        let [tower, _, mut pi] = three_with(t, files);
        drop(tower);
        taken_away(t, "tower");
        write(t, "tower/notes.txt", "notes");
        if token_lost {
            fs::remove_dir_all(token_store_dir(&t.join("tower"), "tower")).unwrap();
        }
        for at in [10, 60, 110] {
            let mut tower = open(t, "tower");
            let refused = tower.scan(ts(at));
            let gone = matches!(refused, Err(SyncError::FolderUnavailable { .. }));
            assert!(gone, "{files} {token_lost}: {refused:?}");
            let _ = pull(&mut pi, &tower, at + 1);
            let there = fs::read_dir(t.join("tower")).unwrap().count();
            assert_eq!(there, 1, "{}", dump(&t.join("tower")));
        }
        assert_eq!(deletions(&pi), 0);
        fs::remove_dir_all(t.join("tower")).unwrap();
        fs::rename(t.join("the drive"), t.join("tower")).unwrap();
        let mut tower = open(t, "tower");
        pull(&mut tower, &pi, 120).unwrap();
        assert_eq!(tower.scan(ts(121)).unwrap().deleted, 0);
    }
}

/// Another folder is in the place of `member`'s: one without a marker, one of another folder, or the
/// same folder of another member. Returns what is there.
fn another_folder(t: &Path, member: &str, whose: Option<(&str, &str)>) -> Vec<(String, Vec<u8>)> {
    taken_away(t, member);
    write(t, &format!("{member}/notes.txt"), "notes");
    if let Some((folder, member_id)) = whose {
        let marker = FolderMarker::new(folder.into(), member_id.into(), 7);
        let fs = RealFs::open(t.join(member)).unwrap();
        fs.write_marker(&marker).unwrap();
    }
    all_bytes(&t.join(member))
}

/// The drive is taken out just when another member shows that this one was restored from a backup,
/// and so counts anew. That makes no marker either, and takes no other folder for this one.
#[test]
fn a_folder_that_goes_away_while_it_counts_anew_gets_no_marker() {
    type Other = Option<(&'static str, &'static str)>;
    struct TakesAway<'a>(EnginePeer<'a, RealFs, RedbIndexStore>, &'a Path, Other);
    impl Peer for TakesAway<'_> {
        fn member_id(&self) -> &str {
            self.0.member_id()
        }
        fn handshake(&self, hello: &HandshakeHello) -> Result<PeerHandshake> {
            another_folder(self.1, "tower", self.2);
            self.0.handshake(hello)
        }
        fn records_since(
            &self,
            incarnation: u64,
            seq: u64,
            limit: PageLimit,
            cancel: Option<&AtomicBool>,
        ) -> Result<RecordsPage> {
            self.0.records_since(incarnation, seq, limit, cancel)
        }
        fn fetch_file(
            &self,
            path: &str,
            hash: Hash,
            options: &FetchOptions,
        ) -> Result<Box<dyn Read + Send>> {
            self.0.fetch_file(path, hash, options)
        }
    }

    for whose in [None, Some(("other", "tower")), Some(("docs", "studio"))] {
        let root = scratch();
        let t = root.path();
        let [tower, mut studio, _pi] = three_with(t, 5);
        drop(tower);
        back_up(t, "tower");
        let mut tower = open(t, "tower");
        write(t, "tower/lost", "lost");
        tower.scan(ts(10)).unwrap();
        pull(&mut studio, &tower, 11).unwrap();
        drop(tower);
        restore(t, "tower");
        let mut tower = open(t, "tower");
        let before = tower.meta().unwrap();
        let peer = TakesAway(EnginePeer::new(&studio, "tower"), t, whose);
        let refused = tower.pull_from_peer(&peer, ts(12));
        let gone = matches!(refused, Err(SyncError::FolderUnavailable { .. }));
        assert!(gone, "{whose:?}: {refused:?}");
        assert_eq!(tower.meta().unwrap(), before, "{whose:?}");
        let here = all_bytes(&t.join("tower"));
        let marker = RealFs::open(t.join("tower")).unwrap().read_marker();
        let theirs =
            whose.map(|(folder, member)| FolderMarker::new(folder.into(), member.into(), 7));
        assert_eq!(marker.unwrap(), theirs);
        fs::remove_dir_all(t.join("tower")).unwrap();
        fs::remove_dir_all(t.join("the drive")).unwrap();
        fs::create_dir(t.join("tower")).unwrap();
        let as_it_was = another_folder(t, "tower", whose);
        assert_eq!(here, as_it_was, "{whose:?}");

        // With its own folder it goes on.
        fs::remove_dir_all(t.join("tower")).unwrap();
        restore(t, "tower");
        let mut tower = open(t, "tower");
        pull(&mut tower, &studio, 13).unwrap();
        assert_eq!(read(t, "tower/lost").unwrap(), "lost", "{whose:?}");
    }
}

/// A copy of a whole folder names the member it is from. If its first start is interrupted, its marker
/// names the new member already, and the index not yet.
#[test]
fn a_copied_folder_goes_on_after_its_first_start_was_interrupted() {
    let root = scratch();
    let t = root.path();
    let [tower, mut studio, _] = three_with(t, 3);
    drop(tower);
    let theirs = RealFs::open(t.join("tower")).unwrap().read_marker();
    fs::create_dir(t.join("copy")).unwrap();
    let copy = RealFs::open(t.join("copy")).unwrap();
    copy.write_marker(&theirs.unwrap().unwrap()).unwrap();
    for (path, bytes) in all_bytes(&t.join("tower")) {
        fs::create_dir_all(t.join("copy").join(&path).parent().unwrap()).unwrap();
        fs::write(t.join("copy").join(&path), bytes).unwrap();
    }
    fs::copy(t.join("tower.redb"), t.join("copy.redb")).unwrap();
    let hooked = HookFs::new(&t.join("copy"));
    hooked.add("write_marker", When::After, 1, || Act::Crash);
    let config = || cfg("laptop", &["tower", "studio", "pi", "laptop"]);
    let tokens = || token_store_for(&t.join("copy"), "laptop");
    let index = || RedbIndexStore::open(t.join("copy.redb")).unwrap();
    assert!(SyncEngine::open(config(), hooked, index(), tokens()).is_err());

    assert_eq!(copy.read_marker().unwrap().unwrap().member_id, "laptop");
    let mut laptop = SyncEngine::open(config(), copy, index(), tokens()).unwrap();
    assert_eq!(laptop.meta().unwrap().local_member, "laptop");
    write(t, "copy/new", "new");
    assert_eq!(laptop.scan(ts(10)).unwrap().deleted, 0);
    studio.add_member("laptop").unwrap();
    pull(&mut studio, &laptop, 11).unwrap();
    assert_eq!(read(t, "studio/new").unwrap(), "new");
}

/// The same while the files are counted that a new folder has, or the bin of one is read to make its
/// list again.
#[test]
fn a_folder_that_is_swapped_while_it_is_looked_through_keeps_its_marker() {
    for (rebuilt, whose) in [
        (false, ("other", "tower")),
        (false, ("docs", "studio")),
        (true, ("other", "tower")),
        (true, ("docs", "studio")),
    ] {
        let root = scratch();
        let t = root.path().to_path_buf();
        let folder = t.join("tower");
        write(&t, "tower/here", "here");
        let hooked = HookFs::new(&folder);
        let index = RedbIndexStore::open(t.join("tower.redb")).unwrap();
        let tokens = || token_store_for(&t.join("tower"), "tower");
        let swap = {
            let t = t.clone();
            move || {
                another_folder(&t, "tower", Some(whose));
                Act::Continue
            }
        };
        let refused = if rebuilt {
            let mut tower = SyncEngine::open(cfg("tower", &ALL), hooked, index, tokens()).unwrap();
            tower.scan(ts(1)).unwrap();
            tower.fs().clear();
            tower.fs().add("read_marker", When::After, 1, swap);
            tower.rebuild_from_disk(ts(2)).err()
        } else {
            hooked.add("walk", When::After, 1, swap);
            SyncEngine::open(cfg("tower", &ALL), hooked, index, tokens()).err()
        };
        let gone = matches!(refused, Some(SyncError::FolderUnavailable { .. }));
        assert!(gone, "{rebuilt} {whose:?}: {refused:?}");
        let marker = RealFs::open(&folder).unwrap().read_marker().unwrap();
        assert_eq!(
            marker,
            Some(FolderMarker::new(whose.0.into(), whose.1.into(), 7))
        );

        // With its own folder it goes on.
        fs::remove_dir_all(&folder).unwrap();
        fs::rename(t.join("the drive"), &folder).unwrap();
        let mut tower = open(&t, "tower");
        tower.scan(ts(3)).unwrap();
        let mut pi = open(&t, "pi");
        pull(&mut pi, &tower, 4).unwrap();
        assert_eq!(read(&t, "pi/here").unwrap(), "here", "{rebuilt} {whose:?}");
    }
}

/// Fails as if the computer stopped before the token is written, or right after.
struct StopsAtToken {
    store: FileInstanceTokenStore,
    after: bool,
}

impl InstanceTokenStore for StopsAtToken {
    fn read_token(&self, folder_id: &str) -> Result<Option<String>> {
        self.store.read_token(folder_id)
    }
    fn write_token(&self, folder_id: &str, token: &str) -> Result<()> {
        if self.after {
            self.store.write_token(folder_id, token)?;
        }
        Err(SyncError::Fs {
            path: None,
            detail: "stopped".into(),
            kind: FsErrorKind::Crash,
        })
    }
    fn remove_token(&self, folder_id: &str) -> Result<()> {
        self.store.remove_token(folder_id)
    }
}

/// The index, the marker and the token of a new folder are written one after the other.
#[test]
fn a_first_start_that_was_interrupted_goes_on() {
    for stops in ["before the marker", "before the token", "after the token"] {
        let root = scratch();
        let t = root.path();
        write(t, "tower/here", "here");
        let fs = HookFs::new(&t.join("tower"));
        if stops == "before the marker" {
            fs.add("write_marker", When::Before, 1, || Act::Crash);
        }
        let token_store = StopsAtToken {
            store: token_store_for(&t.join("tower"), "tower"),
            after: stops == "after the token",
        };
        let index = RedbIndexStore::open(t.join("tower.redb")).unwrap();
        assert!(SyncEngine::open(cfg("tower", &ALL), fs, index, token_store).is_err());

        let mut tower = open(t, "tower");
        assert!(tower.store().list_problems().unwrap().is_empty(), "{stops}");
        tower.scan(ts(1)).unwrap();
        let mut pi = open(t, "pi");
        pull(&mut pi, &tower, 2).unwrap();
        assert_eq!(read(t, "pi/here").unwrap(), "here", "{stops}");

        // From here on it is a folder like any other.
        drop(tower);
        taken_away(t, "tower");
        let mut tower = open(t, "tower");
        assert!(tower.scan(ts(3)).is_err(), "{stops}");
    }
}

/// A marker that is not the one of the interrupted start belongs to an index that is gone.
#[test]
fn an_interrupted_first_start_does_not_take_the_folder_of_another_index() {
    let root = scratch();
    let t = root.path();
    write(t, "tower/here", "here");
    let hooked = HookFs::new(&t.join("tower"));
    hooked.add("write_marker", When::Before, 1, || Act::Crash);
    let token_store = token_store_for(&t.join("tower"), "tower");
    let index = RedbIndexStore::open(t.join("tower.redb")).unwrap();
    assert!(SyncEngine::open(cfg("tower", &ALL), hooked, index, token_store).is_err());
    drop(open_real(
        &t.join("tower"),
        &t.join("other.redb"),
        "tower",
        &ALL,
    ));
    let marker = fs::read(t.join("tower/.legion-sync/marker.json")).unwrap();
    let mut tower = open(t, "tower");
    assert!(tower.scan(ts(1)).is_err());
    let now = fs::read(t.join("tower/.legion-sync/marker.json")).unwrap();
    assert_eq!(marker, now);
}

/// What others deleted here still counts when the list of it would go with what is known of them.
#[test]
fn deletions_count_together_after_a_new_start() {
    for what in ["token lost", "restored", "rebuilt", "left", "other anew"] {
        let root = scratch();
        let t = root.path();
        let [mut tower, _, mut pi] = three_with(t, 5);
        for n in 1..=3 {
            fs::remove_file(t.join(format!("tower/{n}"))).unwrap();
        }
        assert!(!tower.scan(ts(10)).unwrap().brake_tripped);
        pull(&mut pi, &tower, 11).unwrap();
        let before = pi.meta().unwrap().incarnation;
        match what {
            "token lost" => {
                drop(pi);
                fs::remove_dir_all(token_store_dir(&t.join("pi"), "pi")).unwrap();
                pi = open(t, "pi");
            }
            "restored" => {
                pull(&mut tower, &pi, 11).unwrap();
                drop(pi);
                back_up(t, "pi");
                pi = open(t, "pi");
                write(t, "pi/new", "new");
                pi.scan(ts(11)).unwrap();
                pull(&mut tower, &pi, 11).unwrap();
                drop(pi);
                restore(t, "pi");
                pi = open(t, "pi");
                pull(&mut pi, &tower, 12).unwrap();
                fs::remove_file(t.join("pi/new")).unwrap();
            }
            "rebuilt" => drop(pi.rebuild_from_disk(ts(12)).unwrap()),
            "left" => pi.remove_member("tower").unwrap(),
            _ => {
                let before = tower.meta().unwrap().incarnation;
                drop(tower);
                fs::remove_dir_all(token_store_dir(&t.join("tower"), "tower")).unwrap();
                let tower = open(t, "tower");
                assert_ne!(tower.meta().unwrap().incarnation, before);
                pull(&mut pi, &tower, 12).unwrap();
            }
        }
        let rotated = pi.meta().unwrap().incarnation != before;
        assert_eq!(rotated, !matches!(what, "left" | "other anew"), "{what}");
        fs::remove_file(t.join("pi/4")).unwrap();
        fs::remove_file(t.join("pi/dir/deep")).unwrap();
        assert!(pi.scan(ts(13)).unwrap().brake_tripped, "{what}");
    }
}

/// A file that is missing here and that someone else deleted too is gone once. It is not among the
/// files that are left, and not among those that go either.
#[test]
fn what_both_deleted_does_not_count_as_going_once_more() {
    for then_here in [false, true] {
        let root = scratch();
        let t = root.path();
        let [mut tower, _, mut pi] = three_with(t, 60);
        let lose = |engine: &mut Real, files: std::ops::RangeInclusive<i32>, at: i64| {
            let member = engine.meta().unwrap().local_member;
            for n in files {
                fs::remove_file(t.join(format!("{member}/{n}"))).unwrap();
            }
            engine.scan(ts(at)).unwrap().brake_tripped
        };
        assert!(!lose(&mut tower, 1..=20, 10));
        tower.scan(ts(50)).unwrap();
        assert!(!lose(&mut pi, 1..=20, 51));
        pull(&mut pi, &tower, 52).unwrap();
        assert_eq!(pi.meta().unwrap().pending_deletions.len(), 20);
        // 40 files are left, and 20 of them go.
        if then_here {
            assert!(!lose(&mut pi, 21..=40, 53), "20 are left");
        } else {
            assert!(!lose(&mut tower, 21..=40, 53));
            tower.scan(ts(54 + 30)).unwrap();
            pi.scan(ts(53)).unwrap();
            pull(&mut pi, &tower, 54).unwrap();
            assert!(!t.join("pi/21").exists());
        }
    }
}

/// What comes back was acknowledged long ago. Taking that back would look like a restored backup.
#[test]
fn what_does_not_fit_yet_comes_back_later() {
    let root = scratch();
    let t = root.path();
    let [tower, _, mut pi] = three_with(t, 5);
    drop(tower);
    wipe(&t.join("tower"));
    let db = t.join("tower.redb");
    let mut tower = open_hook(&t.join("tower"), &db, "tower", &ALL);
    assert!(tower.scan(ts(10)).unwrap().brake_tripped);
    tower.resolve_deletion_brake(BringBack, ts(11)).unwrap();
    tower.fs_mut().free_space = Some(0);
    assert_eq!(pull(&mut tower, &pi, 12).unwrap().held_back, 5);
    write(t, "pi/new", "new");
    pi.scan(ts(13)).unwrap();
    pull(&mut pi, &tower, 14).unwrap();
    pull(&mut tower, &pi, 15).unwrap();
    pull(&mut pi, &tower, 16).unwrap();
    assert!(!t.join("tower/1").exists());

    tower.fs_mut().free_space = None;
    pull(&mut tower, &pi, 17).unwrap();
    assert_eq!(read(t, "tower/1").unwrap(), "file 1");
    assert_eq!(read(t, "tower/dir/deep").unwrap(), "deep");
    assert_eq!(read(t, "tower/new").unwrap(), "new");
}

/// Every step of answering and fetching is a place to crash at.
#[test]
fn a_crash_while_bringing_back_loses_nothing() {
    let members = ["tower", "pi"];
    let setup = |t: &Path| {
        let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &members);
        for i in 1..5 {
            write(t, &format!("pi/{i}"), &format!("file {i}"));
        }
        write(t, "pi/dir/deep", "deep");
        pi.scan(ts(0)).unwrap();
        let mut tower = open_tower(t);
        pull(&mut tower, &pi, 1).unwrap();
        pull(&mut pi, &tower, 2).unwrap();
        pull(&mut tower, &pi, 3).unwrap();
        wipe(&t.join("tower"));
        assert!(tower.scan(ts(10)).unwrap().brake_tripped);
        tower.fs().clear();
        (tower, pi)
    };
    fn open_tower(t: &Path) -> SyncEngine<HookFs, RedbIndexStore> {
        open_hook(
            &t.join("tower"),
            &t.join("tower.redb"),
            "tower",
            &["tower", "pi"],
        )
    }

    let root = scratch();
    let (mut tower, pi) = setup(root.path());
    tower.resolve_deletion_brake(BringBack, ts(11)).unwrap();
    pull(&mut tower, &pi, 12).unwrap();
    let steps = tower.fs().counts.borrow().clone();
    assert!(steps.len() > 5, "{steps:?}");

    for (step, times) in steps {
        for nth in 1..=times {
            let root = scratch();
            let t = root.path();
            let (mut tower, mut pi) = setup(t);
            tower.fs().add(step, When::Before, nth, || Act::Crash);
            let crashed = tower
                .resolve_deletion_brake(BringBack, ts(11))
                .and_then(|_| pull(&mut tower, &pi, 12));
            let at = format!("{step} #{nth}");
            assert!(tower.fs().all_fired(), "{at} did not happen: {crashed:?}");
            drop(tower);

            let mut tower = open_tower(t);
            tower.recover().unwrap();
            tower.scan(ts(100)).unwrap();
            if tower.is_paused().unwrap() {
                tower.resolve_deletion_brake(BringBack, ts(101)).unwrap();
            }
            for now in [102, 103] {
                pull(&mut pi, &tower, now).unwrap();
                pull(&mut tower, &pi, now).unwrap();
            }
            for folder in [t.join("tower"), t.join("pi")] {
                for i in 1..5 {
                    let text = read(&folder, &i.to_string());
                    assert_eq!(text, Some(format!("file {i}")), "{at}");
                }
                assert_eq!(read(&folder, "dir/deep").as_deref(), Some("deep"), "{at}");
                assert_eq!(where_is(&folder, b"deep").len(), 1, "{at}");
            }
            assert_eq!((deletions(&tower), deletions(&pi)), (0, 0), "{at}");
        }
    }
}
