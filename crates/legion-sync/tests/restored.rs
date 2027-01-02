//! A member that is restored from a backup counts its changes from there again. What the others
//! have of the time in between, and what it writes now, are both kept, whoever meets first.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use legion_sync::apply::StoreIndexView;
use legion_sync::{
    Edit, FolderMeta, FsCapabilities, IgnoreMatcher, IndexRecord, IndexStore, MemoryIndexStore,
    RealFs, ReconcileDecision, RecordProvenance, RedbIndexStore, StoreBatch, SyncEngine,
    VersionKey, VersionVector, reconcile_record,
};
use legion_xfer::EntryKind;
use legion_xfer::hash::hash_bytes;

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

/// However often it is saved after the restore, or was saved before the loss.
#[test]
fn many_saves_hide_neither_of_the_two() {
    for (lost_saves, saves) in [(1, 20), (20, 1), (20, 20)] {
        for other_changes in [0, 40] {
            let root = asks_the_third_first(
                |t, tower| {
                    for n in 1..lost_saves {
                        save(t, tower, "x", &format!("lost {n}"), 11);
                    }
                    save(t, tower, "x", "the lost week", 11);
                },
                |t, tower| {
                    for n in 1..saves {
                        save(t, tower, "x", &format!("new {n}"), 40);
                    }
                    save(t, tower, "x", "today", 40);
                    for n in 0..other_changes {
                        save(t, tower, "other", &format!("other {n}"), 41);
                    }
                },
            );
            everyone_has(root.path(), &["the lost week", "today"]);
        }
    }
}

/// Going back to what was there before is a change like any other.
#[test]
fn going_back_to_an_earlier_content_after_the_restore_is_kept() {
    for lost_deletion in [false, true] {
        let root = scratch();
        let t = root.path();
        let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
        save(t, &mut tower, "x", "A", 0);
        save(t, &mut tower, "x", "B", 1);
        meet([&mut tower, &mut studio, &mut pi], 2);
        drop(tower);
        back_up(t, "tower");
        let mut tower = open(t, "tower");
        save(t, &mut tower, "y", "y", 10);
        if lost_deletion {
            fs::remove_file(t.join("tower/x")).unwrap();
            tower.scan(ts(11)).unwrap();
        } else {
            save(t, &mut tower, "x", "C", 11);
        }
        pull(&mut studio, &tower, 12);
        pull(&mut pi, &studio, 13);
        drop(tower);
        restore(t, "tower");
        let mut tower = open(t, "tower");
        save(t, &mut tower, "x", "A", 20);
        save(t, &mut tower, "z", "z", 21);
        pull(&mut tower, &pi, 22);
        meet([&mut pi, &mut tower, &mut studio], 23);
        everyone_has(t, if lost_deletion { &["A"] } else { &["A", "C"] });
    }
}

/// Without an index there is no change in common, so the content has to say that Pi saw the other
/// version, however that came about.
#[test]
fn an_edit_after_a_rebuild_replaces_what_it_was_made_of() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    save(t, &mut tower, "x", "first", 0);
    save(t, &mut tower, "x", "second", 1);
    meet([&mut tower, &mut studio, &mut pi], 2);
    pi.rebuild_from_disk(ts(10)).unwrap();
    save(t, &mut pi, "x", "third", 11);
    meet([&mut tower, &mut pi, &mut studio], 12);
    for member in ALL {
        assert_eq!(live(t, member), BTreeSet::from(["third".to_string()]));
    }
}

/// The same if the backup does not know yet that Studio has the file, so that the two versions have
/// not one counter in common.
#[test]
fn going_back_to_the_content_of_the_backup_is_kept() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    save(t, &mut tower, "x", "A", 0);
    pull(&mut studio, &tower, 1);
    drop(tower);
    back_up(t, "tower");
    let mut tower = open(t, "tower");
    save(t, &mut tower, "y", "y", 2);
    save(t, &mut studio, "x", "B", 3);
    meet([&mut tower, &mut studio, &mut pi], 4);
    drop(tower);
    restore(t, "tower");
    let mut tower = open(t, "tower");
    save(t, &mut tower, "x", "C", 20);
    save(t, &mut tower, "x", "A", 21);
    meet([&mut tower, &mut studio, &mut pi], 22);
    everyone_has(t, &["A", "B", "y"]);
}

/// The backup does not know yet that Studio has Tower's files, so Tower writes them into its new
/// count. What was made of them in the meantime replaces them all the same.
#[test]
fn what_others_made_of_the_files_in_the_backup_comes_without_copies() {
    for begun_by_studio in [false, true] {
        for asks_first in [false, true] {
            let root = scratch();
            let t = root.path();
            let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
            if begun_by_studio {
                save(t, &mut studio, "x", "begun", 0);
                save(t, &mut studio, "gone", "begun, too", 0);
                meet([&mut tower, &mut studio, &mut pi], 1);
            }
            save(t, &mut tower, "x", "first", 10);
            save(t, &mut tower, "gone", "unwanted", 10);
            pull(&mut studio, &tower, 11);
            drop(tower);
            back_up(t, "tower");
            let mut tower = open(t, "tower");
            save(t, &mut tower, "y", "y", 12);
            save(t, &mut studio, "x", "second", 20);
            fs::remove_file(t.join("studio/gone")).unwrap();
            studio.scan(ts(21)).unwrap();
            meet([&mut tower, &mut studio, &mut pi], 22);
            drop(tower);
            restore(t, "tower");
            let mut tower = open(t, "tower");
            if asks_first {
                meet([&mut tower, &mut studio, &mut pi], 30);
            } else {
                meet([&mut studio, &mut pi, &mut tower], 30);
            }
            for member in ALL {
                let texts = ["second", "y"].map(String::from);
                assert_eq!(live(t, member), BTreeSet::from(texts), "{member}");
            }
        }
    }
}

/// Tower and Pi write the same, apart from each other. Studio saw only that Tower did.
#[test]
fn an_edit_replaces_nothing_that_another_member_wrote_as_well() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    save(t, &mut tower, "x", "the same", 0);
    save(t, &mut pi, "x", "the same", 1);
    pull(&mut studio, &tower, 2);
    save(t, &mut studio, "x", "more", 3);
    pull(&mut tower, &pi, 4);
    pull(&mut tower, &studio, 5);
    meet([&mut tower, &mut studio, &mut pi], 6);
    everyone_has(t, &["the same", "more"]);
}

/// Saves `x` and opens the index again each time, as a computer does that is started every day.
fn save_day_after_day(t: &Path, engine: &mut Real, text: &str, days: i64, at: i64) {
    let member = engine.meta().unwrap().local_member;
    for day in 1..=days {
        let text = match day {
            _ if day == days => text.to_string(),
            _ => format!("{text}, day {day}"),
        };
        save(t, engine, "x", &text, at);
        // The old one has to let go of the index first.
        let elsewhere = t.join("elsewhere");
        let nothing = open_real(&elsewhere, &t.join("elsewhere.redb"), "tower", &ALL);
        drop(std::mem::replace(engine, nothing));
        *engine = open(t, &member);
    }
}

/// The list of changes ends after 16 sessions. What counts later in our own name was lost here.
#[test]
fn a_lost_edit_of_more_days_than_a_version_remembers_replaces_nothing() {
    // With few other changes since, Tower counts less than it did, and learns so from Pi only after
    // Pi took note of its edit. From then on it counts under a new key, which the lost one lacks.
    for others in [39, 0] {
        let root = asks_the_third_first(
            |t, tower| save_day_after_day(t, tower, "the lost month", 20, 11),
            |t, tower| {
                save(t, tower, "x", "today", 40);
                for at in 41..41 + others {
                    save(t, tower, "other", &format!("other {at}"), at);
                }
            },
        );
        everyone_has(root.path(), &["the lost month", "today"]);
    }
}

/// A member that lost its token before counts under a new key, and the files that it saved earlier
/// have older ones. When others saved them for many days, they still replace what is here.
#[test]
fn a_member_that_counted_anew_before_gets_no_copies() {
    for saves_between in [false, true] {
        let root = scratch();
        let t = root.path();
        let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
        for (times, at) in [(1, 0), (2, 10), (3, 20)] {
            if times == 1 || saves_between {
                save(t, &mut tower, "x", &format!("save {times}"), at);
            }
            meet([&mut tower, &mut studio, &mut pi], at + 1);
            let before = tower.meta().unwrap().incarnation;
            drop(tower);
            fs::remove_dir_all(token_store_dir(&t.join("tower"), "tower")).unwrap();
            tower = open(t, "tower");
            assert_ne!(tower.meta().unwrap().incarnation, before);
        }
        meet([&mut tower, &mut studio, &mut pi], 30);
        save_day_after_day(t, &mut studio, "the last", 20, 40);
        meet([&mut pi, &mut tower, &mut studio], 50);
        for member in ALL {
            let only = BTreeSet::from(["the last".to_string()]);
            assert_eq!(live(t, member), only, "{saves_between} {member}");
        }
    }
}

/// Studio runs all the time and Tower starts every day, and both save the same file, while Pi is
/// away with a version of Tower's. After that only the restore tells whether it was replaced: the
/// changes that the new version names are the same.
#[test]
fn only_a_restore_makes_a_version_from_long_ago_a_lost_one() {
    for restored in [false, true] {
        for (days, studio_saves) in [(15, false), (20, false), (20, true)] {
            let root = scratch();
            let t = root.path();
            let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
            save(t, &mut studio, "x", "begun", 0);
            meet([&mut tower, &mut studio, &mut pi], 1);
            drop(tower);
            back_up(t, "tower");
            let mut tower = open(t, "tower");
            save(t, &mut tower, "x", "long ago", 11);
            pull(&mut pi, &tower, 12);
            if restored {
                drop(tower);
                restore(t, "tower");
                tower = open(t, "tower");
            } else {
                pull(&mut studio, &tower, 12);
            }
            for day in 1..=days {
                let at = 20 + 2 * day;
                save_day_after_day(t, &mut tower, &format!("day {day}"), 1, at);
                pull(&mut studio, &tower, at);
                if studio_saves {
                    save(t, &mut studio, "x", &format!("evening {day}"), at + 1);
                    pull(&mut tower, &studio, at + 1);
                }
            }
            meet([&mut tower, &mut studio, &mut pi], 100);
            for member in ALL {
                let here = live(t, member);
                let what = format!("{restored} {days} {studio_saves} {member}: {here:?}");
                assert_eq!(here.contains("long ago"), restored, "{what}");
                assert_eq!(here.len(), 1 + usize::from(restored), "{what}");
            }
        }
    }
}

/// Once all 16 sessions are from after the restore, they do not show any more that the lost version
/// was never seen here, and it is taken for a replaced one. Pi has it from Studio, which is away, so
/// nobody notices the restore, whoever asks first.
#[test]
#[ignore = "a limit: nothing that is sent tells this from a member that was away for 16 sessions"]
fn limit_a_lost_edit_before_sixteen_days_of_new_ones() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    save(t, &mut tower, "x", "first", 0);
    meet([&mut tower, &mut studio, &mut pi], 1);
    drop(tower);
    back_up(t, "tower");
    let mut tower = open(t, "tower");
    save(t, &mut tower, "x", "the lost week", 11);
    pull(&mut studio, &tower, 30);
    pull(&mut pi, &studio, 31);
    drop(tower);
    restore(t, "tower");
    let mut tower = open(t, "tower");
    save_day_after_day(t, &mut tower, "today", 16, 40);
    for at in 91..94 {
        pull(&mut tower, &pi, at);
        pull(&mut pi, &tower, at);
    }
    meet([&mut studio, &mut pi, &mut tower], 94);
    everyone_has(t, &["the lost week", "today"]);
}

/// A member that was away for long gets what was saved many times since, in one session or in more
/// than a version remembers, without a copy of its old version.
#[test]
fn a_member_that_was_away_for_many_versions_gets_no_copies() {
    for (every_day, back_after) in [(false, 0), (false, 5), (true, 0)] {
        let root = scratch();
        let t = root.path();
        let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
        for at in 0..5 {
            save(t, &mut tower, "x", &format!("save {at}"), at);
        }
        meet([&mut tower, &mut studio, &mut pi], 5);
        if every_day {
            save_day_after_day(t, &mut tower, "the last", 20, 10);
        } else {
            for at in 10..40 {
                save(t, &mut tower, "x", &format!("save {at}"), at);
                if back_after > 0 && at % back_after == 0 {
                    save(t, &mut tower, "x", "save 1", at);
                }
                pull(&mut studio, &tower, at);
                pull(&mut tower, &studio, at);
            }
            save(t, &mut tower, "x", "the last", 40);
        }
        meet([&mut pi, &mut studio, &mut tower], 50);
        for member in ALL {
            let here = live(t, member);
            let only = BTreeSet::from(["the last".to_string()]);
            assert_eq!(here, only, "{every_day} {back_after} {member}");
        }
    }
}

/// Studio has the first version and gets the last one. Pi has one from in between, and gets the last
/// one from Studio. What Studio had says nothing about what Pi has.
#[test]
fn a_version_passes_on_what_it_was_made_of_and_nothing_else() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    save_day_after_day(t, &mut tower, "first", 1, 0);
    meet([&mut tower, &mut studio, &mut pi], 1);
    save_day_after_day(t, &mut tower, "between", 3, 10);
    pull(&mut pi, &tower, 11);
    save_day_after_day(t, &mut tower, "the last", 20, 20);
    pull(&mut studio, &tower, 21);
    pull(&mut pi, &studio, 22);
    assert_eq!(live(t, "pi"), BTreeSet::from(["the last".to_string()]));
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

/// A list of changes that is full may not go back to where two versions parted. Then a change that
/// is in both of them shows it, and so does a later count of our own that we do not know.
#[test]
fn a_full_list_of_changes_decides_only_what_it_can() {
    let tower = VersionKey::new("tower", 7);
    let version = |counter: u64, sessions: &[u64], text: &[u8]| IndexRecord {
        path: "x".into(),
        kind: EntryKind::File,
        size: text.len() as u64,
        mtime: ts(0),
        disk_mtime: None,
        disk_change_id: None,
        mode: None,
        hash: Some(hash_bytes(text)),
        link_target: None,
        deleted: false,
        provenance: RecordProvenance::Versioned(VersionVector::singleton(tower.clone(), counter)),
        base_hash: None,
        modified_by: "tower".into(),
        seq: 1,
        recent_hashes: Vec::new(),
        edits: sessions
            .iter()
            .map(|s| Edit {
                session: *s,
                counter: 1,
            })
            .collect(),
        conflict_of: None,
        conflict_dismissed: false,
    };
    let full: Vec<u64> = (4..20).rev().collect();
    let decide = |member: &str, here: IndexRecord, comes: IndexRecord| {
        let mut meta = FolderMeta::new(&cfg(member, &ALL), 7, "token".into());
        meta.local_clock = 99;
        let mut store = MemoryIndexStore::new();
        let batch = StoreBatch {
            upsert_records: vec![here],
            ..StoreBatch::default()
        };
        store.apply_batch(batch).unwrap();
        reconcile_record(
            &StoreIndexView::new(&store),
            &comes,
            "pi",
            &meta,
            &FsCapabilities::unix(),
            &IgnoreMatcher::default(),
        )
    };
    let replaces = |member: &str, here: &[u64], comes: &[u64]| {
        let here = version(5, here, b"here");
        let decided = decide(member, here, version(9, comes, b"comes"));
        matches!(decided, ReconcileDecision::Fetch { .. })
    };
    assert!(replaces("studio", &[10, 9], &full), "it was seen");
    assert!(!replaces("studio", &[2, 1], &full[..15]), "it was not");
    assert!(!replaces("studio", &[2, 10], &full), "they parted after 10");
    assert!(
        replaces("studio", &[2, 1], &full),
        "nothing speaks against it"
    );
    assert!(!replaces("tower", &[2, 1], &full), "we did not make that");

    // A version that is taken over names the same changes here as where it came from.
    let deleted = |mut record: IndexRecord| {
        (record.deleted, record.hash, record.size) = (true, None, 0);
        record
    };
    let here = || version(5, &[2, 1], b"here");
    let comes = || version(9, &full, b"comes");
    for (here, comes) in [
        (here(), comes()),
        (here(), deleted(comes())),
        (deleted(here()), comes()),
        (deleted(here()), deleted(comes())),
        (version(5, &[2, 1], b"comes"), comes()),
    ] {
        let edits = comes.edits.clone();
        let taken = match decide("studio", here, comes) {
            ReconcileDecision::Fetch { record, .. }
            | ReconcileDecision::MetadataOnly { record, .. } => record,
            ReconcileDecision::DeleteToBin { tombstone, .. } => tombstone,
            other => panic!("{other:?}"),
        };
        assert_eq!(taken.edits, edits);
    }

    // Nobody loses anything here, so it takes no new version.
    let same = decide(
        "studio",
        version(9, &[2], b"same"),
        version(5, &[3], b"same"),
    );
    assert_eq!(same, ReconcileDecision::Keep);
    let deletion = deleted(version(5, &[3], b""));
    let mut folder = deletion.clone();
    (folder.deleted, folder.kind) = (false, EntryKind::Dir);
    for nothing in [deletion, folder] {
        let decided = decide("studio", version(9, &[2], b"here"), nothing);
        assert_eq!(decided, ReconcileDecision::Keep);
    }
}
