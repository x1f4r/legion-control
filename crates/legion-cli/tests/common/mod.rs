//! Runs the built `legion` binary inside a temporary directory of its own: `LEGION_HOME` and the home
//! directory both point into it, so nothing a test does reaches the real configuration.

#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitCode, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a test waits for a line before calling the binary stuck.
pub const PATIENCE: Duration = Duration::from_secs(60);

/// Gives the push a change to the devices or favourites makes by itself longer than the product's
/// 5 s for each machine. A push that reaches its machine takes no longer for it, and one on a
/// loaded machine is not cut off while the processes at the other end are still starting.
pub const PUSH_TIMEOUT: (&str, &str) = ("LEGION_TEST_PUSH_TIMEOUT_S", "60");

/// The same for each system of a machine that has several, which has 4 s to answer.
pub const SYSTEM_TIMEOUT: (&str, &str) = ("LEGION_TEST_SYSTEM_TIMEOUT_S", "60");

pub struct Home {
    dir: tempfile::TempDir,
}

/// What one run of the binary came to.
pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    /// stdout as the one JSON value it should be.
    pub fn json(&self) -> Value {
        serde_json::from_str(self.stdout.trim()).unwrap_or_else(|error| {
            panic!(
                "stdout is not JSON ({error}):\n{}\nstderr:\n{}",
                self.stdout, self.stderr
            )
        })
    }
}

impl Home {
    pub fn new() -> Home {
        Self::new_from(tempfile::tempdir().unwrap())
    }

    /// Creates a `Home` under a directory with no group-/world-writable ancestors (preferring
    /// Cargo's `CARGO_TARGET_TMPDIR` over `/tmp`), so real `sshd` with `StrictModes yes` accepts
    /// `AuthorizedKeysFile` paths inside it on runners where `/tmp` is `1777`.
    pub fn new_strict() -> Home {
        let dir = if let Some(base) = option_env!("CARGO_TARGET_TMPDIR") {
            let base_path = PathBuf::from(base);
            std::fs::create_dir_all(&base_path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ =
                    std::fs::set_permissions(&base_path, std::fs::Permissions::from_mode(0o700));
            }
            tempfile::tempdir_in(&base_path).unwrap()
        } else {
            tempfile::tempdir().unwrap()
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700));
        }
        Self::new_from(dir)
    }

    /// A home with a path so short that a socket in its state directory can be bound, which one in
    /// the temporary directory of macOS cannot.
    #[cfg(unix)]
    pub fn new_short() -> Home {
        Self::new_from(tempfile::tempdir_in("/tmp").unwrap())
    }

    fn new_from(dir: tempfile::TempDir) -> Home {
        legion_os::detach::let_children_detach_for_test();
        let home = Home { dir };
        std::fs::create_dir_all(home.home().join("projects").join("app")).unwrap();
        std::fs::create_dir_all(home.home().join(".ssh")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(home.home(), std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(
                home.home().join(".ssh"),
                std::fs::Permissions::from_mode(0o700),
            );
        }
        home
    }

    /// The directory `~` stands for.
    pub fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    /// What `LEGION_HOME` is set to.
    pub fn legion_home(&self) -> PathBuf {
        self.dir.path().join("legion")
    }

    pub fn state(&self) -> PathBuf {
        self.legion_home().join("state")
    }

    pub fn write_config(&self, name: &str, text: &str) {
        let config = self.dir.path().join("legion").join("config");
        std::fs::create_dir_all(&config).unwrap();
        legion_core::config::write_atomically(&config.join(name), text.as_bytes()).unwrap();
    }

    /// The audit log, one value per line.
    pub fn audit(&self) -> Vec<Value> {
        std::fs::read_to_string(self.state().join("audit.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_legion"));
        command
            .args(args)
            .env("LEGION_HOME", self.dir.path().join("legion"))
            .env("HOME", self.home())
            .env("USERPROFILE", self.home())
            .env(PUSH_TIMEOUT.0, PUSH_TIMEOUT.1)
            .env(SYSTEM_TIMEOUT.0, SYSTEM_TIMEOUT.1)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_STATE_HOME")
            .current_dir(self.dir.path());
        command
    }

    pub fn run(&self, args: &[&str]) -> Run {
        self.run_with_stdin(args, "")
    }

    /// Runs `meta.doctor`, and again for up to [`PATIENCE`] while `cut_off` finds in its checks that
    /// it gave up on something, for which its 5 s can be too short when processes start slowly.
    pub fn doctor(&self, args: &[&str], cut_off: impl Fn(&[Value]) -> bool) -> Run {
        let deadline = Instant::now() + PATIENCE;
        loop {
            let run = self.run(&[&["meta.doctor"], args].concat());
            if run.code != 0
                || !cut_off(run.json()["checks"].as_array().unwrap())
                || Instant::now() > deadline
            {
                return run;
            }
        }
    }

    pub fn run_with_stdin(&self, args: &[&str], stdin: &str) -> Run {
        self.run_command(&mut self.command(args), stdin)
    }

    /// Runs a command from [`Home::command`] that was changed since.
    pub fn run_command(&self, command: &mut Command, stdin: &str) -> Run {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.as_bytes())
            .unwrap();
        let Output {
            status,
            stdout,
            stderr,
        } = child.wait_with_output().unwrap();
        Run {
            code: status.code().unwrap_or(-1),
            stdout: String::from_utf8(stdout).unwrap(),
            stderr: String::from_utf8(stderr).unwrap(),
        }
    }

    /// One `legion rpc` for a test that makes many calls here.
    pub fn caller(&self) -> Caller {
        Caller {
            session: self.session(&[]),
            calls: 0,
        }
    }

    /// `legion rpc` with these arguments, ready to be talked to.
    pub fn session(&self, args: &[&str]) -> Session {
        let mut full = vec!["rpc"];
        full.extend_from_slice(args);
        self.session_from(&mut self.command(&full))
    }

    /// The session a paired device has: `legion rpc` behind the command its key is limited to.
    pub fn device_session(&self, principal: &str, device: &str, pairing: &str) -> Session {
        let root = self.legion_home().to_string_lossy().into_owned();
        let mut command = self.command(&[
            "gate",
            "--as",
            principal,
            "--device",
            device,
            "--pairing",
            pairing,
            "--home",
            &root,
        ]);
        self.session_from(command.env("SSH_ORIGINAL_COMMAND", "legion rpc"))
    }

    fn session_from(&self, command: &mut Command) -> Session {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        // A thread reads, so a test can wait for a line with a deadline instead of hanging.
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Session {
            child,
            stdin,
            lines,
        }
    }
}

/// A running `legion rpc`.
pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
}

impl Session {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "legion rpc did not exit within {timeout:?}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin is already closed");
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    pub fn send_json(&mut self, value: &Value) {
        self.send(&value.to_string());
    }

    /// The next line the session writes, as JSON.
    pub fn next(&mut self) -> Value {
        let line = self
            .lines
            .recv_timeout(PATIENCE)
            .unwrap_or_else(|error| panic!("no line from legion rpc: {error}"));
        serde_json::from_str(line.trim_end())
            .unwrap_or_else(|error| panic!("{line:?} is not JSON: {error}"))
    }

    /// Lines until one is the reply to `id`, returning it and the notifications seen on the way.
    pub fn reply_to(&mut self, id: &Value) -> (Value, Vec<Value>) {
        let mut seen = Vec::new();
        loop {
            let message = self.next();
            if message.get("id") == Some(id) && message.get("method").is_none() {
                return (message, seen);
            }
            seen.push(message);
        }
    }

    /// Closes stdin and waits for the process to end, returning its exit code.
    pub fn finish(&mut self) -> i32 {
        drop(self.stdin.take());
        let deadline = std::time::Instant::now() + PATIENCE;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            if std::time::Instant::now() > deadline {
                let _ = self.child.kill();
                panic!("legion rpc did not end after its input did");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// What is left on stdout once the process has ended: every line up to the end of the output.
    pub fn rest(&self) -> Vec<String> {
        let mut rest = Vec::new();
        while let Ok(line) = self.lines.recv_timeout(PATIENCE) {
            rest.push(line);
        }
        rest
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Makes calls on a node through one `legion rpc` that stays open.
///
/// The tools and their answers are the ones the command line gives, without a process and new
/// connections to the other nodes for each call. On Windows starting processes is most of what a
/// test of several calls costs.
pub struct Caller {
    session: Session,
    calls: u64,
}

impl Caller {
    /// Calls a tool as the owner. The outcome is as the command line has it: exit code 0 and the
    /// result, or 1 and the error object.
    pub fn call(&mut self, tool: &str, args: Value) -> Run {
        self.ask(json!({"tool": tool, "args": args}))
    }

    /// The same, as another principal, which is `--as` on the command line.
    pub fn call_as(&mut self, principal: &str, tool: &str, args: Value) -> Run {
        self.ask(json!({"tool": tool, "args": args, "as": principal}))
    }

    /// Makes the call that `legion` with these arguments would make: a tool, `key=value` pairs, and
    /// `--as` and `--on`. As there, a value that parses as JSON is JSON and any other is text.
    pub fn run(&mut self, args: &[&str]) -> Run {
        let (tool, mut rest) = args.split_first().expect("a tool");
        let mut params = json!({"tool": tool, "args": {}});
        while let Some((arg, after)) = rest.split_first() {
            rest = after;
            if let Some(option) = arg.strip_prefix("--") {
                assert!(matches!(option, "as" | "on"), "{arg} is not for a call");
                let (value, after) = rest.split_first().expect("a value");
                params[option] = json!(value);
                rest = after;
            } else {
                let (key, value) = arg.split_once('=').expect("key=value");
                params["args"][key] = serde_json::from_str(value).unwrap_or_else(|_| json!(value));
            }
        }
        self.ask(params)
    }

    /// Calls a tool as the owner and returns the notifications that came before the outcome too.
    pub fn watch(&mut self, tool: &str, args: Value) -> (Run, Vec<Value>) {
        let id = self.send(json!({"tool": tool, "args": args}));
        let (reply, seen) = self.session.reply_to(&json!(id));
        (outcome(&reply), seen)
    }

    /// Makes these calls at once and returns their outcomes in the same order.
    pub fn call_all(&mut self, calls: Vec<(&str, Value)>) -> Vec<Run> {
        let first = self.calls + 1;
        for (tool, args) in calls {
            self.send(json!({"tool": tool, "args": args}));
        }
        let mut outcomes: Vec<Option<Run>> = (first..=self.calls).map(|_| None).collect();
        while outcomes.iter().any(Option::is_none) {
            let message = self.session.next();
            if let Some(id) = message["id"].as_u64()
                && id >= first
            {
                outcomes[usize::try_from(id - first).unwrap()] = Some(outcome(&message));
            }
        }
        outcomes.into_iter().flatten().collect()
    }

    /// Closes the session's input and waits for it to end, returning its exit code.
    pub fn finish(&mut self) -> i32 {
        self.session.finish()
    }

    fn ask(&mut self, params: Value) -> Run {
        let id = self.send(params);
        outcome(&self.session.reply_to(&json!(id)).0)
    }

    fn send(&mut self, params: Value) -> u64 {
        self.calls += 1;
        self.session.send_json(
            &json!({"jsonrpc": "2.0", "id": self.calls, "method": "call", "params": params}),
        );
        self.calls
    }
}

/// A reply as the command line would have given it.
fn outcome(reply: &Value) -> Run {
    let (code, value) = match reply.get("error") {
        None => (0, &reply["result"]),
        Some(error) => (1, &error["data"]),
    };
    Run {
        code,
        stdout: value.to_string(),
        stderr: String::new(),
    }
}

/// Whether `path` ends with these parts, which is how a test checks a resolved path without caring
/// how the platform spells the temporary directory above it.
pub fn ends_with(path: &str, parts: &[&str]) -> bool {
    let tail: PathBuf = parts.iter().collect();
    Path::new(path).ends_with(tail)
}

/// Returns `true` when `LEGION_REQUIRE_REAL_BINARY` is set to a truthy value so CI turns skipped
/// real-binary / `sshd` tests into failures.
pub fn require_real_binary() -> bool {
    let Some(raw) = std::env::var_os("LEGION_REQUIRE_REAL_BINARY") else {
        return false;
    };
    let Some(text) = raw.to_str() else {
        return false;
    };
    let trimmed = text.trim();
    !trimmed.is_empty()
        && !trimmed.eq_ignore_ascii_case("0")
        && !trimmed.eq_ignore_ascii_case("false")
        && !trimmed.eq_ignore_ascii_case("no")
}

/// What a node from before blocks could be compared makes of a stream's header: the same without the
/// fields it does not know, which it takes no notice of, or the error it refuses it with. It looks
/// at what a relay is to pass on in the same way.
pub fn read_before_blocks(header: &Value) -> Result<Value, Value> {
    const KNOWN: [(&str, &[&str]); 9] = [
        ("manifest", &["root", "checksum", "exclude"]),
        ("stat", &["path", "checksum", "if_size", "if_hash"]),
        ("get", &["path", "offset", "length", "keep_open"]),
        (
            "put",
            &["path", "size", "hash", "mode", "mtime", "if_exists"],
        ),
        ("pack", &["root", "names"]),
        ("unpack", &["root", "entries", "if_exists"]),
        ("delete", &["root", "names"]),
        ("rename", &["from", "to"]),
        ("relay", &["on", "request", "hops"]),
    ];
    let op = header["op"].as_str().unwrap();
    let Some((_, fields)) = KNOWN.iter().find(|(known, _)| *known == op) else {
        return Err(json!({"error": {
            "code": "unsupported",
            "message": format!("This node does not know the stream operation {op}."),
            "machine": "before",
        }}));
    };
    let mut read = header.clone();
    read.as_object_mut()
        .unwrap()
        .retain(|key, _| ["protocol", "op", "as"].contains(&&**key) || fields.contains(&&**key));
    if op == "relay" {
        // What it passes on is the request as it came.
        read_before_blocks(&header["request"])?;
    }
    Ok(read)
}

/// Runs `legion stream`, which `command` starts, as a node from before blocks could be compared
/// would.
pub fn stream_before_blocks(mut command: Command) -> ExitCode {
    let mut out = std::io::stdout().lock();
    let greeting = json!({
        "protocol": 1,
        "capabilities": ["if_exists", "rename", "stream.relay", "stream.tunnel", "stream.relay.tunnel"],
    });
    writeln!(out, "{greeting}").unwrap();
    out.flush().unwrap();
    let mut input = BufReader::new(std::io::stdin());
    let mut line = String::new();
    input.read_line(&mut line).unwrap();
    let header = match read_before_blocks(&serde_json::from_str(&line).unwrap()) {
        Ok(header) => header,
        Err(refusal) => {
            writeln!(out, "{refusal}").unwrap();
            return ExitCode::from(1);
        }
    };
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut child_in = child.stdin.take().unwrap();
    writeln!(child_in, "{header}").unwrap();
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut input, &mut child_in);
    });
    let mut replies = BufReader::new(child.stdout.take().unwrap());
    replies.read_line(&mut String::new()).unwrap();
    let _ = std::io::copy(&mut replies, &mut out);
    out.flush().unwrap();
    ExitCode::from(u8::from(!child.wait().unwrap().success()))
}

pub fn require_sshd_or_skip(test_name: &str) -> bool {
    if legion_tools::testing::sshd::TestSshd::available() {
        return true;
    }
    if require_real_binary() {
        panic!(
            "{test_name}: sshd/ssh/ssh-keygen unavailable (required because LEGION_REQUIRE_REAL_BINARY is enabled)"
        );
    }
    eprintln!("skipping {test_name}: sshd/ssh/ssh-keygen unavailable");
    false
}
