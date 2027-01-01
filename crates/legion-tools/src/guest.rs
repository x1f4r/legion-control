//! `guest`: one service or one terminal of this machine for somebody who is not in the fleet.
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

/// Adds the `guest` tools.
pub fn register(registry: &mut Registry) {
    registry.add_fn(
        "guest.invite",
        Effect::Admin,
        "Let somebody outside the fleet reach one published service (`service`) or one running terminal (`term`) of this machine, and nothing else. Returns one line to send to that person, who runs `legion guest` with it. The line works for the first computer that uses it, within 24 hours; the access ends after `valid`, at most 30 days, and never later than the caller's own. A guest of a terminal watches what happens from now on; `mode: \"control\"` lets him type, which hands over the whole account and needs `allow_owner: true`. The line is shown once and never logged.",
        invite,
    );
    registry.add_fn(
        "guest.list",
        Effect::Admin,
        "List the guests of this machine and the invitations that were not used yet: name, what each may reach, until when, and whether he is connected.",
        list,
    );
    registry.add_fn(
        "guest.remove",
        Effect::Admin,
        "End the access of a guest, or an invitation that was not used yet, by its name. His connections close within 2 seconds.",
        remove,
    );
}

/// What a guest of a terminal may do.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Mode {
    /// Look.
    #[default]
    Watch,
    /// Look and type.
    Control,
}

/// Arguments of `guest.invite`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct InviteArgs {
    /// A name for the guest, by which `guest.list` shows him and `guest.remove` ends his access.
    name: String,
    /// The published service he may reach. Give `service` or `term`, not both.
    #[serde(default)]
    service: Option<String>,
    /// The id or name of the terminal he may see.
    #[serde(default)]
    term: Option<String>,
    /// What he may do in the terminal: `"watch"` when absent, or `"control"`.
    #[serde(default)]
    mode: Mode,
    /// How long his access lasts, as a number and `m`, `h` or `d`, such as `"8h"`, at most `"30d"`.
    /// A day when absent.
    #[serde(default)]
    valid: Option<String>,
    /// Show him what was printed in the terminal before the invitation too. Off unless given as
    /// true.
    #[serde(default)]
    history: bool,
    /// Allow an invitation that hands over the account, which `mode: "control"` does. Off unless
    /// given as true.
    #[serde(default)]
    allow_owner: bool,
}

/// Arguments of `guest.remove`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RemoveArgs {
    /// The name of the guest.
    name: String,
}

/// What every tool of the family answers as long as there is no door for guests.
fn cannot<T>(args: T) -> Result<Value, ToolError> {
    drop(args);
    Err(not_yet("invite guests"))
}

async fn invite(_ctx: &Ctx, args: InviteArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn list(_ctx: &Ctx, args: NoArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn remove(_ctx: &Ctx, args: RemoveArgs) -> Result<Value, ToolError> {
    cannot(args)
}
