//! Control groups of Linux, by which a process is ended together with everything it started.
//!
//! The group that systemd hands over to the node holds the group `node` with guard and node
//! themselves, one `call-<n>` for each program the node runs for somebody, and one `holder-<id>` for
//! each terminal. Each of them can make another one beside its own.
//!
//! No controller is ever switched on for them. What is needed here, to end all of a group and to add
//! up its processor time, is there without. The kernel takes no process into a group that passes
//! controllers on, and systemd puts the guard straight into the group above when it starts again. So
//! the node would stay away for as long as a terminal lives.

use std::io;
use std::time::Duration;

/// Moves this process into the group `name` below the one the service was given, so that others can
/// be made beside it. `None` without a group of our own.
///
/// Where systemd did the same already there is nothing left to do. That it can is why the guard
/// calls this as its first act: older versions cannot.
pub fn enter_subgroup(name: &str) -> Option<()> {
    sys::enter(name)
}

/// A group beside the one of this process: a new one, or the one with this name that is there
/// already, so that a node that started again finds what it had. `None` where we may make none, and
/// where a group cannot be ended as a whole (before Linux 5.14).
pub fn own_subgroup(name: &str) -> Option<Subgroup> {
    sys::beside_ours(name).map(|group| Subgroup { group })
}

/// A group of processes.
#[derive(Debug)]
pub struct Subgroup {
    group: sys::Group,
}

impl Subgroup {
    /// Moves a process into it, and with it everything that process starts from then on.
    pub fn adopt(&self, pid: u32) -> io::Result<()> {
        // The system would take 0 for whoever asks.
        if pid == 0 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.group.adopt(pid)
    }

    /// Ends all of it at once, with everything that left its process group or hides in a group below.
    /// Nothing in it can ignore that or get away by starting something new.
    pub fn kill(&self) -> io::Result<()> {
        self.group.kill()
    }

    /// How much time of a processor it has used.
    pub fn cpu(&self) -> Option<Duration> {
        self.group.cpu()
    }

    /// Takes the group away as soon as nothing runs in it. Comes back at once: if something still
    /// does, a thread waits for its end. What is left when this program ends first is found again by
    /// [`own_subgroup`].
    pub fn remove_when_empty(self) {
        self.group.remove_when_empty();
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use std::ffi::OsStr;
    use std::fs::{self, File};
    use std::io::{self, Read};
    use std::os::fd::AsRawFd;
    use std::path::{Component, Path, PathBuf};
    use std::time::Duration;

    /// Where the one tree of control groups is. Older systems with one tree for each controller have
    /// something else there, and are left alone.
    const ROOT: &str = "/sys/fs/cgroup";
    /// The processes of a group. Whoever is written into it is moved there.
    const PROCESSES: &str = "cgroup.procs";
    /// Ends the group and all below it.
    const KILL: &str = "cgroup.kill";
    /// Whether something runs in the group or below it.
    const EVENTS: &str = "cgroup.events";
    /// How long a wait for the end of a group goes on without looking.
    const LOOK_AGAIN: Duration = Duration::from_secs(60);
    /// How often it is tried to take away a group in which nothing runs, 10 ms apart. What is below
    /// it may be of another account.
    const TRIES: u32 = 500;

    /// The memory of a thread that waits for the end of a group.
    pub(super) const STACK: usize = 64 * 1024;

    #[derive(Debug)]
    pub(super) struct Group(PathBuf);

    pub(super) fn enter(name: &str) -> Option<()> {
        let ours = ours()?;
        if ours.file_name() == Some(OsStr::new(name)) {
            return Some(());
        }
        let group = Group::make(ours.join(one_name(name)?))?;
        // 0 is whoever writes it.
        if group.adopt(0).is_ok() {
            return Some(());
        }
        let _ = fs::remove_dir(&group.0);
        None
    }

    pub(super) fn beside_ours(name: &str) -> Option<Group> {
        let ours = ours()?;
        let own_name = ours.file_name()?.to_str()?;
        // In any other group we are a guest, for example in the one of somebody's login, and what is
        // beside it is not ours.
        if own_name != "node" && !own_name.starts_with("call-") && !own_name.starts_with("holder-")
        {
            return None;
        }
        Group::make(ours.parent()?.join(one_name(name)?))
    }

    /// The group of this process.
    fn ours() -> Option<PathBuf> {
        if !Path::new(ROOT).join("cgroup.controllers").exists() {
            return None;
        }
        find(&fs::read_to_string("/proc/self/cgroup").ok()?)
    }

    /// The group that `/proc/<pid>/cgroup` names.
    pub(super) fn find(text: &str) -> Option<PathBuf> {
        let path = Path::new(text.lines().find_map(|line| line.strip_prefix("0::/"))?);
        // One with `..` in it lies outside of what this container can see.
        path.components()
            .all(|part| matches!(part, Component::Normal(_)))
            .then(|| Path::new(ROOT).join(path))
    }

    /// `name` if it can be the name of a group, and is not one of the kernel's own files.
    pub(super) fn one_name(name: &str) -> Option<&str> {
        let plain = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_');
        (!name.is_empty() && name.len() <= 128 && name.bytes().all(plain)).then_some(name)
    }

    impl Group {
        fn make(path: PathBuf) -> Option<Group> {
            let made = match fs::create_dir(&path) {
                Ok(()) => true,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
                Err(_) => return None,
            };
            // A group that cannot be ended is worth nothing here.
            if path.join(KILL).exists() {
                return Some(Group(path));
            }
            if made {
                let _ = fs::remove_dir(&path);
            }
            None
        }

        pub(super) fn adopt(&self, pid: u32) -> io::Result<()> {
            fs::write(self.0.join(PROCESSES), pid.to_string())
        }

        pub(super) fn kill(&self) -> io::Result<()> {
            fs::write(self.0.join(KILL), "1")
        }

        pub(super) fn cpu(&self) -> Option<Duration> {
            let text = fs::read_to_string(self.0.join("cpu.stat")).ok()?;
            let used = text
                .lines()
                .find_map(|line| line.strip_prefix("usage_usec "))?;
            Some(Duration::from_micros(used.trim().parse().ok()?))
        }

        pub(super) fn remove_when_empty(self) {
            if !matches!(remove(&self.0), Rest::Running) {
                return;
            }
            // It may take weeks. So it is a thread with little memory, which sleeps until the kernel
            // says that something changed.
            let waiting = std::thread::Builder::new()
                .name("legion-cgroup".to_owned())
                .stack_size(STACK)
                .spawn(move || {
                    let mut empty = 0;
                    while empty < TRIES && matches!(remove(&self.0), Rest::Running) {
                        empty = if wait_for_change(&self.0) {
                            0
                        } else {
                            empty + 1
                        };
                    }
                });
            drop(waiting);
        }
    }

    /// What is left of a group.
    #[derive(Debug)]
    pub(super) enum Rest {
        Nothing,
        /// Something runs in it.
        Running,
        /// Nothing runs in it, and it cannot be taken away.
        Group,
    }

    /// Takes a group away with those below it, which a program may have made in there, as deep as it
    /// liked. Nothing is touched while something runs in it.
    pub(super) fn remove(group: &Path) -> Rest {
        if populated(&fs::read_to_string(group.join(EVENTS)).unwrap_or_default()) {
            return Rest::Running;
        }
        // Each stands before those in it, so they go in the other order.
        let mut below = vec![group.to_owned()];
        let mut looked = 0;
        while let Some(next) = below.get(looked) {
            if let Ok(entries) = fs::read_dir(next) {
                let folder = |entry: &fs::DirEntry| entry.file_type().is_ok_and(|it| it.is_dir());
                below.extend(entries.flatten().filter(folder).map(|entry| entry.path()));
            }
            looked += 1;
        }
        for inner in below.drain(1..).rev() {
            let _ = fs::remove_dir(inner);
        }
        match fs::remove_dir(group) {
            Ok(()) => Rest::Nothing,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Rest::Nothing,
            // Something was moved into it just now.
            Err(error) if error.raw_os_error() == Some(libc::EBUSY) => Rest::Running,
            Err(_) => Rest::Group,
        }
    }

    /// Whether something runs in a group or below it, by its events.
    pub(super) fn populated(events: &str) -> bool {
        events.lines().any(|line| line == "populated 1")
    }

    /// Waits until the last process in the group ended, or until something else makes it worth
    /// looking again. `false` if nothing ran in it already.
    #[allow(unsafe_code)]
    fn wait_for_change(group: &Path) -> bool {
        // The kernel tells of what changed since this file was last read, so it has to be read, and
        // through the same handle.
        let mut text = String::new();
        let events = File::open(group.join(EVENTS))
            .and_then(|mut events| events.read_to_string(&mut text).map(|_| events));
        let (true, Ok(events)) = (populated(&text), events) else {
            std::thread::sleep(Duration::from_millis(10));
            return false;
        };
        let mut wait = libc::pollfd {
            fd: events.as_raw_fd(),
            events: libc::POLLPRI,
            revents: 0,
        };
        let most = i32::try_from(LOOK_AGAIN.as_millis()).unwrap_or(i32::MAX);
        // SAFETY: one structure, which lives until the call returns, as does the file in it.
        unsafe { libc::poll(&raw mut wait, 1, most) };
        true
    }
}

#[cfg(not(target_os = "linux"))]
mod sys {
    use std::convert::Infallible;
    use std::io;
    use std::time::Duration;

    #[derive(Debug)]
    pub(super) struct Group(Infallible);

    pub(super) fn enter(_: &str) -> Option<()> {
        None
    }

    pub(super) fn beside_ours(_: &str) -> Option<Group> {
        None
    }

    impl Group {
        pub(super) fn adopt(&self, _: u32) -> io::Result<()> {
            match self.0 {}
        }

        pub(super) fn kill(&self) -> io::Result<()> {
            match self.0 {}
        }

        pub(super) fn cpu(&self) -> Option<Duration> {
            match self.0 {}
        }

        pub(super) fn remove_when_empty(self) {
            match self.0 {}
        }
    }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use std::fs;
    use std::io::Write as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    use super::*;

    /// Set where the tests below run in a group that systemd has handed over to them.
    const INSIDE: &str = "LEGION_TEST_CGROUP";

    /// Runs the test `inner` of this module, in a group that is already its own.
    fn again(inner: &str) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &format!("cgroup::tests::{inner}"), "--nocapture"])
            .env(INSIDE, "1");
        command
    }

    fn group_of(pid: u32) -> PathBuf {
        sys::find(&fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap()).unwrap()
    }

    /// A program that is moved into `group` before it does anything.
    fn start_in(group: &Subgroup, command: &Command) -> Child {
        let mut child = Command::new("sh")
            .args(["-c", "read go; exec \"$0\" \"$@\""])
            .arg(command.get_program())
            .args(command.get_args())
            .env(INSIDE, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        group.adopt(child.id()).unwrap();
        child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        child
    }

    fn within(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(started.elapsed() < Duration::from_secs(20), "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn processes(group: &Path) -> Vec<u32> {
        fs::read_to_string(group.join("cgroup.procs"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect()
    }

    #[test]
    fn reads_the_own_group() {
        let find = |text: &str| sys::find(text).map(|path| path.to_str().unwrap().to_owned());
        assert_eq!(
            find("0::/system.slice/legion-node.service/node\n").as_deref(),
            Some("/sys/fs/cgroup/system.slice/legion-node.service/node")
        );
        // A system that has both kinds says so in several lines.
        assert_eq!(
            find("12:cpu,cpuacct:/a\n1:name=systemd:/b\n0::/c/d\n").as_deref(),
            Some("/sys/fs/cgroup/c/d")
        );
        assert_eq!(find("12:cpu,cpuacct:/a\n1:name=systemd:/b\n"), None);
        // What lies outside of a container is not ours.
        assert_eq!(find("0::/../other/node\n"), None);
    }

    #[test]
    fn a_name_is_one_step_and_no_file_of_the_kernel() {
        for name in ["node", "call-17", "holder-a2b3c4d5", "call_1"] {
            assert_eq!(sys::one_name(name), Some(name));
        }
        for name in ["", ".", "..", "a/b", "/a", "cgroup.procs", "a b", "a\n"] {
            assert_eq!(sys::one_name(name), None, "{name:?}");
        }
    }

    #[test]
    fn an_empty_group_is_told_from_one_that_runs() {
        assert!(sys::populated("populated 1\nfrozen 0\n"));
        assert!(!sys::populated("populated 0\nfrozen 0\n"));
        assert!(!sys::populated(""));
    }

    /// A program may make as many groups in each other as it likes. They are folders, and are taken
    /// away as such.
    #[test]
    fn many_groups_in_each_other_are_taken_away_with_little_memory() {
        let home = tempfile::tempdir().unwrap();
        let group = home.path().join("call-1");
        for (inside, depth) in [("a/", 1000), ("b/", 3)] {
            fs::create_dir_all(group.join(inside.repeat(depth))).unwrap();
        }
        let top = group.clone();
        let rest = std::thread::Builder::new()
            .stack_size(sys::STACK)
            .spawn(move || sys::remove(&top))
            .unwrap()
            .join()
            .unwrap();
        assert!(matches!(rest, sys::Rest::Nothing), "{rest:?}");
        assert!(!group.exists());
    }

    /// With a controller switched on in the group of the service, systemd before 254 cannot start
    /// the service again while a terminal lives.
    #[test]
    fn nothing_switches_on_a_controller() {
        fn look(folder: &Path, file: &str, found: &mut Vec<String>) {
            for entry in fs::read_dir(folder).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if entry.file_name() != "target" {
                        look(&path, file, found);
                    }
                } else if path.extension().is_some_and(|ending| ending == "rs") {
                    let text = fs::read_to_string(&path).unwrap();
                    found.extend(
                        text.lines()
                            .filter(|line| line.contains(file))
                            .map(|line| format!("{}: {line}", path.display())),
                    );
                }
            }
        }
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut found = Vec::new();
        // Written in two parts, so that this test does not find itself.
        look(crates, concat!("subtree", "_control"), &mut found);
        assert!(found.is_empty(), "{found:#?}");
        look(crates, concat!("cgroup", ".procs"), &mut found);
        assert!(!found.is_empty(), "the search finds nothing at all");
    }

    #[test]
    fn groups_beside_the_one_of_a_service() {
        // The manager of this account hands over a group without asking for more rights. Where there
        // is none, as in most containers, `in_a_group_of_our_own` has to be run in a service by hand.
        let scope = |command: &[&str]| {
            let mut run = Command::new("systemd-run");
            run.args(["--user", "--scope", "--quiet", "--collect"])
                .args(["--property", "Delegate=yes"])
                .arg("--")
                .args(command);
            run
        };
        let works = scope(&["true"])
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !works {
            eprintln!("not tested: no systemd here that hands over a group");
            return;
        }
        let inner = again("in_a_group_of_our_own");
        let words: Vec<&str> = std::iter::once(inner.get_program())
            .chain(inner.get_args())
            .map(|word| word.to_str().unwrap())
            .collect();
        let out = scope(&words).env(INSIDE, "1").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let errors = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{text}{errors}");
        assert!(text.contains("all groups did what they should"), "{text}");
    }

    #[test]
    fn in_a_group_of_our_own() {
        if std::env::var_os(INSIDE).is_none() {
            return;
        }
        let me = std::process::id();
        enter_subgroup("node").unwrap();
        let node = group_of(me);
        assert!(node.ends_with("node"), "{}", node.display());
        let service = node.parent().unwrap().to_owned();
        // As for a guard whose systemd did it already.
        enter_subgroup("node").unwrap();
        assert_eq!(group_of(me), node);

        // A call, and a terminal that something in it opens.
        let call = own_subgroup("call-1").unwrap();
        let out = start_in(&call, &again("in_a_call"))
            .wait_with_output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}");
        let holder = service.join("holder-x");
        let inside = processes(&holder);
        assert_eq!(inside.len(), 1, "{text}");

        // Whoever asks again gets what is there, and can end it.
        let again = own_subgroup("holder-x").unwrap();
        let twice = own_subgroup("holder-x").unwrap();
        assert!(again.cpu().is_some());
        again.kill().unwrap();
        within("the terminal ends", || processes(&holder).is_empty());
        again.remove_when_empty();
        twice.remove_when_empty();
        within("its group goes", || !holder.exists());
        call.remove_when_empty();
        within("the group of the call goes", || {
            !service.join("call-1").exists()
        });

        ends_what_ignores_signals(&service);
        goes_when_the_last_one_ended(&service);

        // A process that is gone, and one that there never is.
        let group = own_subgroup("call-4").unwrap();
        assert!(group.adopt(0).is_err());
        assert!(group.adopt(u32::MAX >> 1).is_err());
        assert!(own_subgroup("../call-5").is_none());
        group.remove_when_empty();

        let control = service.join(concat!("cgroup.subtree", "_control"));
        assert_eq!(fs::read_to_string(control).unwrap().trim(), "");
        println!("all groups did what they should");
    }

    /// The part of a program in `call-1`, which leaves a terminal behind.
    #[test]
    fn in_a_call() {
        if std::env::var_os(INSIDE).is_none() {
            return;
        }
        assert!(group_of(std::process::id()).ends_with("call-1"));
        let holder = own_subgroup("holder-x").unwrap();
        #[allow(clippy::zombie_processes)] // It has to outlive this program.
        let child = start_in(&holder, Command::new("sleep").arg("600"));
        let group = group_of(child.id());
        assert!(group.ends_with("holder-x"), "{}", group.display());
        assert!(!group.to_str().unwrap().contains("call-1"));
    }

    fn ends_what_ignores_signals(service: &Path) {
        let group = own_subgroup("call-2").unwrap();
        let stubborn = "trap '' TERM HUP INT; \
             setsid sh -c \"trap '' TERM; while :; do sleep 600; done\" & \
             sleep 600 & echo up; while :; do sleep 600; done";
        let mut child = start_in(&group, Command::new("sh").args(["-c", stubborn]));
        let path = service.join("call-2");
        within("its children run", || processes(&path).len() >= 4);
        for pid in processes(&path) {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
        std::thread::sleep(Duration::from_millis(300));
        assert!(processes(&path).len() >= 2, "TERM was enough");
        group.kill().unwrap();
        assert!(!child.wait().unwrap().success());
        within("all of it ends", || processes(&path).is_empty());
        group.remove_when_empty();
    }

    fn goes_when_the_last_one_ended(service: &Path) {
        let group = own_subgroup("call-3").unwrap();
        let before = group.cpu().unwrap();
        // Uses a processor, and then makes groups below its own, as a program for containers does, and
        // more of them in each other than any needs.
        let busy = "i=0; while [ $i -lt 200000 ]; do i=$((i+1)); done; mkdir -p \"$1/$2\"; \
             mkdir \"$1/inside\" && echo $$ > \"$1/inside/cgroup.procs\" && echo done; read end";
        let path = service.join("call-3");
        let mut child = Command::new("sh")
            .args(["-c", &format!("read go; {busy}"), "sh"])
            .arg(&path)
            .arg("deep/".repeat(200))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        group.adopt(child.id()).unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"go\n").unwrap();
        within("it moved into a group of its own", || {
            group_of(child.id()).ends_with("call-3/inside")
        });
        let used = group.cpu().unwrap() - before;
        assert!(used > Duration::from_millis(5), "{used:?}");
        group.remove_when_empty();
        std::thread::sleep(Duration::from_millis(200));
        assert!(path.exists(), "taken away under a program that runs");
        drop(input);
        child.wait().unwrap();
        within("both groups go", || !path.exists());
    }
}
