//! `net`: programs on one machine of the fleet, reached from another one: services by name, and
//! ports that lead there.
//!
//! Only the seam: the tools have the names, rights and arguments they will keep, and each says that
//! it cannot yet.
#![expect(dead_code, reason = "no tool looks at its arguments yet")]

use legion_core::proto::Effect;
use legion_core::{Ctx, NoArgs, Registry, ToolError};
use legion_wire::not_yet;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

/// Adds the `net` tools.
pub fn register(registry: &mut Registry) {
    registry.add_fn(
        "net.publish",
        Effect::Admin,
        "Give a program on this machine a name, so that other machines of the fleet can reach it: `name: \"notes\", target: \"127.0.0.1:3000\"`. The owner can reach it at once, everybody else only after `net.grant`. Nothing is opened to the network; the way there leads through legion. `kind: \"http\"` also lists it for `legion web`. A name that is there already gets the new target.",
        publish,
    );
    registry.add_fn(
        "net.unpublish",
        Effect::Admin,
        "Take the name of a program on this machine away again. Connections to it that are open end within 2 seconds, and grants for it go with it.",
        unpublish,
    );
    registry.add_fn(
        "net.services",
        Effect::Read,
        "List the programs this machine has published by name that the caller may reach, with their kind, and for the owner also who may reach them and until when. Call it with on=\"all\" to see those of every machine.",
        services,
    );
    registry.add_fn(
        "net.grant",
        Effect::Admin,
        "Let a principal reach one published service of this machine, and nothing else here. `until` ends it by itself. A caller whose own access ends gives no more time than it has left.",
        grant,
    );
    registry.add_fn(
        "net.revoke",
        Effect::Admin,
        "Take back what `net.grant` gave. Connections that are open end within 2 seconds.",
        revoke,
    );
    registry.add_fn(
        "net.forward",
        Effect::Exec,
        "Open a port on this machine that leads to a program on another one: a service by its name (`machine: \"tower\", service: \"notes\"`), or for the owner any port as seen from there (`port: 5432`). It listens on 127.0.0.1 and ::1 only, keeps its port, and is there again after a restart. Every program and account on this computer can connect to it, with the rights of the caller who opened it. Returns its `id` and the port. Requests that a web page of another origin causes are refused unless `raw: true` is given.",
        forward,
    );
    registry.add_fn(
        "net.listen",
        Effect::Exec,
        "The other way round: open a port on another machine, on its loopback only, that leads to a program on this one, as `ssh -R` does. `port` is the port here and `at` the one there. Returns its `id` and the port it got.",
        listen,
    );
    registry.add_fn(
        "net.forwards",
        Effect::Read,
        "List what `net.forward` and `net.listen` have opened on this machine, with the address, where it leads, for whom, how many bytes passed, and the last error.",
        forwards,
    );
    registry.add_fn(
        "net.unforward",
        Effect::Exec,
        "Close what `net.forward` or `net.listen` has opened, by its `id`. Its connections end.",
        unforward,
    );
}

/// How a service is spoken to.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Kind {
    /// Bytes over TCP, a unix socket or a named pipe.
    #[default]
    Tcp,
    /// Web pages.
    Http,
    /// Packets over UDP.
    Udp,
}

/// Arguments of `net.publish`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PublishArgs {
    /// Its name: lower-case letters, digits, `-` and `_`, starting with a letter or digit.
    name: String,
    /// Where it is: `"127.0.0.1:3000"`, `"unix:/run/notes.sock"`, or on Windows `"pipe:notes"`.
    target: String,
    /// How it is spoken to: `"tcp"` when absent, `"http"` or `"udp"`.
    #[serde(default)]
    kind: Kind,
    /// The host name a web service wants to be called by, if that is not its address.
    #[serde(default)]
    host: Option<String>,
}

/// Arguments of `net.unpublish`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UnpublishArgs {
    /// The name of the service.
    name: String,
}

/// Arguments of `net.grant`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct GrantArgs {
    /// The principal, as policy.toml names it.
    principal: String,
    /// The name of a service of this machine.
    service: String,
    /// Until when, such as `"2027-02-01T00:00:00Z"`. Until it is revoked when absent.
    #[serde(default)]
    until: Option<String>,
}

/// Arguments of `net.revoke`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RevokeArgs {
    /// The principal, as policy.toml names it.
    principal: String,
    /// The name of a service of this machine.
    service: String,
}

/// Arguments of `net.forward`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ForwardArgs {
    /// The machine it leads to.
    machine: String,
    /// Which system of that machine, if it has several. The one that runs when absent.
    #[serde(default)]
    system: Option<String>,
    /// A service that machine has published. Give one of `service`, `port`, `unix` and `pipe`.
    #[serde(default)]
    service: Option<String>,
    /// A port as seen from that machine.
    #[serde(default)]
    port: Option<u16>,
    /// The host the port is on, as seen from that machine; that machine itself when absent.
    #[serde(default)]
    host: Option<String>,
    /// The path of a unix socket on that machine.
    #[serde(default)]
    unix: Option<String>,
    /// The name of a named pipe on that machine, if it runs Windows.
    #[serde(default)]
    pipe: Option<String>,
    /// `port` is one for UDP, and so is the one that is opened here. Off unless given as true.
    #[serde(default)]
    udp: bool,
    /// The port to open here. The same as there if it is free, and otherwise any, when absent.
    #[serde(default)]
    local_port: Option<u16>,
    /// Open a unix socket at this path and no port.
    #[serde(default)]
    local_unix: Option<String>,
    /// On Windows, open a named pipe with this name and no port.
    #[serde(default)]
    local_pipe: Option<String>,
    /// Let requests of web pages from anywhere through. Off unless given as true.
    #[serde(default)]
    raw: bool,
}

/// Arguments of `net.listen`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListenArgs {
    /// The machine the port is opened on.
    machine: String,
    /// Which system of that machine, if it has several. The one that runs when absent.
    #[serde(default)]
    system: Option<String>,
    /// The port it leads to, as seen from this machine.
    port: u16,
    /// The host that port is on, as seen from this machine; this machine itself when absent.
    #[serde(default)]
    host: Option<String>,
    /// The port to open there. Any that is free when absent, and then always the same.
    #[serde(default)]
    at: Option<u16>,
}

/// Arguments of `net.unforward`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UnforwardArgs {
    /// Its id, as `net.forwards` shows it.
    id: String,
}

/// What every tool of the family answers as long as no way leads anywhere.
fn cannot<T>(args: T) -> Result<Value, ToolError> {
    drop(args);
    Err(not_yet("reach programs on other machines"))
}

async fn publish(_ctx: &Ctx, args: PublishArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn unpublish(_ctx: &Ctx, args: UnpublishArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn services(_ctx: &Ctx, args: NoArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn grant(_ctx: &Ctx, args: GrantArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn revoke(_ctx: &Ctx, args: RevokeArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn forward(_ctx: &Ctx, args: ForwardArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn listen(_ctx: &Ctx, args: ListenArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn forwards(_ctx: &Ctx, args: NoArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn unforward(_ctx: &Ctx, args: UnforwardArgs) -> Result<Value, ToolError> {
    cannot(args)
}
