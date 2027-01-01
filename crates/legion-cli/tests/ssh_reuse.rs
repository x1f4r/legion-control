//! Calls that follow each other use one SSH connection, and a connection that died, was forbidden
//! or belongs to somebody else's configuration is never in the way of one.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{Home, Run};
use legion_tools::testing::sshd::{TestSshd, generate_ed25519_keypair, write_known_hosts};

/// `tower`, which reaches `pi` through a real `sshd`.
struct Pair {
    tower: Home,
    pi: Home,
    sshd: TestSshd,
    /// Where the `ssh` on the `PATH` of `tower` writes its arguments, one call to a line.
    calls: PathBuf,
    ssh_config: PathBuf,
}

impl Pair {
    /// `None` where there is no `sshd` to test with.
    fn new() -> Option<Pair> {
        if !common::require_sshd_or_skip("ssh_reuse") {
            return None;
        }
        // A socket's path has to be short, which one under the target directory is not.
        let tower = Home::new_short();
        let pi = Home::new_strict();
        let keys = pi.home().join("authorized_keys");
        let pi_home = pi.legion_home();
        let sshd = TestSshd::start(keys.clone(), &[("LEGION_HOME", pi_home.to_str().unwrap())])
            .expect("a throwaway sshd")?;
        let id = tower.home().join("id");
        let public = generate_ed25519_keypair(sshd.ssh_keygen_bin(), &id, "tower").unwrap();
        std::fs::write(&keys, public).unwrap();
        let known_hosts = tower.home().join("known_hosts");
        write_known_hosts(
            &known_hosts,
            sshd.host(),
            sshd.port(),
            &[sshd.host_key_line().to_owned()],
        )
        .unwrap();

        let ssh_config = tower.home().join("ssh_config");
        std::fs::write(
            &ssh_config,
            format!(
                "Host pi other\n  HostName {}\n  Port {}\n  User {}\n  IdentityFile {}\n  \
                 IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile none\n",
                sshd.host(),
                sshd.port(),
                sshd.user(),
                id.display(),
                known_hosts.display()
            ),
        )
        .unwrap();
        let bin = tower.home().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let calls = tower.home().join("calls");
        let ssh = bin.join("ssh");
        std::fs::write(
            &ssh,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\n[ ! -f '{}' ] || . '{1}'\n\
                 exec '{}' -F '{}' \"$@\"\n",
                calls.display(),
                bin.join("first").display(),
                sshd.ssh_bin().display(),
                ssh_config.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = env!("CARGO_BIN_EXE_legion");
        tower.write_config("node.toml", "name = \"tower\"\n");
        pi.write_config("node.toml", "name = \"pi\"\n");
        tower.write_config("fleet.toml", &fleet_of(program));
        Some(Pair {
            tower,
            pi,
            sshd,
            calls,
            ssh_config,
        })
    }

    fn legion(&self, args: &[&str]) -> Run {
        self.legion_with_agent(args, "")
    }

    fn legion_with_agent(&self, args: &[&str], agent: &str) -> Run {
        self.tower.run_command(&mut self.command(args, agent), "")
    }

    fn command(&self, args: &[&str], agent: &str) -> Command {
        let bin = self.tower.home().join("bin");
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let mut command = self.tower.command(args);
        command.env("PATH", path).env("SSH_AUTH_SOCK", agent);
        command
    }

    /// Lets `legion` on `pi` start only after a banner and so many seconds.
    fn start_slowly(&self, seconds: u32) {
        let slow = self.pi.home().join("slow");
        let program = env!("CARGO_BIN_EXE_legion");
        std::fs::write(
            &slow,
            format!("#!/bin/sh\necho Welcome\nsleep {seconds}\nexec '{program}' \"$@\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        self.tower.write_config(
            "fleet.toml",
            &format!(
                "[machines.pi]\nssh = \"pi\"\nprogram = \"{}\"\n",
                slow.display()
            ),
        );
    }

    /// Calls a tool on `pi`.
    fn ask(&self) {
        let run = self.legion(&["meta.whoami", "--on", "pi", "--json"]);
        assert_eq!(
            run.code,
            0,
            "{}{}\n{}",
            run.stdout,
            run.stderr,
            self.sshd.logs()
        );
        assert_eq!(run.json()["node"], "pi");
    }

    /// Copies a file with `text` in it to `pi`.
    fn copy(&self, text: &str) {
        let from = self.tower.home().join("hello.txt");
        let to = self.pi.home().join("hello.txt");
        std::fs::write(&from, text).unwrap();
        let run = self.legion(&[
            "cp",
            from.to_str().unwrap(),
            &format!("pi:{}", to.display()),
        ]);
        assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
        assert_eq!(std::fs::read_to_string(to).unwrap(), text);
    }

    /// Whether the `ssh` used here understands its configuration.
    fn reads_config(&self) -> bool {
        let question = Command::new(self.sshd.ssh_bin())
            .arg("-F")
            .arg(&self.ssh_config)
            .args(["-G", "pi"])
            .output()
            .unwrap();
        question.status.success()
    }

    /// How many connections `sshd` has let in.
    fn connections(&self) -> usize {
        self.sshd.logs().matches("Accepted publickey").count()
    }

    fn sockets(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.tower.state().join("ssh"))
            .map(|dir| {
                dir.map(|entry| entry.unwrap().path())
                    .filter(|path| {
                        let kind = std::fs::symlink_metadata(path).unwrap().file_type();
                        std::os::unix::fs::FileTypeExt::is_socket(&kind)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The names of connections that were given up.
    fn given_up(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.tower.state().join("ssh"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_dir())
            .collect()
    }

    /// Makes the connections look as old as the century, and so the names that were given up.
    fn age(&self) {
        for socket in self.sockets().into_iter().chain(self.given_up()) {
            let touched = Command::new("touch")
                .args(["-t", "200001010000"])
                .arg(&socket)
                .status()
                .unwrap();
            assert!(touched.success());
        }
    }

    /// The processes that hold a connection of this test open.
    fn holders(&self) -> Vec<String> {
        let needle = format!("ssh: {}", self.tower.state().join("ssh").display());
        processes(|args| args.starts_with(&needle))
    }

    /// Stops what `sshd` runs for the connections there are, as if the network were gone.
    fn silence(&self) -> Silent {
        let silent = Silent(processes_of(&self.sshd.pid().to_string()));
        assert!(!silent.0.is_empty());
        Pair::signal("-STOP", &silent.0);
        silent
    }

    fn signal(signal: &str, pids: &[String]) {
        for pid in pids {
            let _ = Command::new("kill").args([signal, pid]).status();
        }
    }
}

/// Both names for `pi`, where `program` is `legion`.
fn fleet_of(program: &str) -> String {
    format!(
        "[machines.pi]\nssh = \"pi\"\nprogram = \"{program}\"\n\
         [machines.other]\nssh = \"other\"\nprogram = \"{program}\"\n"
    )
}

/// Stopped processes, which go on once this is dropped, so that none is left behind.
struct Silent(Vec<String>);

impl Drop for Silent {
    fn drop(&mut self) {
        Pair::signal("-CONT", &self.0);
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        Pair::signal("-KILL", &self.holders());
    }
}

/// The ids of the processes whose command line `wanted` accepts.
fn processes(wanted: impl Fn(&str) -> bool) -> Vec<String> {
    let listed = Command::new("ps")
        .args(["-axo", "pid=,args="])
        .output()
        .unwrap();
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| line.trim().split_once(' '))
        .filter(|(_, args)| wanted(args.trim()))
        .map(|(pid, _)| pid.to_owned())
        .collect()
}

fn wait_until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < deadline, "gave up waiting until {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn group_of(pid: &str) -> String {
    let listed = Command::new("ps")
        .args(["-o", "pgid=", "-p", pid])
        .output()
        .unwrap();
    String::from_utf8_lossy(&listed.stdout).trim().to_owned()
}

fn mode(path: &Path) -> u32 {
    std::fs::symlink_metadata(path)
        .unwrap()
        .permissions()
        .mode()
        & 0o777
}

#[test]
fn calls_and_copies_that_follow_each_other_connect_once_each() {
    let Some(pair) = Pair::new() else { return };
    for _ in 0..4 {
        pair.ask();
    }
    assert_eq!(pair.connections(), 1, "{}", pair.sshd.logs());
    // A configuration can depend on the command, so it is part of the question.
    let calls = std::fs::read_to_string(&pair.calls).unwrap();
    let question = calls.lines().next().unwrap();
    assert!(
        question.starts_with("-vv -G ") && question.contains("legion rpc"),
        "{calls}"
    );

    // Bulk data has a connection of its own.
    for round in 0..3 {
        pair.copy(&format!("hello {round}"));
    }
    assert_eq!(pair.connections(), 2, "{}", pair.sshd.logs());
    assert_eq!(mode(&pair.tower.state().join("ssh")), 0o700);
    for socket in pair.sockets() {
        // Nobody is let in by the mark that `legion stream` greets there.
        assert_eq!(mode(&socket) & !0o010, 0o600, "{}", socket.display());
    }

    // Ctrl-C in the terminal of whoever connected first reaches their process group only.
    let own_group = group_of(&std::process::id().to_string());
    for holder in pair.holders() {
        assert_ne!(group_of(&holder), own_group);
    }
}

/// `ssh` takes the line with which `pi` asks whether the file is still wanted, whether or not anybody
/// reads it, so a copy that is cancelled must not leave it running.
#[test]
fn a_cancelled_copy_leaves_the_old_file_and_the_connection() {
    let Some(pair) = Pair::new() else { return };
    if !pair.reads_config() {
        return;
    }
    // Less than what the other ends of a cancelled transfer get to clean up.
    let (program, waits) = (pair.pi.home().join("program"), pair.pi.home().join("waits"));
    let text = format!(
        "#!/bin/sh\n[ ! -f '{}' ] || export LEGION_TEST_PUT_PLACE_DELAY_MS=1800\nexec '{}' \"$@\"\n",
        waits.display(),
        env!("CARGO_BIN_EXE_legion")
    );
    std::fs::write(&program, text).unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    pair.tower
        .write_config("fleet.toml", &fleet_of(program.to_str().unwrap()));
    pair.copy("old");
    std::fs::write(&waits, "").unwrap();
    let (holders, connections) = (pair.holders(), pair.connections());

    let (from, to) = (
        pair.tower.home().join("hello.txt"),
        pair.pi.home().join("hello.txt"),
    );
    std::fs::write(&from, "new").unwrap();
    let to_pi = format!("pi:{}", to.display());
    let mut copy = pair
        .command(&["cp", from.to_str().unwrap(), &to_pi], "")
        .spawn()
        .unwrap();
    let partial = pair.pi.home().join("hello.txt.legion-part");
    let ended = || {
        pair.pi
            .audit()
            .iter()
            .filter(|line| line["tool"] == "stream.put")
            .count()
    };
    let before = ended();
    wait_until("it has arrived", || {
        std::fs::read(&partial).is_ok_and(|sent| sent == b"new")
    });
    Pair::signal("-INT", &[copy.id().to_string()]);
    assert!(!copy.wait().unwrap().success());
    wait_until("the other end has stopped", || ended() > before);
    assert_eq!(std::fs::read_to_string(&to).unwrap(), "old");
    assert_eq!(std::fs::read_to_string(&partial).unwrap(), "new");
    assert_eq!(pair.holders(), holders);
    std::fs::remove_file(&waits).unwrap();
    pair.copy("new");
    assert_eq!(pair.connections(), connections);
}

#[test]
fn other_names_keys_and_settings_do_not_share() {
    let Some(pair) = Pair::new() else { return };
    pair.ask();
    // `other` resolves to the same address, but what `ssh` was asked for is not the same.
    let run = pair.legion(&["meta.whoami", "--on", "other", "--json"]);
    assert!(run.stdout.contains("pi"), "{}{}", run.stdout, run.stderr);
    assert_eq!(pair.connections(), 2, "{}", pair.sshd.logs());

    // Another agent may hold other keys.
    let whoami = ["meta.whoami", "--on", "pi", "--json"];
    for _ in 0..2 {
        let run = pair.legion_with_agent(&whoami, "/nonexistent/agent");
        assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
        assert_eq!(pair.connections(), 3, "{}", pair.sshd.logs());
    }

    // A relative name is another agent in another directory.
    for _ in 0..2 {
        let run = pair.legion_with_agent(&whoami, "agent");
        assert_eq!(run.code, 0, "{}{}", run.stdout, run.stderr);
    }
    assert_eq!(pair.connections(), 5, "{}", pair.sshd.logs());

    // The name again, after its configuration changed.
    let config = std::fs::read_to_string(&pair.ssh_config).unwrap();
    std::fs::write(
        &pair.ssh_config,
        format!("{config}  HostKeyAlias renamed\n"),
    )
    .unwrap();
    let run = pair.legion(&whoami);
    assert_ne!(
        run.code, 0,
        "the host key is not known under that name: {}",
        run.stdout
    );
}

#[test]
fn a_dead_connection_is_replaced_within_the_call() {
    for work in [Pair::ask, |pair: &Pair| pair.copy("hello")] {
        let Some(pair) = Pair::new() else { return };
        work(&pair);
        // The first copy also asks what the machine is, over the connection for calls.
        let before = pair.connections();
        let made = || pair.connections() - before;

        // The other end is gone, as after a restart.
        let sessions = || processes_of(&pair.sshd.pid().to_string());
        Pair::signal("-KILL", &sessions());
        work(&pair);
        work(&pair);
        assert_eq!(made(), 1, "{}", pair.sshd.logs());

        // The network is gone without a word: what was sent is never answered.
        let silent = pair.silence();
        work(&pair);
        drop(silent);
        // The one that helped out was not shared, and the next is again.
        work(&pair);
        work(&pair);
        assert_eq!(made(), 3, "{}", pair.sshd.logs());

        // This end was killed and left its socket behind.
        Pair::signal("-KILL", &pair.holders());
        assert!(!pair.sockets().is_empty());
        work(&pair);
        work(&pair);
        assert_eq!(made(), 4, "{}", pair.sshd.logs());
    }
}

#[test]
fn a_caller_that_is_stopped_while_it_waits_warns_the_next() {
    // A time limit ends a hook with `TERM`, which `legion` takes as a wish to cancel the call.
    for signal in ["-KILL", "-TERM", "-INT"] {
        let Some(pair) = Pair::new() else { return };
        pair.ask();
        let silent = pair.silence();
        let mut caller = pair
            .command(&["meta.whoami", "--on", "pi"], "")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let [socket] = &pair.sockets()[..] else {
            panic!("{:?}", pair.sockets())
        };
        let started = std::time::Instant::now();
        while mode(socket) == 0o600 && started.elapsed().as_secs() < 30 {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Pair::signal(signal, &[caller.id().to_string()]);
        caller.wait().unwrap();
        // Nobody else may open it all the same.
        assert_eq!(mode(socket), 0o700, "{signal}");
        assert_eq!(pair.sockets(), std::slice::from_ref(socket), "{signal}");
        pair.ask();
        assert!(
            std::fs::symlink_metadata(socket).unwrap().is_dir(),
            "{signal}: it was given up"
        );
        drop(silent);
    }
}

#[test]
fn a_machine_that_is_slow_to_answer_keeps_its_connection() {
    let Some(pair) = Pair::new() else { return };
    // Longer than a connection that was there is waited for alone.
    pair.start_slowly(3);
    pair.ask();
    let holders = pair.holders();
    assert_eq!(holders.len(), 1);
    pair.ask();
    assert_eq!(pair.holders(), holders);
    assert_eq!(pair.sockets().len(), 1);
}

#[test]
fn a_machine_without_legion_does_not_collect_connections() {
    let Some(pair) = Pair::new() else { return };
    let broken = pair.pi.home().join("broken");
    let program = env!("CARGO_BIN_EXE_legion");
    let install = |script: &str| {
        std::fs::write(&broken, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    install(&format!("exec '{program}' \"$@\""));
    pair.tower
        .write_config("fleet.toml", &fleet_of(broken.to_str().unwrap()));
    pair.ask();
    pair.copy("hello");
    let holders = pair.holders();
    let from = pair.tower.home().join("hello.txt");
    // At once, after the next caller is warned, and after a new connection is tried beside it.
    for seconds in ["0", "0", "0", "0.8", "0.8", "0.8", "3"] {
        install(&format!("sleep {seconds}\nexit 127"));
        let run = pair.legion(&["meta.whoami", "--on", "pi"]);
        assert_ne!(run.code, 0, "{}", run.stdout);
        let run = pair.legion(&["cp", from.to_str().unwrap(), "pi:/nonexistent/hello"]);
        assert_ne!(run.code, 0, "{}", run.stdout);
        for socket in pair.sockets() {
            assert_eq!(
                mode(&socket) & 0o100,
                0,
                "nobody is warned of a good connection"
            );
        }
    }
    assert_eq!(pair.holders(), holders);
    assert!(pair.given_up().is_empty());

    // It is installed again, and the connections are as good as before.
    install(&format!("exec '{program}' \"$@\""));
    let before = pair.connections();
    pair.ask();
    pair.copy("hello again");
    assert_eq!(pair.connections(), before, "{}", pair.sshd.logs());
}

#[test]
fn what_the_old_connection_said_counts_if_the_new_one_is_silent() {
    let Some(pair) = Pair::new() else { return };
    pair.ask();
    let holders = pair.holders();
    // The machine runs another system than it did, so what was right for it fails there, and no
    // new connection to find that out is to be had in time.
    std::fs::write(
        pair.tower.home().join("bin/first"),
        "case \"$*\" in\n\
         *' -G '*) ;;\n\
         *ControlMaster*'sh -c'*) sleep 3; exit 127 ;;\n\
         *'sh -c'*) exec sleep 60 ;;\n\
         esac\n",
    )
    .unwrap();
    pair.ask();
    assert_eq!(pair.holders(), holders);
}

#[test]
fn a_refusal_is_told_although_the_old_connection_still_works() {
    let Some(pair) = Pair::new() else { return };
    pair.ask();
    let fleet = fleet_of(env!("CARGO_BIN_EXE_legion")).replace("ssh =", "os = \"unix\"\nssh =");
    pair.tower.write_config("fleet.toml", &fleet);
    std::fs::write(
        pair.tower.home().join("bin/first"),
        "case \"$*\" in\n\
         *' -G '*) ;;\n\
         *ControlMaster*'sh -c'*) read -r hello; exit 127 ;;\n\
         *'sh -c'*) read -r hello; echo 'Permission denied (publickey).' >&2; exit 255 ;;\n\
         esac\n",
    )
    .unwrap();
    let run = pair.legion(&["meta.whoami", "--on", "pi"]);
    let said = format!("{}{}", run.stdout, run.stderr);
    assert_ne!(run.code, 0, "{said}");
    assert!(
        said.contains("127")
            && said.contains(". A new connection failed too: ")
            && said.contains("Permission denied"),
        "{said}"
    );
}

#[test]
fn a_command_in_the_configuration_that_does_not_end_is_not_waited_for() {
    let Some(pair) = Pair::new() else { return };
    std::fs::write(
        pair.tower.home().join("bin/first"),
        "case \"$*\" in *' -G '*) trap '' TERM; sleep 30 ;; esac\n",
    )
    .unwrap();
    // It gets two seconds. Waiting until it ends would take two more, each time, while a busy
    // machine is slow only now and then.
    let quickest = (0..3)
        .map(|_| {
            let started = std::time::Instant::now();
            pair.ask();
            started.elapsed()
        })
        .min()
        .unwrap();
    assert!(quickest.as_secs_f64() < 3.8, "{quickest:?}");
    let question = |line: &str| line.contains(pair.calls.parent().unwrap().to_str().unwrap());
    assert!(processes(|line| question(line) && line.contains(" -G ")).is_empty());
}

#[test]
fn a_copy_waits_for_the_connection_that_answers_first() {
    let Some(pair) = Pair::new() else { return };
    pair.start_slowly(0);
    pair.copy("hello");
    let holders = pair.holders();
    // Longer than a connection may take to be made, which this one was long ago.
    pair.start_slowly(11);
    let before = pair.connections();
    pair.copy("hello again");
    let after = pair.connections();
    assert!(after > before, "no new one was tried");
    assert_eq!(pair.holders(), holders);
    pair.start_slowly(0);
    pair.copy("and again");
    assert_eq!(pair.connections(), after, "{}", pair.sshd.logs());
}

#[test]
fn a_legion_from_before_the_greeting_is_refused_as_soon_as_without_reuse() {
    let Some(pair) = Pair::new() else { return };
    // It waits for the header before it says anything, and then does not say what it speaks.
    let old = pair.pi.home().join("old");
    let program = env!("CARGO_BIN_EXE_legion");
    let script = format!(
        "#!/bin/sh\n[ \"$1\" = stream ] || exec '{program}' \"$@\"\n\
         read -r header\necho '{{\"ready\": true}}'\ncat > /dev/null\n"
    );
    std::fs::write(&old, script).unwrap();
    std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Another program greets there, which says nothing about this one.
    pair.copy("hello");
    pair.tower
        .write_config("fleet.toml", &fleet_of(old.to_str().unwrap()));
    let from = pair.tower.home().join("hello.txt");
    std::fs::write(&from, "hello").unwrap();
    let to = format!("pi:{}", pair.pi.home().join("hello.txt").display());
    let streams = || {
        let calls = std::fs::read_to_string(&pair.calls).unwrap_or_default();
        let is_stream = |line: &&str| line.contains(" stream") && !line.contains(" -G ");
        calls.lines().filter(is_stream).count()
    };
    let said_by = |run: &Run| format!("{}{}", run.stdout, run.stderr);
    let mut said = Vec::new();
    let mut opened = Vec::new();
    for _ in 0..3 {
        let before = streams();
        let run = pair.legion(&["cp", from.to_str().unwrap(), &to]);
        assert_ne!(run.code, 0, "{}", run.stdout);
        assert!(
            said_by(&run).contains("which stream protocol it speaks"),
            "{}{}",
            run.stdout,
            run.stderr
        );
        said.push(said_by(&run));
        opened.push(streams() - before);
    }
    // None is waited for, which would show as a second one beside it.
    assert_eq!(opened, [opened[0]; 3]);
    assert_eq!(said[0], said[1]);
    let sockets = pair.sockets();
    let greeted = sockets.iter().filter(|path| mode(path) != 0o600).count();
    assert_eq!(greeted, 1, "only where the other program did");
    assert!(pair.given_up().is_empty());

    // It is updated. What the old one left is not used, and the next one is.
    pair.tower.write_config("fleet.toml", &fleet_of(program));
    pair.copy("hello");
}

#[test]
fn calls_go_through_where_no_socket_can_be_made() {
    let Some(pair) = Pair::new() else { return };
    let dir = pair.tower.state().join("ssh");
    let shared = || {
        std::fs::read_to_string(&pair.calls)
            .unwrap()
            .contains("ControlMaster")
    };
    std::fs::create_dir_all(pair.tower.state()).unwrap();
    std::fs::write(&dir, "").unwrap();
    pair.ask();
    pair.copy("hello");
    assert!(!shared(), "asked for a connection in a file");
    std::fs::remove_file(&dir).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    // Root can write anywhere.
    let can_write = std::fs::write(dir.join("probe"), "").is_ok();
    pair.ask();
    pair.copy("hello");
    assert!(
        can_write || !shared(),
        "asked for a connection that cannot be shared"
    );
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn callers_that_find_the_same_dead_connection_all_get_through() {
    let Some(pair) = Pair::new() else { return };
    pair.ask();
    let silent = pair.silence();
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| pair.ask());
        }
    });
    drop(silent);
    // What they leave behind is a connection that is good, or none.
    pair.ask();
    let made = pair.connections();
    pair.ask();
    assert_eq!(pair.connections(), made, "{}", pair.sshd.logs());
}

#[test]
fn a_key_that_was_removed_is_noticed_once_the_connection_is_old() {
    let Some(pair) = Pair::new() else { return };
    pair.ask();
    pair.age();
    pair.ask();
    assert_eq!(pair.connections(), 2, "{}", pair.sshd.logs());
    let given_up = pair.given_up();
    assert_eq!(given_up.len(), 1);

    std::fs::write(pair.pi.home().join("authorized_keys"), "").unwrap();
    pair.age();
    let run = pair.legion(&["meta.whoami", "--on", "pi", "--json"]);
    assert_ne!(run.code, 0, "{}", run.stdout);
    assert_eq!(pair.connections(), 2, "{}", pair.sshd.logs());
    // Names do not pile up, even if there is always a connection when somebody looks.
    assert!(!given_up[0].exists() && !pair.given_up().is_empty());
}

/// The children of `parent` and theirs.
fn processes_of(parent: &str) -> Vec<String> {
    let listed = Command::new("ps")
        .args(["-axo", "pid=,ppid="])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&listed.stdout).into_owned();
    let mut found = vec![parent.to_owned()];
    let mut next = 0;
    while next < found.len() {
        for line in text.lines() {
            let mut ids = line.split_whitespace();
            if let (Some(pid), Some(of)) = (ids.next(), ids.next())
                && of == found[next]
            {
                found.push(pid.to_owned());
            }
        }
        next += 1;
    }
    found.split_off(1)
}

#[test]
fn nothing_is_shared_where_it_was_switched_off_or_set_up_already() {
    let Some(pair) = Pair::new() else { return };
    pair.tower
        .write_config("node.toml", "name = \"tower\"\n[ssh]\nreuse = false\n");
    pair.ask();
    pair.ask();
    assert_eq!(pair.connections(), 2, "{}", pair.sshd.logs());
    assert!(pair.sockets().is_empty());
    pair.tower.write_config("node.toml", "name = \"tower\"\n");

    let config = std::fs::read_to_string(&pair.ssh_config).unwrap();
    // `ssh` does not say all of this one.
    let long = format!(
        "Match user \"*\" host pi,{} LocalNetwork 192.0.2.0/24\n  Port 1",
        "a,".repeat(490) + "a"
    );
    for own in [
        "ControlPath ~/mine-%C",
        "ControlMaster auto\n  ControlPath none",
        "LocalForward 127.0.0.1:1 127.0.0.1:1",
        "ForwardAgent yes",
        "IdentityFile ${HOME}/another",
        "PermitLocalCommand yes\n  LocalCommand true",
        // What it says can be another thing by the time of the connection.
        "Match exec \"sleep 1.2\"\n  Port 1",
        "Match LocalNetwork 192.0.2.0/24\n  Port 1",
        "Match Local\"Network\" 192.0.2.0/24\n  Port 1",
        &long,
    ] {
        std::fs::write(&pair.ssh_config, format!("{config}  {own}\n")).unwrap();
        // An `ssh` from before 2023 does not know `LocalNetwork` and refuses to connect at all.
        if own.contains("192.0.2.0/24") && !pair.reads_config() {
            continue;
        }
        std::fs::write(&pair.calls, "").unwrap();
        pair.ask();
        let calls = std::fs::read_to_string(&pair.calls).unwrap();
        assert!(calls.contains("-G"), "{calls}");
        assert!(!calls.contains("ControlMaster"), "{own}: {calls}");
        // However long the question took, there is as much time to connect as without it.
        let connects = calls.lines().filter(|call| !call.contains("-G"));
        assert!(
            connects.clone().count() > 0
                && connects
                    .clone()
                    .all(|call| call.contains("ConnectTimeout=10")),
            "{own}: {calls}"
        );
    }
}
