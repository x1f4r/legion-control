//! Real-disk safety regression tests: membership changes that reach members at
//! different times, on real directories.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;

use crate::safety_common::*;
use legion_sync::{IndexStore, SyncFs};

/// pi has not yet heard that nas joined; it pulls records nas touched from tower.
#[test]
fn m1_member_learned_late_never_receives_files() {
    let tmp = scratch();
    let t = tmp.path();
    let all = ["tower", "pi", "nas"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    let mut nas = open_real(&t.join("nas"), &t.join("nas.redb"), "nas", &all);
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &["tower", "pi"]);

    fs::create_dir_all(t.join("nas")).unwrap();
    fs::write(t.join("nas/photo.jpg"), b"nas photo").unwrap();
    nas.scan(ts(0)).unwrap();
    tower
        .pull_from_peer(&EnginePeer::new(&nas, "tower"), ts(1))
        .unwrap();
    assert!(t.join("tower/photo.jpg").exists());

    let r = pi
        .pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(2))
        .unwrap();
    println!("pi pull before learning nas: {r:?}");
    pi.add_member("nas").unwrap();
    let r = pi
        .pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(3))
        .unwrap();
    println!("pi pull after learning nas: {r:?}");
    let st = pi.status().unwrap();
    println!(
        "pi status problems: {:?}",
        (
            &st.state,
            st.members
                .iter()
                .map(|m| format!("{:?}", m))
                .collect::<Vec<_>>()
        )
    );
    drop(pi);
    let mut pi = open_real(
        &t.join("pi"),
        &t.join("pi.redb"),
        "pi",
        &["tower", "pi", "nas"],
    );
    let r = pi
        .pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(4))
        .unwrap();
    println!("pi pull after restart: {r:?}");
    let st = pi.status().unwrap();
    println!(
        "pi status problems after restart: {:?}",
        (
            &st.state,
            st.members
                .iter()
                .map(|m| format!("{:?}", m))
                .collect::<Vec<_>>()
        )
    );
    assert!(
        t.join("pi/photo.jpg").exists(),
        "pi never receives nas's file from tower"
    );
}

/// A deletion pi skipped (version names a member pi did not know yet) is acknowledged anyway,
/// tower forgets it, and a later member brings the file back to everyone.
#[test]
fn m2_skipped_deletion_acknowledged_then_resurrected() {
    let tmp = scratch();
    let t = tmp.path();
    let all = ["tower", "pi", "nas"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    let mut nas = open_real(&t.join("nas"), &t.join("nas.redb"), "nas", &all);
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &["tower", "pi"]);

    fs::create_dir_all(t.join("tower")).unwrap();
    fs::write(t.join("tower/report.txt"), b"report v1").unwrap();
    tower.scan(ts(0)).unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(1))
        .unwrap();
    nas.pull_from_peer(&EnginePeer::new(&tower, "nas"), ts(1))
        .unwrap();
    // nas edits; tower takes it; then tower deletes the file.
    fs::write(t.join("nas/report.txt"), b"report v2 by nas").unwrap();
    nas.scan(ts(10)).unwrap();
    tower
        .pull_from_peer(&EnginePeer::new(&nas, "tower"), ts(11))
        .unwrap();
    fs::remove_file(t.join("tower/report.txt")).unwrap();
    tower.scan(ts(20)).unwrap();
    let r = pi
        .pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(21))
        .unwrap();
    println!("pi pull of the deletion: {r:?}");
    nas.pull_from_peer(&EnginePeer::new(&tower, "nas"), ts(21))
        .unwrap();
    // Exchange acknowledgements.
    tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(22))
        .unwrap();
    tower
        .pull_from_peer(&EnginePeer::new(&nas, "tower"), ts(22))
        .unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(23))
        .unwrap();
    nas.pull_from_peer(&EnginePeer::new(&tower, "nas"), ts(23))
        .unwrap();
    let _r = tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(24))
        .unwrap();
    let _r2 = tower
        .pull_from_peer(&EnginePeer::new(&nas, "tower"), ts(24))
        .unwrap();
    let tomb = tower.store().get_record("report.txt").unwrap();
    println!("tower record for report.txt after acks: {tomb:?}");
    println!(
        "pi still has: {:?}",
        fs::read(t.join("pi/report.txt"))
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned())
    );

    // pi learns nas; later a new laptop joins everyone and first meets pi.
    pi.add_member("nas").unwrap();
    for e in [&mut tower, &mut nas] {
        e.add_member("laptop").unwrap();
    }
    pi.add_member("laptop").unwrap();
    let mut laptop = open_real(
        &t.join("laptop"),
        &t.join("laptop.redb"),
        "laptop",
        &["tower", "pi", "nas", "laptop"],
    );
    laptop
        .pull_from_peer(&EnginePeer::new(&pi, "laptop"), ts(30))
        .unwrap();
    tower
        .pull_from_peer(&EnginePeer::new(&laptop, "tower"), ts(31))
        .unwrap();
    nas.pull_from_peer(&EnginePeer::new(&tower, "nas"), ts(32))
        .unwrap();
    println!(
        "tower: {:?} nas: {:?} laptop: {:?}",
        fs::read(t.join("tower/report.txt"))
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned()),
        fs::read(t.join("nas/report.txt"))
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned()),
        fs::read(t.join("laptop/report.txt"))
            .ok()
            .map(|b| String::from_utf8_lossy(&b).into_owned()),
    );
    assert!(
        !t.join("tower/report.txt").exists(),
        "deleted report.txt came back on tower"
    );
}

/// Models copying a sync folder while Legion is stopped (caller must drop any open `SyncEngine`
/// on `src` first because Windows holds byte-range locks on open `.legion-sync/index.redb`).
fn copy_folder_while_stopped(src: &std::path::Path, dst: &std::path::Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let ty = entry.file_type().unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_folder_while_stopped(&from, &to);
        } else if ty.is_file() {
            let meta = fs::metadata(&from).unwrap();
            fs::copy(&from, &to).unwrap();
            if let Ok(mtime) = meta.modified()
                && let Ok(file) = fs::OpenOptions::new().write(true).open(&to)
            {
                let _ = file.set_modified(mtime);
            }
        }
    }
}

/// pi is restored from a backup (folder and index together), makes a few changes, and tower
/// pulls from pi before pi pulls from tower.
#[test]
fn m3_restored_backup_few_changes_silently_lost() {
    let tmp = scratch();
    let t = tmp.path();
    let all = ["tower", "pi"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    fs::create_dir_all(t.join("pi")).unwrap();
    for i in 0..30 {
        fs::write(t.join(format!("pi/f{i}.txt")), format!("base {i}")).unwrap();
    }
    pi.scan(ts(0)).unwrap();
    tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(1))
        .unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(1))
        .unwrap();
    // Backup of pi (folder + index) taken now.
    drop(pi);
    fs::create_dir_all(t.join("backup")).unwrap();
    copy_folder_while_stopped(&t.join("pi"), &t.join("backup/pi"));
    fs::copy(t.join("pi.redb"), t.join("backup/pi.redb")).unwrap();
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    // pi keeps working; tower sees those changes.
    for i in 0..10 {
        fs::write(t.join(format!("pi/f{i}.txt")), format!("after backup {i}")).unwrap();
    }
    pi.scan(ts(10)).unwrap();
    tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(11))
        .unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(11))
        .unwrap();
    // Disk dies; the person restores pi from the backup.
    drop(pi);
    fs::remove_dir_all(t.join("pi")).unwrap();
    copy_folder_while_stopped(&t.join("backup/pi"), &t.join("pi"));
    fs::copy(t.join("backup/pi.redb"), t.join("pi.redb")).unwrap();
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    // The person writes 15 new documents before the machines meet.
    for i in 0..15 {
        fs::write(
            t.join(format!("pi/new{i}.txt")),
            format!("new after restore {i}"),
        )
        .unwrap();
    }
    pi.scan(ts(20)).unwrap();
    let r1 = tower.pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(21));
    println!("tower pull: {r1:?}");
    let r2 = pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(22));
    println!(
        "pi pull: {r2:?} incarnation now {:x}",
        pi.meta().unwrap().incarnation
    );
    for k in 0..3 {
        let _ = tower.pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(30 + k));
        let _ = pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(30 + k));
    }
    let missing: Vec<_> = (0..15)
        .filter(|i| !t.join(format!("tower/new{i}.txt")).exists())
        .collect();
    println!("new files missing on tower: {missing:?}");
    println!("tower status: {:?}", tower.status().unwrap().state);
    println!("pi status: {:?}", pi.status().unwrap().state);
    assert!(missing.is_empty(), "pi's new documents never reach tower");
}

/// Two machines. The laptop is off; tower deletes a file, then tower's Legion is reinstalled
/// (index lost, folder kept). The laptop comes back with its old copy.
#[test]
fn m4_reinstall_while_other_member_off_resurrects() {
    let tmp = scratch();
    let t = tmp.path();
    let all = ["tower", "laptop"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    let mut laptop = open_real(&t.join("laptop"), &t.join("laptop.redb"), "laptop", &all);
    fs::create_dir_all(t.join("tower")).unwrap();
    fs::write(
        t.join("tower/old-tax-return.pdf"),
        b"private, deleted on purpose",
    )
    .unwrap();
    fs::write(t.join("tower/keep.txt"), b"keep").unwrap();
    tower.scan(ts(0)).unwrap();
    laptop
        .pull_from_peer(&EnginePeer::new(&tower, "laptop"), ts(1))
        .unwrap();
    tower
        .pull_from_peer(&EnginePeer::new(&laptop, "tower"), ts(1))
        .unwrap();
    // Laptop goes off for weeks. Tower deletes the file.
    fs::remove_file(t.join("tower/old-tax-return.pdf")).unwrap();
    tower.scan(ts(10)).unwrap();
    let inc_before = tower.meta().unwrap().incarnation;
    // Tower is reinstalled: its folder (including its sync store) is kept, while its machine-local
    // instance token is wiped. Decision 2 rotates incarnation while keeping all deletion history.
    drop(tower);
    let _ = fs::remove_dir_all(token_store_dir(&t.join("tower"), "tower"));
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    assert!(!tower.is_index_damaged());
    assert_ne!(
        tower.meta().unwrap().incarnation,
        inc_before,
        "reinstall with lost token must rotate incarnation while keeping history"
    );
    // Laptop returns.
    for k in 0..3 {
        let _ = tower.pull_from_peer(&EnginePeer::new(&laptop, "tower"), ts(30 + k));
        let _ = laptop.pull_from_peer(&EnginePeer::new(&tower, "laptop"), ts(30 + k));
    }
    println!(
        "tower has it: {} laptop has it: {}",
        t.join("tower/old-tax-return.pdf").exists(),
        t.join("laptop/old-tax-return.pdf").exists()
    );
    assert!(
        !t.join("tower/old-tax-return.pdf").exists(),
        "deleted file came back on tower"
    );
    assert!(
        !t.join("laptop/old-tax-return.pdf").exists(),
        "deleted file was not deleted on laptop"
    );
}

/// After the restore, the person edits files that had also changed after the backup.
#[test]
fn m5_restored_backup_new_edits_replaced_by_old() {
    let tmp = scratch();
    let t = tmp.path();
    let all = ["tower", "pi"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    fs::create_dir_all(t.join("pi")).unwrap();
    for i in 0..10 {
        fs::write(t.join(format!("pi/f{i}.txt")), format!("base {i}")).unwrap();
    }
    pi.scan(ts(0)).unwrap();
    tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(1))
        .unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(1))
        .unwrap();
    drop(pi);
    fs::create_dir_all(t.join("backup")).unwrap();
    copy_folder_while_stopped(&t.join("pi"), &t.join("backup/pi"));
    fs::copy(t.join("pi.redb"), t.join("backup/pi.redb")).unwrap();
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    for round in 0..3 {
        for i in 0..5 {
            fs::write(
                t.join(format!("pi/f{i}.txt")),
                format!("after backup {i} r{round}"),
            )
            .unwrap();
        }
        pi.scan(ts(10 + round)).unwrap();
    }
    tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(14))
        .unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(14))
        .unwrap();
    drop(pi);
    fs::remove_dir_all(t.join("pi")).unwrap();
    copy_folder_while_stopped(&t.join("backup/pi"), &t.join("pi"));
    fs::copy(t.join("backup/pi.redb"), t.join("pi.redb")).unwrap();
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    for i in 0..5 {
        fs::write(t.join(format!("pi/f{i}.txt")), format!("TODAY's work {i}")).unwrap();
    }
    pi.scan(ts(20)).unwrap();
    for k in 0..3 {
        let a = tower.pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(30 + k));
        let b = pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(30 + k));
        println!(
            "round {k}: tower {:?} / pi {:?}",
            a.map(|r| (r.applied, r.kept)),
            b.map(|r| (r.applied, r.kept))
        );
    }
    for i in 0..5 {
        let want = format!("TODAY's work {i}");
        let live_pi = fs::read_dir(t.join("pi"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().unwrap().is_file())
            .any(|e| fs::read(e.path()).unwrap() == want.as_bytes());
        let live_tower = fs::read_dir(t.join("tower"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().unwrap().is_file())
            .any(|e| fs::read(e.path()).unwrap() == want.as_bytes());
        println!(
            "f{i}: today's work live on pi {live_pi}, on tower {live_tower}, anywhere {:?}; pi f{i} now {:?}",
            where_is(&t.join("pi"), want.as_bytes()),
            String::from_utf8_lossy(&fs::read(t.join(format!("pi/f{i}.txt"))).unwrap())
        );
        assert!(live_pi, "TODAY's work {i} must stay live on pi");
        assert!(live_tower, "TODAY's work {i} must reach tower as live");
    }
}

/// After the restore, the person edits files that had also changed after the backup.
#[test]
fn m6_restored_backup_more_changes_than_gap() {
    let tmp = scratch();
    let t = tmp.path();
    let all = ["tower", "pi"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    fs::create_dir_all(t.join("pi")).unwrap();
    for i in 0..10 {
        fs::write(t.join(format!("pi/f{i}.txt")), format!("base {i}")).unwrap();
    }
    pi.scan(ts(0)).unwrap();
    tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(1))
        .unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(1))
        .unwrap();
    drop(pi);
    fs::create_dir_all(t.join("backup")).unwrap();
    copy_folder_while_stopped(&t.join("pi"), &t.join("backup/pi"));
    fs::copy(t.join("pi.redb"), t.join("backup/pi.redb")).unwrap();
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    for round in 0..3 {
        for i in 0..5 {
            fs::write(
                t.join(format!("pi/f{i}.txt")),
                format!("after backup {i} r{round}"),
            )
            .unwrap();
        }
        pi.scan(ts(10 + round)).unwrap();
    }
    tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(14))
        .unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(14))
        .unwrap();
    drop(pi);
    fs::remove_dir_all(t.join("pi")).unwrap();
    copy_folder_while_stopped(&t.join("backup/pi"), &t.join("pi"));
    fs::copy(t.join("backup/pi.redb"), t.join("pi.redb")).unwrap();
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    for i in 0..20 {
        fs::write(t.join(format!("pi/extra{i}.txt")), format!("extra {i}")).unwrap();
    }
    pi.scan(ts(19)).unwrap();
    for i in 0..5 {
        fs::write(t.join(format!("pi/f{i}.txt")), format!("TODAY's work {i}")).unwrap();
    }
    pi.scan(ts(20)).unwrap();
    for k in 0..3 {
        let a = tower.pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(30 + k));
        let b = pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(30 + k));
        println!(
            "round {k}: tower {:?} / pi {:?}",
            a.map(|r| (r.applied, r.kept)),
            b.map(|r| (r.applied, r.kept))
        );
    }
    for i in 0..5 {
        let want = format!("TODAY's work {i}");
        let live_pi = fs::read_dir(t.join("pi"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().unwrap().is_file())
            .any(|e| fs::read(e.path()).unwrap() == want.as_bytes());
        let live_tower = fs::read_dir(t.join("tower"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().unwrap().is_file())
            .any(|e| fs::read(e.path()).unwrap() == want.as_bytes());
        println!(
            "f{i}: today's work live on pi {live_pi}, on tower {live_tower}, anywhere {:?}; pi f{i} now {:?}",
            where_is(&t.join("pi"), want.as_bytes()),
            String::from_utf8_lossy(&fs::read(t.join(format!("pi/f{i}.txt"))).unwrap())
        );
        assert!(live_pi, "TODAY's work {i} must stay live on pi");
        assert!(live_tower, "TODAY's work {i} must reach tower as live");
    }
}

/// After the restore, the person edits files that had also changed after the backup.
#[test]
fn m7_restored_backup_edit_first_then_more() {
    let tmp = scratch();
    let t = tmp.path();
    let all = ["tower", "pi"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &all);
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    fs::create_dir_all(t.join("pi")).unwrap();
    for i in 0..10 {
        fs::write(t.join(format!("pi/f{i}.txt")), format!("base {i}")).unwrap();
    }
    pi.scan(ts(0)).unwrap();
    tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(1))
        .unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(1))
        .unwrap();
    drop(pi);
    fs::create_dir_all(t.join("backup")).unwrap();
    copy_folder_while_stopped(&t.join("pi"), &t.join("backup/pi"));
    fs::copy(t.join("pi.redb"), t.join("backup/pi.redb")).unwrap();
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    for round in 0..3 {
        for i in 0..5 {
            fs::write(
                t.join(format!("pi/f{i}.txt")),
                format!("after backup {i} r{round}"),
            )
            .unwrap();
        }
        pi.scan(ts(10 + round)).unwrap();
    }
    tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(14))
        .unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(14))
        .unwrap();
    drop(pi);
    fs::remove_dir_all(t.join("pi")).unwrap();
    copy_folder_while_stopped(&t.join("backup/pi"), &t.join("pi"));
    fs::copy(t.join("backup/pi.redb"), t.join("pi.redb")).unwrap();
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &all);
    for i in 0..5 {
        fs::write(t.join(format!("pi/f{i}.txt")), format!("TODAY's work {i}")).unwrap();
    }
    pi.scan(ts(19)).unwrap();
    for i in 0..20 {
        fs::write(t.join(format!("pi/extra{i}.txt")), format!("extra {i}")).unwrap();
    }
    pi.scan(ts(20)).unwrap();
    for k in 0..3 {
        let a = tower.pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(30 + k));
        let b = pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(30 + k));
        println!(
            "round {k}: tower {:?} / pi {:?}",
            a.map(|r| (r.applied, r.kept)),
            b.map(|r| (r.applied, r.kept))
        );
    }
    for i in 0..5 {
        let want = format!("TODAY's work {i}");
        let live_pi = fs::read_dir(t.join("pi"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().unwrap().is_file())
            .any(|e| fs::read(e.path()).unwrap() == want.as_bytes());
        let live_tower = fs::read_dir(t.join("tower"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_type().unwrap().is_file())
            .any(|e| fs::read(e.path()).unwrap() == want.as_bytes());
        println!(
            "f{i}: today's work live on pi {live_pi}, on tower {live_tower}, anywhere {:?}; pi f{i} now {:?}",
            where_is(&t.join("pi"), want.as_bytes()),
            String::from_utf8_lossy(&fs::read(t.join(format!("pi/f{i}.txt"))).unwrap())
        );
        assert!(live_pi, "TODAY's work {i} must stay live on pi");
        assert!(live_tower, "TODAY's work {i} must reach tower as live");
    }
}

/// The last pull before the restore skipped a file that was being saved, and so confirmed only what
/// came before it. It took later changes all the same, and pi learns from them that it is older.
#[test]
fn a_skipped_file_does_not_hide_that_a_member_was_restored() {
    for skipped in 0..5 {
        let tmp = scratch();
        let t = tmp.path();
        let all = ["tower", "pi"];
        let open = |member: &str| {
            open_real(
                &t.join(member),
                &t.join(format!("{member}.redb")),
                member,
                &all,
            )
        };
        let write_all = |text: &str| {
            for i in 0..5 {
                fs::write(t.join(format!("pi/f{i}")), format!("{text} {i}")).unwrap();
            }
        };
        let (mut tower, mut pi) = (open("tower"), open("pi"));
        write_all("base");
        pi.scan(ts(0)).unwrap();
        tower
            .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(1))
            .unwrap();
        pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(1))
            .unwrap();
        drop(pi);
        copy_folder_while_stopped(&t.join("pi"), &t.join("backup"));
        fs::copy(t.join("pi.redb"), t.join("backup.redb")).unwrap();

        let mut pi = open("pi");
        write_all("after the backup");
        pi.scan(ts(10)).unwrap();
        write_all("and once more");
        pi.scan(ts(11)).unwrap();
        fs::write(t.join(format!("pi/f{skipped}")), "in the middle of a save").unwrap();
        let pulled = tower
            .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(12))
            .unwrap();
        assert_eq!((pulled.applied, pulled.deferred), (4, 1));
        drop(pi);

        fs::remove_dir_all(t.join("pi")).unwrap();
        copy_folder_while_stopped(&t.join("backup"), &t.join("pi"));
        fs::copy(t.join("backup.redb"), t.join("pi.redb")).unwrap();
        let mut pi = open("pi");
        write_all("today's work");
        pi.scan(ts(20)).unwrap();
        // More than there was before the restore, so the numbers alone do not show it.
        for i in 0..10 {
            fs::write(t.join(format!("pi/extra{i}")), format!("extra {i}")).unwrap();
        }
        pi.scan(ts(21)).unwrap();
        for at in 30..33 {
            let _ = tower.pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(at));
            let _ = pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(at));
        }
        for member in ["tower", "pi"] {
            let files = all_bytes(&t.join(member)).into_iter();
            let live: Vec<_> = files
                .filter(|(path, _)| !path.starts_with(".legion-sync"))
                .collect();
            for i in 0..5 {
                let want = format!("today's work {i}").into_bytes();
                assert!(
                    live.iter().any(|(_, bytes)| *bytes == want),
                    "skipped f{skipped}, today's f{i} is not at {member}: {}",
                    dump(&t.join(member))
                );
            }
        }
    }
}

/// A newly joining member stopping mid-page (due to a deferral or page limit) on a peer that
/// already ran tombstone/fingerprint pruning must still receive valid chained fingerprints and
/// never trip false duplicate-member detection or self-rotation.
#[test]
fn m8_joining_member_mid_page_deferral_after_pruning_preserves_fingerprints() {
    let tmp = scratch();
    let t = tmp.path();
    let two = ["tower", "pi"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &two);
    let mut pi = open_real(&t.join("pi"), &t.join("pi.redb"), "pi", &two);

    fs::create_dir_all(t.join("tower")).unwrap();
    for i in 0..5 {
        fs::write(t.join(format!("tower/f{i}.txt")), format!("v1-{i}")).unwrap();
    }
    tower.scan(ts(0)).unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(1))
        .unwrap();
    // Tower learns pi's direct ack and runs GC/pruning.
    tower
        .pull_from_peer(&EnginePeer::new(&pi, "tower"), ts(2))
        .unwrap();

    // Unscanned edit on tower's last file causes a deferral when laptop pulls.
    fs::write(t.join("tower/f4.txt"), "unscanned-newer-bytes").unwrap();

    // Laptop joins the existing two-member folder.
    let three = ["tower", "pi", "laptop"];
    tower.add_member("laptop").unwrap();
    pi.add_member("laptop").unwrap();
    let mut laptop = open_real(&t.join("laptop"), &t.join("laptop.redb"), "laptop", &three);

    let rep1 = laptop
        .pull_from_peer(&EnginePeer::new(&tower, "laptop"), ts(10))
        .unwrap();
    assert!(rep1.deferred >= 1, "unscanned f4.txt must defer on page 1");

    // Tower pulling from laptop while laptop is mid-page must NOT falsely rotate tower, and
    // laptop pulling from tower again must NOT falsely flag tower as a duplicate member!
    let tower_inc_before = tower.meta().unwrap().incarnation;
    tower
        .pull_from_peer(&EnginePeer::new(&laptop, "tower"), ts(11))
        .unwrap();
    assert_eq!(
        tower.meta().unwrap().incarnation,
        tower_inc_before,
        "tower must not falsely self-rotate when laptop stopped mid-page"
    );

    tower.scan(ts(12)).unwrap();
    laptop
        .pull_from_peer(&EnginePeer::new(&tower, "laptop"), ts(13))
        .unwrap();
    assert_eq!(
        fs::read_to_string(t.join("laptop/f4.txt")).unwrap(),
        "unscanned-newer-bytes"
    );
}

fn interrupted_replacement(
    t: &std::path::Path,
) -> legion_sync::SyncEngine<HookFs, legion_sync::RedbIndexStore> {
    let members = ["tower", "pi"];
    let mut tower = open_real(&t.join("tower"), &t.join("tower.redb"), "tower", &members);
    let mut pi = open_hook(&t.join("pi"), &t.join("pi.redb"), "pi", &members);
    fs::write(t.join("tower/doc"), b"original").unwrap();
    tower.scan(ts(0)).unwrap();
    pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(1))
        .unwrap();
    fs::write(t.join("tower/doc"), b"remote replacement").unwrap();
    tower.scan(ts(10)).unwrap();

    // Force the claim-then-rename path on every platform. Both versions are now
    // in temporary files and only the pending operation knows which is which.
    pi.fs_mut().no_exchange = true;
    pi.fs_mut().no_replace_backup = true;
    pi.fs()
        .add("move_live_to_tmp_no_replace", When::After, 1, || Act::Crash);
    assert!(
        pi.pull_from_peer(&EnginePeer::new(&tower, "pi"), ts(11))
            .unwrap_err()
            .is_crash()
    );
    assert!(pi.fs().all_fired());
    assert!(pi.store().load_pending_op().unwrap().is_some());
    assert!(!t.join("pi/doc").exists());
    pi.fs().clear();
    pi
}

#[test]
fn rotation_recovers_interrupted_replacement_before_resequencing() {
    for (lost_token, reopen) in [(true, true), (false, true), (false, false)] {
        let tmp = scratch();
        let t = tmp.path();
        let root = t.join("pi");
        let mut pi = interrupted_replacement(t);
        let mut marker = pi.fs().read_marker().unwrap().unwrap();
        let old_inc = marker.incarnation;
        if lost_token {
            fs::remove_dir_all(token_store_dir(&root, "pi")).unwrap();
        } else {
            marker.incarnation = if old_inc == 1 { 2 } else { 1 };
            pi.fs().write_marker(&marker).unwrap();
        }
        if reopen {
            drop(pi);
            pi = open_hook(&root, &t.join("pi.redb"), "pi", &["tower", "pi"]);
        } else {
            pi.retry_held_back_local(ts(20)).unwrap();
        }

        let meta = pi.meta().unwrap();
        assert_ne!(meta.incarnation, old_inc);
        assert_ne!(meta.incarnation, marker.incarnation);
        assert!(pi.store().load_pending_op().unwrap().is_none());
        assert_eq!(fs::read(root.join("doc")).unwrap(), b"remote replacement");
        let bin = pi.list_bin().unwrap();
        assert_eq!(bin.len(), 1);
        assert_eq!(
            fs::read(root.join(".legion-sync/bin").join(&bin[0].storage_name)).unwrap(),
            b"original"
        );
        assert!(pi.fs().list_tmp().unwrap().is_empty());
        let doc = pi.store().get_record("doc").unwrap().unwrap();
        assert_eq!(doc.hash, Some(pi.fs().hash_live("doc").unwrap().0));
        assert_eq!((doc.seq, meta.local_seq), (1, 1));
        assert_eq!(
            meta.head_fingerprint,
            Some(legion_sync::chain_fingerprint(
                None,
                1,
                doc.head_fingerprint()
            ))
        );
        assert_eq!(
            pi.store().get_seq_fingerprint(1).unwrap(),
            meta.head_fingerprint
        );
        assert_eq!(pi.store().get_seq_fingerprint(2).unwrap(), None);
    }
}

#[test]
fn rotation_stops_if_recovery_cannot_inspect_the_claim() {
    let tmp = scratch();
    let mut pi = interrupted_replacement(tmp.path());
    let pending = pi.store().load_pending_op().unwrap();
    let old = pi.meta().unwrap();
    let mut marker = pi.fs().read_marker().unwrap().unwrap();
    marker.incarnation = if old.incarnation == 1 { 2 } else { 1 };
    pi.fs().write_marker(&marker).unwrap();
    pi.fs().add("stat_live", When::Before, 1, || {
        Act::Err(legion_sync::FsErrorKind::PermissionDenied)
    });
    assert!(pi.retry_held_back_local(ts(20)).is_err());
    assert!(pi.fs().all_fired());
    assert_eq!(pi.meta().unwrap(), old);
    assert_eq!(pi.fs().read_marker().unwrap(), Some(marker));
    assert_eq!(pi.store().load_pending_op().unwrap(), pending);
}

#[test]
fn rotation_never_replays_a_claim_on_an_unidentified_folder() {
    let tmp = scratch();
    let t = tmp.path();
    let root = t.join("pi");
    let mut pi = interrupted_replacement(t);
    let pending = pi.store().load_pending_op().unwrap();
    let original = pi.fs().read_marker().unwrap().unwrap();
    let mut wrong = original.clone();
    wrong.member_id = "tower".to_string();
    pi.fs().write_marker(&wrong).unwrap();
    assert!(matches!(
        pi.recover(),
        Err(legion_sync::SyncError::FolderUnavailable { .. })
    ));
    assert_eq!(pi.store().load_pending_op().unwrap(), pending);
    drop(pi);
    fs::remove_dir_all(token_store_dir(&root, "pi")).unwrap();
    fs::write(root.join("unrelated"), b"other folder").unwrap();
    for marker in [Some(wrong), None] {
        if marker.is_none() {
            fs::remove_file(root.join(legion_sync::SYNC_MARKER_FILE)).unwrap();
        }
        let mut pi = open_hook(&root, &t.join("pi.redb"), "pi", &["tower", "pi"]);
        assert!(matches!(
            pi.scan(ts(20)),
            Err(legion_sync::SyncError::FolderUnavailable { .. })
        ));
        assert_eq!(pi.store().load_pending_op().unwrap(), pending);
        assert_eq!(pi.fs().read_marker().unwrap(), marker);
        assert!(!root.join("doc").exists());
        if marker.is_none() {
            // The drive returns without a restart. The lost token still requires rotation.
            pi.fs().write_marker(&original).unwrap();
            assert!(pi.recover().unwrap().recovered_pending_op);
            assert_ne!(pi.meta().unwrap().incarnation, original.incarnation);
            assert_eq!(fs::read(root.join("doc")).unwrap(), b"remote replacement");
        }
    }
}
