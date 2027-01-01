//! `term`: terminals that go on when nobody looks, for programs that ask questions.
//!
//! Only the seam: the tools have the names, rights and arguments they will keep, and each says that
//! it cannot yet.
#![expect(dead_code, reason = "no tool looks at its arguments yet")]

use std::collections::BTreeMap;

use legion_core::proto::Effect;
use legion_core::{Ctx, NoArgs, Registry, ToolError};
use legion_wire::not_yet;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

/// How much of the output one reply holds unless it is told otherwise, in bytes.
const DEFAULT_READ: u32 = 16 * 1024;
/// The size of a terminal nobody looks at yet.
const DEFAULT_SIZE: (u16, u16) = (120, 32);

/// Adds the `term` tools.
pub fn register(registry: &mut Registry) {
    registry.add_fn(
        "term.open",
        Effect::Exec,
        "Open a terminal that keeps running when the connection ends, with the login shell or the command `run` in it. Use this for programs that need a terminal or ask questions: installers, editors, a REPL, `sudo`, `ssh`. For a command that only prints, use `exec.run`; for a long one nobody types into, `job.start`. Returns its `id`, for `term.read`, `term.send` and `term.wait`. It belongs to the caller's principal, and others see it only after `term.share`. A person looks at it with `legion term`. End it with `term.close`.",
        open,
    );
    registry.add_fn(
        "term.list",
        Effect::Read,
        "List the terminals the caller may see: its own, those shared with it, and for the owner all of them, with name, state, size, viewers, and the exit code of those that have ended. Ended ones are kept for some days.",
        list,
    );
    registry.add_fn(
        "term.read",
        Effect::Read,
        "Read the output of a terminal from the offset `from`, or its newest part. Returns `text` and `next`, the offset to go on from, so a repeated read costs only what is new; `skipped` says how many bytes are too old to be there, and `exit` how the program ended. `as: \"screen\"` gives the screen as a person sees it now, which is what you want from a program that paints one, such as an editor or a menu.",
        read,
    );
    registry.add_fn(
        "term.send",
        Effect::Exec,
        "Type into a terminal: either `text` as it is, or `keys` such as `[\"up\", \"enter\"]` or `[\"ctrl-c\"]`. `text` does not press Enter by itself; end it with `\\n` for that. Returns `next`, the offset in the input after what was typed. Give that as `at` with the next text, and a call that is repeated after an error types nothing twice.",
        send,
    );
    registry.add_fn(
        "term.wait",
        Effect::Read,
        "Wait until a terminal shows `text`, prints nothing for `quiet_ms` milliseconds, or its program has ended (`exit: true`), for at most `timeout_s` seconds. Give exactly one of the three. Returns whether it happened as `matched`, the new output as `text`, and `next`. Use it after `term.send` in place of reading again and again.",
        wait,
    );
    registry.add_fn(
        "term.resize",
        Effect::Exec,
        "Give a terminal another size in characters. Programs that paint the whole screen paint it again. While a person looks at it with `legion term`, the size of that window counts.",
        resize,
    );
    registry.add_fn(
        "term.close",
        Effect::Exec,
        "End a terminal and everything that runs in it. Returns how its program ended. What it printed stays readable for some days.",
        close,
    );
    registry.add_fn(
        "term.share",
        Effect::Admin,
        "Let another principal watch a terminal (`mode: \"watch\"`) or type into it too (`mode: \"control\"`) for some minutes. Whoever types into it can do everything its owner can. `mode: \"none\"` ends a share, which closes the views of that principal within 2 seconds. A watcher sees what happens from now on and nothing from before, unless `history: true` is given; the reply says which. A caller whose own access ends gives no more time than it has left.",
        share,
    );
}

/// Arguments of `term.open`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct OpenArgs {
    /// The command, as a line for the login shell. The shell itself when absent.
    #[serde(default)]
    run: Option<String>,
    /// The directory it starts in. The home directory when absent.
    #[serde(default)]
    cwd: Option<String>,
    /// Environment variables in addition to those of a login.
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// Characters in a line; 120 when absent.
    #[serde(default = "default_cols")]
    cols: u16,
    /// Lines; 32 when absent.
    #[serde(default = "default_rows")]
    rows: u16,
    /// A name to find it by, such as `"build"`.
    #[serde(default)]
    name: Option<String>,
}

fn default_cols() -> u16 {
    DEFAULT_SIZE.0
}

fn default_rows() -> u16 {
    DEFAULT_SIZE.1
}

/// In which form output is read.
#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ReadForm {
    /// Plain text without colours and cursor movements.
    #[default]
    Text,
    /// The screen as it is now.
    Screen,
    /// Every byte, in base64.
    Raw,
}

/// Arguments of `term.read`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    /// Its id or name.
    id: String,
    /// The offset to read from, which is `next` of an earlier reply. The newest part when absent.
    #[serde(default)]
    from: Option<u64>,
    /// At most so many bytes, up to 131072; 16384 when absent.
    #[serde(default = "default_max")]
    max: u32,
    /// In which form: `"text"` when absent, `"screen"` or `"raw"`.
    #[serde(default, rename = "as")]
    form: ReadForm,
}

fn default_max() -> u32 {
    DEFAULT_READ
}

/// Arguments of `term.send`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SendArgs {
    /// Its id or name.
    id: String,
    /// What to type, as it is. Give `text` or `keys`, not both.
    #[serde(default)]
    text: Option<String>,
    /// Keys to press, one after the other: a character, `enter`, `tab`, `esc`, `backspace`, `up`,
    /// `down`, `left`, `right`, `home`, `end`, `pageup`, `pagedown`, `delete`, `f1` to `f12`, or
    /// `ctrl-` and `alt-` with a character. Give `text` or `keys`, not both.
    #[serde(default)]
    keys: Option<Vec<String>>,
    /// The offset in the input this belongs at, which is `next` of an earlier reply. What was typed
    /// there already is not typed again.
    #[serde(default)]
    at: Option<u64>,
}

/// Arguments of `term.wait`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitArgs {
    /// Its id or name.
    id: String,
    /// Until this appears in the output.
    #[serde(default)]
    text: Option<String>,
    /// Until nothing was printed for so many milliseconds.
    #[serde(default)]
    quiet_ms: Option<u32>,
    /// Until its program has ended.
    #[serde(default)]
    exit: bool,
    /// Look at the output from this offset on, which is `next` of an earlier reply. From now on
    /// when absent.
    #[serde(default)]
    from: Option<u64>,
    /// Seconds to wait, up to 300.
    timeout_s: f64,
}

/// Arguments of `term.resize`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ResizeArgs {
    /// Its id or name.
    id: String,
    /// Characters in a line.
    cols: u16,
    /// Lines.
    rows: u16,
}

/// Arguments of `term.close`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CloseArgs {
    /// Its id or name.
    id: String,
}

/// What a share lets its principal do.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ShareMode {
    /// Look.
    Watch,
    /// Look and type.
    Control,
    /// Nothing any more.
    None,
}

/// Arguments of `term.share`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ShareArgs {
    /// Its id or name.
    id: String,
    /// The principal it is shared with, as policy.toml names it.
    principal: String,
    /// `"watch"`, `"control"`, or `"none"` to end the share.
    mode: ShareMode,
    /// For how many minutes. Required unless the share ends.
    #[serde(default)]
    minutes: Option<u32>,
    /// Show a watcher what was printed before the share too. Off unless given as true.
    #[serde(default)]
    history: bool,
}

/// What every tool of the family answers as long as nothing keeps a terminal.
fn cannot<T>(args: T) -> Result<Value, ToolError> {
    drop(args);
    Err(not_yet("keep terminals open"))
}

async fn open(_ctx: &Ctx, args: OpenArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn list(_ctx: &Ctx, args: NoArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn read(_ctx: &Ctx, args: ReadArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn send(_ctx: &Ctx, args: SendArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn wait(_ctx: &Ctx, args: WaitArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn resize(_ctx: &Ctx, args: ResizeArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn close(_ctx: &Ctx, args: CloseArgs) -> Result<Value, ToolError> {
    cannot(args)
}

async fn share(_ctx: &Ctx, args: ShareArgs) -> Result<Value, ToolError> {
    cannot(args)
}
