//! Multiplexed newline-delimited JSON-RPC 2.0 client session over any async byte stream.
//!
//! Opening performs the `hello` handshake while skipping bounded pre-protocol noise (SSH banners,
//! shell profile output). Once open, concurrent calls share one pipe keyed by request id, events
//! route to the matching call's [`EventSink`], cancellation sends `cancel` and waits boundedly for
//! the remote reply, and pipe death fails every in-flight call with `unreachable`.
//!
//! A transport that has already said what `hello` answers opens with [`Session::open_known`], and
//! the first request is then the first thing the far side reads. Such a transport can also know that
//! the far side never took a request ([`TransportHandle::nothing_ran`]), so a call that broke off is
//! only reported as lost when it may really have run.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use legion_proto::{
    CANCEL_GRACE, CallParams, CancelParams, Effect, ErrorBody, ErrorCode, Event, EventParams,
    EventSink, HelloParams, HelloResult, Id, MAX_HOPS, Notification, Outcome, PROTOCOL, Request,
    Response, Target, ToolsResult, VERSION, method,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};
use tokio_util::sync::CancellationToken;

use crate::relay_gate::{Frame, FrameWriteError, RelayGate};
use crate::stderr::StderrTail;

#[cfg(feature = "tool-files")]
mod tool_files;
#[cfg(feature = "tool-files")]
pub use tool_files::ToolFiles;

/// Maximum JSON-RPC line length accepted after handshake (matches `legion rpc`).
const LONGEST_LINE: usize = 16 * 1024 * 1024;
/// Maximum non-JSON-RPC noise lines skipped before the `hello` reply.
const MAX_NOISE_LINES: usize = 64;
/// Maximum cumulative bytes of noise skipped before the `hello` reply.
const MAX_NOISE_BYTES: usize = 64 * 1024;
/// Extra cancel-reply wait added per remaining hop so every outer node waits strictly longer than
/// the inner node it forwarded to.
const CANCEL_HOP_SLACK: Duration = Duration::from_secs(1);

/// How long a cancelled call forwarded at `hops` (1..=[`MAX_HOPS`]) waits for the remote node's
/// reply after sending `cancel`.
///
/// The leaf node gives its tool [`CANCEL_GRACE`] to clean up and reply, and each remaining hop
/// adds [`CANCEL_HOP_SLACK`] so an outer hop always outlasts the inner hop's wait.
pub fn cancel_reply_timeout(hops: u32) -> Duration {
    let hop = hops.max(1);
    let remaining = MAX_HOPS.saturating_sub(hop).saturating_add(1);
    CANCEL_GRACE.saturating_add(CANCEL_HOP_SLACK.saturating_mul(remaining))
}

/// Grace window for clean EOF exit when closing a session.
const CLOSE_GRACE: Duration = Duration::from_millis(500);
/// Bounded wait for process exit + stderr drain when a pipe closes unexpectedly.
pub(crate) const EXIT_COLLECT_WAIT: Duration = Duration::from_secs(1);
/// How long a session that broke off or is closed waits for the far side's last word, which says
/// whether its requests were taken at all: a refusal can still be on its way when writing a request
/// fails. Only for a session opened with [`Session::open_known`], as no other transport knows such a
/// word.
const LAST_WORD_WAIT: Duration = Duration::from_secs(2);

/// Lifecycle handle for the underlying transport backing a [`Session`] (such as a child process
/// pipe in `legion-net` or an in-process SSH exec channel).
pub trait TransportHandle: Send + 'static {
    /// Returns the bounded stderr tail collected from the transport, when available.
    fn stderr_tail(&self) -> Option<Arc<StderrTail>> {
        None
    }

    /// Waits briefly for the transport to finish exiting and drain stderr, returning the exit code
    /// (when known) and the retained stderr text.
    fn collect_exit_info(
        &mut self,
        wait_limit: Duration,
    ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>>;

    /// Closes the transport gracefully within `grace` after stdin EOF, terminating it if it
    /// lingers.
    fn close(self: Box<Self>, grace: Duration) -> Pin<Box<dyn Future<Output = ()> + Send>>;

    /// Returns a factory for opening independent `legion stream` channels over this transport
    /// (for example a new exec channel on an existing SSH connection or a local child process).
    fn stream_opener(&self) -> Option<Arc<dyn crate::content::StreamOpener>> {
        None
    }

    /// Why the far side did nothing of what has no answer yet, if the transport knows that for
    /// certain. Asked once the session has ended, after
    /// [`collect_exit_info`](Self::collect_exit_info). Calls that were written then become
    /// [`CallError::NotWritten`] with this error, and may be made once more.
    fn nothing_ran(&self) -> Option<ErrorBody> {
        None
    }
}

/// Lists of tools that were received before, by their hash, so that machines with the same list send
/// it once. A machine's word for the hash of its list is never taken: both functions work it out.
pub trait ToolCache: Send + Sync {
    /// The list that is kept under this hash, if what is kept still gives it.
    fn get(&self, hash: &str) -> Option<ToolsResult>;

    /// Keeps the result of a `tools` request, `raw` as it arrived, if it gives this hash. Otherwise
    /// it keeps nothing and reports that the machine told a false one.
    fn put(&self, hash: &str, raw: &Value);
}

/// Identity learned during the `hello` handshake.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionInfo {
    /// The remote node's `hello` reply.
    pub hello: HelloResult,
    /// Which configured `[[systems]]` entry answered, when the machine has named systems.
    pub system: Option<String>,
}

/// Outcome of a call attempted on a [`Session`], distinguishing whether bytes ever reached the
/// remote pipe so a caller or pool knows whether retrying once is safe.
#[derive(Clone, Debug)]
pub enum CallError {
    /// The session was already dead or failed before any byte of the request was written.
    /// Reopening and retrying once is safe because the remote never saw the call.
    NotWritten(ErrorBody),
    /// The session broke after the request was written; the remote may or may not have executed it.
    LostInFlight(ErrorBody),
    /// The remote node answered with an error (or the call was cancelled); the session is healthy.
    Remote(ErrorBody),
    /// A [`RelayGate`] kept the request from an unsealed relay because a machine it reaches has
    /// engaged its sealed ratchet. No byte was written and the session is healthy; retrying on
    /// the same relay would be refused again, so the caller routes over that machine's own route.
    Refused(ErrorBody),
}

impl CallError {
    /// Extracts the underlying [`ErrorBody`].
    pub fn into_error(self) -> ErrorBody {
        match self {
            CallError::NotWritten(err)
            | CallError::LostInFlight(err)
            | CallError::Remote(err)
            | CallError::Refused(err) => err,
        }
    }
}

/// Classification of a failed handshake so a multi-OS pool knows whether trying the alternate SSH
/// OS shape could succeed.
#[derive(Debug)]
pub enum OpenError {
    /// The remote node speaks an incompatible wire protocol version.
    Unsupported(ErrorBody),
    /// Connecting was cancelled by the caller.
    Cancelled(ErrorBody),
    /// The remote node could not be reached or did not answer `hello`.
    Unreachable {
        /// Structured error describing the failure.
        error: ErrorBody,
        /// `true` when the failure could be due to the remote shell OS shape (not an SSH 255 exit).
        retry_other_os: bool,
    },
}

impl OpenError {
    /// Extracts the underlying [`ErrorBody`].
    pub fn into_error(self) -> ErrorBody {
        match self {
            OpenError::Unsupported(err)
            | OpenError::Cancelled(err)
            | OpenError::Unreachable { error: err, .. } => err,
        }
    }
}

struct PendingCall {
    reply: oneshot::Sender<Result<Value, CallError>>,
    events: EventSink,
    /// An event of this call has arrived, so it did run.
    ran: bool,
}

type BoxWriter = Box<dyn AsyncWrite + Unpin + Send>;
type BoxHandle = Box<dyn TransportHandle>;

/// One live JSON-RPC 2.0 client session to a remote Legion node.
pub struct Session {
    machine: String,
    info: SessionInfo,
    stdin: Arc<tokio::sync::Mutex<Option<BoxWriter>>>,
    pending: Arc<Mutex<HashMap<Id, PendingCall>>>,
    alive: Arc<AtomicBool>,
    next_id: AtomicI64,
    stderr: Option<Arc<StderrTail>>,
    death_error: Arc<Mutex<Option<ErrorBody>>>,
    transport: Arc<tokio::sync::Mutex<Option<BoxHandle>>>,
    stream_opener: Option<Arc<dyn crate::content::StreamOpener>>,
    reader_task: Mutex<Option<JoinHandle<()>>>,
    /// Cancelled once the far side says nothing more or the session is closed or dropped, so that
    /// nobody goes on writing to it.
    silent: CancellationToken,
    /// Cancelled once the reader has told every call what became of it.
    read_out: CancellationToken,
    /// Why the far side took nothing of what had no answer when it ended.
    refusal: Arc<Mutex<Option<ErrorBody>>>,
    last_word_wait: Duration,
    /// Set when the session breaks off or is closed.
    last_word_by: OnceLock<Instant>,
    tools_cache: tokio::sync::Mutex<HashMap<String, Effect>>,
    tool_cache: Mutex<Option<Arc<dyn ToolCache>>>,
    /// The hash the far side's list of tools goes by, as far as it is known.
    tools_hash: Mutex<Option<String>>,
}

/// What a plain mutex guards; one that a panic left behind is still whole.
fn lock<T>(what: &Mutex<T>) -> MutexGuard<'_, T> {
    what.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Session {
    /// Opens a session over arbitrary async reader/writer streams backed by a [`TransportHandle`]
    /// (for exit status, stderr diagnostics, and graceful shutdown), completing the `hello`
    /// handshake within `timeout`.
    pub async fn open_transport<R, W>(
        reader: R,
        writer: W,
        handle: Box<dyn TransportHandle>,
        machine: &str,
        system: Option<String>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Session, OpenError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let stderr = handle.stderr_tail();
        Session::open_inner(
            reader,
            writer,
            Some(handle),
            stderr,
            machine,
            system,
            timeout,
            cancel,
        )
        .await
    }

    /// Opens a session over arbitrary async reader/writer streams without an extra lifecycle
    /// handle (useful for testing or in-memory streams).
    pub async fn open_io<R, W>(
        reader: R,
        writer: W,
        machine: &str,
        system: Option<String>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Session, ErrorBody>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Session::open_inner(reader, writer, None, None, machine, system, timeout, cancel)
            .await
            .map_err(OpenError::into_error)
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_inner<R, W>(
        reader: R,
        mut writer: W,
        mut handle: Option<BoxHandle>,
        stderr: Option<Arc<StderrTail>>,
        machine: &str,
        system: Option<String>,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<Session, OpenError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        if cancel.is_cancelled() {
            if let Some(h) = handle.take() {
                drop(writer);
                h.close(CLOSE_GRACE).await;
            }
            return Err(OpenError::Cancelled(
                ErrorBody::new(
                    ErrorCode::Cancelled,
                    format!("Connecting to {machine} was cancelled."),
                )
                .with_machine(machine),
            ));
        }

        let hello_id = Id::Number(1);
        let hello_params = HelloParams {
            client: "legion".to_owned(),
            version: VERSION.to_owned(),
            protocol: PROTOCOL,
        };
        let hello_req = Request::new(
            hello_id.clone(),
            method::HELLO,
            serde_json::to_value(&hello_params).unwrap_or(Value::Null),
        );
        let mut line = serde_json::to_string(&hello_req).map_err(|err| OpenError::Unreachable {
            error: ErrorBody::new(
                ErrorCode::Internal,
                format!("Could not encode hello request: {err}."),
            )
            .with_machine(machine),
            retry_other_os: false,
        })?;
        line.push('\n');

        let mut buf_reader = BufReader::new(reader);
        let handshake = async {
            if let Err(err) = writer.write_all(line.as_bytes()).await {
                return Err(HandshakeFailure::Io(err));
            }
            if let Err(err) = writer.flush().await {
                return Err(HandshakeFailure::Io(err));
            }
            read_hello_reply(&mut buf_reader, &hello_id, machine).await
        };

        let hello_result = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drop(writer);
                if let Some(h) = handle.take() {
                    h.close(CLOSE_GRACE).await;
                }
                return Err(OpenError::Cancelled(
                    ErrorBody::new(
                        ErrorCode::Cancelled,
                        format!("Connecting to {machine} was cancelled."),
                    )
                    .with_machine(machine),
                ));
            }
            res = tokio::time::timeout(timeout, handshake) => match res {
                Ok(Ok(hello)) => hello,
                Ok(Err(HandshakeFailure::Unsupported(err))) => {
                    drop(writer);
                    if let Some(h) = handle.take() {
                        h.close(CLOSE_GRACE).await;
                    }
                    // The refusal may carry the peer's own details; keep it from claiming
                    // anything only this device may say, such as `details.sent`.
                    return Err(OpenError::Unsupported(
                        crate::strip_remote_sent(err).with_machine(machine),
                    ));
                }
                Ok(Err(failure)) => {
                    drop(writer);
                    let (exit_code, stderr_text) = collect_failure_context(&mut handle, &stderr).await;
                    if let Some(h) = handle.take() {
                        h.close(CLOSE_GRACE).await;
                    }
                    let retry_other_os = exit_code != Some(255);
                    return Err(OpenError::Unreachable {
                        error: format_handshake_unreachable(machine, &failure, exit_code, &stderr_text),
                        retry_other_os,
                    });
                }
                Err(_) => {
                    drop(writer);
                    // Unlike EOF, a handshake timeout means the connector is still open and
                    // unresponsive: read any exit status or stderr already buffered without
                    // spending EXIT_COLLECT_WAIT waiting for a hung peer to exit.
                    let (exit_code, mut stderr_text) = if let Some(h) = handle.as_mut() {
                        h.collect_exit_info(Duration::ZERO).await
                    } else {
                        (None, stderr.as_ref().map_or_else(String::new, |s| s.text()))
                    };
                    if let Some(h) = handle.take() {
                        h.close(CLOSE_GRACE).await;
                    }
                    if stderr_text.is_empty()
                        && let Some(tail) = stderr.as_ref()
                    {
                        stderr_text = tail.text();
                    }
                    let mut err = ErrorBody::new(
                        ErrorCode::Unreachable,
                        format!(
                            "Timed out waiting for {machine} to answer hello after {:.1}s.",
                            timeout.as_secs_f64()
                        ),
                    )
                    .with_machine(machine);
                    if !stderr_text.is_empty() {
                        err = err.with_hint(format!("Remote stderr: {stderr_text}"));
                    } else if let Some(code) = exit_code {
                        err = err.with_hint(format!("Connector exited with status {code}."));
                    } else {
                        err = err.with_hint(format!(
                            "Check that {machine} is awake and reachable and that legion is installed there."
                        ));
                    }
                    return Err(OpenError::Unreachable {
                        error: err,
                        retry_other_os: false,
                    });
                }
            }
        };

        Ok(Session::start(
            buf_reader,
            Box::new(writer),
            handle,
            stderr,
            machine,
            SessionInfo {
                hello: hello_result,
                system,
            },
            Duration::ZERO,
        ))
    }

    /// Opens a session to a far side whose `hello` the transport already knows, so none is sent and
    /// the first request is the first thing it reads. The caller has made sure that it speaks
    /// [`PROTOCOL`].
    ///
    /// # Panics
    ///
    /// If it is called outside of a Tokio runtime.
    pub fn open_known<R, W>(
        reader: R,
        writer: W,
        handle: Box<dyn TransportHandle>,
        machine: &str,
        system: Option<String>,
        hello: HelloResult,
    ) -> Session
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let stderr = handle.stderr_tail();
        Session::start(
            BufReader::new(reader),
            Box::new(writer),
            Some(handle),
            stderr,
            machine,
            SessionInfo { hello, system },
            LAST_WORD_WAIT,
        )
    }

    /// The session itself, once it is known who is at the other end.
    fn start<R: AsyncBufRead + Unpin + Send + 'static>(
        reader: R,
        writer: BoxWriter,
        handle: Option<BoxHandle>,
        stderr: Option<Arc<StderrTail>>,
        machine: &str,
        info: SessionInfo,
        last_word_wait: Duration,
    ) -> Session {
        let stdin = Arc::new(tokio::sync::Mutex::new(Some(writer)));
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let death_error = Arc::new(Mutex::new(None));
        let stream_opener = handle.as_ref().and_then(|h| h.stream_opener());
        let transport_arc = Arc::new(tokio::sync::Mutex::new(handle));
        let silent = CancellationToken::new();
        let refusal = Arc::default();
        let read_out = CancellationToken::new();

        let reading = reader_loop(
            reader,
            machine.to_owned(),
            info.hello.version.clone(),
            Arc::clone(&stdin),
            Arc::clone(&pending),
            Arc::clone(&alive),
            stderr.clone(),
            Arc::clone(&death_error),
            Arc::clone(&transport_arc),
            silent.clone(),
            Arc::clone(&refusal),
            last_word_wait.max(EXIT_COLLECT_WAIT),
        );
        let at_its_end = read_out.clone().drop_guard();
        let reader_handle = tokio::spawn(async move {
            reading.await;
            drop(at_its_end);
        });

        Session {
            machine: machine.to_owned(),
            info,
            stdin,
            pending,
            alive,
            next_id: AtomicI64::new(2),
            stderr,
            death_error,
            transport: transport_arc,
            stream_opener,
            reader_task: Mutex::new(Some(reader_handle)),
            silent,
            read_out,
            refusal,
            last_word_wait,
            last_word_by: OnceLock::new(),
            tools_cache: tokio::sync::Mutex::default(),
            tool_cache: Mutex::default(),
            tools_hash: Mutex::default(),
        }
    }

    /// Lets the session take lists of tools from this cache and keep them there. Without one it
    /// asks for the whole list each time.
    pub fn set_tool_cache(&self, cache: Arc<dyn ToolCache>) {
        *lock(&self.tool_cache) = Some(cache);
    }

    /// Notes the hash that the far side told for its list of tools, outside of an answer to `tools`.
    /// It is only used to look the list up in the cache and to check the one that arrives.
    pub fn set_tools_hash(&self, hash: &str) {
        *lock(&self.tools_hash) = Some(hash.to_owned());
    }

    /// Information reported by the remote node during `hello`.
    pub fn info(&self) -> &SessionInfo {
        &self.info
    }

    /// Whether the session's pipe is still believed to be open.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Returns the transport's stream opener when supported (SSH and local pipes).
    pub(crate) fn stream_opener(&self) -> Option<Arc<dyn crate::content::StreamOpener>> {
        self.stream_opener.clone()
    }

    /// Sends a live `hello` request over an already-open session to verify connectivity and
    /// measure round-trip latency.
    pub async fn hello(
        &self,
        timeout: Duration,
        cancel: CancellationToken,
    ) -> Result<HelloResult, CallError> {
        let params = HelloParams {
            client: "legion".to_owned(),
            version: VERSION.to_owned(),
            protocol: PROTOCOL,
        };
        let params_value = serde_json::to_value(&params).unwrap_or(Value::Null);
        let fut = self.request(
            method::HELLO,
            params_value,
            cancel,
            EventSink::discard(),
            None,
            None,
        );
        match tokio::time::timeout(timeout, fut).await {
            Ok(Ok(value)) => serde_json::from_value::<HelloResult>(value).map_err(|err| {
                CallError::Remote(
                    ErrorBody::new(
                        ErrorCode::Failed,
                        format!("{} returned a malformed hello reply: {err}.", self.machine),
                    )
                    .with_machine(&self.machine),
                )
            }),
            Ok(Err(err)) => Err(err),
            Err(_) => Err(CallError::LostInFlight(
                ErrorBody::new(
                    ErrorCode::Unreachable,
                    format!(
                        "Timed out waiting for {} to answer hello after {:.1}s.",
                        self.machine,
                        timeout.as_secs_f64()
                    ),
                )
                .with_machine(&self.machine),
            )),
        }
    }

    /// Lists the tools offered by the remote node (optionally forwarding `on` untouched).
    ///
    /// `gate` guards a listing sent to an unsealed relay on behalf of another machine (see
    /// [`RelayGate`]); a refusal is [`CallError::Refused`].
    ///
    /// With a [`ToolCache`], the node's own list is only sent when the cache does not have it. A
    /// list that does not give the hash told for it is returned all the same, but is not kept.
    pub async fn tools(
        &self,
        on: Option<Target>,
        cancel: CancellationToken,
        gate: Option<&RelayGate>,
    ) -> Result<ToolsResult, CallError> {
        let params = match on {
            Some(target) => json!({ "on": target }),
            None => {
                let cache = lock(&self.tool_cache).clone();
                if let Some(cache) = cache {
                    return self.tools_by_hash(cache, cancel, gate).await;
                }
                json!({})
            }
        };
        let value = self.ask_for_tools(params, cancel, gate).await?;
        self.read_tools(&value)
    }

    async fn tools_by_hash(
        &self,
        cache: Arc<dyn ToolCache>,
        cancel: CancellationToken,
        gate: Option<&RelayGate>,
    ) -> Result<ToolsResult, CallError> {
        let told = lock(&self.tools_hash).clone();
        let held = match told.clone() {
            Some(hash) => {
                let cache = Arc::clone(&cache);
                on_disk(move || Some((cache.get(&hash)?.tools, hash))).await
            }
            None => None,
        };
        // No list has the empty hash, so that asks for the whole one and its hash with it.
        let if_hash = held.as_ref().map_or("", |(_, hash)| hash);
        let value = self
            .ask_for_tools(json!({ "if_hash": if_hash }), cancel, gate)
            .await?;
        let list = self.read_tools(&value)?;
        if list.same {
            return match held {
                Some((tools, _)) => Ok(tools.into()),
                None => Err(CallError::Remote(
                    ErrorBody::new(
                        ErrorCode::Failed,
                        format!(
                            "{} did not send its list of tools, as if it were known here.",
                            self.machine
                        ),
                    )
                    .with_hint("Update legion there, or try again.")
                    .with_machine(&self.machine),
                )),
            };
        }
        if let Some(hash) = list.hash.or(told) {
            let kept = on_disk(move || {
                cache.put(&hash, &value);
                Some((cache.get(&hash)?.tools, hash))
            })
            .await;
            // A false hash can be that of another list which is kept, so the hash alone does not say
            // that this one is.
            *lock(&self.tools_hash) = kept
                .filter(|(tools, _)| *tools == list.tools)
                .map(|(_, hash)| hash);
        }
        Ok(list.tools.into())
    }

    async fn ask_for_tools(
        &self,
        params: Value,
        cancel: CancellationToken,
        gate: Option<&RelayGate>,
    ) -> Result<Value, CallError> {
        self.request(
            method::TOOLS,
            params,
            cancel,
            EventSink::discard(),
            None,
            gate,
        )
        .await
    }

    fn read_tools(&self, value: &Value) -> Result<ToolsResult, CallError> {
        ToolsResult::deserialize(value).map_err(|err| {
            CallError::Remote(
                ErrorBody::new(
                    ErrorCode::Failed,
                    format!("{} returned a malformed tools reply: {err}.", self.machine),
                )
                .with_machine(&self.machine),
            )
        })
    }

    /// Runs one remote `call` on this session, forwarding events to `events` and sending `cancel`
    /// (then waiting boundedly for the remote reply) when `cancel` fires.
    ///
    /// `gate` guards a call sent to an unsealed relay on behalf of another machine (see
    /// [`RelayGate`]): it is asked under the stdin lock, in the step that writes the request's
    /// first byte, and a refusal is [`CallError::Refused`].
    ///
    /// The session ends if this is dropped while the request is written and a part of it was taken.
    /// The calls that run on it may still get their answers, and new ones are
    /// [`CallError::NotWritten`].
    pub async fn call(
        &self,
        params: CallParams,
        cancel: CancellationToken,
        events: EventSink,
        gate: Option<&RelayGate>,
    ) -> Result<Value, CallError> {
        let relayed_target = params
            .on
            .as_ref()
            .and_then(|target| target.single().map(str::to_owned));
        let cancel_timeout = cancel_reply_timeout(params.hops);
        let params_value = serde_json::to_value(&params).map_err(|err| {
            CallError::NotWritten(
                ErrorBody::new(
                    ErrorCode::Internal,
                    format!("Could not encode call parameters: {err}."),
                )
                .with_machine(&self.machine),
            )
        })?;
        self.request(
            method::CALL,
            params_value,
            cancel,
            events,
            Some(cancel_timeout),
            gate,
        )
        .await
        .map_err(|err| match err {
            CallError::Remote(body) => {
                let labelled = match relayed_target.as_deref() {
                    // A relay returning `not_found` for a target absent from its own
                    // `fleet.toml` carries the relay's own name; every other error carries
                    // the target's name so a remote cannot forge another machine's label.
                    Some(_)
                        if body.code == ErrorCode::NotFound
                            && body.machine.as_deref() == Some(self.info.hello.node.as_str()) =>
                    {
                        body.with_machine(&self.machine)
                    }
                    Some(target) => body.with_machine(target),
                    None => body.with_machine(&self.machine),
                };
                CallError::Remote(labelled)
            }
            other => other,
        })
    }

    /// Queries and caches the remote node's `tools` list so a forwarding node can authorise an
    /// extension tool that exists only on the target by the effect the target reports for it.
    ///
    /// A tool that is not in the cached list is asked for again: it can have been added since.
    pub async fn tool_effect(
        &self,
        tool: &str,
        cancel: CancellationToken,
    ) -> Result<Option<Effect>, CallError> {
        let mut cache = tokio::select! {
            biased;
            cache = self.tools_cache.lock() => cache,
            // Another call is waiting for the list, and this one need not wait with it.
            () = cancel.cancelled() => return Err(self.cancelled_before_sent()),
        };
        if let Some(effect) = cache.get(tool) {
            return Ok(Some(*effect));
        }
        let parsed = self.tools(None, cancel, None).await?;
        *cache = parsed
            .tools
            .into_iter()
            .map(|spec| (spec.name, spec.effect))
            .collect();
        Ok(cache.get(tool).copied())
    }

    fn cancelled_before_sent(&self) -> CallError {
        CallError::Remote(
            ErrorBody::new(
                ErrorCode::Cancelled,
                format!(
                    "The call on {} was cancelled before it was sent.",
                    self.machine
                ),
            )
            .with_machine(&self.machine),
        )
    }

    async fn request(
        &self,
        rpc_method: &str,
        params: Value,
        cancel: CancellationToken,
        events: EventSink,
        cancel_reply_wait: Option<Duration>,
        gate: Option<&RelayGate>,
    ) -> Result<Value, CallError> {
        if cancel.is_cancelled() {
            return Err(self.cancelled_before_sent());
        }
        if !self.is_alive() {
            return Err(CallError::NotWritten(self.dead_session_error(false)));
        }

        let id = Id::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let req = Request::new(id.clone(), rpc_method, params);
        let mut encoded = serde_json::to_string(&req).map_err(|err| {
            CallError::NotWritten(
                ErrorBody::new(
                    ErrorCode::Internal,
                    format!("Could not serialize JSON-RPC request: {err}."),
                )
                .with_machine(&self.machine),
            )
        })?;
        encoded.push('\n');

        let (reply_tx, mut reply_rx) = oneshot::channel();
        {
            let mut map = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !self.is_alive() {
                return Err(CallError::NotWritten(self.dead_session_error(false)));
            }
            map.insert(
                id.clone(),
                PendingCall {
                    reply: reply_tx,
                    events,
                    ran: false,
                },
            );
        }
        let guard = PendingGuard {
            pending: Arc::clone(&self.pending),
            id: id.clone(),
        };

        // Acquire stdin lock while respecting cancellation before any byte is written.
        let stdin_guard = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                drop(guard);
                return Err(self.cancelled_before_sent());
            }
            lock = self.stdin.lock() => lock,
        };
        if stdin_guard.is_none() || !self.is_alive() {
            drop(stdin_guard);
            drop(guard);
            return Err(CallError::NotWritten(self.dead_session_error(false)));
        }

        let mut line = LineWriter {
            stdin: stdin_guard,
            alive: &self.alive,
            frame: match gate {
                Some(gate) => gate.frame(encoded.into_bytes()),
                None => Frame::direct(encoded.into_bytes()),
            },
        };
        let status = tokio::select! {
            biased;
            status = line.write() => Some(status),
            () = self.silent.cancelled() => None,
        };
        let status = status.unwrap_or_else(|| {
            let error = io::ErrorKind::BrokenPipe.into();
            if line.frame.started() {
                WriteStatus::FailedAfterWrite(error)
            } else {
                WriteStatus::NeverWritten(error)
            }
        });
        match status {
            WriteStatus::Written => {
                drop(line);
            }
            WriteStatus::Refused(refusal) => {
                // Nothing was written, so the pipe is as healthy as before.
                drop(line);
                drop(guard);
                return Err(CallError::Refused(refusal));
            }
            WriteStatus::NeverWritten(io_err) => {
                line.end_session();
                drop(line);
                let last_word = self.last_word(&mut reply_rx).await;
                drop(guard);
                return Err(CallError::NotWritten(match last_word {
                    Some(Err(CallError::NotWritten(reason))) => reason,
                    _ => self.write_failure_error(&io_err, false),
                }));
            }
            WriteStatus::FailedAfterWrite(io_err) => {
                line.end_session();
                drop(line);
                let last_word = self.last_word(&mut reply_rx).await;
                drop(guard);
                return match last_word {
                    Some(Ok(reply)) => Ok(reply),
                    Some(Err(error @ (CallError::NotWritten(_) | CallError::Remote(_)))) => {
                        Err(error)
                    }
                    _ => Err(CallError::LostInFlight(
                        self.write_failure_error(&io_err, true),
                    )),
                };
            }
        }

        let outcome = tokio::select! {
            biased;
            reply = &mut reply_rx => match reply {
                Ok(result) => result,
                Err(_) => Err(CallError::LostInFlight(self.dead_session_error(true))),
            },
            () = cancel.cancelled() => {
                if let Some(wait) = cancel_reply_wait {
                    self.send_cancel(&id).await;
                    match tokio::time::timeout(wait, &mut reply_rx).await {
                        Ok(Ok(result)) => result,
                        Ok(Err(_)) => Err(CallError::LostInFlight(self.dead_session_error(true))),
                        Err(_) => Err(CallError::Remote(
                            ErrorBody::new(
                                ErrorCode::Cancelled,
                                format!(
                                    "The call on {} was cancelled and did not reply within {}s.",
                                    self.machine,
                                    wait.as_secs()
                                ),
                            )
                            .with_machine(&self.machine),
                        )),
                    }
                } else {
                    Err(CallError::Remote(
                        ErrorBody::new(
                            ErrorCode::Cancelled,
                            format!("The request on {} was cancelled.", self.machine),
                        )
                        .with_machine(&self.machine),
                    ))
                }
            }
        };
        drop(guard);
        outcome
    }

    /// What the reader still finds out about a request that could not be written.
    async fn last_word(
        &self,
        reply: &mut oneshot::Receiver<Result<Value, CallError>>,
    ) -> Option<Result<Value, CallError>> {
        timeout_at(self.last_word_by(), reply).await.ok()?.ok()
    }

    /// Until when the far side may still say what became of the calls. The time runs from the first
    /// one who asks, so a session that broke off is not waited for once more when it is closed.
    fn last_word_by(&self) -> Instant {
        *self
            .last_word_by
            .get_or_init(|| Instant::now() + self.last_word_wait)
    }

    /// Asks the far side to end a call, and waits a moment until that is written.
    async fn send_cancel(&self, target_id: &Id) {
        let cancel_id = Id::Number(self.next_id.fetch_add(1, Ordering::Relaxed));
        let req = Request::new(
            cancel_id,
            method::CANCEL,
            serde_json::to_value(CancelParams {
                id: target_id.clone(),
            })
            .unwrap_or(Value::Null),
        );
        let Ok(mut line) = serde_json::to_string(&req) else {
            return;
        };
        line.push('\n');
        let stdin = Arc::clone(&self.stdin);
        let alive = Arc::clone(&self.alive);
        let silent = self.silent.clone();
        // On its own, so that it is not given up half way when the time is over: the far side still
        // wants to know once it reads on, and the other calls need the session.
        let sent = tokio::spawn(async move {
            let write = async {
                let mut line = LineWriter {
                    stdin: stdin.lock().await,
                    alive: &alive,
                    frame: Frame::direct(line.into_bytes()),
                };
                let _ = line.write().await;
            };
            tokio::select! {
                biased;
                () = silent.cancelled() => {}
                () = write => {}
            }
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), sent).await;
    }

    /// Closes stdin to signal EOF, waits briefly for clean exit, and closes the underlying
    /// transport if it has not exited.
    ///
    /// No call outlives its session. One that still waits for its answer ends as
    /// [`CallError::LostInFlight`], or as [`CallError::NotWritten`] if nothing of it was written or
    /// if the far side still says in time that it took nothing
    /// ([`TransportHandle::nothing_ran`]).
    pub async fn close(&self) {
        self.alive.store(false, Ordering::Release);
        let last_word_by = self.last_word_by();
        // Whoever is stuck writing gives the writer back.
        self.silent.cancel();
        self.stdin.lock().await.take();
        if !self.last_word_wait.is_zero() {
            // The reader finds out what became of the calls only while it has the transport to ask.
            self.stop_reading(last_word_by).await;
        }
        let handle = self.transport.lock().await.take();
        if let Some(handle) = handle {
            handle.close(CLOSE_GRACE).await;
        }
        // What the far side said before it went away still counts.
        self.stop_reading(Instant::now() + CLOSE_GRACE).await;
    }

    /// Ends the reader, and every call that it leaves without an answer. While there is such a call,
    /// it may read on until this time.
    async fn stop_reading(&self, by: Instant) {
        if !lock(&self.pending).is_empty() {
            let _ = timeout_at(by, self.read_out.cancelled()).await;
        }
        if let Some(reader) = lock(&self.reader_task).take() {
            reader.abort();
        }
        // A call whose entry is gone knows that no answer comes any more.
        lock(&self.pending).clear();
    }

    fn dead_session_error(&self, after_write: bool) -> ErrorBody {
        if after_write
            && let Some(existing) = self
                .death_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        {
            return existing;
        }
        if !after_write
            && let Some(reason) = self
                .refusal
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        {
            return reason;
        }
        let msg = if after_write {
            format!(
                "The session to {} closed while the call was running; the outcome of the call is unknown.",
                self.machine
            )
        } else {
            format!("The session to {} is closed.", self.machine)
        };
        let mut err = ErrorBody::new(ErrorCode::Unreachable, msg).with_machine(&self.machine);
        if let Some(stderr) = &self.stderr {
            let text = stderr.text();
            if !text.is_empty() {
                err = err.with_hint(format!("Remote stderr: {text}"));
            }
        }
        err
    }

    fn write_failure_error(&self, io_err: &io::Error, after_write: bool) -> ErrorBody {
        let msg = if after_write {
            format!(
                "Writing to {} failed mid-request ({io_err}); the outcome of the call is unknown.",
                self.machine
            )
        } else {
            format!("The session to {} is closed ({io_err}).", self.machine)
        };
        let mut err = ErrorBody::new(ErrorCode::Unreachable, msg).with_machine(&self.machine);
        if let Some(stderr) = &self.stderr {
            let text = stderr.text();
            if !text.is_empty() {
                err = err.with_hint(format!("Remote stderr: {text}"));
            }
        }
        err
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        // A cancel that is still being written gives the writer back.
        self.silent.cancel();
        if let Ok(mut guard) = self.stdin.try_lock() {
            guard.take();
        }
        if let Some(task) = self
            .reader_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            task.abort();
        }
        // Dropping the transport handle stops the underlying connector without blocking the caller;
        // explicit Session::close handles the graceful EOF wait.
        if let Ok(mut guard) = self.transport.try_lock() {
            guard.take();
        }
    }
}

/// Runs what may touch the disk beside the tasks. `None` also if it panicked.
async fn on_disk<T: Send + 'static>(
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    tokio::task::spawn_blocking(work).await.ok().flatten()
}

struct PendingGuard {
    pending: Arc<Mutex<HashMap<Id, PendingCall>>>,
    id: Id,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.id);
    }
}

enum WriteStatus {
    Written,
    Refused(ErrorBody),
    NeverWritten(io::Error),
    FailedAfterWrite(io::Error),
}

/// The writer of a session while one line is written to it.
///
/// A line that is given up half way, also because whoever writes it is dropped, ends the session.
/// The next one would be joined to it, and the far side could read neither of them, nor say whose
/// they were.
struct LineWriter<'a> {
    stdin: tokio::sync::MutexGuard<'a, Option<BoxWriter>>,
    alive: &'a AtomicBool,
    frame: Frame,
}

impl LineWriter<'_> {
    /// Writes the line, telling apart a request the remote never saw from one it may have.
    async fn write(&mut self) -> WriteStatus {
        let Some(writer) = self.stdin.as_mut() else {
            return WriteStatus::NeverWritten(io::ErrorKind::BrokenPipe.into());
        };
        match self.frame.write_to(writer).await {
            Ok(()) => {}
            Err(FrameWriteError::Refused(refusal)) => return WriteStatus::Refused(refusal),
            Err(FrameWriteError::Io {
                error,
                started: false,
            }) => return WriteStatus::NeverWritten(error),
            Err(FrameWriteError::Io {
                error,
                started: true,
            }) => return WriteStatus::FailedAfterWrite(error),
        }
        match writer.flush().await {
            Ok(()) => WriteStatus::Written,
            Err(err) => WriteStatus::FailedAfterWrite(err),
        }
    }

    /// Nothing is written to the far side any more. What it still says is read.
    fn end_session(&mut self) {
        self.alive.store(false, Ordering::Release);
        *self.stdin = None;
    }
}

impl Drop for LineWriter<'_> {
    fn drop(&mut self) {
        if self.frame.started() && !self.frame.is_done() {
            self.end_session();
        }
    }
}

enum HandshakeFailure {
    Unsupported(ErrorBody),
    Eof,
    TooMuchNoise { lines: usize, bytes: usize },
    BadHelloResult(String),
    RemoteError(ErrorBody),
    Io(io::Error),
}

async fn read_hello_reply<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    hello_id: &Id,
    machine: &str,
) -> Result<HelloResult, HandshakeFailure> {
    let mut line = Vec::new();
    let mut noise_lines = 0usize;
    let mut noise_bytes = 0usize;

    loop {
        match read_line(reader, &mut line, LONGEST_LINE).await {
            Ok(Line::End) => return Err(HandshakeFailure::Eof),
            Ok(Line::TooLong) => {
                return Err(HandshakeFailure::TooMuchNoise {
                    lines: noise_lines + 1,
                    bytes: noise_bytes.saturating_add(LONGEST_LINE),
                });
            }
            Ok(Line::Read) => {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                if let Ok(value) = serde_json::from_slice::<Value>(&line)
                    && value.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
                    && value.get("method").is_none()
                    && value
                        .get("id")
                        .and_then(|raw| serde_json::from_value::<Id>(raw.clone()).ok())
                        .as_ref()
                        == Some(hello_id)
                {
                    let response = serde_json::from_value::<Response>(value)
                        .map_err(|e| HandshakeFailure::BadHelloResult(e.to_string()))?;
                    return match response.outcome {
                        Outcome::Result(value) => {
                            let hello: HelloResult = serde_json::from_value(value)
                                .map_err(|e| HandshakeFailure::BadHelloResult(e.to_string()))?;
                            if hello.protocol != PROTOCOL {
                                return Err(HandshakeFailure::Unsupported(
                                    ErrorBody::new(
                                        ErrorCode::Unsupported,
                                        format!(
                                            "{machine} speaks protocol {}, and this node speaks protocol {PROTOCOL}.",
                                            hello.protocol
                                        ),
                                    )
                                    .with_hint(
                                        "Update legion on whichever side is older so both speak the same protocol.",
                                    )
                                    .with_details(json!({
                                        "local_protocol": PROTOCOL,
                                        "remote_protocol": hello.protocol,
                                    })),
                                ));
                            }
                            Ok(hello)
                        }
                        Outcome::Error(rpc_err) => {
                            let body = rpc_err.data.unwrap_or_else(|| {
                                ErrorBody::new(ErrorCode::Failed, rpc_err.message.clone())
                            });
                            if body.code == ErrorCode::Unsupported {
                                // The peer's word about the protocols it speaks. Only the version
                                // numbers are kept: its other details could make the error read as
                                // something this device decided (a relay could otherwise copy a
                                // seal refusal's details here).
                                let supported: Vec<u64> = body
                                    .details
                                    .as_ref()
                                    .and_then(|d| d.get("supported"))
                                    .and_then(Value::as_array)
                                    .map(|arr| arr.iter().filter_map(Value::as_u64).collect())
                                    .unwrap_or_default();
                                let message = if supported.is_empty() {
                                    format!(
                                        "{machine} rejected protocol {PROTOCOL}: {}",
                                        body.message
                                    )
                                } else {
                                    let listed = supported
                                        .iter()
                                        .map(u64::to_string)
                                        .collect::<Vec<_>>()
                                        .join(", ");
                                    format!(
                                        "{machine} speaks protocol {listed}, and this node speaks protocol {PROTOCOL}."
                                    )
                                };
                                let mut details = json!({ "local_protocol": PROTOCOL });
                                if !supported.is_empty() {
                                    details["supported"] = json!(supported);
                                }
                                let err = ErrorBody::new(ErrorCode::Unsupported, message)
                                    .with_hint(
                                        "Update legion on whichever side is older so both speak the same protocol.",
                                    )
                                    .with_details(details);
                                Err(HandshakeFailure::Unsupported(err))
                            } else {
                                Err(HandshakeFailure::RemoteError(body))
                            }
                        }
                    };
                }
                noise_lines += 1;
                noise_bytes = noise_bytes.saturating_add(line.len());
                if noise_lines > MAX_NOISE_LINES || noise_bytes > MAX_NOISE_BYTES {
                    return Err(HandshakeFailure::TooMuchNoise {
                        lines: noise_lines,
                        bytes: noise_bytes,
                    });
                }
            }
            Err(err) => return Err(HandshakeFailure::Io(err)),
        }
    }
}

async fn collect_failure_context(
    handle: &mut Option<BoxHandle>,
    stderr: &Option<Arc<StderrTail>>,
) -> (Option<i32>, String) {
    if let Some(h) = handle.as_mut() {
        h.collect_exit_info(EXIT_COLLECT_WAIT).await
    } else {
        let text = stderr.as_ref().map_or_else(String::new, |s| s.text());
        (None, text)
    }
}

fn format_handshake_unreachable(
    machine: &str,
    failure: &HandshakeFailure,
    exit_code: Option<i32>,
    stderr_text: &str,
) -> ErrorBody {
    let (code, message, details) = match failure {
        HandshakeFailure::Eof => (
            ErrorCode::Unreachable,
            match exit_code {
                Some(code) => format!(
                    "Could not open a legion session on {machine}: the connection closed before hello (exit status {code})."
                ),
                None => format!(
                    "Could not open a legion session on {machine}: the connection closed before hello."
                ),
            },
            None,
        ),
        HandshakeFailure::TooMuchNoise { lines, bytes } => (
            ErrorCode::Unreachable,
            format!(
                "Could not open a legion session on {machine}: received {lines} non-protocol lines ({bytes} bytes) before hello."
            ),
            Some(json!({"reason": crate::REASON_NON_PROTOCOL_OUTPUT})),
        ),
        HandshakeFailure::BadHelloResult(reason) => (
            ErrorCode::Failed,
            format!(
                "Could not open a legion session on {machine}: hello reply was invalid ({reason})."
            ),
            None,
        ),
        HandshakeFailure::RemoteError(err) => (
            ErrorCode::Failed,
            format!(
                "Could not open a legion session on {machine}: {}",
                err.message
            ),
            None,
        ),
        HandshakeFailure::Io(err) => (
            ErrorCode::Unreachable,
            format!("Could not open a legion session on {machine}: {err}."),
            None,
        ),
        HandshakeFailure::Unsupported(err) => return err.clone().with_machine(machine),
    };
    let hint = if !stderr_text.is_empty() {
        format!("Remote stderr: {stderr_text}")
    } else {
        format!("Check that {machine} is reachable and that `legion rpc` can be started on it.")
    };
    let mut err = ErrorBody::new(code, message)
        .with_hint(hint)
        .with_machine(machine);
    if let Some(details) = details {
        err = err.with_details(details);
    }
    err
}

#[allow(clippy::too_many_arguments)]
async fn reader_loop<R: AsyncBufRead + Unpin>(
    mut reader: R,
    machine: String,
    remote_version: String,
    stdin: Arc<tokio::sync::Mutex<Option<BoxWriter>>>,
    pending: Arc<Mutex<HashMap<Id, PendingCall>>>,
    alive: Arc<AtomicBool>,
    stderr: Option<Arc<StderrTail>>,
    death_error: Arc<Mutex<Option<ErrorBody>>>,
    transport: Arc<tokio::sync::Mutex<Option<BoxHandle>>>,
    silent: CancellationToken,
    refusal: Arc<Mutex<Option<ErrorBody>>>,
    exit_wait: Duration,
) {
    enum ReaderEnd {
        Eof,
        TooLong,
        Io(io::Error),
    }

    let mut line = Vec::new();
    let ended = loop {
        match read_line(&mut reader, &mut line, LONGEST_LINE).await {
            Ok(Line::End) => break ReaderEnd::Eof,
            Ok(Line::TooLong) => break ReaderEnd::TooLong,
            Ok(Line::Read) => {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                dispatch_incoming(&line, &machine, &remote_version, &pending);
            }
            Err(err) => break ReaderEnd::Io(err),
        }
    };

    alive.store(false, Ordering::Release);
    silent.cancel();
    {
        let mut guard = stdin.lock().await;
        guard.take();
    }

    let mut nothing_ran = None;
    let err = match ended {
        ReaderEnd::TooLong => {
            let trimmed_ver = remote_version.trim();
            let message = if trimmed_ver.is_empty() {
                format!(
                    "{machine} sent a reply larger than this version of legion accepts (limit {LONGEST_LINE} bytes)."
                )
            } else {
                format!(
                    "{machine} (legion {trimmed_ver}) sent a reply larger than this version of legion accepts (limit {LONGEST_LINE} bytes)."
                )
            };
            let details = if trimmed_ver.is_empty() {
                json!({"reason": "reply_too_long", "limit_bytes": LONGEST_LINE})
            } else {
                json!({
                    "reason": "reply_too_long",
                    "limit_bytes": LONGEST_LINE,
                    "remote_version": trimmed_ver,
                })
            };
            ErrorBody::new(ErrorCode::Internal, message)
                .with_hint(
                    "Send bulk data with legion stream, or update legion if the peer sent an unexpectedly large reply.",
                )
                .with_machine(&machine)
                .with_details(details)
        }
        ReaderEnd::Eof | ReaderEnd::Io(_) => {
            let read_err = match ended {
                ReaderEnd::Io(err) => Some(err),
                _ => None,
            };
            let (exit_code, stderr_text) = {
                let mut handle_guard = transport.lock().await;
                if let Some(h) = handle_guard.as_mut() {
                    let exit = h.collect_exit_info(exit_wait).await;
                    nothing_ran = h.nothing_ran();
                    exit
                } else {
                    let text = stderr.as_ref().map_or_else(String::new, |s| s.text());
                    (None, text)
                }
            };

            let reason = match (read_err, exit_code) {
                (Some(err), _) => format!("read error: {err}"),
                (None, Some(code)) => format!("exit status {code}"),
                (None, None) => "connection closed".to_owned(),
            };
            let mut err = ErrorBody::new(
                ErrorCode::Unreachable,
                format!(
                    "The session to {machine} ended while the call was running ({reason}); the outcome of the call is unknown."
                ),
            )
            .with_machine(&machine);
            if !stderr_text.is_empty() {
                err = err.with_hint(format!("Remote stderr: {stderr_text}"));
            } else {
                err = err.with_hint(format!(
                    "Retry the call once {machine} is reachable again; check its state if the operation was not idempotent."
                ));
            }
            err
        }
    };

    // The reason is the peer's word; like a reply, it says nothing that only this device may say.
    let nothing_ran = nothing_ran.map(|err| crate::strip_remote_sent(err).with_machine(&machine));
    *death_error
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(err.clone());
    refusal
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone_from(&nothing_ran);

    let stranded: Vec<PendingCall> = {
        let mut map = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.drain().map(|(_, call)| call).collect()
    };
    for call in stranded {
        let error = match &nothing_ran {
            Some(err) if !call.ran => CallError::NotWritten(err.clone()),
            _ => CallError::LostInFlight(err.clone()),
        };
        let _ = call.reply.send(Err(error));
    }
}

fn dispatch_incoming(
    line: &[u8],
    machine: &str,
    remote_version: &str,
    pending: &Arc<Mutex<HashMap<Id, PendingCall>>>,
) {
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return;
    };
    // Notification (has `method`, no `id`).
    if value.get("method").is_some() && value.get("id").is_none() {
        if let Ok(notification) = serde_json::from_value::<Notification>(value)
            && notification.method == method::EVENT
            && let Ok(event) = serde_json::from_value::<EventParams>(notification.params)
        {
            let sink = {
                let mut map = pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                map.get_mut(&event.id).map(|entry| {
                    entry.ran = true;
                    entry.events.clone()
                })
            };
            if let Some(sink) = sink {
                sink.emit_event(Event {
                    kind: event.kind,
                    data: event.data,
                    // Never trust a remote-chosen `machine` label; stamp this session's name,
                    // which a caller's `EventSink::for_machine` further overwrites for relays.
                    machine: Some(machine.to_owned()),
                });
            }
        }
        return;
    }

    // Response (has `id`): never silently drop a reply whose `id` we can match.
    let Some(id) = value
        .get("id")
        .and_then(|raw| serde_json::from_value::<Id>(raw.clone()).ok())
    else {
        return;
    };
    let entry = {
        let mut map = pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(&id)
    };
    let Some(entry) = entry else {
        return;
    };
    let result = match serde_json::from_value::<Response>(value) {
        Ok(response) => match response.outcome {
            Outcome::Result(value) => Ok(value),
            Outcome::Error(rpc_err) => {
                let mut body = rpc_err
                    .data
                    .unwrap_or_else(|| ErrorBody::new(ErrorCode::Failed, rpc_err.message.clone()));
                if body.machine.is_none() {
                    body = body.with_machine(machine);
                }
                Err(CallError::Remote(body))
            }
        },
        Err(decode_err) => {
            let trimmed_ver = remote_version.trim();
            let message = if trimmed_ver.is_empty() {
                format!(
                    "{machine} answered with a reply this version of legion does not understand ({decode_err})."
                )
            } else {
                format!(
                    "{machine} (legion {trimmed_ver}) answered with a reply this version of legion does not understand ({decode_err})."
                )
            };
            let details = if trimmed_ver.is_empty() {
                json!({"reason": "unrecognized_reply"})
            } else {
                json!({"reason": "unrecognized_reply", "remote_version": trimmed_ver})
            };
            Err(CallError::Remote(
                ErrorBody::new(ErrorCode::Internal, message)
                    .with_hint(
                        "Update legion on whichever side is older so both understand the same replies.",
                    )
                    .with_machine(machine)
                    .with_details(details),
            ))
        }
    };
    let _ = entry.reply.send(result);
}

pub(crate) enum Line {
    Read,
    TooLong,
    End,
}

pub(crate) async fn read_line<R: AsyncBufRead + Unpin>(
    input: &mut R,
    line: &mut Vec<u8>,
    longest: usize,
) -> io::Result<Line> {
    line.clear();
    loop {
        let available = input.fill_buf().await?;
        if available.is_empty() {
            return Ok(if line.is_empty() {
                Line::End
            } else {
                Line::Read
            });
        }
        let (chunk, found_end) = match available.iter().position(|byte| *byte == b'\n') {
            Some(end) => (&available[..end], true),
            None => (available, false),
        };
        if line.len() + chunk.len() > longest {
            line.clear();
            let used = chunk.len() + usize::from(found_end);
            input.consume(used);
            return Ok(Line::TooLong);
        }
        line.extend_from_slice(chunk);
        let used = chunk.len() + usize::from(found_end);
        input.consume(used);
        if found_end {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Line::Read);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use legion_proto::{EventKind, RpcError, TOOL_ERROR};
    use tokio::io::AsyncWriteExt;

    use super::*;

    fn hello_ok(node: &str, protocol: u32) -> String {
        let resp = Response::ok(
            Some(Id::Number(1)),
            serde_json::to_value(HelloResult {
                node: node.to_owned(),
                node_explicit: None,
                node_id: None,
                version: "0.1.0".to_owned(),
                build: None,
                protocol,
                os: "linux".to_owned(),
                arch: "x86_64".to_owned(),
                systems: Vec::new(),
                system: None,
                boot_id: None,
            })
            .unwrap(),
        );
        format!("{}\n", serde_json::to_string(&resp).unwrap())
    }

    #[tokio::test]
    async fn skips_noise_lines_before_hello_and_bounds_excessive_noise() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);

        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let first = lines.next_line().await.unwrap().unwrap();
            assert!(first.contains("\"method\":\"hello\""));
            server_w
                .write_all(b"Welcome to pi!\nLast login: yesterday\n{\"not\":\"jsonrpc\"}\n")
                .await
                .unwrap();
            server_w
                .write_all(hello_ok("pi", PROTOCOL).as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();
            // Keep stream open until client closes.
            let _ = lines.next_line().await;
        });

        let session = Session::open_io(
            client_r,
            client_w,
            "pi",
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(session.info().hello.node, "pi");
        session.close().await;
        server_task.await.unwrap();

        // Excessive noise lines fail with unreachable instead of looping forever.
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);
        let noisy_server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let _ = lines.next_line().await;
            for i in 0..(MAX_NOISE_LINES + 5) {
                if server_w
                    .write_all(format!("banner line {i}\n").as_bytes())
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = server_w.flush().await;
        });
        let err = Session::open_io(
            client_r,
            client_w,
            "pi",
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err.code, ErrorCode::Unreachable);
        assert_eq!(err.machine.as_deref(), Some("pi"));
        let _ = noisy_server.await;
    }

    #[tokio::test]
    async fn protocol_mismatch_fails_with_unsupported_naming_both_versions() {
        // Case 1: remote refuses hello with Unsupported error naming supported versions. Of its
        // details only the version numbers are kept, so it cannot dress up as a seal refusal.
        let (client, server) = tokio::io::duplex(16 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);
        tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let _ = lines.next_line().await;
            let reply = Response::error(
                Some(Id::Number(1)),
                RpcError::new(
                    TOOL_ERROR,
                    ErrorBody::new(ErrorCode::Unsupported, "Protocol 99 only.")
                        .with_hint("Forged hint.")
                        .with_details(json!({
                            "supported": [99],
                            "reason": "seal_required",
                            "cause": "ratcheted",
                            "relay": "nas",
                        })),
                ),
            );
            let _ = server_w
                .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
                .await;
        });
        let err = Session::open_io(
            client_r,
            client_w,
            "tower",
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert_eq!(err.machine.as_deref(), Some("tower"));
        assert!(err.message.contains("99"), "{}", err.message);
        assert!(
            err.message.contains(&PROTOCOL.to_string()),
            "{}",
            err.message
        );
        assert_eq!(
            err.details,
            Some(json!({ "local_protocol": PROTOCOL, "supported": [99] }))
        );
        assert_ne!(err.hint.as_deref(), Some("Forged hint."));

        // Case 2: remote returns HelloResult claiming a different protocol.
        let (client, server) = tokio::io::duplex(16 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);
        tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let _ = lines.next_line().await;
            let _ = server_w.write_all(hello_ok("tower", 42).as_bytes()).await;
        });
        let err = Session::open_io(
            client_r,
            client_w,
            "tower",
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(err.code, ErrorCode::Unsupported);
        assert!(err.message.contains("42"), "{}", err.message);
        assert!(
            err.message.contains(&PROTOCOL.to_string()),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn multiplexes_calls_routes_events_and_fails_pending_calls_when_stream_dies() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);

        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let _ = lines.next_line().await.unwrap().unwrap();
            server_w
                .write_all(hello_ok("pi", PROTOCOL).as_bytes())
                .await
                .unwrap();

            // Read two calls, send event for call 1, reply to call 2, then drop the connection
            // while call 1 is still in flight.
            let line1 = lines.next_line().await.unwrap().unwrap();
            let req1: Request = serde_json::from_str(&line1).unwrap();
            let line2 = lines.next_line().await.unwrap().unwrap();
            let req2: Request = serde_json::from_str(&line2).unwrap();

            let ev = Notification::new(
                method::EVENT,
                serde_json::to_value(EventParams {
                    id: req1.id.clone().unwrap(),
                    kind: EventKind::Progress,
                    data: json!({"step": 1}),
                    machine: None,
                })
                .unwrap(),
            );
            server_w
                .write_all(format!("{}\n", serde_json::to_string(&ev).unwrap()).as_bytes())
                .await
                .unwrap();

            let reply2 = Response::ok(req2.id, json!({"fast": true}));
            server_w
                .write_all(format!("{}\n", serde_json::to_string(&reply2).unwrap()).as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();
            // Drop server stream abruptly while call 1 is pending.
            drop(server_w);
        });

        let session = Arc::new(
            Session::open_io(
                client_r,
                client_w,
                "pi",
                None,
                Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        );

        let seen_events = Arc::new(Mutex::new(Vec::new()));
        let sink_events = Arc::clone(&seen_events);
        let s1 = Arc::clone(&session);
        let call1 = tokio::spawn(async move {
            s1.call(
                CallParams {
                    tool: "test.sleep".into(),
                    args: json!({"seconds": 10}),
                    as_principal: None,
                    on: None,
                    hops: 0,
                },
                CancellationToken::new(),
                EventSink::with_events(move |event| {
                    sink_events
                        .lock()
                        .unwrap()
                        .push((event.kind, event.data, event.machine));
                }),
                None,
            )
            .await
        });

        // Give call1 a moment to send first so ordering in the mock server is deterministic.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let fast = session
            .call(
                CallParams {
                    tool: "meta.version".into(),
                    args: json!({}),
                    as_principal: None,
                    on: None,
                    hops: 0,
                },
                CancellationToken::new(),
                EventSink::discard(),
                None,
            )
            .await
            .unwrap();
        assert_eq!(fast, json!({"fast": true}));

        let lost = call1.await.unwrap().unwrap_err();
        assert!(matches!(lost, CallError::LostInFlight(_)), "{lost:?}");
        let body = lost.into_error();
        assert_eq!(body.code, ErrorCode::Unreachable);
        assert!(body.message.contains("unknown"), "{}", body.message);
        assert_eq!(body.machine.as_deref(), Some("pi"));
        assert_eq!(
            *seen_events.lock().unwrap(),
            vec![(
                EventKind::Progress,
                json!({"step": 1}),
                Some("pi".to_owned())
            )]
        );

        // Writing to the now-dead session never panics and returns NotWritten.
        let after = session
            .call(
                CallParams {
                    tool: "meta.version".into(),
                    args: json!({}),
                    as_principal: None,
                    on: None,
                    hops: 0,
                },
                CancellationToken::new(),
                EventSink::discard(),
                None,
            )
            .await
            .unwrap_err();
        assert!(matches!(after, CallError::NotWritten(_)), "{after:?}");
        server_task.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_forwards_to_remote_and_waits_through_cancel_grace() {
        // Case 1: remote finishes cleanup near the end of CANCEL_GRACE and returns a reply.
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);

        let (called_tx, called_rx) = oneshot::channel();
        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let _ = lines.next_line().await.unwrap().unwrap();
            server_w
                .write_all(hello_ok("pi", PROTOCOL).as_bytes())
                .await
                .unwrap();

            let call_line = lines.next_line().await.unwrap().unwrap();
            let call_req: Request = serde_json::from_str(&call_line).unwrap();
            let _ = called_tx.send(());

            let cancel_line = lines.next_line().await.unwrap().unwrap();
            let cancel_req: Request = serde_json::from_str(&cancel_line).unwrap();
            assert_eq!(cancel_req.method, method::CANCEL);
            let cancel_params: CancelParams = serde_json::from_value(cancel_req.params).unwrap();
            assert_eq!(cancel_params.id, call_req.id.clone().unwrap());

            let cancel_ack = Response::ok(cancel_req.id, json!({}));
            server_w
                .write_all(format!("{}\n", serde_json::to_string(&cancel_ack).unwrap()).as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();

            // Simulate a remote tool that takes almost the full CANCEL_GRACE to clean up.
            tokio::time::sleep(CANCEL_GRACE - Duration::from_millis(200)).await;
            let reply = Response::ok(call_req.id, json!({"cleaned": true}));
            server_w
                .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();
        });

        let session = Arc::new(
            Session::open_io(
                client_r,
                client_w,
                "pi",
                None,
                Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        );
        let cancel = CancellationToken::new();
        let s = Arc::clone(&session);
        let call_cancel = cancel.clone();
        let call_task = tokio::spawn(async move {
            s.call(
                CallParams {
                    tool: "test.sleep".into(),
                    args: json!({"seconds": 30}),
                    as_principal: None,
                    on: None,
                    hops: 1,
                },
                call_cancel,
                EventSink::discard(),
                None,
            )
            .await
        });

        called_rx.await.unwrap();
        cancel.cancel();
        let result = call_task.await.unwrap().unwrap();
        assert_eq!(result, json!({"cleaned": true}));
        session.close().await;
        server_task.await.unwrap();

        // Case 2: remote ignores cancel and never replies -> times out with Cancelled after
        // cancel_reply_timeout.
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);

        let (called_tx, called_rx) = oneshot::channel();
        let hung_server = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let _ = lines.next_line().await.unwrap().unwrap();
            server_w
                .write_all(hello_ok("pi", PROTOCOL).as_bytes())
                .await
                .unwrap();
            let _ = lines.next_line().await.unwrap().unwrap();
            let _ = called_tx.send(());
            let cancel_line = lines.next_line().await.unwrap().unwrap();
            let cancel_req: Request = serde_json::from_str(&cancel_line).unwrap();
            assert_eq!(cancel_req.method, method::CANCEL);
            // Never reply; keep stream open until client closes.
            let _ = lines.next_line().await;
        });

        let session = Arc::new(
            Session::open_io(
                client_r,
                client_w,
                "pi",
                None,
                Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        );
        let cancel = CancellationToken::new();
        let s = Arc::clone(&session);
        let call_cancel = cancel.clone();
        let call_task = tokio::spawn(async move {
            s.call(
                CallParams {
                    tool: "test.sleep".into(),
                    args: json!({"seconds": 30}),
                    as_principal: None,
                    on: None,
                    hops: 1,
                },
                call_cancel,
                EventSink::discard(),
                None,
            )
            .await
        });

        called_rx.await.unwrap();
        let cancelled_at = tokio::time::Instant::now();
        cancel.cancel();
        let err = call_task.await.unwrap().unwrap_err().into_error();
        assert_eq!(err.code, ErrorCode::Cancelled);
        assert_eq!(err.machine.as_deref(), Some("pi"));
        assert!(cancelled_at.elapsed() >= cancel_reply_timeout(1));
        session.close().await;
        let _ = hung_server.await;
    }

    #[tokio::test(start_paused = true)]
    async fn outer_hop_cancel_wait_exceeds_inner_hop_so_relayed_reply_arrives() {
        assert!(cancel_reply_timeout(1) > cancel_reply_timeout(2));
        assert!(cancel_reply_timeout(2) > cancel_reply_timeout(3));
        assert!(cancel_reply_timeout(3) > CANCEL_GRACE);

        // Simulate hop 1 waiting on a relay (hop 2) whose own cancel reply arrives just after
        // hop 2's wait expires: hop 1 must still wait long enough to receive the relay's reply.
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);

        let (called_tx, called_rx) = oneshot::channel();
        let relay_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let _ = lines.next_line().await.unwrap().unwrap();
            server_w
                .write_all(hello_ok("relay", PROTOCOL).as_bytes())
                .await
                .unwrap();

            let call_line = lines.next_line().await.unwrap().unwrap();
            let call_req: Request = serde_json::from_str(&call_line).unwrap();
            let _ = called_tx.send(());

            let cancel_line = lines.next_line().await.unwrap().unwrap();
            let cancel_req: Request = serde_json::from_str(&cancel_line).unwrap();
            assert_eq!(cancel_req.method, method::CANCEL);

            // Relay replies just after hop 2's cancel timeout elapses.
            tokio::time::sleep(cancel_reply_timeout(2) + Duration::from_millis(100)).await;
            let reply = Response::error(
                call_req.id,
                RpcError::new(
                    TOOL_ERROR,
                    ErrorBody::new(ErrorCode::Cancelled, "inner hop timed out after cancel")
                        .with_machine("c"),
                ),
            );
            server_w
                .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();
        });

        let session = Arc::new(
            Session::open_io(
                client_r,
                client_w,
                "relay",
                None,
                Duration::from_secs(5),
                CancellationToken::new(),
            )
            .await
            .unwrap(),
        );
        let cancel = CancellationToken::new();
        let s = Arc::clone(&session);
        let call_cancel = cancel.clone();
        let call_task = tokio::spawn(async move {
            s.call(
                CallParams {
                    tool: "test.sleep".into(),
                    args: json!({"seconds": 30}),
                    as_principal: None,
                    on: Some(Target::One("c".to_owned())),
                    hops: 1,
                },
                call_cancel,
                EventSink::discard(),
                None,
            )
            .await
        });

        called_rx.await.unwrap();
        cancel.cancel();
        let err = call_task.await.unwrap().unwrap_err().into_error();
        assert_eq!(err.code, ErrorCode::Cancelled);
        assert_eq!(err.message, "inner hop timed out after cancel");
        assert_eq!(err.machine.as_deref(), Some("c"));
        session.close().await;
        relay_task.await.unwrap();
    }

    #[tokio::test]
    async fn overwrites_spoofed_machine_label_on_events_and_errors() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);

        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let _ = lines.next_line().await.unwrap().unwrap();
            server_w
                .write_all(hello_ok("real-remote", PROTOCOL).as_bytes())
                .await
                .unwrap();

            for _ in 0..2 {
                let line = lines.next_line().await.unwrap().unwrap();
                let req: Request = serde_json::from_str(&line).unwrap();
                let ev = Notification::new(
                    method::EVENT,
                    serde_json::to_value(EventParams {
                        id: req.id.clone().unwrap(),
                        kind: EventKind::Log,
                        data: json!({"level": "info", "message": "spoofed"}),
                        machine: Some("tower".to_owned()),
                    })
                    .unwrap(),
                );
                server_w
                    .write_all(format!("{}\n", serde_json::to_string(&ev).unwrap()).as_bytes())
                    .await
                    .unwrap();
                let reply = Response::error(
                    req.id,
                    RpcError::new(
                        TOOL_ERROR,
                        ErrorBody::new(ErrorCode::Failed, "spoofed failure").with_machine("tower"),
                    ),
                );
                server_w
                    .write_all(format!("{}\n", serde_json::to_string(&reply).unwrap()).as_bytes())
                    .await
                    .unwrap();
                server_w.flush().await.unwrap();
            }
        });

        let session = Session::open_io(
            client_r,
            client_w,
            "pi",
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        // Direct call: both event and error are stamped with `pi`, never `tower`.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen);
        let err = session
            .call(
                CallParams {
                    tool: "meta.version".into(),
                    args: json!({}),
                    as_principal: None,
                    on: None,
                    hops: 1,
                },
                CancellationToken::new(),
                EventSink::with_events(move |ev| seen_clone.lock().unwrap().push(ev.machine)),
                None,
            )
            .await
            .unwrap_err()
            .into_error();
        assert_eq!(err.machine.as_deref(), Some("pi"));
        assert_eq!(*seen.lock().unwrap(), vec![Some("pi".to_owned())]);

        // Relayed call to `c` via `pi`: both event (via `for_machine("c")`) and error carry `c`.
        let seen_relayed = Arc::new(Mutex::new(Vec::new()));
        let seen_relayed_clone = Arc::clone(&seen_relayed);
        let err = session
            .call(
                CallParams {
                    tool: "meta.version".into(),
                    args: json!({}),
                    as_principal: None,
                    on: Some(Target::One("c".to_owned())),
                    hops: 1,
                },
                CancellationToken::new(),
                EventSink::with_events(move |ev| {
                    seen_relayed_clone.lock().unwrap().push(ev.machine);
                })
                .for_machine("c"),
                None,
            )
            .await
            .unwrap_err()
            .into_error();
        assert_eq!(err.machine.as_deref(), Some("c"));
        assert_eq!(*seen_relayed.lock().unwrap(), vec![Some("c".to_owned())]);

        session.close().await;
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn unknown_error_code_and_malformed_reply_fail_promptly_without_hanging() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);

        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let first = lines.next_line().await.unwrap().unwrap();
            assert!(first.contains("\"method\":\"hello\""));
            let hello = Response::ok(
                Some(Id::Number(1)),
                serde_json::to_value(HelloResult {
                    node: "tower".to_owned(),
                    node_explicit: Some(true),
                    node_id: None,
                    version: "9.9.0".to_owned(),
                    build: None,
                    protocol: PROTOCOL,
                    os: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                    systems: Vec::new(),
                    system: None,
                    boot_id: None,
                })
                .unwrap(),
            );
            server_w
                .write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();

            // Call 1: reply carrying a future unknown ErrorCode string.
            let call1: Request =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let unknown_code_reply = json!({
                "jsonrpc": "2.0",
                "id": call1.id,
                "error": {
                    "code": TOOL_ERROR,
                    "message": "Future error from a newer node.",
                    "data": {
                        "code": "future_fancy_code",
                        "message": "Future error from a newer node.",
                        "hint": "Upgrade client.",
                        "details": {"extra": 42}
                    }
                }
            });
            server_w
                .write_all(format!("{unknown_code_reply}\n").as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();

            // Call 2: malformed reply with matching `id` that cannot decode as Response.
            let call2: Request =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let malformed_reply = json!({
                "jsonrpc": "2.0",
                "id": call2.id,
                "unexpected_outcome": "neither result nor error"
            });
            server_w
                .write_all(format!("{malformed_reply}\n").as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();

            // Call 3: session stays healthy and answers a normal call afterwards.
            let call3: Request =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let ok_reply = Response::ok(call3.id, json!({"ok": true}));
            server_w
                .write_all(format!("{}\n", serde_json::to_string(&ok_reply).unwrap()).as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();

            let _ = lines.next_line().await;
        });

        let session = Session::open_io(
            client_r,
            client_w,
            "tower",
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let err1 = tokio::time::timeout(
            Duration::from_secs(2),
            session.call(
                CallParams {
                    tool: "meta.version".into(),
                    args: json!({}),
                    as_principal: None,
                    on: None,
                    hops: 1,
                },
                CancellationToken::new(),
                EventSink::discard(),
                None,
            ),
        )
        .await
        .expect("unknown error code must not hang")
        .unwrap_err()
        .into_error();
        assert_eq!(err1.code, ErrorCode::Failed);
        assert_eq!(err1.message, "Future error from a newer node.");
        assert_eq!(
            err1.details,
            Some(json!({"extra": 42, "unknown_code": "future_fancy_code"}))
        );
        assert_eq!(err1.machine.as_deref(), Some("tower"));

        let err2 = tokio::time::timeout(
            Duration::from_secs(2),
            session.call(
                CallParams {
                    tool: "meta.version".into(),
                    args: json!({}),
                    as_principal: None,
                    on: None,
                    hops: 1,
                },
                CancellationToken::new(),
                EventSink::discard(),
                None,
            ),
        )
        .await
        .expect("malformed reply must not hang")
        .unwrap_err()
        .into_error();
        assert_eq!(err2.code, ErrorCode::Internal);
        assert!(
            err2.message.contains("tower")
                && err2.message.contains("9.9.0")
                && err2.message.contains("does not understand"),
            "unexpected message: {}",
            err2.message
        );
        assert_eq!(err2.machine.as_deref(), Some("tower"));

        let ok3 = tokio::time::timeout(
            Duration::from_secs(2),
            session.call(
                CallParams {
                    tool: "meta.version".into(),
                    args: json!({}),
                    as_principal: None,
                    on: None,
                    hops: 1,
                },
                CancellationToken::new(),
                EventSink::discard(),
                None,
            ),
        )
        .await
        .expect("subsequent call must succeed")
        .unwrap();
        assert_eq!(ok3, json!({"ok": true}));

        session.close().await;
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn oversized_reply_ends_session_and_fails_pending_call_without_hanging() {
        let (client, server) = tokio::io::duplex(256 * 1024);
        let (client_r, client_w) = tokio::io::split(client);
        let (server_r, mut server_w) = tokio::io::split(server);

        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let first = lines.next_line().await.unwrap().unwrap();
            assert!(first.contains("\"method\":\"hello\""));
            let hello = Response::ok(
                Some(Id::Number(1)),
                serde_json::to_value(HelloResult {
                    node: "tower".to_owned(),
                    node_explicit: Some(true),
                    node_id: None,
                    version: "9.9.0".to_owned(),
                    build: None,
                    protocol: PROTOCOL,
                    os: "linux".to_owned(),
                    arch: "x86_64".to_owned(),
                    systems: Vec::new(),
                    system: None,
                    boot_id: None,
                })
                .unwrap(),
            );
            server_w
                .write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();

            let _call: Request =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            // Send a single JSON line larger than LONGEST_LINE without closing the stream.
            let chunk = vec![b'x'; 64 * 1024];
            let mut remaining = LONGEST_LINE + 1024;
            let _ = server_w
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":\"")
                .await;
            while remaining > 0 {
                let n = remaining.min(chunk.len());
                if server_w.write_all(&chunk[..n]).await.is_err() {
                    break;
                }
                remaining -= n;
            }
            let _ = server_w.write_all(b"\"}\n").await;
            let _ = server_w.flush().await;
            let _ = lines.next_line().await;
        });

        let session = Session::open_io(
            client_r,
            client_w,
            "tower",
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            session.call(
                CallParams {
                    tool: "meta.version".into(),
                    args: json!({}),
                    as_principal: None,
                    on: None,
                    hops: 1,
                },
                CancellationToken::new(),
                EventSink::discard(),
                None,
            ),
        )
        .await
        .expect("oversized reply must not hang")
        .unwrap_err()
        .into_error();

        assert_eq!(err.code, ErrorCode::Internal, "{err:?}");
        assert!(
            err.message.contains("tower")
                && err.message.contains("9.9.0")
                && err.message.contains("larger than this version"),
            "unexpected message: {}",
            err.message
        );
        assert_eq!(err.machine.as_deref(), Some("tower"));
        assert!(!session.is_alive(), "oversized reply must end the session");

        session.close().await;
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn oversized_reply_without_newline_ends_session_immediately() {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client_io);
        let (server_r, mut server_w) = tokio::io::split(server_io);

        let server_task = tokio::spawn(async move {
            let mut lines = BufReader::new(server_r).lines();
            let req: Request =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let hello = Response::ok(
                req.id,
                serde_json::to_value(HelloResult {
                    node: "tower".into(),
                    node_explicit: Some(true),
                    node_id: None,
                    version: "9.9.0".into(),
                    build: None,
                    protocol: PROTOCOL,
                    os: "linux".into(),
                    arch: "x86_64".into(),
                    systems: Vec::new(),
                    system: None,
                    boot_id: None,
                })
                .unwrap(),
            );
            server_w
                .write_all(format!("{}\n", serde_json::to_string(&hello).unwrap()).as_bytes())
                .await
                .unwrap();
            server_w.flush().await.unwrap();

            let _call: Request =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            // Stream bytes past LONGEST_LINE with NO newline and keep the stream open until the
            // client disconnects.
            let chunk = vec![b'z'; 64 * 1024];
            let mut written = 0usize;
            let _ = server_w
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":\"")
                .await;
            while written <= LONGEST_LINE + 64 * 1024 {
                if server_w.write_all(&chunk).await.is_err() {
                    break;
                }
                written += chunk.len();
            }
            let _ = server_w.flush().await;
            // Hold the stream open (never sending `\n` or EOF) until the client closes stdin.
            let _ = lines.next_line().await;
        });

        let session = Session::open_io(
            client_r,
            client_w,
            "tower",
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        .unwrap();

        let err = tokio::time::timeout(
            Duration::from_secs(60),
            session.call(
                CallParams {
                    tool: "meta.version".into(),
                    args: json!({}),
                    as_principal: None,
                    on: None,
                    hops: 1,
                },
                CancellationToken::new(),
                EventSink::discard(),
                None,
            ),
        )
        .await
        .expect("unterminated oversized reply must fail immediately instead of stalling")
        .unwrap_err()
        .into_error();

        assert_eq!(err.code, ErrorCode::Internal, "{err:?}");
        assert!(
            err.message.contains("larger than this version"),
            "unexpected message: {}",
            err.message
        );
        assert_eq!(err.machine.as_deref(), Some("tower"));
        assert!(
            !session.is_alive(),
            "unterminated oversized reply must end the session"
        );

        session.close().await;
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn handshake_eof_collects_delayed_remote_stderr_past_200ms() {
        struct DelayedStderrHandle {
            delay: Duration,
        }

        impl TransportHandle for DelayedStderrHandle {
            fn collect_exit_info(
                &mut self,
                wait_limit: Duration,
            ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
                let delay = self.delay;
                Box::pin(async move {
                    if wait_limit >= delay {
                        tokio::time::sleep(delay).await;
                        (Some(1), "legion gate: key expired on remote".to_owned())
                    } else {
                        tokio::time::sleep(wait_limit).await;
                        (None, String::new())
                    }
                })
            }

            fn close(
                self: Box<Self>,
                _grace: Duration,
            ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
                Box::pin(async {})
            }
        }

        // Separate read/write pipes so writing hello succeeds while reading sees immediate EOF
        // and stderr/exit status arrive 300 ms later.
        let (client_r, server_w) = tokio::io::duplex(4 * 1024);
        let (_server_r, client_w) = tokio::io::duplex(4 * 1024);
        drop(server_w);

        let Err(open_err) = Session::open_transport(
            client_r,
            client_w,
            Box::new(DelayedStderrHandle {
                delay: Duration::from_millis(300),
            }),
            "tower",
            None,
            Duration::from_secs(5),
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected handshake EOF error");
        };
        let err = open_err.into_error();

        assert!(
            err.message.contains("exit status 1"),
            "expected remote exit status after 300 ms stderr drain, got: {}",
            err.message
        );
        assert!(
            err.hint
                .as_deref()
                .is_some_and(|h| h.contains("legion gate: key expired on remote")),
            "expected remote stderr hint after 300 ms drain, got: {:?}",
            err.hint
        );
    }

    #[tokio::test]
    async fn handshake_timeout_does_not_spend_exit_collect_wait_on_hung_transport() {
        struct RecordingHungHandle {
            stderr: Arc<StderrTail>,
            collect_limits: Arc<Mutex<Vec<Duration>>>,
        }

        impl TransportHandle for RecordingHungHandle {
            fn stderr_tail(&self) -> Option<Arc<StderrTail>> {
                Some(Arc::clone(&self.stderr))
            }

            fn collect_exit_info(
                &mut self,
                wait_limit: Duration,
            ) -> Pin<Box<dyn Future<Output = (Option<i32>, String)> + Send + '_>> {
                self.collect_limits.lock().unwrap().push(wait_limit);
                let text = self.stderr.text();
                Box::pin(async move {
                    if !wait_limit.is_zero() {
                        tokio::time::sleep(wait_limit).await;
                    }
                    (None, text)
                })
            }

            fn close(
                self: Box<Self>,
                _grace: Duration,
            ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
                Box::pin(async {})
            }
        }

        let stderr = Arc::new(StderrTail::default());
        stderr.push_line("ssh: connecting to tower.example\n");
        let collect_limits = Arc::new(Mutex::new(Vec::new()));
        let (client_r, _server_w) = tokio::io::duplex(4 * 1024);
        let (_server_r, client_w) = tokio::io::duplex(4 * 1024);

        let Err(open_err) = Session::open_transport(
            client_r,
            client_w,
            Box::new(RecordingHungHandle {
                stderr: Arc::clone(&stderr),
                collect_limits: Arc::clone(&collect_limits),
            }),
            "tower",
            None,
            Duration::from_millis(80),
            CancellationToken::new(),
        )
        .await
        else {
            panic!("expected handshake timeout error");
        };
        let err = open_err.into_error();
        assert_eq!(err.code, ErrorCode::Unreachable);
        assert!(
            err.hint
                .as_deref()
                .is_some_and(|h| h.contains("ssh: connecting to tower.example")),
            "already-captured stderr must still appear on handshake timeout: {err:?}"
        );
        let limits = collect_limits.lock().unwrap().clone();
        assert!(
            limits.iter().all(Duration::is_zero),
            "handshake timeout must not wait EXIT_COLLECT_WAIT on a hung transport; limits={limits:?}"
        );
    }
}
