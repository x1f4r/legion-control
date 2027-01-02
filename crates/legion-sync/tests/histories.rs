//! Random histories of three members on a real disk, with everything that may happen to a pull at
//! once: links that break, scans that want the engine, restarts, folders that lose everything and
//! get it back, and machines restored from a backup. The simulator has neither of these.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use legion_sync::DeletionBrakeDecision::BringBack;
use legion_sync::{
    FetchOptions, HandshakeHello, InboundDeletionBrakeDecision, IndexRecord, IndexStore,
    MemberState, PageLimit, Peer, PeerHandshake, ProblemKind, PullReport, RealFs, RecordsPage,
    RedbIndexStore, Result, SyncEngine, SyncError, SyncReader,
};
use legion_xfer::Hash;

use crate::safety_common::*;

const ALL: [&str; 3] = ["tower", "studio", "pi"];
const MIB: usize = 1024 * 1024;

type Real = SyncEngine<RealFs, RedbIndexStore>;

fn open(t: &Path, member: &str) -> Real {
    let db = t.join(format!("{member}.redb"));
    open_real(&t.join(member), &db, member, &ALL)
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

/// What happens to a pull after some pages, files and pieces.
#[derive(Clone)]
struct Until {
    steps: Arc<AtomicI64>,
    breaks: bool,
    wanted: Arc<AtomicBool>,
}

impl Until {
    fn new(steps: i64, breaks: bool) -> Self {
        Self {
            steps: Arc::new(AtomicI64::new(steps)),
            breaks,
            wanted: Arc::default(),
        }
    }

    /// Whether the link is broken now. If it does not break, someone wants the engine instead.
    fn broken(&self) -> bool {
        let over = self.steps.fetch_sub(1, Ordering::Relaxed) <= 0;
        if over && !self.breaks {
            self.wanted.store(true, Ordering::Relaxed);
        }
        over && self.breaks
    }
}

/// Another member, served by its reader like in a running node.
struct Served<'a> {
    from: &'a SyncReader<RealFs>,
    member: &'a str,
    caller: &'a str,
    until: Until,
}

impl Served<'_> {
    fn step(&self) -> Result<()> {
        if !self.until.broken() {
            return Ok(());
        }
        Err(SyncError::PeerUnavailable {
            member: self.member.into(),
            detail: "the link broke".into(),
        })
    }
}

impl Peer for Served<'_> {
    fn member_id(&self) -> &str {
        self.member
    }

    fn handshake(&self, hello: &HandshakeHello) -> Result<PeerHandshake> {
        self.from.serve_handshake(self.caller, hello)
    }

    fn records_since(
        &self,
        incarnation: u64,
        seq: u64,
        limit: PageLimit,
        _cancel: Option<&AtomicBool>,
    ) -> Result<RecordsPage> {
        self.step()?;
        self.from
            .serve_records_since(self.caller, incarnation, seq, limit)
    }

    fn fetch_file(
        &self,
        path: &str,
        hash: Hash,
        options: &FetchOptions,
    ) -> Result<Box<dyn Read + Send>> {
        self.step()?;
        let bytes = self
            .from
            .serve_fetch_file_range(self.caller, path, hash, options.offset)?;
        Ok(Box::new(Pieces {
            bytes,
            until: self.until.clone(),
        }))
    }

    fn report_hash_mismatch(&self, path: &str) {
        self.from.note_serve_hash_mismatch(path);
    }
}

struct Pieces {
    bytes: Box<dyn Read + Send>,
    until: Until,
}

impl Read for Pieces {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.until.broken() {
            return Err(io::ErrorKind::ConnectionReset.into());
        }
        self.bytes.read(buf)
    }
}

fn pull(
    to: &mut Real,
    from: &SyncReader<RealFs>,
    [caller, member]: [&str; 2],
    until: Until,
    page: usize,
    at: i64,
) -> Result<PullReport> {
    let options = FetchOptions {
        yield_requested: Some(until.wanted.clone()),
        ..FetchOptions::default()
    };
    let peer = Served {
        from,
        member,
        caller,
        until,
    };
    to.pull_from_peer_with_options(&peer, page, &options, ts(at))
}

fn calm() -> Until {
    Until::new(i64::MAX, false)
}

/// The names of the contents in a folder, by path. Every content ever written has a name.
fn tree(folder: &Path) -> BTreeMap<String, String> {
    let name = |bytes: Vec<u8>| {
        let end = bytes.iter().position(|b| *b == b'|').unwrap();
        String::from_utf8(bytes[..end].to_vec()).unwrap()
    };
    let files = all_bytes(folder).into_iter();
    files
        .filter(|(path, _)| !path.starts_with(".legion-sync"))
        .map(|(path, bytes)| (path, name(bytes)))
        .collect()
}

/// What people did, and so what may be missing at the end.
#[derive(Default)]
struct People {
    written: BTreeSet<String>,
    /// Replaced or deleted by someone, or on no other member when its machine lost it.
    may_be_gone: BTreeSet<String>,
    /// Deleted on purpose, with the path.
    deleted: BTreeMap<String, String>,
    /// Who touched a path. Only what one member alone did is certain to stay deleted.
    touched: BTreeMap<String, BTreeSet<usize>>,
    /// The small contents that each member replaced at a path.
    before: BTreeMap<(usize, String), Vec<String>>,
    /// Contents that someone went back to. Others can have them from the first time, and lose them
    /// to what came in between.
    again: BTreeSet<String>,
    restored: bool,
    log: Vec<String>,
}

/// Writes something new, or what this member had there before if `back` picks one of that.
fn write(t: &Path, who: usize, path: &str, big: bool, back: Option<u64>, people: &Mutex<People>) {
    let file = t.join(ALL[who]).join(path);
    if file.is_dir() || fs::create_dir_all(file.parent().unwrap()).is_err() {
        return;
    }
    let mut people = people.lock().unwrap();
    let old = tree(&t.join(ALL[who])).remove(path);
    let before = people.before.entry((who, path.into())).or_default();
    let back = back.and_then(|n| before.get(n as usize % before.len().max(1)).cloned());
    if back.is_some() && back == old {
        return;
    }
    if let Some(old) = &old
        && fs::metadata(&file).is_ok_and(|m| m.len() < MIB as u64)
    {
        before.push(old.clone());
    }
    people.may_be_gone.extend(old);
    let name = back.unwrap_or_else(|| format!("v{}", people.written.len()));
    if !people.written.insert(name.clone()) {
        people.may_be_gone.remove(&name);
        people.deleted.remove(&name);
        people.again.insert(name.clone());
    }
    people.touched.entry(path.into()).or_default().insert(who);
    people
        .log
        .push(format!("{} writes {name} to {path}", ALL[who]));
    drop(people);
    let rest = if big { MIB + 70_000 } else { name.len() * 7 };
    write_via_rename(&file, format!("{name}|{}", "x".repeat(rest)).as_bytes());
}

fn delete(t: &Path, who: usize, engine: &mut Real, pick: u64, people: &Mutex<People>, at: i64) {
    let here = tree(&t.join(ALL[who]));
    let Some((path, name)) = here.iter().nth(pick as usize % here.len().max(1)) else {
        return;
    };
    let was_known = engine.store().get_record(path).unwrap();
    people.lock().unwrap().may_be_gone.insert(name.clone());
    let _ = fs::remove_file(t.join(ALL[who]).join(path));
    let scan = engine.scan(ts(at));
    let mut people = people.lock().unwrap();
    people.touched.entry(path.clone()).or_default().insert(who);
    if was_known.is_some_and(|r| !r.deleted)
        && scan.is_ok_and(|s| s.deleted > 0 && !s.brake_tripped)
    {
        people.deleted.insert(name.clone(), path.clone());
    }
    let line = format!("{} deletes {name} at {path}", ALL[who]);
    people.log.push(line);
}

/// What a machine has that is nowhere else, or only from another time, before it loses it.
fn only_here(t: &Path, who: usize, people: &Mutex<People>) -> Vec<String> {
    let again = &people.lock().unwrap().again;
    let others = (0..3).filter(|other| *other != who);
    let elsewhere: BTreeSet<_> = others
        .flat_map(|other| tree(&t.join(ALL[other])).into_values())
        .collect();
    let here = tree(&t.join(ALL[who])).into_values();
    here.filter(|name| !elsewhere.contains(name) || again.contains(name))
        .collect()
}

fn lose_everything(t: &Path, who: usize, engine: &mut Real, people: &Mutex<People>, at: i64) {
    let _ = engine.scan(ts(at));
    let gone = only_here(t, who, people);
    let here = tree(&t.join(ALL[who]));
    for path in here.keys() {
        fs::remove_file(t.join(ALL[who]).join(path)).unwrap();
    }
    let _ = engine.scan(ts(at));
    let asked = engine.is_paused().unwrap();
    let mut people = people.lock().unwrap();
    people.may_be_gone.extend(gone);
    for (path, name) in here {
        people.touched.entry(path).or_default().insert(who);
        if !asked {
            people.may_be_gone.insert(name);
        }
    }
    people.log.push(format!("{} loses everything", ALL[who]));
}

/// Nobody in these histories wanted to delete everything, and every deletion of others is right.
fn answer(engine: &mut Real, at: i64) {
    if engine.is_paused().unwrap() {
        engine.resolve_deletion_brake(BringBack, ts(at)).unwrap();
        assert!(!engine.is_paused().unwrap(), "asks again at once");
    }
    for brake in engine.status_at(ts(at)).unwrap().inbound_brakes {
        let apply = InboundDeletionBrakeDecision::ApplyDeletions;
        engine
            .resolve_inbound_deletion_brake(&brake.peer, apply, ts(at))
            .unwrap();
    }
}

fn copy_all(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap().map(|e| e.unwrap()) {
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_all(&entry.path(), &to);
            continue;
        }
        fs::copy(entry.path(), &to).unwrap();
        let modified = entry.metadata().unwrap().modified().unwrap();
        let copy = fs::File::options().write(true).open(&to).unwrap();
        copy.set_modified(modified).unwrap();
    }
}

/// Everything of one machine: its folder, its list, and what says which machine it is.
fn machine(t: &Path, who: &str) -> Vec<String> {
    let names = fs::read_dir(t).unwrap().map(|e| e.unwrap().file_name());
    names
        .map(|name| name.into_string().unwrap())
        .filter(|name| !name.starts_with("backup") && name.contains(who))
        .collect()
}

/// Copies a machine that is off.
pub(crate) fn back_up(t: &Path, who: &str) {
    let backup = t.join(format!("backup-{who}"));
    let _ = fs::remove_dir_all(&backup);
    fs::create_dir(&backup).unwrap();
    for name in machine(t, who) {
        if t.join(&name).is_dir() {
            copy_all(&t.join(&name), &backup.join(&name));
        } else {
            fs::copy(t.join(&name), backup.join(&name)).unwrap();
        }
    }
}

pub(crate) fn restore(t: &Path, who: &str) {
    for name in machine(t, who) {
        if t.join(&name).is_dir() {
            fs::remove_dir_all(t.join(&name)).unwrap();
        } else {
            fs::remove_file(t.join(&name)).unwrap();
        }
    }
    copy_all(&t.join(format!("backup-{who}")), t);
}

/// Lets everyone meet everyone over good links until nothing happens any more. Returns whether they
/// then agree: a restored member can stay refused, which files.md names as a limit.
fn settle(seed: u64, engines: &mut [Real], people: &Mutex<People>, mut at: i64) -> bool {
    for round in 0..30 {
        at += 40;
        let mut quiet = round > 2;
        for engine in engines.iter_mut() {
            let _ = engine.scan(ts(at));
            quiet &= !engine.is_paused().unwrap();
            answer(engine, at);
        }
        for (to, from) in [(0, 1), (0, 2), (1, 0), (1, 2), (2, 0), (2, 1)] {
            let reader = engines[from].reader();
            let engine = &mut engines[to];
            let names = [ALL[to], ALL[from]];
            match pull(engine, &reader, names, calm(), 1024, at) {
                Ok(p) => quiet &= p.applied + p.held_back_resolved + p.deferred == 0,
                Err(_) => quiet = false,
            }
            answer(engine, at);
        }
        if quiet {
            for engine in engines.iter() {
                let mut all = |r: IndexRecord| {
                    assert_eq!(r.edits.is_empty(), r.is_unversioned(), "{r:?}");
                    Ok(true)
                };
                engine.store().scan_records_in_order(&mut all).unwrap();
            }
            return true;
        }
    }
    let states = engines.iter().map(|e| e.status_at(ts(at)).unwrap().state);
    let states: Vec<_> = states.collect();
    let refused = |state: &MemberState| {
        let problems = match state {
            MemberState::Problem { problems, .. } => &problems[..],
            _ => &[],
        };
        let mut kinds = problems.iter().map(|p| p.kind);
        kinds.any(|kind| kind == ProblemKind::DuplicateMemberId)
    };
    if people.lock().unwrap().restored && states.iter().any(refused) {
        println!("history {seed}: the restored member stays refused");
        return false;
    }
    let log = people.lock().unwrap().log.join("\n");
    panic!("history {seed} is never quiet: {states:#?}\n{log}");
}

fn check(t: &Path, seed: u64, people: &People, agree: bool) {
    let trees = ALL.map(|member| tree(&t.join(member)));
    let story = || format!("history {seed}\n{}\n{trees:#?}", people.log.join("\n"));
    let same = trees[0] == trees[1] && trees[1] == trees[2];
    assert!(same || !agree, "{}", story());
    let here: BTreeSet<_> = trees.iter().flat_map(|t| t.values().cloned()).collect();
    for name in people.written.difference(&people.may_be_gone) {
        assert!(here.contains(name), "{name} is lost, {}", story());
    }
    for (name, path) in &people.deleted {
        // A copy of a conflict is made by others, too.
        let copy = path.contains("(changed");
        let alone = people.touched[path].len() == 1 && !people.restored && !copy;
        assert!(!alone || !here.contains(name), "{name} back, {}", story());
    }
    for member in ALL {
        let tmp = t.join(member).join(".legion-sync/tmp");
        for left in fs::read_dir(tmp).into_iter().flatten() {
            let left = left.unwrap().file_name().into_string().unwrap();
            assert!(left.contains("-part-"), "{member} {left}, {}", story());
        }
    }
}

/// Which histories to run: `LEGION_SYNC_HISTORIES` and `LEGION_SYNC_HISTORY_START` ask for more.
fn seeds(usual: u64) -> std::ops::Range<u64> {
    let number = |name: &str, usual| std::env::var(name).map_or(usual, |n| n.parse().unwrap());
    let start = number("LEGION_SYNC_HISTORY_START", 1);
    start..start + number("LEGION_SYNC_HISTORIES", usual)
}

fn start(t: &Path) -> Vec<Real> {
    for member in ALL {
        fs::create_dir_all(t.join(member)).unwrap();
    }
    let mut engines: Vec<Real> = ALL.iter().map(|m| open(t, m)).collect();
    for engine in &mut engines {
        engine.scan(ts(0)).unwrap();
    }
    engines
}

fn some_path(rng: &mut Rng, paths: u64) -> String {
    match rng.below(paths) {
        n if n % 3 == 0 => format!("d{}/f{n}", n % 2),
        n => format!("f{n}"),
    }
}

fn until(rng: &mut Rng) -> Until {
    Until::new(rng.below(9) as i64, rng.below(3) == 0)
}

fn one_after_another(seed: u64) {
    let root = scratch();
    let t = root.path();
    let mut rng = Rng::new(seed);
    // In every second history a member is restored, and its few paths meet again. It asks nobody
    // first, or one, or both, and in half of these histories a member can be away.
    let restored = seed.is_multiple_of(2).then(|| {
        let backed_up = 5 + rng.below(25);
        let at = backed_up + 4 + rng.below(25);
        (
            rng.below(3) as usize,
            backed_up,
            at,
            (seed / 2 % 3) as usize,
        )
    });
    let someone_away = seed / 6 % 2 == 1;
    let paths = if restored.is_some() { 3 } else { 14 };
    let mut away: Option<usize> = None;
    let mut engines: Vec<Option<Real>> = start(t).into_iter().map(Some).collect();
    let people = Mutex::new(People::default());
    let mut before_backup = BTreeMap::new();
    let mut at = 0;
    // Soon after it, or what was lost then is overwritten on purpose before anyone looks.
    let steps = restored.map_or(70, |(_, _, at, _)| at + 4 + rng.below(12));
    for step in 0..steps {
        at += 1 + rng.below(20) as i64;
        if someone_away && rng.below(12) == 0 {
            away = (away.is_none() && rng.below(2) == 0).then(|| rng.below(3) as usize);
            let line = format!("away: {:?}", away.map(|a| ALL[a]));
            people.lock().unwrap().log.push(line);
        }
        let mut who = rng.below(3) as usize;
        let mut what = rng.below(38);
        if let Some((member, backed_up, restored, _)) = restored {
            match step {
                _ if step == backed_up => (who, what) = (member, 100),
                _ if step == restored => (who, what) = (member, 101),
                // It has something to lose, and does something at once when it is back.
                _ if step == backed_up + 1 || step == restored + 1 => (who, what) = (member, 0),
                // The others have it one from the other, and the first is often away then.
                _ if step == restored - 2 => (who, what) = ((member + 1) % 3, 110),
                _ if step == restored - 1 => (who, what) = ((member + 2) % 3, 110),
                _ => {}
            }
            if someone_away && step == restored && rng.below(2) == 0 {
                away = Some((member + 1) % 3);
            }
        }
        let engine = engines[who].as_mut().unwrap();
        match what {
            0..=6 => {
                let path = some_path(&mut rng, paths);
                let back = (rng.below(4) == 0).then(|| rng.below(100));
                // Going back is a change only if what was there in between was seen.
                if back.is_some() {
                    let _ = engine.scan(ts(at));
                }
                write(t, who, &path, rng.below(8) == 0, back, &people);
                // More often than a version remembers what was before it.
                for _ in 0..if rng.below(16) == 0 { 17 } else { 0 } {
                    let _ = engine.scan(ts(at));
                    write(t, who, &path, false, None, &people);
                }
            }
            7..=10 => delete(t, who, engine, rng.below(100), &people, at),
            11 => lose_everything(t, who, engine, &people, at),
            12..=14 => drop(engine.scan(ts(at))),
            15..=16 => drop(engine.expire_bin(ts(at)).unwrap()),
            17..=19 => {
                engines[who] = None;
                let mut engine = open(t, ALL[who]);
                engine.recover().unwrap();
                engines[who] = Some(engine);
            }
            100 => {
                engines[who] = None;
                back_up(t, ALL[who]);
                engines[who] = Some(open(t, ALL[who]));
                let line = format!("{} is backed up", ALL[who]);
                let mut people = people.lock().unwrap();
                people.log.push(line);
                before_backup = people.before.clone();
            }
            // Once: a second time within a day a person is asked.
            101 => {
                engines[who] = None;
                let gone = only_here(t, who, &people);
                restore(t, ALL[who]);
                let mut engine = open(t, ALL[who]);
                let first = rng.below(2) as usize;
                let others = [(who + 1 + first) % 3, (who + 2 - first) % 3];
                let asks = restored.map_or(0, |(_, _, _, asks)| asks);
                let line = format!("{} is restored and asks {asks}", ALL[who]);
                people.lock().unwrap().log.push(line);
                for from in others.into_iter().take(asks) {
                    if away == Some(from) || away == Some(who) {
                        continue;
                    }
                    let reader = engines[from].as_ref().unwrap().reader();
                    let names = [ALL[who], ALL[from]];
                    let _ = pull(&mut engine, &reader, names, calm(), 1024, at);
                }
                engines[who] = Some(engine);
                let mut people = people.lock().unwrap();
                people.may_be_gone.extend(gone);
                people.restored = true;
                // It cannot go back to what it only had later.
                people.before.retain(|(member, _), _| *member != who);
                before_backup.retain(|(member, _), _| *member == who);
                people.before.append(&mut before_backup);
            }
            _ => {
                let from = match what {
                    110 => (who + 2) % 3,
                    _ => (who + 1 + rng.below(2) as usize) % 3,
                };
                if away == Some(who) || away == Some(from) {
                    continue;
                }
                let reader = engines[from].as_ref().unwrap().reader();
                let engine = engines[who].as_mut().unwrap();
                let names = [ALL[who], ALL[from]];
                let page = 1 + rng.below(8) as usize;
                let until = if what == 110 { calm() } else { until(&mut rng) };
                let pulled = pull(engine, &reader, names, until, page, at);
                let pulled = pulled.map(|p| (p.applied, p.yielded));
                let line = format!("{} pulls from {}: {pulled:?}", ALL[who], ALL[from]);
                people.lock().unwrap().log.push(line);
            }
        }
        answer(engines[who].as_mut().unwrap(), at);
    }
    let mut engines: Vec<Real> = engines.into_iter().flatten().collect();
    let agree = settle(seed, &mut engines, &people, at);
    check(t, seed, &people.lock().unwrap(), agree);
}

/// Every member writes, scans and pulls in a thread of its own, while the others read from it.
fn at_the_same_time(seed: u64) {
    let root = scratch();
    let t = root.path();
    let mut engines = start(t);
    let readers: Vec<_> = engines.iter().map(|e| e.reader()).collect();
    let people = Mutex::new(People::default());
    let clock = AtomicI64::new(1);
    std::thread::scope(|s| {
        for (who, engine) in engines.iter_mut().enumerate() {
            let (people, clock, readers) = (&people, &clock, &readers);
            s.spawn(move || {
                let mut rng = Rng::new(seed * 3 + who as u64);
                for _ in 0..40 {
                    let at = clock.fetch_add(1 + rng.below(4) as i64, Ordering::Relaxed);
                    match rng.below(18) {
                        0..=3 => {
                            let path = some_path(&mut rng, 14);
                            let back = (rng.below(4) == 0).then(|| rng.below(100));
                            if back.is_some() {
                                let _ = engine.scan(ts(at));
                            }
                            write(t, who, &path, rng.below(8) == 0, back, people);
                        }
                        4..=5 => delete(t, who, engine, rng.below(100), people, at),
                        6 => drop(engine.scan(ts(at))),
                        n => {
                            let from = (who + 1 + rng.below(2) as usize) % 3;
                            let until = if n < 12 { calm() } else { until(&mut rng) };
                            let page = 1 + rng.below(8) as usize;
                            let names = [ALL[who], ALL[from]];
                            let pulled = pull(engine, &readers[from], names, until, page, at);
                            let pulled = pulled.map(|p| (p.applied, p.yielded));
                            let damaged = matches!(
                                pulled,
                                Err(SyncError::IndexDamaged { .. } | SyncError::CorruptData { .. })
                            );
                            assert!(!damaged, "history {seed}: {pulled:?}");
                            let line = format!("{} from {}: {pulled:?}", ALL[who], ALL[from]);
                            people.lock().unwrap().log.push(line);
                        }
                    }
                    answer(engine, at);
                }
            });
        }
    });
    let agree = settle(seed, &mut engines, &people, clock.load(Ordering::Relaxed));
    check(t, seed, &people.lock().unwrap(), agree);
}

#[test]
fn no_history_loses_a_file() {
    for seed in seeds(40) {
        one_after_another(seed);
    }
}

#[test]
fn no_history_at_the_same_time_loses_a_file() {
    for seed in seeds(40) {
        at_the_same_time(seed);
    }
}

/// A restored machine gives the same numbers to other changes. What an interrupted pull had done of
/// the old ones says nothing about them.
#[test]
fn a_restored_member_sends_what_it_writes_after_a_broken_pull() {
    let root = scratch();
    let t = root.path();
    let mut tower = open(t, "tower");
    let mut pi = open(t, "pi");
    fs::write(t.join("tower/a"), "a").unwrap();
    tower.scan(ts(0)).unwrap();
    let to_pi = ["pi", "tower"];
    pull(&mut pi, &tower.reader(), to_pi, calm(), 100, 1).unwrap();
    pull(&mut tower, &pi.reader(), ["tower", "pi"], calm(), 100, 1).unwrap();
    drop(tower);
    back_up(t, "tower");

    // Two more changes. The folder is done first, and the link breaks before the file is here.
    let mut tower = open(t, "tower");
    fs::write(t.join("tower/big"), "the big one").unwrap();
    tower.scan(ts(10)).unwrap();
    fs::create_dir(t.join("tower/dir")).unwrap();
    tower.scan(ts(11)).unwrap();
    let broken = Until::new(1, true);
    pull(&mut pi, &tower.reader(), to_pi, broken, 100, 12).unwrap_err();
    assert!(t.join("pi/dir").exists() && !t.join("pi/big").exists());
    drop(tower);

    restore(t, "tower");
    let mut tower = open(t, "tower");
    for (at, name) in [(20, "one"), (21, "two")] {
        fs::write(t.join("tower").join(name), name).unwrap();
        tower.scan(ts(at)).unwrap();
    }
    for at in 22..25 {
        let _ = pull(&mut pi, &tower.reader(), to_pi, calm(), 100, at);
        let _ = pull(&mut tower, &pi.reader(), ["tower", "pi"], calm(), 100, at);
    }
    for name in ["one", "two"] {
        let arrived = fs::read_to_string(t.join("pi").join(name)).unwrap_or_default();
        assert_eq!(arrived, name, "{}", dump(&t.join("pi")));
    }
}

/// It learns that it was restored from what the others have of it, and that can be the first part
/// of a pull that stopped. Otherwise it takes its own newer file for a forged one.
#[test]
fn a_restored_member_gets_back_what_a_stopped_pull_had_taken() {
    let root = scratch();
    let t = root.path();
    let mut tower = open(t, "tower");
    let mut pi = open(t, "pi");
    fs::write(t.join("tower/a"), "old").unwrap();
    tower.scan(ts(0)).unwrap();
    let (to_pi, to_tower) = (["pi", "tower"], ["tower", "pi"]);
    pull(&mut pi, &tower.reader(), to_pi, calm(), 100, 1).unwrap();
    pull(&mut tower, &pi.reader(), to_tower, calm(), 100, 1).unwrap();
    drop(tower);
    back_up(t, "tower");

    let mut tower = open(t, "tower");
    fs::write(t.join("tower/a"), vec![1; 2 * MIB]).unwrap();
    tower.scan(ts(10)).unwrap();
    fs::write(t.join("tower/new"), "new").unwrap();
    tower.scan(ts(11)).unwrap();
    // New files come first, and the link breaks within the large one.
    let broken = Until::new(8, true);
    pull(&mut pi, &tower.reader(), to_pi, broken, 100, 12).unwrap_err();
    assert!(t.join("pi/new").exists());
    drop(tower);

    restore(t, "tower");
    let mut tower = open(t, "tower");
    for at in 20..23 {
        let _ = pull(&mut tower, &pi.reader(), to_tower, calm(), 100, at);
        let _ = pull(&mut pi, &tower.reader(), to_pi, calm(), 100, at);
    }
    for member in ["tower", "pi"] {
        let folder = t.join(member);
        assert!(folder.join("new").exists(), "{member}: {}", dump(&folder));
    }
}

/// The same, for a member that had brought files back before the backup was made.
#[test]
fn what_a_restored_member_writes_wins_after_it_brought_files_back() {
    let root = scratch();
    let t = root.path();
    let mut tower = open(t, "tower");
    let mut pi = open(t, "pi");
    let (to_pi, to_tower) = (["pi", "tower"], ["tower", "pi"]);
    let write_all = |text: &str, files: usize| {
        for i in 0..files {
            fs::write(t.join(format!("tower/{i}")), format!("{text} {i}")).unwrap();
        }
    };
    write_all("first", 6);
    tower.scan(ts(0)).unwrap();
    pull(&mut pi, &tower.reader(), to_pi, calm(), 100, 1).unwrap();
    for i in 0..6 {
        fs::remove_file(t.join(format!("tower/{i}"))).unwrap();
    }
    assert!(tower.scan(ts(2)).unwrap().brake_tripped);
    tower.resolve_deletion_brake(BringBack, ts(3)).unwrap();
    pull(&mut tower, &pi.reader(), to_tower, calm(), 100, 4).unwrap();
    pull(&mut pi, &tower.reader(), to_pi, calm(), 100, 4).unwrap();
    // One more, which was not there before.
    write_all("second", 7);
    tower.scan(ts(5)).unwrap();
    pull(&mut pi, &tower.reader(), to_pi, calm(), 100, 6).unwrap();
    pull(&mut tower, &pi.reader(), to_tower, calm(), 100, 6).unwrap();
    drop(tower);
    back_up(t, "tower");

    let mut tower = open(t, "tower");
    for at in 10..13 {
        write_all(&format!("after the backup, {at}"), 7);
        tower.scan(ts(at)).unwrap();
    }
    pull(&mut pi, &tower.reader(), to_pi, calm(), 100, 13).unwrap();
    drop(tower);

    restore(t, "tower");
    let mut tower = open(t, "tower");
    write_all("today", 7);
    tower.scan(ts(20)).unwrap();
    for at in 21..24 {
        let _ = pull(&mut pi, &tower.reader(), to_pi, calm(), 100, at);
        let _ = pull(&mut tower, &pi.reader(), to_tower, calm(), 100, at);
    }
    for member in ["tower", "pi"] {
        for i in 0..7 {
            let text = fs::read_to_string(t.join(member).join(i.to_string())).unwrap();
            assert_eq!(text, format!("today {i}"), "{member}");
        }
    }
}

/// Two members offer different versions of a large file, and no link lasts for a whole one.
#[test]
fn two_versions_of_a_large_file_do_not_undo_each_other() {
    let root = scratch();
    let t = root.path();
    let [mut tower, mut studio, mut pi] = ALL.map(|m| open(t, m));
    fs::write(t.join("tower/big"), vec![1; 4 * MIB]).unwrap();
    tower.scan(ts(0)).unwrap();
    let names = ["studio", "tower"];
    pull(&mut studio, &tower.reader(), names, calm(), 100, 1).unwrap();
    fs::write(t.join("tower/big"), vec![2; 5 * MIB]).unwrap();
    tower.scan(ts(10)).unwrap();

    let arrived = || fs::read(t.join("pi/big")).is_ok_and(|bytes| bytes == vec![2; 5 * MIB]);
    let mut rounds = 0;
    while !arrived() {
        rounds += 1;
        assert!(rounds < 20, "neither gets further");
        for (from, name) in [(&tower, "tower"), (&studio, "studio")] {
            // About one MiB until it breaks.
            let until = Until::new(18, true);
            let _ = pull(&mut pi, &from.reader(), ["pi", name], until, 100, 20);
        }
    }
    let left = fs::read_dir(t.join("pi/.legion-sync/tmp")).unwrap().count();
    assert_eq!(left, 0, "nobody needs the part of the other version");
    assert!(pi.store().list_staged_tmps().unwrap().is_empty());
}
