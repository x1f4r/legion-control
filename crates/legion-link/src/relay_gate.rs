//! The send rule for unsealed relays.
//!
//! Once a machine's ratchet has engaged (it completed a sealed session), this device never begins
//! writing anything addressed to it to a relay outside a sealed tunnel. The rule is enforced at
//! the moment bytes are handed to the transport, not when an answer comes back: a relay that
//! could forge a late answer could forge an early one just as well, so dropping late answers buys
//! nothing, while never sending a new request keeps every later request on the sealed route.
//!
//! [`RelayGate`] is that check. Every frame written to an unsealed relay on behalf of another
//! machine (a JSON-RPC call or tools listing with `on`, a relayed stream `get` or `put` header,
//! each pipelined window, each upload byte) is a [`Frame`] whose only write path asks the gate.
//! [`RelayGate::admit`] reads the ratchet under the configuration lock that sets it
//! (`Link::mark_node_sealed` takes the same lock) and, in the same step, hands the frame's first
//! bytes to the transport with a non-blocking `poll_write`. So a ratchet engaged before that step
//! stops the frame before any byte leaves, and one engaged after it finds the frame already on
//! the wire, where it finishes on the relay it was sent through.
//!
//! A refusal is told apart from any other error by a local tag ([`ErrorBody::local_tag`]) that
//! never crosses the wire, never by its `details`: a relay can copy a refusal's `details` into an
//! error of its own, but it cannot make that error a refusal.

use std::collections::HashSet;
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use legion_proto::{ErrorBody, ErrorCode, Target};
use serde_json::json;
use tokio::io::AsyncWrite;

use crate::link::{Link, LinkConfig};
use crate::{DETAIL_SENT, REASON_SEAL_REQUIRED};

/// `details.cause` of a [`RelayGate`] refusal: the machine is ratcheted, so this relay may not
/// carry anything new for it.
pub(crate) const CAUSE_RATCHETED: &str = "ratcheted";

/// The local tag ([`ErrorBody::with_local_tag`]) on every [`RelayGate`] refusal. It is what makes
/// a refusal one: the tag never crosses the wire, so no peer can produce it, whatever the
/// `details` of its error say.
const GATE_REFUSAL_TAG: &str = "legion_link::relay_gate";

/// The local tag on the `seal_required` error a router gives when a ratcheted machine has no
/// sealed route (`seal_required_error` in `link.rs`).
pub(crate) const SEAL_REQUIRED_TAG: &str = "legion_link::seal_required";

/// Whether `err` is a sealed-session refusal this device made: a [`RelayGate`] refusal or a
/// router's `seal_required`. Only such an error may be shown as one. A peer's error never
/// qualifies, whatever its `details.reason` says, since the tag never crosses the wire (and
/// errors read from peers lose any `seal_required` reason on arrival).
pub fn is_local_seal_refusal(err: &ErrorBody) -> bool {
    matches!(err.local_tag(), Some(GATE_REFUSAL_TAG | SEAL_REQUIRED_TAG))
        && err
            .details
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(serde_json::Value::as_str)
            == Some(REASON_SEAL_REQUIRED)
}

/// Which machines a request sent to a node with `on` reaches through that node.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// One machine, answered bare: `on: "<machine>"`, or a list naming only that machine.
    One(String),
    /// Several machines, answered as a fan-out keyed by machine, in order without repeats.
    Listed(Vec<String>),
    /// `on: "all"`: the node itself and its `fleet.toml` machines, which only that node knows.
    All,
}

impl Reach {
    /// What `target` reaches: a list naming one machine, however often, reaches only it.
    pub(crate) fn of(target: &Target) -> Self {
        match target {
            Target::One(machine) => Self::One(machine.clone()),
            Target::Many(names) => match sole_name(names) {
                Some(machine) => Self::One(machine.to_owned()),
                None => {
                    let mut seen = HashSet::new();
                    Self::Listed(
                        names
                            .iter()
                            .filter(|name| seen.insert(name.as_str()))
                            .cloned()
                            .collect(),
                    )
                }
            },
            Target::All => Self::All,
        }
    }
}

/// The one machine `names` lists, however often, when it lists only one.
pub(crate) fn sole_name(names: &[String]) -> Option<&str> {
    let first = names.first()?;
    names
        .iter()
        .all(|name| name == first)
        .then_some(first.as_str())
}

/// The first machine `reach` takes through `via` whose ratchet has engaged in `cfg`, if any.
///
/// `via` answering for itself is never refused: that answer comes over `via`'s own session. For
/// `all` only `via` knows which machines it covers, so any ratcheted machine other than `via`
/// counts.
pub(crate) fn first_sealed_reached(reach: &Reach, via: &str, cfg: &LinkConfig) -> Option<String> {
    let sealed = |machine: &str| machine != via && cfg.node(machine).is_some_and(|n| n.sealed);
    match reach {
        Reach::One(machine) => sealed(machine).then(|| machine.clone()),
        Reach::Listed(machines) => machines.iter().find(|m| sealed(m)).cloned(),
        Reach::All => cfg
            .nodes
            .iter()
            .find(|n| n.sealed && n.node != via)
            .map(|n| n.node.clone()),
    }
}

/// The refusal for a frame [`RelayGate`] kept from `via`: `machine` is ratcheted, and nothing was
/// sent. Callers reroute on it (see [`is_gate_refusal`]) instead of showing it. Its `details`
/// describe it for a reader; only its local tag identifies it.
pub(crate) fn gate_refusal(machine: &str, via: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Unsupported,
        format!(
            "Kept a request for {machine} from the unsealed relay {via}: {machine} has completed a sealed session, so only a sealed session may carry requests to it."
        ),
    )
    .with_hint(format!(
        "Nothing was sent. Reach {machine} directly or through a relay that can open a sealed tunnel."
    ))
    .with_machine(machine)
    .with_details(json!({
        "reason": REASON_SEAL_REQUIRED,
        "cause": CAUSE_RATCHETED,
        "target": machine,
        "relay": via,
        DETAIL_SENT: false,
    }))
    .with_local_tag(GATE_REFUSAL_TAG)
}

/// Whether `err` is a [`RelayGate`] refusal made by this process. Only the local tag counts: an
/// error read from a peer never carries one, so a relay cannot pass off its own error as a
/// refusal by copying a refusal's `details`.
pub(crate) fn is_gate_refusal(err: &ErrorBody) -> bool {
    err.local_tag() == Some(GATE_REFUSAL_TAG)
}

/// The send rule for one relay and the machines a request reaches through it.
///
/// Made only by [`Link::relay_gate`]. Cheap to clone: a handle to the link and two names.
#[derive(Clone)]
pub struct RelayGate {
    link: Link,
    via: String,
    reach: Reach,
}

impl std::fmt::Debug for RelayGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayGate")
            .field("via", &self.via)
            .field("reach", &self.reach)
            .finish_non_exhaustive()
    }
}

impl Link {
    /// The gate for frames written to `via` on behalf of the machines `reach` names.
    pub(crate) fn relay_gate(&self, via: &str, reach: &Reach) -> RelayGate {
        RelayGate {
            link: self.clone(),
            via: via.to_owned(),
            reach: reach.clone(),
        }
    }

    /// Whether `err` is a [`RelayGate`] refusal: made on this device, for a machine whose ratchet
    /// has engaged. A ratchet never disengages while a request is routed, so a lookalike that a
    /// relay slipped through for a machine that is not ratcheted is not taken for one.
    pub(crate) fn refused_by_gate(&self, err: &ErrorBody) -> bool {
        is_gate_refusal(err)
            && err.machine.as_deref().is_some_and(|machine| {
                self.with_config_locked(|cfg| cfg.node(machine).is_some_and(|n| n.sealed))
            })
    }
}

impl RelayGate {
    /// The relay this gate guards.
    pub(crate) fn via(&self) -> &str {
        &self.via
    }

    /// The `on` of an envelope this gate guards: the machines it reaches through the relay.
    pub(crate) fn on(&self) -> serde_json::Value {
        match &self.reach {
            Reach::One(machine) => json!(machine),
            Reach::Listed(machines) => json!(machines),
            Reach::All => json!("all"),
        }
    }

    /// Runs `write` (a non-blocking `poll_write` of a frame's first bytes) only if no machine
    /// this gate reaches is ratcheted, with the configuration locked so the ratchet cannot
    /// engage between the check and the write. Otherwise returns the refusal and runs nothing.
    pub(crate) fn admit<T>(&self, write: impl FnOnce() -> T) -> Result<T, ErrorBody> {
        self.link.with_config_locked(|cfg| {
            match first_sealed_reached(&self.reach, &self.via, cfg) {
                Some(machine) => Err(gate_refusal(&machine, &self.via)),
                None => Ok(write()),
            }
        })
    }

    /// A frame for this relay, written only through [`RelayGate::admit`].
    pub(crate) fn frame(&self, bytes: Vec<u8>) -> Frame {
        Frame {
            bytes,
            gate: Some(self.clone()),
            written: 0,
        }
    }
}

/// Why a [`Frame`] could not be written.
#[derive(Debug)]
pub(crate) enum FrameWriteError {
    /// The gate refused it; no byte was written.
    Refused(ErrorBody),
    /// The transport failed; `started` says whether any byte had already been accepted.
    Io { error: io::Error, started: bool },
}

/// One frame on its way to a transport. A frame for an unsealed relay asks its [`RelayGate`]
/// before its first byte; once that byte is accepted, the rest is written unconditionally,
/// because the relay already holds the start of the request.
#[derive(Debug)]
pub(crate) struct Frame {
    bytes: Vec<u8>,
    gate: Option<RelayGate>,
    written: usize,
}

impl Frame {
    /// A frame for a peer that is the machine itself (direct, sealed, or local), which needs no
    /// gate.
    pub(crate) fn direct(bytes: Vec<u8>) -> Self {
        Self {
            bytes,
            gate: None,
            written: 0,
        }
    }

    /// Whether any byte of this frame has been accepted by the transport.
    pub(crate) fn started(&self) -> bool {
        self.written > 0
    }

    /// Whether the whole frame has been written.
    #[cfg(test)]
    pub(crate) fn is_done(&self) -> bool {
        self.written >= self.bytes.len()
    }

    /// Writes as much of the frame as `writer` accepts now. While no byte has been accepted, each
    /// poll asks the gate again, so a ratchet that engages while the transport is full still
    /// stops the frame. Does not flush.
    pub(crate) fn poll_write_to<W: AsyncWrite + Unpin + ?Sized>(
        &mut self,
        cx: &mut Context<'_>,
        writer: &mut W,
    ) -> Poll<Result<(), FrameWriteError>> {
        while self.written < self.bytes.len() {
            let polled = if self.written == 0 {
                match &self.gate {
                    Some(gate) => {
                        let bytes = &self.bytes;
                        match gate.admit(|| Pin::new(&mut *writer).poll_write(cx, bytes)) {
                            Ok(polled) => polled,
                            Err(refusal) => {
                                return Poll::Ready(Err(FrameWriteError::Refused(refusal)));
                            }
                        }
                    }
                    None => Pin::new(&mut *writer).poll_write(cx, &self.bytes),
                }
            } else {
                Pin::new(&mut *writer).poll_write(cx, &self.bytes[self.written..])
            };
            match polled {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(FrameWriteError::Io {
                        error: io::Error::new(io::ErrorKind::WriteZero, "pipe closed"),
                        started: self.started(),
                    }));
                }
                Poll::Ready(Ok(n)) => self.written += n,
                Poll::Ready(Err(error)) => {
                    return Poll::Ready(Err(FrameWriteError::Io {
                        error,
                        started: self.started(),
                    }));
                }
            }
        }
        Poll::Ready(Ok(()))
    }

    /// Writes the whole frame to `writer` (without flushing).
    pub(crate) async fn write_to<W: AsyncWrite + Unpin + ?Sized>(
        &mut self,
        writer: &mut W,
    ) -> Result<(), FrameWriteError> {
        std::future::poll_fn(|cx| self.poll_write_to(cx, writer)).await
    }
}

/// Writes `buf` to `writer` through `gate`: an upload byte for an unsealed relay is a frame of
/// its own, so each write asks the gate before handing bytes to the transport.
pub(crate) fn poll_gated_write<W: AsyncWrite + Unpin + ?Sized>(
    gate: Option<&RelayGate>,
    cx: &mut Context<'_>,
    writer: &mut W,
    buf: &[u8],
) -> Result<Poll<io::Result<usize>>, ErrorBody> {
    match gate {
        Some(gate) => gate.admit(|| Pin::new(writer).poll_write(cx, buf)),
        None => Ok(Pin::new(writer).poll_write(cx, buf)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::invite::SshTarget;
    use crate::link::NodeLink;

    fn target() -> SshTarget {
        SshTarget {
            hosts: vec!["192.0.2.10".into()],
            port: 22,
            user: "me".into(),
            host_keys: vec![],
        }
    }

    /// `tower` (a relay), `pi` and `nas`, with `sealed` ratcheted.
    fn config(sealed: &[&str]) -> LinkConfig {
        let mut cfg = LinkConfig::default();
        for name in ["tower", "pi", "nas"] {
            let mut entry = NodeLink::ssh(name, target(), None);
            entry.sealed = sealed.contains(&name);
            cfg.upsert_node(entry);
        }
        cfg
    }

    fn listed(names: &[&str]) -> Reach {
        Reach::Listed(names.iter().map(|n| (*n).to_owned()).collect())
    }

    #[test]
    fn the_gate_table_refuses_exactly_a_ratcheted_machine_other_than_the_relay() {
        let one = |m: &str| Reach::One(m.to_owned());
        // (reach, via, sealed machines, refused machine)
        let table: Vec<(Reach, &str, &[&str], Option<&str>)> = vec![
            // One machine.
            (one("pi"), "tower", &[], None),
            (one("pi"), "tower", &["pi"], Some("pi")),
            (one("pi"), "tower", &["nas"], None),
            (one("tower"), "tower", &["tower"], None),
            (one("pi"), "tower", &["tower"], None),
            // A list: any one ratcheted machine refuses the whole frame.
            (listed(&["pi", "nas"]), "tower", &[], None),
            (listed(&["pi", "nas"]), "tower", &["nas"], Some("nas")),
            (listed(&["pi", "nas"]), "tower", &["pi", "nas"], Some("pi")),
            (listed(&["tower", "pi"]), "tower", &["tower"], None),
            (
                listed(&["tower", "pi"]),
                "tower",
                &["tower", "pi"],
                Some("pi"),
            ),
            // `all`: every ratcheted machine but the relay counts, named or not.
            (Reach::All, "tower", &[], None),
            (Reach::All, "tower", &["tower"], None),
            (Reach::All, "tower", &["nas"], Some("nas")),
            (Reach::All, "pi", &["tower"], Some("tower")),
        ];
        for (reach, via, sealed, refused) in table {
            let cfg = config(sealed);
            assert_eq!(
                first_sealed_reached(&reach, via, &cfg).as_deref(),
                refused,
                "{reach:?} via {via} with {sealed:?} ratcheted"
            );
            let link = Link::new(cfg);
            let gate = link.relay_gate(via, &reach);
            let mut ran = false;
            let outcome = gate.admit(|| ran = true);
            assert_eq!(outcome.is_ok(), refused.is_none(), "{reach:?} via {via}");
            assert_eq!(ran, refused.is_none(), "{reach:?} via {via}");
            if let (Err(err), Some(machine)) = (outcome, refused) {
                assert!(is_gate_refusal(&err), "{err:?}");
                assert_eq!(err.code, ErrorCode::Unsupported);
                assert_eq!(err.machine.as_deref(), Some(machine));
                let details = err.details.as_ref().unwrap();
                assert_eq!(details["relay"], json!(via));
                assert_eq!(details[DETAIL_SENT], json!(false));
            }
        }
    }

    #[test]
    fn a_list_naming_one_machine_reaches_only_it() {
        let many = |names: &[&str]| Target::Many(names.iter().map(|n| (*n).to_owned()).collect());
        assert_eq!(Reach::of(&many(&["pi", "pi"])), Reach::One("pi".into()));
        assert_eq!(
            Reach::of(&many(&["pi", "nas", "pi"])),
            listed(&["pi", "nas"])
        );
        assert_eq!(Reach::of(&Target::All), Reach::All);
    }

    #[test]
    fn a_remote_error_cannot_pass_for_a_gate_refusal() {
        let refusal = gate_refusal("pi", "tower");
        assert!(is_gate_refusal(&refusal));
        // A relay that copies a refusal word for word, and an error this device then marks as
        // unsent, are still not refusals: the tag never crosses the wire.
        let copied: ErrorBody =
            serde_json::from_value(serde_json::to_value(&refusal).unwrap()).unwrap();
        assert_eq!(copied.details, refusal.details);
        assert!(!is_gate_refusal(&copied));
        assert!(!is_local_seal_refusal(&copied));
        assert!(!is_gate_refusal(&crate::unsent_via(copied, "tower")));
        assert!(is_local_seal_refusal(&refusal));
    }

    /// An error read from a peer never keeps a `seal_required` reason, so it cannot be shown as
    /// this device's refusal either.
    #[test]
    fn a_peer_error_loses_a_seal_required_reason_on_arrival() {
        let wire = serde_json::json!({
            "code": "unsupported",
            "message": "copied",
            "details": {
                "reason": REASON_SEAL_REQUIRED,
                "cause": CAUSE_RATCHETED,
                "relay": "tower",
                DETAIL_SENT: false,
            },
        });
        let read = crate::decode_remote_error(&wire, "tower");
        assert_eq!(read.details, Some(serde_json::json!({ "relay": "tower" })));
        assert!(!is_local_seal_refusal(&read));
        // Any other reason stays as the peer wrote it.
        let other = serde_json::json!({
            "code": "unsupported",
            "message": "old",
            "details": { "reason": "relay_too_old", "cause": "x" },
        });
        assert_eq!(
            crate::decode_remote_error(&other, "tower").details,
            Some(serde_json::json!({ "reason": "relay_too_old", "cause": "x" }))
        );
    }

    #[test]
    fn a_refusal_counts_only_while_its_machine_is_ratcheted() {
        let link = Link::new(config(&["pi"]));
        let refusal = gate_refusal("pi", "tower");
        assert!(link.refused_by_gate(&refusal));
        // A machine forgotten (or never ratcheted) since: the refusal no longer explains anything,
        // so the routers treat it like any other unsent failure.
        assert!(!link.refused_by_gate(&gate_refusal("nas", "tower")));
        assert!(!link.refused_by_gate(&gate_refusal("laptop", "tower")));
    }

    /// A writer that accepts up to `budget` more bytes, then reports pending.
    struct Valve {
        budget: usize,
        got: Vec<u8>,
    }

    impl AsyncWrite for Valve {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.budget == 0 {
                return Poll::Pending;
            }
            let take = buf.len().min(self.budget);
            self.budget -= take;
            self.got.extend_from_slice(&buf[..take]);
            Poll::Ready(Ok(take))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[test]
    fn a_frame_not_yet_started_asks_the_gate_again_on_every_poll() {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let link = Link::new(config(&[]));
        let mut frame = link
            .relay_gate("tower", &Reach::One("pi".into()))
            .frame(b"0123456789".to_vec());
        let mut valve = Valve {
            budget: 0,
            got: Vec::new(),
        };
        assert!(frame.poll_write_to(&mut cx, &mut valve).is_pending());
        assert!(!frame.started());

        link.mark_node_sealed("pi");
        valve.budget = 100;
        let refused = frame.poll_write_to(&mut cx, &mut valve);
        assert!(
            matches!(&refused, Poll::Ready(Err(FrameWriteError::Refused(err))) if is_gate_refusal(err)),
            "{refused:?}"
        );
        assert!(valve.got.is_empty());
    }

    #[test]
    fn a_started_frame_finishes_though_the_ratchet_engages_mid_frame() {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let link = Link::new(config(&[]));
        let mut frame = link
            .relay_gate("tower", &Reach::One("pi".into()))
            .frame(b"0123456789".to_vec());
        let mut valve = Valve {
            budget: 3,
            got: Vec::new(),
        };
        assert!(frame.poll_write_to(&mut cx, &mut valve).is_pending());
        assert!(frame.started());

        link.mark_node_sealed("pi");
        valve.budget = 100;
        assert!(matches!(
            frame.poll_write_to(&mut cx, &mut valve),
            Poll::Ready(Ok(()))
        ));
        assert!(frame.is_done());
        assert_eq!(valve.got, b"0123456789");
    }

    #[test]
    fn a_direct_frame_needs_no_gate() {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut frame = Frame::direct(b"hello".to_vec());
        let mut valve = Valve {
            budget: 100,
            got: Vec::new(),
        };
        assert!(matches!(
            frame.poll_write_to(&mut cx, &mut valve),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(valve.got, b"hello");
    }
}
