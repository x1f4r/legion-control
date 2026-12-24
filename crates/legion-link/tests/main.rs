//! The tests of sessions, routes and relays over in-process SSH, in one program: a program per file
//! would compile and link the same code once for each of them. `resume` stays on its own because it
//! needs no SSH, `sshd` because a script runs it against a real server, and `ssh_bridge` because its
//! two tests start real programs one after the other and take longer than everything here.

mod common;

mod content_reopen;
mod fan_out_answers;
mod fleet_routes;
mod pairing;
mod ratchet_route_state;
mod relay_gate;
mod relays_word;
#[cfg(feature = "testing")]
mod sealed_auth;
mod sealed_sessions;
