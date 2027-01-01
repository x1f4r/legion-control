//! Two or three machines on this computer, each with a home and a node of its own, that reach each
//! other over the loopback address with the real program. One module for each part; each is filled
//! with the part it tests.

#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

mod bytes;
mod calls;
mod connect;
mod exec;
mod fwd;
mod guest;
mod join;
mod node;
mod phone;
mod rollout;
mod sftp;
mod ssh;
mod term;
mod tools;
mod udp;
mod update;
mod web;
