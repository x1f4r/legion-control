//! Making a machine part of the fleet by its key: over its ssh login, or with an invitation.
//!
//! Only the seam: the tools have the names, rights and arguments they will keep, and each says that
//! it cannot yet. What a machine is told of the others, and how a person settles what the list of
//! machines leaves open, is added with that list.
#![expect(dead_code, reason = "no tool looks at its arguments yet")]

use legion_core::{Ctx, Registry, ToolError};
use legion_proto::Effect;
use legion_wire::not_yet;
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
        "List the machines this one knows by their keys: name, system, the principal each acts as here, and who added it. `set` with `principal` changes what a machine may do, which needs the owner role, and `allow_owner: true` to make it an owner.",
        fleet.clone(),
        |_, ctx, args| Box::pin(peers(ctx, args)),
    ));
    registry.add(FleetTool::<JoinArgs, Value, _>::new(
        "fleet.join",
        Effect::Admin,
        "Let a machine of the fleet that is reached over ssh today be reached by its key from now on, without ssh: exchange the keys over that ssh login, install the service there if it is missing, and check the new way. `machine: \"all\"` does it for every machine in fleet.toml; those that are off are named in `pending`. Needs the owner role, and `allow_owner: true` unless `principal` names a lesser right. For a machine without ssh, use `fleet.invite`.",
        fleet.clone(),
        |_, ctx, args| Box::pin(join(ctx, args)),
    ));
    registry.add(FleetTool::<InviteArgs, Value, _>::new(
        "fleet.invite",
        Effect::Admin,
        "Make an invitation for a new machine that ssh does not reach: one line, which a person types into `legion join` on that machine. It is good for one machine and for a short time. Every machine of this fleet can then reach the new one, and it can do here what `principal` may. Needs the owner role, and `allow_owner: true` unless `principal` names a lesser right. The line is shown once and never logged.",
        fleet.clone(),
        |_, ctx, args| Box::pin(invite(ctx, args)),
    ));
    registry.add(FleetTool::<AcceptArgs, Value, _>::new(
        "fleet.accept",
        Effect::Admin,
        "Used by `fleet.join` on the machine that joins, and only over its ssh login or on the machine itself: take over the list of machines of the fleet. A machine that is part of another fleet already refuses unless `merge: true` is given.",
        fleet.clone(),
        |_, ctx, args| Box::pin(accept(ctx, args)),
    ));
    registry.add(FleetTool::<IdentityArgs, Value, _>::new(
        "fleet.identity",
        Effect::Admin,
        "Used by `fleet.join`: return the public key of this machine with a signature over `nonce`, which shows that the key is its own, and how it is reached. Makes the key if there is none yet.",
        fleet,
        |_, ctx, args| Box::pin(identity(ctx, args)),
    ));
}

/// Arguments of `fleet.peers`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PeersArgs {
    /// Change what this machine may do here and on the other machines. Requires `principal` and the
    /// owner role.
    #[serde(default)]
    set: Option<String>,
    /// The principal it acts as from now on, as policy.toml names it, or `"nobody"`.
    #[serde(default)]
    principal: Option<String>,
    /// Allow a principal with the owner role or another one that can change who may do what. Off
    /// unless given as true.
    #[serde(default)]
    allow_owner: bool,
}

/// Arguments of `fleet.join`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct JoinArgs {
    /// A machine in fleet.toml, or `"all"`.
    machine: String,
    /// Which system of it, if it has several. The one that runs when absent.
    #[serde(default)]
    system: Option<String>,
    /// The principal it acts as on the machines of the fleet; `"owner"` when absent.
    #[serde(default)]
    principal: Option<String>,
    /// Allow a principal with the owner role or another one that can change who may do what. Off
    /// unless given as true.
    #[serde(default)]
    allow_owner: bool,
    /// Take the key the machine has now for the one that is known, as after a new installation. Off
    /// unless given as true.
    #[serde(default)]
    replace: bool,
}

/// Arguments of `fleet.invite`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InviteArgs {
    /// The name the new machine gets in the fleet.
    name: String,
    /// The principal it acts as on the machines of the fleet; `"owner"` when absent.
    #[serde(default)]
    principal: Option<String>,
    /// How long the line can be used, as a number and `m`; `"15m"` when absent, which is the most.
    #[serde(default)]
    valid: Option<String>,
    /// Allow a principal with the owner role or another one that can change who may do what. Off
    /// unless given as true.
    #[serde(default)]
    allow_owner: bool,
}

/// Arguments of `fleet.accept`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AcceptArgs {
    /// Go on although this machine is part of another fleet, and keep its machines too. Off unless
    /// given as true.
    #[serde(default)]
    merge: bool,
}

/// Arguments of `fleet.identity`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdentityArgs {
    /// 32 hex digits that the caller has just made up.
    nonce: String,
}

fn cannot<T>(args: T) -> Result<Value, ToolError> {
    drop(args);
    Err(not_yet("reach machines by their keys"))
}

async fn peers(_ctx: &Ctx, args: PeersArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn join(_ctx: &Ctx, args: JoinArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn invite(_ctx: &Ctx, args: InviteArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn accept(_ctx: &Ctx, args: AcceptArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn identity(_ctx: &Ctx, args: IdentityArgs) -> Result<Value, ToolError> {
    cannot(args)
}
