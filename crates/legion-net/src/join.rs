//! The tools by which a fleet decides which keys belong to it. They ask for changes, and a person
//! signs them with `legion sign`; only a block counts at once, and only on the machine it is made on.
//!
//! Only the seam: the tools have the names, rights and arguments they will keep, and each says that
//! it cannot yet.
#![expect(dead_code, reason = "no tool looks at its arguments yet")]

use legion_core::{Ctx, Registry, ToolError};
use legion_proto::Effect;
use legion_wire::peers::SignedList;
use legion_wire::{PeerKey, not_yet};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use crate::pool::Fleet;
use crate::tools::FleetTool;

/// Adds the tools by which machines get to know each other's keys.
pub(crate) fn register(registry: &mut Registry, fleet: Fleet) {
    registry.add(FleetTool::<PeersArgs, Value, _>::new(
        "fleet.peers",
        Effect::Read,
        "Return the fleet as this machine knows it by keys: the machines, phones and relays of its signed list with what each may do, the number of that list, the keys blocked on this machine alone, the changes that were asked here and wait for a signature, the last move to another fleet, and what is wrong. Call with on=\"all\" to see which machines still have an older list.",
        fleet.clone(),
        |fleet, ctx, args| Box::pin(peers(fleet, ctx, args)),
    ));
    registry.add(FleetTool::<JoinArgs, Value, _>::new(
        "fleet.join",
        Effect::Admin,
        "Ask for a machine that is reached over ssh today to become a machine of the signed list, which every other one then reaches by its key, without ssh. Reads its key over that ssh login, installs the node there if it is missing, gives it the list, and files the request. `machine: \"all\"` does it for every machine in fleet.toml; those that are off are named and can join later. Nothing is let in before a person has confirmed it with `legion sign` at a terminal. The first time, run it at a terminal: that makes the fleet and shows its code, once. Needs the owner role. For a machine without ssh, use `fleet.invite`.",
        fleet.clone(),
        |fleet, ctx, args| Box::pin(join(fleet, ctx, args)),
    ));
    registry.add(FleetTool::<InviteArgs, Value, _>::new(
        "fleet.invite",
        Effect::Admin,
        "Make an invitation for a machine that ssh does not reach: one line, which a person pastes into `legion join` on that machine. The line lets nobody in. It only lets a machine ask, and a person then compares the short key that `legion join` shows and confirms it with `legion sign` at a terminal. `off: true` ends every open invitation of this machine. The first time, run it at a terminal: that makes the fleet and shows its code, once. Needs the owner role. The line is shown once and never logged.",
        fleet.clone(),
        |fleet, ctx, args| Box::pin(invite(fleet, ctx, args)),
    ));
    registry.add(FleetTool::<SetArgs, Value, _>::new(
        "fleet.set",
        Effect::Admin,
        "Ask for a change to a machine of the signed list: the principal it acts as, its name, or the addresses it is always tried at. Nothing changes before a person has confirmed it with `legion sign` at a terminal. A machine whose principal becomes a lesser one can still log in by ssh as the owner wherever its ssh key stands; the reply names those places. Needs the owner role.",
        fleet.clone(),
        |fleet, ctx, args| Box::pin(set(fleet, ctx, args)),
    ));
    registry.add(FleetTool::<RelayArgs, Value, _>::new(
        "fleet.relay",
        Effect::Admin,
        "Ask for a relay to be added to the signed list, or with `remove: true` for one to be taken off it. A relay is a server that runs `legion relay`, where machines meet that cannot reach each other directly; it passes on packets that it cannot read, and may do nothing on any machine. Nothing changes before a person has confirmed it with `legion sign` at a terminal. Needs the owner role.",
        fleet.clone(),
        |fleet, ctx, args| Box::pin(relay(fleet, ctx, args)),
    ));
    registry.add(FleetTool::<BlockArgs, Value, _>::new(
        "fleet.block",
        Effect::Admin,
        "Block a machine or phone on this machine alone, at once and without a signature: its connections close within 2 seconds, and nothing of it is served any more. `fleet.remove` and `device.remove` call it on the other machines; to get rid of a machine everywhere, use those. With `ssh` the named ssh keys are also taken out of authorized_keys here, and with `ssh` alone nothing is blocked. `off: true` ends a block that no signed list has confirmed, and puts the ssh keys back that it took out. The reply lists the ssh keys that may still log in here. Needs the owner role.",
        fleet.clone(),
        |fleet, ctx, args| Box::pin(block(fleet, ctx, args)),
    ));
    registry.add(FleetTool::<IdentityArgs, Value, _>::new(
        "fleet.identity",
        Effect::Admin,
        "Used by `fleet.join`: return the public key of this machine with a signature over `nonce`, which shows that the key is its own, and how it is reached. Makes the key if there is none yet.",
        fleet.clone(),
        |fleet, ctx, args| Box::pin(identity(fleet, ctx, args)),
    ));
    registry.add(FleetTool::<AcceptArgs, Value, _>::new(
        "fleet.accept",
        Effect::Admin,
        "Used by `legion sign` and `fleet.join` on every other machine: take over a signed list. It counts by its signature, whoever brings it, and only if it is newer than the one this machine has. With `fleet` it begins to trust that fleet, which only a call at the machine or over its ssh login can do; a machine that is part of another fleet refuses unless `replace: true` is given.",
        fleet,
        |fleet, ctx, args| Box::pin(accept(fleet, ctx, args)),
    ));
}

/// Arguments of `fleet.peers`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PeersArgs {
    /// Return the signed list itself too, as `fleet.accept` takes it. Off unless given as true.
    #[serde(default)]
    signed: bool,
}

/// Arguments of `fleet.join`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct JoinArgs {
    /// A machine in fleet.toml, or `"all"`.
    machine: String,
    /// The principal it acts as on the machines of the fleet, as policy.toml names it; `"owner"`
    /// when absent.
    #[serde(default)]
    principal: Option<String>,
    /// Which system of it, if it has several. The one that runs when absent.
    #[serde(default)]
    system: Option<String>,
    /// Take the key the machine has now in place of the one the list has for it, as after a new
    /// installation, and take the machine out of another fleet it is part of. Off unless given as
    /// true.
    #[serde(default)]
    replace: bool,
}

/// Arguments of `fleet.invite`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InviteArgs {
    /// The name the machine gets in the fleet; the one it calls itself when absent.
    #[serde(default)]
    name: Option<String>,
    /// The name of its system, for a machine that has several; the one it gives when absent.
    #[serde(default)]
    system: Option<String>,
    /// The principal it acts as on the machines of the fleet, as policy.toml names it; `"owner"`
    /// when absent.
    #[serde(default)]
    principal: Option<String>,
    /// How long the line can be used, as a number and `m`; `"15m"` when absent, which is the most.
    #[serde(default)]
    valid: Option<String>,
    /// End every open invitation of this machine in place of making one. Off unless given as true.
    #[serde(default)]
    off: bool,
}

/// Arguments of `fleet.set`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SetArgs {
    /// The machine, as the list names it.
    machine: String,
    /// Which system of it. Required if the list has several.
    #[serde(default)]
    system: Option<String>,
    /// The principal it acts as from then on, as policy.toml names it, or `"nobody"`.
    #[serde(default)]
    principal: Option<String>,
    /// Its new name.
    #[serde(default)]
    name: Option<String>,
    /// The addresses it is always tried at, such as `"192.0.2.10:41414"`, in place of those the list
    /// has. An empty list takes them away.
    #[serde(default)]
    addrs: Option<Vec<String>>,
}

/// Arguments of `fleet.relay`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RelayArgs {
    /// Its address, such as `"https://relay.example"`.
    url: String,
    /// Its public key in 64 hex digits. Required unless it is taken off the list.
    #[serde(default)]
    key: Option<PeerKeyArg>,
    /// The UDP port at which it tells machines their own address; 7842 when absent.
    #[serde(default)]
    quic_port: Option<u16>,
    /// Ask for it to be taken off the list. Off unless given as true.
    #[serde(default)]
    remove: bool,
}

/// Arguments of `fleet.block`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct BlockArgs {
    /// A machine of the list, with every system and so every key it has. Give `name` or `key`, not
    /// both.
    #[serde(default)]
    name: Option<String>,
    /// One key in 64 hex digits.
    #[serde(default)]
    key: Option<PeerKeyArg>,
    /// Somebody else had the key: what was made with it here ends too, which is its guests, grants,
    /// forwards, terminals and jobs. Off unless given as true.
    #[serde(default)]
    stolen: bool,
    /// Public ssh keys to take out of authorized_keys on this machine, each as it stands there.
    #[serde(default)]
    ssh: Vec<String>,
    /// End the block in place of making one. Off unless given as true.
    #[serde(default)]
    off: bool,
}

/// Arguments of `fleet.identity`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdentityArgs {
    /// 32 hex digits that the caller has just made up.
    nonce: String,
}

/// Arguments of `fleet.accept`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AcceptArgs {
    /// The signed list, as `fleet.peers signed=true` returns it.
    #[schemars(with = "SignedListShape")]
    list: SignedList,
    /// The key of the fleet to trust from now on, in 64 hex digits. Absent for a list of the fleet
    /// this machine is in.
    #[serde(default)]
    fleet: Option<PeerKeyArg>,
    /// Leave the fleet this machine is in for that one. Off unless given as true.
    #[serde(default)]
    replace: bool,
}

/// What a [`SignedList`] looks like to whoever reads the schema.
#[derive(JsonSchema)]
struct SignedListShape {
    /// The version of this object.
    v: u32,
    /// The list as JSON text, byte for byte as it was signed.
    list: String,
    /// The signature over that text, in hex.
    sig: String,
    /// What a relay is told, as JSON text.
    relay: String,
    /// The signature over that text, in hex.
    relay_sig: String,
}

/// A key in an argument, which is refused with the argument's name if it is none.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(transparent)]
struct PeerKeyArg(#[schemars(with = "String")] PeerKey);

fn cannot<T>(args: T, what: &str) -> Result<Value, ToolError> {
    drop(args);
    Err(not_yet(what))
}

async fn peers(_fleet: &Fleet, _ctx: &Ctx, args: PeersArgs) -> Result<Value, ToolError> {
    cannot(args, "keep a signed list of machines")
}

async fn join(_fleet: &Fleet, _ctx: &Ctx, args: JoinArgs) -> Result<Value, ToolError> {
    cannot(args, "add a machine by its key")
}

async fn invite(_fleet: &Fleet, _ctx: &Ctx, args: InviteArgs) -> Result<Value, ToolError> {
    cannot(args, "invite a machine")
}

async fn set(_fleet: &Fleet, _ctx: &Ctx, args: SetArgs) -> Result<Value, ToolError> {
    cannot(args, "change a machine of a signed list")
}

async fn relay(_fleet: &Fleet, _ctx: &Ctx, args: RelayArgs) -> Result<Value, ToolError> {
    cannot(args, "use a relay")
}

async fn block(_fleet: &Fleet, _ctx: &Ctx, args: BlockArgs) -> Result<Value, ToolError> {
    cannot(args, "block a machine by its key")
}

async fn identity(_fleet: &Fleet, _ctx: &Ctx, args: IdentityArgs) -> Result<Value, ToolError> {
    cannot(args, "show the key of this machine")
}

async fn accept(_fleet: &Fleet, _ctx: &Ctx, args: AcceptArgs) -> Result<Value, ToolError> {
    cannot(args, "take over a signed list of machines")
}
