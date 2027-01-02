//! Process connectors: the single place in `legion-net` that spawns child processes whose stdin
//! and stdout form a pipe to a remote `legion rpc` or `legion stream` process.
//!
//! Nothing a caller supplies is ever quoted for a remote shell: SSH invokes one of a few fixed
//! command shapes built from a fixed [`Subcommand`] and, optionally, a strictly validated program
//! name or path.

use std::ffi::OsStr;
use std::future::Future;
use std::io::Cursor;
use std::path::Path;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

pub use legion_link::{RemoteOs, StderrTail, Subcommand, TransportHandle, remote_command};
use legion_os::lock::FileLock;
use legion_proto::{ErrorBody, ErrorCode};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader, Chain, ReadBuf};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

use crate::config::validate_ssh_target;
use crate::reuse::{Shared, Socket};

/// The output of a connector process, after what was read of it to see whether it greets.
pub struct PipeReader {
    from: Chain<Cursor<Vec<u8>>, ChildStdout>,
    /// Where to say that it greeted, until it did.
    greets: Option<(Socket, Greeting)>,
}

impl AsyncRead for PipeReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let old = buf.filled().len();
        ready!(Pin::new(&mut self.from).poll_read(cx, buf))?;
        if let Some((socket, greeting)) = &mut self.greets
            && let Some(greeted) = greeting.is_in(&buf.filled()[old..])
        {
            if greeted {
                socket.greeted();
            }
            self.greets = None;
        }
        Poll::Ready(Ok(()))
    }
}

/// How long a process may take to end after its output did.
const ENDS_WITHIN: Duration = Duration::from_millis(500);

/// The most that is read while a greeting is waited for, as in a transfer.
const MOST_BEFORE_GREETING: usize = 64 * 1024;

/// Builds the exact argument vector passed to `ssh` (excluding `"ssh"` itself).
pub fn ssh_args(
    target: &str,
    connect_timeout_secs: u64,
    remote_cmd: &str,
) -> Result<Vec<String>, ErrorBody> {
    validate_ssh_target(target).map_err(|reason| {
        ErrorBody::new(ErrorCode::InvalidArgs, format!("{reason}."))
            .with_hint("Check the ssh target in fleet.toml.")
    })?;
    let timeout = connect_timeout_secs.max(1);
    Ok(vec![
        "-T".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-o".to_owned(),
        format!("ConnectTimeout={timeout}"),
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        target.to_owned(),
        remote_cmd.to_owned(),
    ])
}

/// The arguments of the `ssh` that runs `legion <subcommand>` on `target`.
pub(crate) fn ssh_args_for(
    target: &str,
    os: RemoteOs,
    subcommand: Subcommand,
    program: Option<&str>,
    connect_timeout: Duration,
) -> Result<Vec<String>, ErrorBody> {
    let remote_cmd = remote_command(os, subcommand, program)?;
    // ssh takes whole seconds. What is left of 10 s a moment later is still 10, but ssh should not
    // get much more than there is, since it says more about what went wrong than whoever stops it.
    let seconds = (connect_timeout + Duration::from_millis(250)).as_secs();
    ssh_args(target, seconds, &remote_cmd)
}

/// Derives the command argv for `subcommand` from a `fleet.toml` `command` entry.
///
/// For [`Subcommand::Rpc`] the argv is returned untouched. For [`Subcommand::Stream`], a trailing
/// `"rpc"` argument is swapped for `"stream"`; commands that do not end in `"rpc"` are refused
/// with `unsupported` rather than guessing where the subcommand lives.
pub(crate) fn command_argv_for_subcommand(
    argv: &[String],
    subcommand: Subcommand,
) -> Result<Vec<String>, ErrorBody> {
    if argv.is_empty() || argv[0].is_empty() {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            "The configured connector command is empty.",
        )
        .with_hint("Set command to a non-empty argv array in fleet.toml."));
    }
    match subcommand {
        Subcommand::Rpc => Ok(argv.to_vec()),
        Subcommand::Stream => {
            if argv.last().map(String::as_str) == Some("rpc") {
                let mut stream_argv = argv.to_vec();
                if let Some(last) = stream_argv.last_mut() {
                    *last = "stream".to_owned();
                }
                Ok(stream_argv)
            } else {
                Err(ErrorBody::new(
                    ErrorCode::Unsupported,
                    "This machine uses a custom command that does not end with `rpc`, so a `legion stream` pipe cannot be derived from it.",
                )
                .with_hint("End the command in fleet.toml with `rpc`, or connect over ssh."))
            }
        }
    }
}

/// A live connector process whose stdin and stdout are piped to a remote Legion subcommand.
pub struct Pipe {
    stdin: ChildStdin,
    stdout: ChildStdout,
    /// What was read of `stdout` already.
    said: Vec<u8>,
    /// The connection it has to itself, where a greeting is noted.
    socket: Option<Socket>,
    handle: PipeHandle,
}

impl Pipe {
    /// Spawns a custom connector command from `fleet.toml`.
    pub fn spawn_command(argv: &[String], subcommand: Subcommand) -> Result<Pipe, ErrorBody> {
        let argv = command_argv_for_subcommand(argv, subcommand)?;
        spawn_process(&argv[0], &argv[1..])
    }

    /// Spawns `ssh` targeting `target` with the fixed remote command shape for `os` and `subcommand`.
    pub fn spawn_ssh(
        target: &str,
        os: RemoteOs,
        subcommand: Subcommand,
        program: Option<&str>,
        connect_timeout: Duration,
    ) -> Result<Pipe, ErrorBody> {
        let args = ssh_args_for(target, os, subcommand, program, connect_timeout)?;
        Pipe::spawn_ssh_over(args, None)
    }

    /// Runs `ssh` with `args`, over the connection `shared` names when there is one.
    pub(crate) fn spawn_ssh_over(
        args: Vec<String>,
        shared: Option<&Shared>,
    ) -> Result<Pipe, ErrorBody> {
        match shared {
            // The connection outlives this process, so Ctrl-C in its terminal must not end it
            // under the sessions of others.
            Some(shared) => {
                let args: Vec<String> = shared.args().into_iter().chain(args).collect();
                spawn(Command::new("ssh").args(args).own_group(), "ssh")
            }
            None => spawn_process("ssh", &args),
        }
    }

    /// Keeps others from the connection until this process has ended, and notes on it when the
    /// other end greets.
    pub(crate) fn hold(&mut self, shared: Shared) {
        let (socket, lane) = shared.into_transfer();
        self.socket = Some(socket);
        self.handle.lane = lane;
    }

    /// Waits up to `limit` for `legion stream` at the other end to greet, which stays in the pipe
    /// to be read with whatever came before it. `false` when it does not, or ends first.
    pub(crate) async fn greets_within(&mut self, limit: Duration) -> bool {
        let greeting = reads_greeting(&mut self.stdout, &mut self.said);
        tokio::time::timeout(limit, greeting).await == Ok(true)
    }

    /// Whether it ended because what it ran on the other machine did, as where `legion` is not
    /// installed. `ssh` itself ends with 255 when it has no connection.
    pub(crate) async fn ended_there(&mut self) -> bool {
        let (code, _) = self.handle.collect_exit_info(ENDS_WITHIN).await;
        code.is_some_and(|code| code != 255)
    }

    /// Splits the pipe into its raw stdin, stdout, and process lifecycle handle.
    pub fn into_parts(self) -> (ChildStdin, PipeReader, PipeHandle) {
        let stdout = PipeReader {
            from: Cursor::new(self.said).chain(self.stdout),
            greets: self.socket.map(|socket| (socket, Greeting::default())),
        };
        (self.stdin, stdout, self.handle)
    }

    /// Borrowed access to the bounded stderr collector.
    pub fn stderr_tail(&self) -> &Arc<StderrTail> {
        &self.handle.stderr
    }

    /// Closes stdin, waits up to `grace` for clean exit, and kills the process if it lingers.
    pub async fn close(self, grace: Duration) {
        drop(self.stdin);
        drop(self.stdout);
        self.handle.close(grace).await;
    }
}

/// Reads `from` into `said` until the other end has greeted. `false` if it does not.
async fn reads_greeting(from: &mut (impl AsyncRead + Unpin), said: &mut Vec<u8>) -> bool {
    let mut greeting = Greeting::default();
    loop {
        let old = said.len();
        if !matches!(from.read_buf(said).await, Ok(1..)) {
            return false;
        }
        if let Some(greeted) = greeting.is_in(&said[old..]) {
            return greeted;
        }
    }
}

/// Looks for the line that says which stream protocol is spoken. A login script can print other
/// lines before it, which say nothing about the node behind it.
#[derive(Default)]
struct Greeting {
    /// What there is of a line that has not ended.
    line: Vec<u8>,
    seen: usize,
}

impl Greeting {
    /// Whether the other end greeted, now that it said `more`. `None` if that is still open.
    fn is_in(&mut self, more: &[u8]) -> Option<bool> {
        self.seen += more.len();
        for part in more.split_inclusive(|byte| *byte == b'\n') {
            self.line.extend_from_slice(part);
            if part.ends_with(b"\n") {
                let value = serde_json::from_slice::<serde_json::Value>(&self.line);
                if value.is_ok_and(|value| value.get("protocol").is_some()) {
                    return Some(true);
                }
                self.line.clear();
            }
        }
        (self.seen >= MOST_BEFORE_GREETING).then_some(false)
    }
}

/// Owns the connector child process and its background stderr drain task after stdin/stdout have
/// been split out.
pub struct PipeHandle {
    child: Child,
    stderr: Arc<StderrTail>,
    stderr_task: Option<JoinHandle<()>>,
    /// Kept from others for as long as this process runs.
    lane: Option<FileLock>,
    is_ssh: bool,
}

impl PipeHandle {
    /// The bounded stderr collector attached to this process.
    pub fn stderr_tail(&self) -> Arc<StderrTail> {
        Arc::clone(&self.stderr)
    }

    /// Waits briefly for the process to exit and for stderr draining to flush, returning the exit
    /// code (if exited) and the captured stderr tail. Both waits share a single `wait_limit`
    /// budget; if the child is still running when it expires, stderr draining is left for `close`.
    pub async fn collect_exit_info(&mut self, wait_limit: Duration) -> (Option<i32>, String) {
        let deadline = tokio::time::Instant::now() + wait_limit;
        let (exited, exit_code) = match self.child.try_wait() {
            Ok(Some(status)) => (true, status.code()),
            _ if wait_limit.is_zero() => (false, None),
            _ => match tokio::time::timeout_at(deadline, self.child.wait()).await {
                Ok(Ok(status)) => (true, status.code()),
                _ => (false, None),
            },
        };
        if exited
            && !wait_limit.is_zero()
            && let Some(mut task) = self.stderr_task.take()
            && tokio::time::timeout_at(deadline, &mut task).await.is_err()
        {
            task.abort();
        }
        (exit_code, self.stderr.text())
    }

    /// How long it may take to end once the file it is sent is not wanted any more: `grace`, or no
    /// time at all for `ssh`.
    ///
    /// The node at the other end asks by writing a line, which `ssh` takes until it writes itself
    /// and learns that nobody reads any more. What it ran outlives it and cleans up on its own, and
    /// a connection it shares goes on. Any other command may be that node, which sees its output
    /// closed at once.
    pub(crate) fn grace_when_unwanted(&self, grace: Duration) -> Duration {
        if self.is_ssh { Duration::ZERO } else { grace }
    }

    /// Waits up to `grace` for the child to exit cleanly (after stdin has been closed), then kills
    /// and reaps it if it is still running.
    pub async fn close(mut self, grace: Duration) {
        let exited = tokio::time::timeout(grace, self.child.wait()).await;
        if exited.is_err() {
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

impl TransportHandle for PipeHandle {
    fn stderr_tail(&self) -> Option<Arc<StderrTail>> {
        Some(Arc::clone(&self.stderr))
    }

    fn collect_exit_info(
        &mut self,
        wait_limit: Duration,
    ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
        Box::pin(PipeHandle::collect_exit_info(self, wait_limit))
    }

    fn close(self: Box<Self>, grace: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(PipeHandle::close(*self, grace))
    }
}

impl Drop for PipeHandle {
    fn drop(&mut self) {
        // Non-blocking best-effort cleanup so dropping on an async runtime thread never sleeps.
        // Graceful EOF waiting lives in `PipeHandle::close` / `Router::shutdown`.
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.start_kill();
            let _ = self.child.try_wait();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

/// Puts a command in a process group of its own, where the system has them.
trait OwnGroup {
    fn own_group(&mut self) -> &mut Self;
}

impl OwnGroup for Command {
    fn own_group(&mut self) -> &mut Self {
        #[cfg(unix)]
        self.process_group(0);
        self
    }
}

fn spawn_process(program: &str, args: &[String]) -> Result<Pipe, ErrorBody> {
    spawn(Command::new(program).args(args), program)
}

fn spawn(cmd: &mut Command, program: &str) -> Result<Pipe, ErrorBody> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|err| {
        let hint = if program == "ssh" {
            "Install OpenSSH (`ssh`) and ensure it is on PATH."
        } else {
            "Check that the connector program in fleet.toml exists and is executable."
        };
        ErrorBody::new(
            ErrorCode::Unreachable,
            format!("Could not start `{program}`: {err}."),
        )
        .with_hint(hint)
    })?;

    let stdin = child.stdin.take().ok_or_else(|| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Spawned `{program}` without a stdin pipe."),
        )
    })?;
    let stdout = child.stdout.take().ok_or_else(|| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Spawned `{program}` without a stdout pipe."),
        )
    })?;
    let stderr_pipe = child.stderr.take().ok_or_else(|| {
        ErrorBody::new(
            ErrorCode::Internal,
            format!("Spawned `{program}` without a stderr pipe."),
        )
    })?;

    let stderr = Arc::new(StderrTail::default());
    let stderr_task = tokio::spawn(drain_stderr(stderr_pipe, Arc::clone(&stderr)));
    Ok(Pipe {
        stdin,
        stdout,
        said: Vec::new(),
        socket: None,
        handle: PipeHandle {
            child,
            stderr,
            stderr_task: Some(stderr_task),
            lane: None,
            is_ssh: Path::new(program).file_stem() == Some(OsStr::new("ssh")),
        },
    })
}

async fn drain_stderr(stderr: ChildStderr, tail: Arc<StderrTail>) {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&buf);
                tail.push_line(&text);
            }
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    #[tokio::test]
    async fn only_a_greeting_counts_as_one_and_nothing_that_was_read_is_lost() {
        let greeting = "{\"protocol\": 1, \"capabilities\": []}\n";
        let banner = "Welcome\n{\"motd\": 1}\n\n";
        for (parts, greets) in [
            (vec![greeting], true),
            (vec![banner, greeting, "\0more"], true),
            (vec!["Wel", "come\n{\"proto", "col\": 1}\n"], true),
            (vec![banner], false),
            (vec!["{\"protocol\": 1"], false),
            (vec![], false),
        ] {
            let (mut to, mut from) = tokio::io::duplex(1024);
            let sent = parts.clone();
            tokio::spawn(async move {
                for part in sent {
                    to.write_all(part.as_bytes()).await.unwrap();
                    tokio::task::yield_now().await;
                }
            });
            let mut said = Vec::new();
            assert_eq!(
                reads_greeting(&mut from, &mut said).await,
                greets,
                "{parts:?}"
            );
            from.read_to_end(&mut said).await.unwrap();
            assert_eq!(said, parts.concat().into_bytes());
        }
        let mut endless = tokio::io::repeat(b'x');
        assert!(!reads_greeting(&mut endless, &mut Vec::new()).await);
    }

    #[test]
    fn ssh_gets_the_whole_seconds_that_are_left_to_connect() {
        for (left, seconds) in [(10_000, 10), (9990, 10), (7490, 7), (1, 1), (0, 1)] {
            let left = Duration::from_millis(left);
            let args = ssh_args_for("pi", RemoteOs::Unix, Subcommand::Rpc, None, left).unwrap();
            assert!(
                args.contains(&format!("ConnectTimeout={seconds}")),
                "{args:?}"
            );
        }
    }

    #[test]
    fn default_remote_commands_match_the_design_shapes() {
        assert_eq!(
            remote_command(RemoteOs::Unix, Subcommand::Rpc, None).unwrap(),
            r#"sh -c 'command -v legion >/dev/null 2>&1 && exec legion rpc || exec "$HOME/.local/bin/legion" rpc'"#
        );
        assert_eq!(
            remote_command(RemoteOs::Windows, Subcommand::Rpc, None).unwrap(),
            "legion rpc"
        );
        assert_eq!(
            remote_command(RemoteOs::Unix, Subcommand::Stream, None).unwrap(),
            r#"sh -c 'command -v legion >/dev/null 2>&1 && exec legion stream || exec "$HOME/.local/bin/legion" stream'"#
        );
        assert_eq!(
            remote_command(RemoteOs::Windows, Subcommand::Stream, None).unwrap(),
            "legion stream"
        );
    }

    #[test]
    fn custom_program_replaces_legion_and_refuses_unsafe_characters() {
        assert_eq!(
            remote_command(RemoteOs::Unix, Subcommand::Rpc, Some("legion-beta")).unwrap(),
            r#"sh -c 'command -v legion-beta >/dev/null 2>&1 && exec legion-beta rpc || exec "$HOME/.local/bin/legion-beta" rpc'"#
        );
        assert_eq!(
            remote_command(RemoteOs::Unix, Subcommand::Rpc, Some("/opt/legion/legion")).unwrap(),
            "sh -c 'exec /opt/legion/legion rpc'"
        );
        assert_eq!(
            remote_command(RemoteOs::Unix, Subcommand::Stream, Some("~/tools/legion")).unwrap(),
            "sh -c 'exec ~/tools/legion stream'"
        );
        assert_eq!(
            remote_command(
                RemoteOs::Windows,
                Subcommand::Rpc,
                Some(r"C:\Tools\legion.exe")
            )
            .unwrap(),
            r"C:\Tools\legion.exe rpc"
        );
        for unsafe_prog in [
            "",
            "-v",
            "legion;id",
            "/path with space/legion",
            "legion'quote",
            r"C:\trailing\",
            "$(whoami)",
        ] {
            let err =
                remote_command(RemoteOs::Unix, Subcommand::Rpc, Some(unsafe_prog)).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgs, "{unsafe_prog:?}");
        }
    }

    #[test]
    fn ssh_args_pass_target_as_one_argument_and_refuse_leading_dash() {
        let args = ssh_args("me@tower.example", 8, "legion rpc").unwrap();
        assert_eq!(
            args,
            vec![
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=8",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "me@tower.example",
                "legion rpc",
            ]
        );
        // Zero timeout clamps to 1 so OpenSSH accepts ConnectTimeout.
        let clamped = ssh_args("pi", 0, "legion rpc").unwrap();
        assert!(clamped.contains(&"ConnectTimeout=1".to_owned()));

        assert_eq!(
            ssh_args("-oProxyCommand=evil", 5, "legion rpc")
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgs
        );
    }

    #[test]
    fn no_ssh_invocation_contains_control_options() {
        for os in [RemoteOs::Unix, RemoteOs::Windows] {
            for subcommand in [Subcommand::Rpc, Subcommand::Stream] {
                for program in [None, Some("/opt/legion/legion")] {
                    let remote_cmd = remote_command(os, subcommand, program).unwrap();
                    let args = ssh_args("me@tower.example", 10, &remote_cmd).unwrap();
                    // Check every option flag and `-o` value before the target and remote command.
                    for arg in &args[..args.len() - 2] {
                        let lower = arg.to_ascii_lowercase();
                        assert!(
                            !lower.contains("controlmaster")
                                && !lower.contains("controlpath")
                                && !lower.contains("controlpersist")
                                && arg != "-M"
                                && arg != "-S"
                                && arg != "-O",
                            "unexpected control option {arg:?} in {args:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn command_subcommand_derivation_swaps_trailing_rpc_for_stream() {
        let base = vec![
            "docker".to_owned(),
            "exec".to_owned(),
            "-i".to_owned(),
            "box".to_owned(),
            "legion".to_owned(),
            "rpc".to_owned(),
        ];
        assert_eq!(
            command_argv_for_subcommand(&base, Subcommand::Rpc).unwrap(),
            base
        );
        assert_eq!(
            command_argv_for_subcommand(&base, Subcommand::Stream).unwrap(),
            vec!["docker", "exec", "-i", "box", "legion", "stream"]
        );

        let custom = vec!["my-bridge".to_owned(), "--node".to_owned(), "pi".to_owned()];
        assert_eq!(
            command_argv_for_subcommand(&custom, Subcommand::Stream)
                .unwrap_err()
                .code,
            ErrorCode::Unsupported
        );
    }

    #[test]
    fn stderr_tail_is_bounded_and_keeps_the_latest_lines() {
        let tail = StderrTail::default();
        for i in 0..50 {
            tail.push_line(&format!("line-{i}\n"));
        }
        let text = tail.text();
        assert!(!text.contains("line-0"), "{text}");
        assert!(text.contains("line-49"), "{text}");
        assert!(text.len() <= 8 * 1024 + 200);
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn collect_exit_info_bounds_total_wait_for_running_child_to_single_limit() {
        let pipe = Pipe::spawn_command(
            &[
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                "exec sleep 30".to_owned(),
            ],
            Subcommand::Rpc,
        )
        .unwrap();
        let (_stdin, _stdout, mut handle) = pipe.into_parts();
        let limit = Duration::from_millis(600);
        let started = tokio::time::Instant::now();
        let (code, _stderr) = handle.collect_exit_info(limit).await;
        let elapsed = started.elapsed();
        assert_eq!(code, None);
        assert!(
            handle.stderr_task.is_some(),
            "collect_exit_info must not wait on or abort stderr_task while the child is still running"
        );
        assert_eq!(
            elapsed, limit,
            "collect_exit_info must wait for its limit once, not twice"
        );
        handle.close(Duration::from_millis(50)).await;
    }
}
