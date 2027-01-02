//! A member that is restored from a backup counts its changes from there again. What the others
//! have of the time in between, and what it writes now, are both kept, whoever meets first.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use legion_sync::{IndexStore, RealFs, RedbIndexStore, SyncEngine};

use crate::histories::{back_up, restore};
use crate::safety_common::*;

const ALL: [&str; 3] = ["tower", "studio", "pi"];

type Real = SyncEngine<RealFs, RedbIndexStore>;

fn open(t: &Path, member: &str) -> Real {
    let db = t.join(format!("{member}.redb"));
    open_real(&t.join(member), &db, member, &ALL)
}

fn pull(to: &mut Real, from: &Real, at: i64) {
    let caller = to.meta().unwrap().local_member;
    let _ = to.pull_from_peer(&EnginePeer::new(from, &caller), ts(at));
}

fn save(t: &Path, engine: &mut Real, path: &str, text: &str, at: i64) {
    let root = t.join(engine.meta().unwrap().local_member);
    write_via_rename(&root.join(path), text.as_bytes());
    engine.scan(ts(at)).unwrap();
}

/// Everyone asks everyone, in the order given.
fn meet(engines: [&mut Real; 3], at: i64) {
    let [a, b, c] = engines;
    for at in at..at + 4 {
        pull(a, b, at);
        pull(a, c, at);
        pull(b, a, at);
        pull(b, c, at);
        pull(c, a, at);
        pull(c, b, at);
    }
}

/// The contents of all files but those of the engine.
fn live(t: &Path, member: &str) -> BTreeSet<String> {
    let files = all_bytes(&t.join(member)).into_iter();
    files
        .filter(|(path, _)| !path.starts_with(".legion-sync"))
        .map(|(_, bytes)| String::from_utf8(bytes).unwrap())
        .collect()
}

fn everyone_has(t: &Path, texts: &[&str]) {
    for member in ALL {
        let here = live(t, member);
        for text in texts {
            assert!(here.contains(*text), "{member} lost {text:?}: {here:?}");
        }
    }
}

/// Tower is backed up with a file, and changes it by `lost`. Studio has that from Tower, and Pi from
/// Studio. Tower is restored, changes it by `today`, and asks Pi, which cannot know of the restore.
fn asks_the_third_first(
    lost: impl Fn(&Path, &mut Real),
    today: impl Fn(&Path, &mut Real),
) -> Scratch {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    save(t, &mut tower, "x", "first", 0);
    meet([&mut tower, &mut studio, &mut pi], 1);
    drop(tower);
    back_up(t, "tower");
    let mut tower = open(t, "tower");
    save(t, &mut tower, "y", "y", 10);
    lost(t, &mut tower);
    pull(&mut studio, &tower, 30);
    pull(&mut pi, &studio, 31);
    drop(tower);
    restore(t, "tower");
    let mut tower = open(t, "tower");
    today(t, &mut tower);
    save(t, &mut tower, "z", "z", 90);
    meet([&mut pi, &mut tower, &mut studio], 91);
    drop((tower, studio, pi));
    root
}

#[test]
fn an_edit_after_the_restore_meets_the_lost_one_at_a_third_member() {
    let root = asks_the_third_first(
        |t, tower| save(t, tower, "x", "the lost week", 11),
        |t, tower| save(t, tower, "x", "today", 40),
    );
    everyone_has(root.path(), &["the lost week", "today", "y", "z"]);
}

#[test]
fn an_edit_after_the_restore_survives_a_lost_deletion() {
    let root = asks_the_third_first(
        |t, tower| {
            fs::remove_file(t.join("tower/x")).unwrap();
            tower.scan(ts(11)).unwrap();
        },
        |t, tower| save(t, tower, "x", "today", 40),
    );
    everyone_has(root.path(), &["today", "y", "z"]);
}

#[test]
fn a_lost_edit_survives_a_deletion_after_the_restore() {
    let root = asks_the_third_first(
        |t, tower| save(t, tower, "x", "the lost week", 11),
        |t, tower| {
            for at in 40..44 {
                save(t, tower, "other", &format!("other {at}"), at);
            }
            fs::remove_file(t.join("tower/x")).unwrap();
            tower.scan(ts(45)).unwrap();
        },
    );
    everyone_has(root.path(), &["the lost week", "y", "z"]);
}

/// A file that was saved often has a full ancestry. It still shows where the two parted.
#[test]
fn both_versions_of_a_file_that_was_saved_often_are_kept() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    for at in 0..30 {
        save(t, &mut tower, "x", &format!("save {at}"), at);
    }
    meet([&mut tower, &mut studio, &mut pi], 30);
    drop(tower);
    back_up(t, "tower");
    let mut tower = open(t, "tower");
    save(t, &mut tower, "x", "the lost week", 40);
    pull(&mut studio, &tower, 41);
    pull(&mut pi, &studio, 42);
    drop(tower);
    restore(t, "tower");
    let mut tower = open(t, "tower");
    for at in 50..60 {
        save(t, &mut tower, "x", &format!("today {at}"), at);
    }
    meet([&mut pi, &mut tower, &mut studio], 61);
    everyone_has(t, &["the lost week", "today 59"]);
}

/// A file that became a folder was replaced by someone who had seen it, or was not.
#[test]
fn a_folder_in_the_place_of_a_file_hides_only_what_its_maker_had_seen() {
    let to_folder = |t: &Path, tower: &mut Real| {
        fs::remove_file(t.join("tower/x")).unwrap();
        fs::create_dir(t.join("tower/x")).unwrap();
        save(t, tower, "x/inside", "inside", 40);
    };
    let root = asks_the_third_first(
        |t, tower| save(t, tower, "x", "the lost week", 11),
        |t, tower| {
            for at in 20..24 {
                save(t, tower, "other", &format!("other {at}"), at);
            }
            to_folder(t, tower);
        },
    );
    everyone_has(root.path(), &["the lost week", "inside"]);

    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    save(t, &mut tower, "x", "first", 0);
    meet([&mut tower, &mut studio, &mut pi], 1);
    to_folder(t, &mut tower);
    meet([&mut tower, &mut studio, &mut pi], 41);
    for member in ALL {
        let here = live(t, member);
        assert_eq!(here, BTreeSet::from(["inside".to_string()]), "{member}");
    }
}

/// A link has contents too: where it points.
#[test]
#[cfg(unix)]
fn a_link_that_was_changed_is_kept_as_well() {
    let point = |t: &Path, tower: &mut Real, to: &str, at: i64| {
        let _ = fs::remove_file(t.join("tower/x"));
        std::os::unix::fs::symlink(to, t.join("tower/x")).unwrap();
        tower.scan(ts(at)).unwrap();
    };
    let root = asks_the_third_first(
        |t, tower| point(t, tower, "the lost week", 11),
        |t, tower| {
            for at in 20..24 {
                save(t, tower, "other", &format!("other {at}"), at);
            }
            save(t, tower, "x", "today", 40);
        },
    );
    let t = root.path();
    everyone_has(t, &["today"]);
    for member in ALL {
        let links = fs::read_dir(t.join(member)).unwrap().flatten();
        let links: Vec<_> = links.filter_map(|f| fs::read_link(f.path()).ok()).collect();
        assert_eq!(links, [Path::new("the lost week")], "{member}");
    }
}

/// The ancestry of a file ends after 16 versions. Once all of them are from after the restore, they
/// do not show any more that the lost one was never seen here, and it is taken for a replaced one.
#[test]
#[ignore = "a limit: nothing that is sent tells this from a member that was away for 16 versions"]
fn limit_a_lost_edit_before_sixteen_new_ones() {
    let root = asks_the_third_first(
        |t, tower| save(t, tower, "x", "the lost week", 11),
        |t, tower| {
            for at in 40..60 {
                save(t, tower, "x", &format!("today {at}"), at);
            }
        },
    );
    everyone_has(root.path(), &["the lost week", "today 59"]);
}

/// A member that was away for long gets what was saved many times since, without a copy of its old
/// version.
#[test]
fn a_member_that_was_away_for_many_versions_gets_no_copies() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    for at in 0..5 {
        save(t, &mut tower, "x", &format!("save {at}"), at);
    }
    meet([&mut tower, &mut studio, &mut pi], 5);
    for at in 10..40 {
        save(t, &mut tower, "x", &format!("save {at}"), at);
        pull(&mut studio, &tower, at);
        pull(&mut tower, &studio, at);
    }
    meet([&mut pi, &mut studio, &mut tower], 50);
    for member in ALL {
        assert_eq!(
            live(t, member),
            BTreeSet::from(["save 39".to_string()]),
            "{member}"
        );
    }
}

/// Studio's changes came to Pi, and Pi knows that Studio was restored, but is away. Tower has the
/// lost versions and no way to know that they are. Studio sees its own later counts there.
#[test]
fn what_a_restored_member_writes_survives_while_the_one_who_knows_is_away() {
    for other_changes_first in [0, 20] {
        let root = scratch();
        let t = root.path();
        let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
        let save_all = |studio: &mut Real, text: &str, at: i64| {
            for i in 0..4 {
                write_via_rename(
                    &t.join(format!("studio/{i}")),
                    format!("{text} {i}").as_bytes(),
                );
            }
            studio.scan(ts(at)).unwrap();
        };
        save_all(&mut studio, "first", 0);
        meet([&mut tower, &mut studio, &mut pi], 1);
        drop(studio);
        back_up(t, "studio");
        let mut studio = open(t, "studio");
        for at in 10..13 {
            save_all(&mut studio, &format!("the lost week {at}"), at);
        }
        pull(&mut pi, &studio, 14);
        pull(&mut tower, &pi, 15);
        drop(studio);

        restore(t, "studio");
        let mut studio = open(t, "studio");
        for i in 0..other_changes_first {
            save(
                t,
                &mut studio,
                &format!("other {i}"),
                &format!("other {i}"),
                20,
            );
        }
        save_all(&mut studio, "today", 21);
        for at in 22..25 {
            pull(&mut tower, &studio, at);
            pull(&mut studio, &tower, at);
        }
        meet([&mut studio, &mut pi, &mut tower], 100);
        for i in 0..4 {
            let (lost, today) = (format!("the lost week 12 {i}"), format!("today {i}"));
            everyone_has(t, &[&lost, &today]);
        }
    }
}

/// Whoever pulls first has both versions at once, whichever of them counts more.
#[test]
fn one_pull_is_enough_to_have_both() {
    for (other_changes, tower_asks) in [(0, true), (0, false), (20, true), (20, false)] {
        let root = scratch();
        let t = root.path();
        let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
        save(t, &mut tower, "x", "first", 0);
        meet([&mut tower, &mut studio, &mut pi], 1);
        drop(tower);
        back_up(t, "tower");
        let mut tower = open(t, "tower");
        for at in 10..15 {
            save(t, &mut tower, "y", &format!("y {at}"), at);
        }
        save(t, &mut tower, "x", "the lost week", 15);
        pull(&mut studio, &tower, 16);
        pull(&mut pi, &studio, 17);
        drop(tower);
        restore(t, "tower");
        let mut tower = open(t, "tower");
        for at in 20..20 + other_changes {
            save(t, &mut tower, "z", &format!("z {at}"), at);
        }
        save(t, &mut tower, "x", "today", 50);
        let version = |engine: &Real| {
            let record = engine.store().get_record("x").unwrap().unwrap();
            (record.provenance, record.hash)
        };
        let before = [version(&tower), version(&pi)];
        let (asks, after) = if tower_asks {
            pull(&mut tower, &pi, 51);
            ("tower", version(&tower))
        } else {
            pull(&mut pi, &tower, 51);
            ("pi", version(&pi))
        };
        for (other, hash) in before {
            let differs = other != after.0 || hash == after.1;
            assert!(
                differs,
                "{other_changes}, {asks}: one version, two contents"
            );
        }
        let here = live(t, asks);
        for text in ["the lost week", "today"] {
            assert!(here.contains(text), "{other_changes}, {asks}: {here:?}");
        }
    }
}
