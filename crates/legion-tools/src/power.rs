//! `power`: whether this machine is busy, and putting it to sleep, restarting it (perhaps into
//! another system) and shutting it down.
//!
//! These tools change something the caller cannot watch happen: the machine goes down underneath
//! the process that was asked. So every reply says what was handed to the system, never that it
//! happened; the action is scheduled a few seconds out so the reply still arrives; a restart into
//! another system arms the firmware and reads it back before anything is scheduled; and a machine
//! is not interrupted while it is busy, or while nobody has said what keeps it busy, unless the
//! caller says `force`. An action handed over and not yet carried out can be called off with
//! `power.cancel`.
//!
//! Everything that touches the machine goes through an [`Actuator`]; see [`actuator`] for why a
//! test build can never act on the machine it runs on. The platform's commands are built in
//! [`plan`], the firmware arming in `boot`, and Wake-on-LAN, which the fleet tools in
//! `legion-net` send through the same actuator, in [`wol`].

mod actuator;
mod boot;
pub mod busy;
mod delay;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
pub mod pending;
pub mod plan;
pub mod wol;

use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use legion_core::config::{BootTarget, NodeFile};
use legion_core::proto::{Effect, ErrorBody, ErrorCode, ToolSpec};
use legion_core::{
    BoxFuture, Ctx, LazySpec, NoArgs, Registry, Tool, ToolError, input_schema, parse_args,
};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub use self::actuator::{Actuator, Ran, Scheduled, Started, Stopped, SystemActuator, actuator};
pub use self::delay::{DELAY_MODE, try_delay_cli};

use self::busy::Busy;
use self::pending::Pending;
use self::plan::{Action, Answer, Check, Platform, SLEEP_DELAY_S, Timing};

/// The delay `power.restart` and `power.shutdown` use when not given one, and their range. The
/// default only lets the reply leave; the most, ten minutes, is for an owner who wants time to
/// call a restart or shutdown off with power.cancel, from this machine or another, before it
/// happens. Anything later is a schedule, which belongs in a job rather than a pending power
/// action that holds every other power call up for hours.
const DELAY_S: (u32, u32, u32) = (3, 1, 600);
/// How long asking the system whether it would allow an action may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
/// How long each `before_sleep` command, and a command that schedules itself, may take.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a call waits for its delayed runner to take over before giving the action up.
const HANDOFF_PATIENCE: Duration = Duration::from_secs(15);

/// What every gated tool's description says about the gate.
const GATE: &str = "Busy gate: the call fails with `busy` while a busy probe or an exclusive job says the machine is busy, or while node.toml says nothing about what keeps it busy (`unmonitored`; the error says what to write); `force: true` goes ahead anyway. Without it the state is checked again just before acting: on Linux and macOS also when the delay has passed, so a machine that became busy meanwhile is not interrupted and `last` says so; on Windows, whose own timer carries out a restart or shutdown, only when it is handed over. On Linux a logind inhibitor (an application asking not to be interrupted) also fails it with `busy`, naming who holds it; `force` does not override that, `ignore_inhibitors: true` does. One power action runs at a time: while one is pending the call fails with `conflict`. `dry_run: true` returns the exact commands without running them, and when a check would refuse the real call, what it would say (`would_refuse`).";

/// Adds the local `power` tools, acting through [`actuator`].
pub fn register(registry: &mut Registry) {
    register_with(registry, actuator());
}

/// Adds the local `power` tools, acting through `actuator`.
pub fn register_with(registry: &mut Registry, actuator: Arc<dyn Actuator>) {
    registry.add(PowerTool::new(
        "power.status",
        Effect::Read,
        "Report this machine's power state without changing anything: the sleep, restart or shutdown handed over and not yet carried out (`pending`, which power.cancel calls off) and how the last one ended (`last`); whether it is busy (`idle`; `busy` with the reasons, each from a busy probe or an exclusive job; or `unmonitored` when node.toml says nothing about what keeps it busy), which system of the machine this is, its boot id (which changes on every restart), the boot targets power.restart can name in `into`, and whether system actions run through sudo. Busy probes run concurrently, each within its own timeout.",
        Arc::clone(&actuator),
        |actuator, ctx, _args: NoArgs| Box::pin(status(actuator, ctx)),
    ));
    registry.add(PowerTool::new(
        "power.sleep",
        Effect::Power,
        &format!(
            "Put this machine to sleep about {SLEEP_DELAY_S} seconds after this call replies. The reply means the sleep was handed to the operating system, not that the machine is asleep. The commands in node.toml's [power] before_sleep run first, and a failure there stops the sleep. {GATE}"
        ),
        Arc::clone(&actuator),
        |actuator, ctx, args: SleepArgs| {
            Box::pin(act(
                actuator,
                ctx,
                Request {
                    action: Action::Sleep,
                    into: None,
                    force: args.force,
                    ignore_inhibitors: args.ignore_inhibitors,
                    delay_s: SLEEP_DELAY_S,
                    dry_run: args.dry_run,
                },
            ))
        },
    ));
    registry.add(PowerTool::new(
        "power.restart",
        Effect::Power,
        &format!(
            "Restart this machine `delay_s` seconds (1 to 600, default 3) after this call replies, optionally into another of its systems: `into` names a boot target from node.toml ([boot.<name>]), the firmware is set to start it once and read back, and only when the setting reads back is the restart scheduled; otherwise nothing restarts. The reply means the restart was scheduled, not that it happened, and carries the current boot id to compare with later; until it happens, power.cancel calls it off. To restart another machine and confirm which system came back, call power.switch from a different machine. {GATE}"
        ),
        Arc::clone(&actuator),
        |actuator, ctx, args: RestartArgs| {
            Box::pin(async move {
                let delay_s = delay(args.delay_s)?;
                act(
                    actuator,
                    ctx,
                    Request {
                        action: Action::Restart,
                        into: args.into,
                        force: args.force,
                        ignore_inhibitors: args.ignore_inhibitors,
                        delay_s,
                        dry_run: args.dry_run,
                    },
                )
                .await
            })
        },
    ));
    registry.add(PowerTool::new(
        "power.shutdown",
        Effect::Power,
        &format!(
            "Power this machine off `delay_s` seconds (1 to 600, default 3) after this call replies. The reply means the shutdown was scheduled, not that it happened; until it happens, power.cancel calls it off. Bringing the machine back takes Wake-on-LAN (power.wake from another machine) or someone at it. {GATE}"
        ),
        Arc::clone(&actuator),
        |actuator, ctx, args: ShutdownArgs| {
            Box::pin(async move {
                let delay_s = delay(args.delay_s)?;
                act(
                    actuator,
                    ctx,
                    Request {
                        action: Action::Shutdown,
                        into: None,
                        force: args.force,
                        ignore_inhibitors: args.ignore_inhibitors,
                        delay_s,
                        dry_run: args.dry_run,
                    },
                )
                .await
            })
        },
    ));
    registry.add(PowerTool::new(
        "power.cancel",
        Effect::Power,
        "Call off the sleep, restart or shutdown handed over on this machine and not yet carried out: on Linux and macOS the delayed runner is stopped before it runs the command, on Windows a restart or shutdown is called off with `shutdown /a`, and a one-time firmware boot entry the restart had armed is cleared again. power.status then shows the action as `last`, cancelled, with who cancelled it. `cancelled: false` with a `detail` when nothing is pending, or when the action has already started and can no longer be stopped. Not gated on the machine being busy.",
        actuator,
        |actuator, ctx, _args: NoArgs| Box::pin(cancel(actuator, ctx)),
    ));
}

/// A tool whose handler is given a value it was registered with, such as the [`Actuator`] the
/// power tools act through or the fleet handle the fleet-level ones reach other machines with.
pub struct PowerTool<S, A, O, F> {
    spec: LazySpec,
    state: S,
    handler: F,
    types: PhantomData<fn(A) -> O>,
}

impl<S, A, O, F> PowerTool<S, A, O, F>
where
    S: Send + Sync + 'static,
    A: DeserializeOwned + JsonSchema + Send + 'static,
    O: Serialize + 'static,
    F: for<'a> Fn(&'a S, &'a Ctx, A) -> BoxFuture<'a, Result<O, ToolError>> + Send + Sync + 'static,
{
    /// A tool named `name` whose schema comes from `A`, calling `handler` with `state`.
    pub fn new(name: &str, effect: Effect, description: &str, state: S, handler: F) -> Self {
        PowerTool {
            spec: LazySpec::new(name, effect, description, input_schema::<A>),
            state,
            handler,
            types: PhantomData,
        }
    }
}

impl<S, A, O, F> Tool for PowerTool<S, A, O, F>
where
    S: Send + Sync + 'static,
    A: DeserializeOwned + JsonSchema + Send + 'static,
    O: Serialize + 'static,
    F: for<'a> Fn(&'a S, &'a Ctx, A) -> BoxFuture<'a, Result<O, ToolError>> + Send + Sync + 'static,
{
    fn spec(&self) -> &ToolSpec {
        self.spec.get()
    }

    fn name(&self) -> &str {
        self.spec.name()
    }

    fn effect(&self) -> Effect {
        self.spec.effect()
    }

    fn call<'a>(&'a self, ctx: &'a Ctx, args: Value) -> BoxFuture<'a, Result<Value, ToolError>> {
        Box::pin(async move {
            let args = parse_args::<A>(self.spec.name(), args)?;
            let out = (self.handler)(&self.state, ctx, args).await?;
            match serde_json::to_value(&out) {
                Ok(value @ Value::Object(_)) => Ok(value),
                Ok(_) => Err(ErrorBody::new(
                    ErrorCode::Internal,
                    format!("{} did not return a JSON object.", self.spec.name()),
                )),
                Err(error) => Err(ErrorBody::new(
                    ErrorCode::Internal,
                    format!(
                        "{} returned a result that cannot be written as JSON: {error}.",
                        self.spec.name()
                    ),
                )),
            }
        })
    }
}

/// Arguments of `power.sleep`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SleepArgs {
    /// Go ahead even while the machine is busy or unmonitored. It does not override a logind
    /// inhibitor; `ignore_inhibitors` does.
    #[serde(default)]
    force: bool,
    /// Linux: go ahead even while a logind inhibitor (an application asking not to be
    /// interrupted, such as a running update or an unsaved document) holds the action back,
    /// through systemctl's own `-i`. It needs `[power] sudo = true`. No effect elsewhere.
    #[serde(default)]
    ignore_inhibitors: bool,
    /// Return the exact commands this call would run, without running them.
    #[serde(default)]
    dry_run: bool,
}

/// Arguments of `power.restart`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RestartArgs {
    /// A boot target from this machine's node.toml ([boot.<name>]) to start once, such as
    /// `windows`; power.status lists them. Absent restarts into the firmware's usual choice.
    #[serde(default)]
    into: Option<String>,
    /// Go ahead even while the machine is busy or unmonitored. It does not override a logind
    /// inhibitor; `ignore_inhibitors` does.
    #[serde(default)]
    force: bool,
    /// Linux: go ahead even while a logind inhibitor (an application asking not to be
    /// interrupted, such as a running update or an unsaved document) holds the action back,
    /// through systemctl's own `-i`. It needs `[power] sudo = true`. No effect elsewhere.
    #[serde(default)]
    ignore_inhibitors: bool,
    /// Seconds between the reply and the restart, 1 to 600; 3 when absent.
    #[serde(default)]
    #[schemars(range(min = 1, max = 600))]
    delay_s: Option<u32>,
    /// Return the exact commands this call would run, without running them.
    #[serde(default)]
    dry_run: bool,
}

/// Arguments of `power.shutdown`.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ShutdownArgs {
    /// Go ahead even while the machine is busy or unmonitored. It does not override a logind
    /// inhibitor; `ignore_inhibitors` does.
    #[serde(default)]
    force: bool,
    /// Linux: go ahead even while a logind inhibitor (an application asking not to be
    /// interrupted, such as a running update or an unsaved document) holds the action back,
    /// through systemctl's own `-i`. It needs `[power] sudo = true`. No effect elsewhere.
    #[serde(default)]
    ignore_inhibitors: bool,
    /// Seconds between the reply and the shutdown, 1 to 600; 3 when absent.
    #[serde(default)]
    #[schemars(range(min = 1, max = 600))]
    delay_s: Option<u32>,
    /// Return the exact commands this call would run, without running them.
    #[serde(default)]
    dry_run: bool,
}

fn delay(given: Option<u32>) -> Result<u32, ErrorBody> {
    let (default, least, most) = DELAY_S;
    match given {
        None => Ok(default),
        Some(seconds) if (least..=most).contains(&seconds) => Ok(seconds),
        Some(seconds) => Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!("delay_s must be {least} to {most} seconds, and {seconds} was given."),
        )
        .with_hint(format!(
            "Leave it out for {default} seconds, enough for the reply to leave; give more to keep time to call it off with power.cancel."
        ))),
    }
}

/// What `power.status` returns.
#[derive(Debug, Serialize)]
struct StatusResult {
    /// Which system of the machine this is, as node.toml names it.
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    /// The current boot's id.
    boot_id: Option<String>,
    /// Whether the machine may be interrupted, and why not.
    busy: Busy,
    /// The systems power.restart can start, and how.
    targets: Vec<TargetInfo>,
    /// Whether system actions run through `sudo -n`.
    sudo: bool,
    /// The action handed over and not yet run, while there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pending: Option<Pending>,
    /// The last handed-over action that has run, and how it ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    last: Option<pending::Outcome>,
}

#[derive(Debug, Serialize)]
struct TargetInfo {
    name: String,
    how: String,
}

async fn status(actuator: &Arc<dyn Actuator>, ctx: &Ctx) -> Result<StatusResult, ToolError> {
    let platform = Platform::of(ctx.os())?;
    let file = ctx.config().get::<NodeFile>()?;
    let busy = evaluate(actuator, ctx, &file).await;
    Ok(StatusResult {
        system: file.system.as_ref().map(ToString::to_string),
        boot_id: ctx.boot_id(),
        busy,
        targets: file
            .boot
            .iter()
            .map(|(name, target)| TargetInfo {
                name: name.clone(),
                how: boot::describe(platform, target),
            })
            .collect(),
        sudo: file.power.sudo && platform.has_sudo(),
        pending: pending::pending(ctx.paths(), ctx.boot_id().as_deref()),
        last: pending::last_known(ctx.paths(), ctx.boot_id().as_deref()),
    })
}

async fn evaluate(actuator: &Arc<dyn Actuator>, ctx: &Ctx, file: &NodeFile) -> Busy {
    let paths = ctx.paths().clone();
    let jobs = tokio::task::spawn_blocking(move || crate::job::exclusive_running_jobs(&paths))
        .await
        .unwrap_or_else(|error| {
            Err(ErrorBody::new(
                ErrorCode::Internal,
                format!("reading the job records stopped unexpectedly: {error}"),
            ))
        });
    busy::evaluate(actuator, file.busy.as_ref(), jobs, ctx.cancel_token()).await
}

/// One sleep, restart or shutdown, as asked.
struct Request {
    action: Action,
    into: Option<String>,
    force: bool,
    ignore_inhibitors: bool,
    delay_s: u32,
    dry_run: bool,
}

/// What a check would have refused a dry run with.
#[derive(Debug, Serialize)]
struct WouldRefuse {
    code: ErrorCode,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

/// A check's outcome: an error for a real call; for a dry run, noted (the first one) and passed.
fn check(
    outcome: Result<(), ErrorBody>,
    dry_run: bool,
    noted: &mut Option<WouldRefuse>,
) -> Result<(), ErrorBody> {
    match outcome {
        Err(error) if dry_run => {
            if noted.is_none() {
                *noted = Some(WouldRefuse {
                    code: error.code,
                    message: error.message,
                    hint: error.hint,
                });
            }
            Ok(())
        }
        other => other,
    }
}

/// What `power.sleep`, `power.restart` and `power.shutdown` return.
#[derive(Debug, Serialize)]
struct ActionResult {
    /// `sleep`, `restart` or `shutdown`.
    action: Action,
    /// Whether the action was handed to the system; false on a dry run.
    scheduled: bool,
    /// Seconds between the reply and the action.
    in_s: u32,
    /// The boot target the machine restarts into.
    #[serde(skip_serializing_if = "Option::is_none")]
    into: Option<String>,
    /// The firmware entry armed for it, when it names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    entry: Option<String>,
    /// The current boot's id, to tell later whether the machine came back.
    boot_id: Option<String>,
    /// Every command that changes the machine, in the order they run (or would).
    commands: Vec<Vec<String>>,
    /// Whether this was a dry run.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    dry_run: bool,
    /// Anything that may keep the action from happening as scheduled.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// On a dry run, the error the real call would fail with at its first refusing check.
    #[serde(skip_serializing_if = "Option::is_none")]
    would_refuse: Option<WouldRefuse>,
}

async fn act(
    actuator: &Arc<dyn Actuator>,
    ctx: &Ctx,
    request: Request,
) -> Result<ActionResult, ToolError> {
    let platform = Platform::of(ctx.os())?;
    let file = ctx.config().get::<NodeFile>()?;
    let sudo = file.power.sudo && platform.has_sudo();
    let what = request.action.phrase();
    let cancel = ctx.cancel_token();

    // What can be known without asking the machine anything, before the busy gate, so a call that
    // could never work says why at once.
    let target = match &request.into {
        None => None,
        Some(name) => {
            let target = find_target(&file, name)?;
            boot::check_supported(platform, name, target)?;
            Some((name.as_str(), target))
        }
    };
    let plan = plan::action_plan(
        platform,
        request.action,
        request.delay_s,
        sudo,
        request.ignore_inhibitors,
        file.power.sleep.as_deref(),
        &|name| actuator.find_program(name),
    )?;
    let boot_id = ctx.boot_id();
    let dry_run = request.dry_run;
    let mut would_refuse = None;
    // One power action at a time, from before the gate until this one is handed over. An action
    // already pending is reported before whether the machine is busy, on every platform: it will
    // interrupt the machine whatever the busy state, so `busy` would send the caller to wait for
    // the wrong thing, and once the machine was idle a second action would follow the first.
    let _call = if dry_run {
        let conflict = pending::would_conflict(ctx.paths(), boot_id.as_deref());
        check(conflict.map_or(Ok(()), Err), dry_run, &mut would_refuse)?;
        None
    } else {
        Some(pending::begin(
            ctx.paths(),
            request.action,
            boot_id.as_deref(),
        )?)
    };
    if !request.force {
        if !dry_run {
            let state_dir = ctx.paths().state_dir().to_path_buf();
            let settle = move || crate::job::settle_exclusive_launches(&state_dir);
            // What stays unsettled is still busy at the gate.
            let _ = tokio::task::spawn_blocking(settle).await;
        }
        check(
            gate(actuator, ctx, &file, what).await,
            dry_run,
            &mut would_refuse,
        )?;
    }
    for asked in &plan.checks {
        let answer = ask(actuator, ctx, platform, sudo, &request, asked, &plan.argv).await;
        check(answer, dry_run, &mut would_refuse)?;
    }
    let arming = match target {
        Some((name, target)) => {
            Some(boot::prepare(actuator.as_ref(), cancel, platform, sudo, name, target).await?)
        }
        None => None,
    };
    let before: &[Vec<String>] = if request.action == Action::Sleep {
        &file.power.before_sleep
    } else {
        &[]
    };

    let mut commands: Vec<Vec<String>> = Vec::new();
    commands.extend(arming.iter().map(|arming| arming.arm.clone()));
    commands.extend(before.iter().cloned());
    commands.push(plan.argv.clone());
    let mut result = ActionResult {
        action: request.action,
        scheduled: false,
        in_s: request.delay_s,
        into: request.into.clone(),
        entry: arming.as_ref().and_then(|arming| arming.entry.clone()),
        boot_id: boot_id.clone(),
        commands,
        dry_run: request.dry_run,
        warnings: Vec::new(),
        would_refuse,
    };
    if request.dry_run {
        return Ok(result);
    }

    // Again, just before anything changes: a job may have started while the above ran.
    if !request.force {
        gate(actuator, ctx, &file, what).await?;
    }
    for command in before {
        let ran = actuator.run(command, COMMAND_TIMEOUT, cancel).await?;
        if !ran.ok() {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "The before_sleep command `{}` failed ({}), so the machine was not put to sleep.",
                    command.join(" "),
                    describe_failure(&ran)
                ),
            )
            .with_hint("Fix the command under [power] before_sleep in node.toml, or remove it.")
            .with_details(json!({"argv": command, "exit_code": ran.exit_code})));
        }
    }
    if let (Some(arming), Some((name, _))) = (&arming, target) {
        boot::arm(actuator.as_ref(), cancel, platform, sudo, name, arming).await?;
    }
    let dir = pending::dir(ctx.paths());
    if plan.timing == Timing::SelfTimed && !request.force {
        result.warnings.push(format!(
            "Windows itself times this {}: whether the machine is busy was checked now, and will not be checked again when it happens in {} s. power.cancel calls it off until then.",
            request.action.as_str(),
            request.delay_s
        ));
    }
    let mut record = pending::record(
        &plan,
        request.action,
        request.into.clone(),
        request.delay_s,
        boot_id,
        arming.as_ref().and_then(|arming| arming.disarm.clone()),
    );
    record.force = request.force;
    record.config_dir = Some(ctx.paths().config_dir().to_path_buf());
    record.readback = arming.as_ref().map(|arming| arming.readback.clone());
    let handed = match plan.timing {
        Timing::Delayed => hand_over(actuator, &dir, &mut record).await,
        Timing::SelfTimed => match actuator.run(&plan.argv, COMMAND_TIMEOUT, cancel).await {
            // Windows times it: the record stands for it until it is due.
            Ok(ran) => plan::read_self_timed(&plan.argv, what, &ran)
                .and_then(|()| pending::write_pending(&dir, &record))
                .map(|()| Vec::new()),
            Err(error) => Err(error),
        },
    };
    let handed_warnings = match handed {
        Ok(warnings) => warnings,
        Err(error) => match (&request.into, &record.disarm) {
            (None, _) => return Err(error),
            // Armed but not restarted: whatever restarts the machine next would land there.
            (Some(name), disarm) => {
                let after = disarm_after_failure(
                    actuator,
                    cancel,
                    (platform, sudo),
                    disarm.as_deref(),
                    record.readback.as_ref(),
                    name,
                )
                .await;
                let mut error = error;
                error.message = format!("{} {after}", error.message);
                return Err(error);
            }
        },
    };
    result.warnings.extend(handed_warnings);
    result.scheduled = true;
    Ok(result)
}

/// What a restart into `name` armed and did not use leaves behind: said the same way when its
/// hand-over fails and when it is called off.
fn stays_armed(name: &str) -> String {
    format!(
        "The firmware stays set to start {name} on the next boot, whatever causes it: [boot.{name}] in node.toml gives no disarm command to clear it with."
    )
}

/// After a disarm command succeeded, whether the next boot reads back cleared, in a sentence.
async fn cleared(
    actuator: &Arc<dyn Actuator>,
    cancel: &legion_core::CancellationToken,
    (platform, sudo): (Platform, bool),
    disarm: &[String],
    readback: Option<&boot::Readback>,
    name: &str,
) -> String {
    let done = format!(
        "The firmware's setting to start {name} next was cleared again with `{}`",
        disarm.join(" ")
    );
    match readback {
        None => format!("{done}."),
        Some(readback) => {
            match boot::read_back_cleared(actuator.as_ref(), cancel, platform, sudo, readback).await
            {
                Ok(()) => format!("{done}, and reads back cleared."),
                Err(found) => format!(
                    "{done}, but it does not read back cleared ({found}), so the next restart, whatever causes it, may start {name}."
                ),
            }
        }
    }
}

/// Clears an arming whose restart could not be handed over, saying how that went.
async fn disarm_after_failure(
    actuator: &Arc<dyn Actuator>,
    cancel: &legion_core::CancellationToken,
    platform: (Platform, bool),
    disarm: Option<&[String]>,
    readback: Option<&boot::Readback>,
    name: &str,
) -> String {
    let stays =
        format!("The firmware stays set to start {name} on the next boot, whatever causes it.");
    let Some(disarm) = disarm else {
        return stays_armed(name);
    };
    match actuator.run(disarm, COMMAND_TIMEOUT, cancel).await {
        Ok(ran) if ran.ok() => cleared(actuator, cancel, platform, disarm, readback, name).await,
        Ok(ran) => format!(
            "Clearing it with `{}` failed ({}), so: {stays}",
            disarm.join(" "),
            describe_failure(&ran)
        ),
        Err(error) => format!(
            "Clearing it with `{}` failed ({}), so: {stays}",
            disarm.join(" "),
            error.message
        ),
    }
}

/// Records the action, starts its delayed runner and waits until the runner has taken over; on any
/// failure the record is given up, so a runner that starts late does nothing.
async fn hand_over(
    actuator: &Arc<dyn Actuator>,
    dir: &std::path::Path,
    record: &mut Pending,
) -> Result<Vec<String>, ErrorBody> {
    pending::write_pending(dir, record)?;
    let job = Scheduled {
        argv: record.argv.clone(),
        delay: Duration::from_secs(u64::from(record.delay_s)),
        dir: dir.to_path_buf(),
        id: record.id.clone(),
    };
    let give_up = |record: &mut Pending| {
        if matches!(
            pending::call_off(dir, &record.id),
            pending::CallOff::Unsure | pending::CallOff::Gone
        ) {
            record.abandoned = true;
            let _ = pending::write_pending(dir, record);
        }
    };
    let warnings = match actuator.schedule(&job).await {
        Ok(started) => {
            let mut warnings = started.warnings;
            match &started.runner {
                Some(runner) => {
                    if let Err(error) = pending::write_runner(dir, &record.id, runner) {
                        warnings.push(format!(
                            "{} power.cancel can still call the action off, but cannot stop its runner before it is due.",
                            error.message
                        ));
                    }
                }
                None => warnings.push(
                    "The delayed runner gave no handle, so power.cancel can call the action off but cannot stop its runner before it is due.".to_owned(),
                ),
            }
            warnings
        }
        Err(error) => {
            give_up(record);
            return Err(error);
        }
    };
    if pending::wait_for_runner(dir, &record.id, HANDOFF_PATIENCE).await {
        Ok(warnings)
    } else {
        Err(ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "The delayed runner did not take the action over within {} seconds, so it was given up and will not run.",
                HANDOFF_PATIENCE.as_secs()
            ),
        )
        .with_hint(format!(
            "Its output, if it started at all, is in {}.",
            delay::log_path(dir).display()
        )))
    }
}

/// What `power.cancel` returns.
#[derive(Debug, Serialize)]
struct CancelResult {
    /// Whether a pending action was called off, so it will not happen.
    cancelled: bool,
    /// `sleep`, `restart` or `shutdown`: the action it was about, when there was one.
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<Action>,
    /// The hand-over's id, as power.status shows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    /// When it was to happen, RFC 3339.
    #[serde(skip_serializing_if = "Option::is_none")]
    was_due: Option<String>,
    /// What was done, or why nothing could be.
    detail: String,
}

/// How long a cancel waits for a stopped runner's lock to go with it.
const RUNNER_GONE_PATIENCE: Duration = Duration::from_secs(5);

/// Windows' "no shutdown was in progress" (ERROR_NO_SHUTDOWN_IN_PROGRESS).
const NO_SHUTDOWN_IN_PROGRESS: i32 = 1116;

async fn cancel(actuator: &Arc<dyn Actuator>, ctx: &Ctx) -> Result<CancelResult, ToolError> {
    Platform::of(ctx.os())?;
    let paths = ctx.paths();
    let dir = pending::dir(paths);
    // A call still preparing its own action finishes first; a cancel then deals with what it left.
    let _call = pending::begin_cancel(paths)?;
    let boot_id = ctx.boot_id();
    let record = pending::read_pending(&dir).filter(|record| {
        pending::fate(
            record,
            jiff::Timestamp::now(),
            boot_id.as_deref(),
            pending::runner_holds(&dir),
        ) == pending::Fate::Pending
    });
    let Some(record) = record else {
        return Ok(nothing_pending(paths, boot_id.as_deref()));
    };
    if record.runner {
        cancel_runner(actuator, ctx, &dir, record).await
    } else {
        cancel_self_timed(actuator, ctx, &dir, record).await
    }
}

/// Calls off an action a delayed runner carries out: marked called off under `fire.lock`, so the
/// runner can no longer start it, and then the runner itself stopped, so the power lock it holds
/// goes with it.
async fn cancel_runner(
    actuator: &Arc<dyn Actuator>,
    ctx: &Ctx,
    dir: &std::path::Path,
    record: Pending,
) -> Result<CancelResult, ToolError> {
    let record = match pending::call_off(dir, &record.id) {
        pending::CallOff::CalledOff(record) => *record,
        pending::CallOff::TooLate(record) => {
            let fired = record.fired.clone().unwrap_or_default();
            return Ok(CancelResult {
                cancelled: false,
                action: Some(record.action),
                was_due: pending::due_at(&record),
                detail: format!(
                    "Too late: {} started `{}` at {fired}, and a command that has started can no longer be called off from here.",
                    describe_action(&record),
                    record.argv.join(" ")
                ),
                id: Some(record.id),
            });
        }
        pending::CallOff::Gone => {
            return Ok(nothing_pending(ctx.paths(), ctx.boot_id().as_deref()));
        }
        pending::CallOff::Unsure => {
            return Err(ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "{} could not be taken, so whether the {} can still be called off is unknown; nothing was changed.",
                    dir.join("fire.lock").display(),
                    record.action.as_str()
                ),
            )
            .with_hint("Try again in a moment; power.status shows whether it is still pending."));
        }
    };
    // From here on the runner will not run it, whatever becomes of the runner itself.
    let was_due = pending::due_at(&record);
    let due = was_due.clone().unwrap_or_else(|| "its time".to_owned());
    let stopped = match pending::read_runner(dir, &record.id) {
        Some(runner) => match actuator.stop_runner(&runner).await {
            Ok(stopped) if stopped.all_gone => {
                let deadline = tokio::time::Instant::now() + RUNNER_GONE_PATIENCE;
                while pending::runner_holds(dir) && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                format!("Its runner (process {}) was stopped.", runner.process.pid)
            }
            Ok(stopped) => format!(
                "Its runner could not be stopped (processes {:?} are still running); it will wake at {due}, find the action called off and run nothing, and until then the next power action waits for it.",
                stopped.survivors
            ),
            Err(error) => format!(
                "Its runner could not be stopped ({}); it will wake at {due}, find the action called off and run nothing, and until then the next power action waits for it.",
                error.message
            ),
        },
        None => format!(
            "Its runner's handle was not recorded, so it was left to wake at {due}, find the action called off and run nothing; until then the next power action waits for it."
        ),
    };
    let (disarmed, disarm_note) = disarm_after_cancel(actuator, ctx, &record).await;
    record_cancelled(ctx, dir, &record, String::new(), disarmed);
    Ok(CancelResult {
        cancelled: true,
        action: Some(record.action),
        was_due,
        detail: format!(
            "Called off {}, which was due at {due}: it will not run. {stopped}{disarm_note}",
            describe_action(&record)
        ),
        id: Some(record.id),
    })
}

/// Calls off a restart or shutdown Windows times itself, with `shutdown /a`, and reads Windows'
/// own answer.
async fn cancel_self_timed(
    actuator: &Arc<dyn Actuator>,
    ctx: &Ctx,
    dir: &std::path::Path,
    record: Pending,
) -> Result<CancelResult, ToolError> {
    let abort = plan::strings(&["shutdown", "/a"]);
    let ran = actuator
        .run(&abort, COMMAND_TIMEOUT, ctx.cancel_token())
        .await?;
    let said = ran.said();
    let was_due = pending::due_at(&record);
    if ran.ok() {
        let (disarmed, disarm_note) = disarm_after_cancel(actuator, ctx, &record).await;
        record_cancelled(ctx, dir, &record, said, disarmed);
        return Ok(CancelResult {
            cancelled: true,
            action: Some(record.action),
            detail: format!(
                "Windows called off {}, which was due at {}: `shutdown /a` succeeded.{disarm_note}",
                describe_action(&record),
                was_due.as_deref().unwrap_or("its time")
            ),
            was_due,
            id: Some(record.id),
        });
    }
    match ran.exit_code {
        Some(NO_SHUTDOWN_IN_PROGRESS) => {
            // Nothing for Windows to call off on this boot: someone did it on the machine.
            let outcome = pending::Outcome {
                fate: Some(pending::Fate::DidNotHappen),
                said: said.clone(),
                ..outcome_of(&record)
            };
            let _ = pending::write_outcome(dir, &outcome);
            pending::clear_pending(dir);
            Ok(CancelResult {
                cancelled: false,
                action: Some(record.action),
                was_due,
                detail: format!(
                    "Windows says there is nothing to call off ({said}): {} was already called off on the machine, so it will not happen; nothing was changed.",
                    describe_action(&record)
                ),
                id: Some(record.id),
            })
        }
        Some(5) => Err(plan::refused(
            Platform::Windows,
            "call off the pending restart or shutdown",
            false,
            &abort,
            &said,
        )),
        _ => Err(ErrorBody::new(
            ErrorCode::Failed,
            format!(
                "`shutdown /a` did not call off {}: {}.",
                describe_action(&record),
                if said.is_empty() {
                    "it said nothing"
                } else {
                    &said
                }
            ),
        )
        .with_hint("power.status shows whether it is still pending.")
        .with_details(json!({"argv": abort, "exit_code": ran.exit_code, "said": said}))),
    }
}

/// Clears a one-time firmware boot entry the called-off restart had armed, as the runner does
/// when a restart fails; returns what to record and what to add to the detail.
async fn disarm_after_cancel(
    actuator: &Arc<dyn Actuator>,
    ctx: &Ctx,
    record: &Pending,
) -> (Option<pending::Disarmed>, String) {
    let Some(into) = record.into.as_deref() else {
        return (None, String::new());
    };
    let Some(disarm) = &record.disarm else {
        return (None, format!(" {}", stays_armed(into)));
    };
    let sudo = ctx
        .config()
        .get::<NodeFile>()
        .is_ok_and(|file| file.power.sudo);
    let platform = match Platform::of(ctx.os()) {
        Ok(platform) => platform,
        Err(error) => return (None, format!(" {}", error.message)),
    };
    let sudo = sudo && platform.has_sudo();
    match actuator
        .run(disarm, COMMAND_TIMEOUT, ctx.cancel_token())
        .await
    {
        Ok(ran) => {
            let note = if ran.ok() {
                format!(
                    " {}",
                    cleared(
                        actuator,
                        ctx.cancel_token(),
                        (platform, sudo),
                        disarm,
                        record.readback.as_ref(),
                        into
                    )
                    .await
                )
            } else {
                format!(
                    " Clearing the firmware's setting to start {into} next with `{}` failed ({}), so the next restart, whatever causes it, may start {into}.",
                    disarm.join(" "),
                    describe_failure(&ran)
                )
            };
            let disarmed = pending::Disarmed {
                argv: disarm.clone(),
                exit_code: ran.exit_code,
                said: ran.said(),
            };
            (Some(disarmed), note)
        }
        Err(error) => (
            None,
            format!(
                " Clearing the firmware's setting to start {into} next with `{}` failed ({}), so the next restart, whatever causes it, may start {into}.",
                disarm.join(" "),
                error.message
            ),
        ),
    }
}

/// Writes the cancellation as the action's outcome and removes the pending record.
fn record_cancelled(
    ctx: &Ctx,
    dir: &std::path::Path,
    record: &Pending,
    said: String,
    disarmed: Option<pending::Disarmed>,
) {
    let outcome = pending::Outcome {
        fate: Some(pending::Fate::Cancelled),
        said,
        disarmed,
        cancelled_by: Some(ctx.principal().to_owned()),
        cancelled_at: Some(pending::now()),
        ..outcome_of(record)
    };
    // Unwritten, power.status would say only that the runner is gone; the action still will not
    // run, which is what matters.
    let _ = pending::write_outcome(dir, &outcome);
    pending::clear_pending(dir);
}

fn outcome_of(record: &Pending) -> pending::Outcome {
    pending::Outcome {
        id: record.id.clone(),
        action: record.action,
        into: record.into.clone(),
        argv: record.argv.clone(),
        since: record.since.clone(),
        ran_at: None,
        fate: None,
        exit_code: None,
        timed_out: false,
        said: String::new(),
        disarmed: None,
        cancelled_by: None,
        cancelled_at: None,
    }
}

/// The answer when there is nothing to call off, saying what became of the last action.
fn nothing_pending(paths: &legion_core::Paths, boot_id: Option<&str>) -> CancelResult {
    let detail = match pending::last_known(paths, boot_id) {
        None => "Nothing is pending on this machine: no sleep, restart or shutdown has been handed over.".to_owned(),
        Some(last) => {
            let how = match (last.fate, &last.cancelled_by, &last.ran_at) {
                (Some(pending::Fate::Cancelled), Some(by), _) => format!(
                    "was called off by {by} at {}",
                    last.cancelled_at.as_deref().unwrap_or("an unknown time")
                ),
                (Some(pending::Fate::Happened), ..) => "happened: the machine has booted since".to_owned(),
                (Some(pending::Fate::DidNotHappen), ..) => "did not happen and is no longer due".to_owned(),
                (Some(pending::Fate::GivenUp), ..) => "was given up by the call that handed it over".to_owned(),
                (Some(pending::Fate::RunnerGone), ..) => "is no longer pending: its runner is gone".to_owned(),
                (_, _, Some(ran_at)) => format!(
                    "ran at {ran_at}{}",
                    last.exit_code.map_or_else(String::new, |code| format!(" and exited {code}"))
                ),
                _ => "is no longer pending".to_owned(),
            };
            format!(
                "Nothing is pending on this machine. The last action, a {} handed over at {}, {how}.",
                last.action.as_str(),
                last.since
            )
        }
    };
    CancelResult {
        cancelled: false,
        action: None,
        id: None,
        was_due: None,
        detail,
    }
}

/// "the restart into windows handed over at …", for messages.
fn describe_action(record: &Pending) -> String {
    match &record.into {
        Some(into) => format!(
            "the {} into {into} handed over at {}",
            record.action.as_str(),
            record.since
        ),
        None => format!(
            "the {} handed over at {}",
            record.action.as_str(),
            record.since
        ),
    }
}

fn find_target<'a>(file: &'a NodeFile, name: &str) -> Result<&'a BootTarget, ErrorBody> {
    file.boot.get(name).ok_or_else(|| {
        let known: Vec<&str> = file.boot.keys().map(String::as_str).collect();
        let hint = if known.is_empty() {
            "This machine's node.toml has no boot targets. Add one, such as [boot.windows] with efi_label = \"Windows Boot Manager\", to restart into another system.".to_owned()
        } else {
            format!("The boot targets in node.toml are {}.", known.join(", "))
        };
        ErrorBody::new(
            ErrorCode::NotFound,
            format!("There is no boot target called {name} in this machine's node.toml."),
        )
        .with_hint(hint)
        .with_details(json!({"targets": known}))
    })
}

async fn gate(
    actuator: &Arc<dyn Actuator>,
    ctx: &Ctx,
    file: &NodeFile,
    what: &str,
) -> Result<(), ErrorBody> {
    let busy = evaluate(actuator, ctx, file).await;
    if busy.state == busy::BusyState::Idle {
        Ok(())
    } else {
        Err(busy::refusal(
            &busy,
            what,
            &ctx.config().path_of::<NodeFile>(),
        ))
    }
}

/// Asks the system whether it would allow the action, because the command that carries it out
/// runs after the reply and cannot report a refusal.
async fn ask(
    actuator: &Arc<dyn Actuator>,
    ctx: &Ctx,
    platform: Platform,
    sudo: bool,
    request: &Request,
    check: &Check,
    argv: &[String],
) -> Result<(), ErrorBody> {
    let what = request.action.phrase();
    let outcome = actuator
        .run(check.argv(), CHECK_TIMEOUT, ctx.cancel_token())
        .await;
    let mut answer = plan::read_check(check, &outcome);
    // sudo-rs lists only the command it matched, not the rule that decides it: ask for the rules.
    if let (Check::Sudo(_), Answer::Unknown(_), Ok(ran)) = (check, &answer, &outcome)
        && ran.ok()
        && let Some(matched) = plan::matched_command(&ran.stdout)
    {
        let rules = actuator
            .run(
                &plan::sudo_rules_command(),
                CHECK_TIMEOUT,
                ctx.cancel_token(),
            )
            .await;
        answer = plan::read_rules(&rules, &matched);
    }
    match answer {
        Answer::Allowed => Ok(()),
        // Root may where this account may not; sudo is asked next.
        Answer::Refused(_) if sudo && matches!(check, Check::Logind(_)) => Ok(()),
        Answer::Refused(said) => Err(plan::refused(platform, what, sudo, argv, &said)),
        Answer::Inhibited { said, .. } if !request.ignore_inhibitors => {
            Err(inhibited(actuator, ctx, request.action, &said).await)
        }
        // Overriding an inhibitor is a privilege of its own, which root has.
        Answer::Inhibited { .. } if sudo => Ok(()),
        Answer::Inhibited { said, .. } => Err(plan::refused(
            platform,
            &format!("{what} past an inhibitor"),
            false,
            argv,
            &format!(
                "logind answered {said:?}, and overriding an inhibitor needs privileges this account does not have"
            ),
        )),
        Answer::Unavailable(why) => Err(ErrorBody::new(
            ErrorCode::Unsupported,
            format!("This machine cannot {what}: {why}."),
        )
        .with_details(json!({"asked": check.argv()}))),
        Answer::Unknown(why) => {
            let hint = match check {
                Check::Logind(_) => {
                    "legion asks logind before scheduling, also with sudo = true, because the scheduled command cannot report a refusal back. Run the command in details.asked as this account to see why it fails; logind answers \"Access denied\" when polkit is not installed."
                }
                Check::Sudo(_) => {
                    "Make sure sudo is installed and works without a password for the command in details.argv, or set sudo = false under [power] in node.toml."
                }
                Check::Root(_) => {
                    "Set sudo = true under [power] in node.toml so the command runs through sudo -n."
                }
            };
            Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("Could not find out whether this account may {what}: {why}."),
            )
            .with_hint(hint)
            .with_details(json!({"asked": check.argv(), "argv": argv})))
        }
    }
}

/// The `busy` error for an action logind holds back, naming who holds it and why.
async fn inhibited(
    actuator: &Arc<dyn Actuator>,
    ctx: &Ctx,
    action: Action,
    said: &str,
) -> ErrorBody {
    let listed = actuator
        .run(
            &plan::inhibitors_command(),
            CHECK_TIMEOUT,
            ctx.cancel_token(),
        )
        .await;
    let inhibitors = match &listed {
        Ok(ran) if ran.ok() => plan::parse_inhibitors(&ran.stdout, action),
        _ => Vec::new(),
    };
    let who = if inhibitors.is_empty() {
        "an inhibitor logind did not list".to_owned()
    } else {
        inhibitors
            .iter()
            .map(|inhibitor| {
                format!(
                    "{} ({}, pid {})",
                    inhibitor.who, inhibitor.why, inhibitor.pid
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    };
    ErrorBody::new(
        ErrorCode::Busy,
        format!(
            "Refused to {}: logind is holding it back for {who}.",
            action.phrase()
        ),
    )
    .with_hint(
        "Wait until they let go, or pass ignore_inhibitors: true to override them (with [power] sudo = true). force does not: an inhibitor is something on the machine asking not to be interrupted.",
    )
    .with_details(json!({"logind": said, "inhibitors": inhibitors}))
}

fn describe_failure(ran: &Ran) -> String {
    match (ran.timed_out, ran.exit_code) {
        (true, _) => "it did not finish in time".to_owned(),
        (false, Some(code)) if ran.first_line().is_empty() => format!("it exited {code}"),
        (false, Some(code)) => format!("it exited {code}: {}", ran.first_line()),
        (false, None) => "it was stopped by a signal".to_owned(),
    }
}

#[cfg(test)]
mod tests;
