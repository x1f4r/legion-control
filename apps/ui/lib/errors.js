// Centralized plain-language error formatting and technical-details gating.
// Every UI surface that renders errors routes through this module so raw codes, reasons,
// CLI commands, backticks, config file paths, and dotted tool names only appear when
// Technical details is on.

import { busyReasonLabel, joinNames, shortName } from './format.js';

const TOOL_NAME_RE =
  /\b(?:agent|audit|config|device|env|exec|ext|fav|fleet|fs|job|meta|net|power|proj|svc|sync|sys|token|update)\.[a-z_]+\b/;

const TERMINAL_HINT_PATTERNS = [
  /\blegion(?:\s+help|\s+tools|\s+serve|\s+pair|\s+token|\s+fleet|\s+device|\s+rpc|\s+stream)?\b/i,
  /`[^`]+`/,
  /\b(?:policy|fleet|node|devices|tokens|projects|favorites|sync)\.toml\b/i,
  /\btools\.d\b/i,
  /\b(?:GET|POST|PUT|DELETE)\s+\/v\d+\//,
  /(?:^|[\s(])(?:~\/|\/(?:etc|home|var|usr|opt)\/|[A-Za-z]:\\)/,
  /\b(?:force|dry_run|on|if_exists)\s*[:=]\s*(?:true|false|["'<])/i,
  /\s--[a-z][a-z0-9-]*/,
  TOOL_NAME_RE,
];

const TECHNICAL_MESSAGE_PATTERNS = [
  TOOL_NAME_RE,
  /`/,
  /\blegion\s+help\b/i,
  /\b(?:policy|fleet|node|devices|tokens|projects|favorites|sync)\.toml\b/i,
  /\b(?:unknown field|missing field|expected one of|invalid type)\b/i,
  /\bPrincipal\s+"[^"]+"\s+\(role\s+"[^"]+"\)/,
];

/**
 * Returns true when a hint string reads like a terminal command, backticked syntax,
 * tool reference, HTTP endpoint, or config file path to edit.
 */
export function isTerminalHint(text) {
  if (typeof text !== 'string') return false;
  const trimmed = text.trim();
  if (!trimmed) return false;
  return TERMINAL_HINT_PATTERNS.some((re) => re.test(trimmed));
}

/**
 * Returns true when an error message contains raw technical details (dotted tool names,
 * backticks, serde field errors, config file names, or principal/role syntax).
 */
export function containsTechnicalText(text) {
  if (typeof text !== 'string') return false;
  const trimmed = text.trim();
  if (!trimmed) return false;
  return TECHNICAL_MESSAGE_PATTERNS.some((re) => re.test(trimmed));
}

/**
 * Plain-language sentence for an error's stable `code`, used whenever Technical details is off
 * and the raw message would expose technical details (or for codes that always need plain wording).
 */
export function plainMessageForCode(code, { machine = null, deviceNoun = 'device' } = {}) {
  const target = machine || 'This machine';
  const named = machine || 'this machine';
  switch (String(code || '').toLowerCase()) {
    case 'needs_newer_legion':
    case 'unknown_tool':
      return `${target} needs a newer Legion for this.`;
    case 'invalid_args':
      return `${target} did not understand that. Updating its Legion may help.`;
    case 'unsupported':
      return `${target} can't do this.`;
    case 'denied':
      return `${target} doesn't let this ${deviceNoun} do that.`;
    case 'not_found':
      return 'Not found. It may have been moved or deleted.';
    case 'exists':
      return 'Something with that name already exists.';
    case 'conflict':
      return 'It changed in the meantime. Try again.';
    case 'unreachable':
      return `Can't reach ${named} right now.`;
    case 'timeout':
      return `${target} took too long.`;
    case 'cancelled':
      return 'Stopped.';
    case 'busy':
      return `${target} is busy. Try again in a moment.`;
    case 'failed':
    case 'internal':
    default:
      return `Something went wrong on ${named}.`;
  }
}

/**
 * The mark on an error this device's own Legion wrote. It is a symbol, which no JSON can carry, so
 * no machine's answer (a tool result, a fan-out entry, an HTTP reply) can wear it; only the native
 * app's link puts it on, and only on an error the app itself flagged as its own (`local: true` on
 * a command's error or a transfer's).
 */
const LOCAL = Symbol('legion.localError');

/** Marks `error` as this device's own and returns it. Only the native app's link calls this. */
export function markLocal(error) {
  if (error && typeof error === 'object') error[LOCAL] = true;
  return error;
}

/** Whether `error` carries this device's own mark (see `markLocal`). */
export function isLocal(error) {
  return error?.[LOCAL] === true;
}

/** `copy` with `error`'s mark, if it has one, for code that rebuilds an error to keep it. */
export function keepLocalMark(error, copy) {
  return isLocal(error) ? markLocal(copy) : copy;
}

/**
 * Whether `error` is a sealed-session refusal: the machine has completed a sealed session, so the
 * app no longer reaches it through a relay that cannot seal (`details.reason: 'seal_required'`).
 * Nothing was sent, so it is safe to try again. The machine itself is fine; only the route is
 * refused. Only this device can refuse that way, so only an error with its own mark counts: the
 * same words from any machine are that machine's error like any other.
 */
export function isSealRefusal(error) {
  return (
    isLocal(error) &&
    String(error?.code || '').toLowerCase() === 'unsupported' &&
    error?.details?.reason === 'seal_required'
  );
}

/** Reasons that describe the route to a machine, never the machine or this device. */
const ROUTE_REASONS = new Set(['relay_too_old', 'target_too_old', 'seal_required']);

/**
 * Whether `error` is about the route to a machine rather than the machine itself or this device:
 * a sealed-session refusal, a route reason (a relay or target too old to seal), an error that names
 * a relay (`details.relay`), or one that failed before anything was sent (`details.sent: false`).
 * Such an error says nothing about what the machine serves or what this device can open.
 *
 * Any machine may make these claims, and they count without this device's mark: they only keep the
 * interface from concluding something about a machine (that it serves no content, or that no app
 * here opens a file), never make it conclude anything or blame another machine. A relay too old
 * to pass a stream along, several hops away, legitimately reports it this way.
 */
export function isRouteError(error) {
  const details = error?.details;
  return (
    isSealRefusal(error) ||
    ROUTE_REASONS.has(details?.reason ?? error?.reason) ||
    Boolean(details?.relay) ||
    details?.sent === false
  );
}

/** Whether a machine refused this device itself, whatever it asked for: only pairing again helps. */
export function isPairingError(error) {
  return error?.code === 'denied' && ['device_removed_or_unknown', 'auth_failed', 'host_key_mismatch'].includes(error.details?.reason);
}

/** Whether a refresh of the machines ended because none of them could be reached (see lib/fleet.js). */
export function isCutOff(error) {
  return error?.code === 'unreachable' && error.details?.reason === 'cut_off';
}

/**
 * Whether the call that ended with `error` may have been carried out all the same: it was sent, and
 * its answer never came, or the machine stopped in the middle. A machine that was never reached is
 * named by whoever tried.
 */
export function isAnswerLost(error) {
  const { code, machine, message, details } = error || {};
  // With git's own words the machine did answer: what it could not reach was the repository.
  if (details?.sent === false || details?.git) return false;
  return ['timeout', 'cancelled'].includes(code) || (code === 'unreachable' && (!machine || /outcome of the call is unknown/.test(message)));
}

/** How long a screen waits for what it reads. */
export const READ_MS = 45_000;

/** Said of a change whose answer never came. */
export const outcomeUnknown = (machine) => `${machine || 'The machine'} stopped answering, so it is not known whether that worked.`;

/** Ends the wait for `machine` after `ms`. The error is `silent`: the machine itself said nothing about time. */
export async function within(ms, machine, work, signal = null) {
  const abort = new AbortController();
  const stop = () => abort.abort();
  if (signal?.aborted) stop();
  signal?.addEventListener('abort', stop, { once: true });
  let timer = null;
  const end = new Promise((_, reject) => {
    timer = setTimeout(() => {
      reject({ code: 'timeout', message: `${machine || 'The machine'} did not answer in time.`, hint: null, machine: machine || null, silent: true });
      stop();
    }, ms);
  });
  try {
    return await Promise.race([work(abort.signal), end]);
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener('abort', stop);
  }
}

/**
 * Whether a failed content request says the machine itself cannot serve content, so the UI may
 * stop offering previews from it. A file too large to show inline says something about one file,
 * and a route error (see `isRouteError`) about one route, never the machine.
 */
export function marksContentUnsupported(error) {
  if (String(error?.code || '').toLowerCase() !== 'unsupported') return false;
  return error?.details?.reason !== 'too_large_for_inline' && !isRouteError(error);
}

/**
 * Whether opening a file in another app failed because no app on this device handles it: the
 * device says so (`no_handler`), or the open was `unsupported` with no reason at all and not about
 * the route. Any other reason is a plain failure: no launcher at all (`no_opener`), a name Legion
 * won't launch (`unsafe_name`), or a sealed-session refusal or relay failure never reads as a
 * missing app.
 */
export function isNoHandler(error) {
  const reason = error?.reason || error?.details?.reason || null;
  if (reason === 'no_handler') return true;
  return String(error?.code || '').toLowerCase() === 'unsupported' && !reason && !isRouteError(error);
}

/**
 * What the file viewer shows when a file could not be read because of a sealed-session refusal:
 * the machine serves the file and only the route was refused, so it never says the machine's
 * Legion is too old to show it, and since reading changes nothing, it offers to try again. Returns
 * `{ heading, body }`, or `null` for any other error.
 */
export function sealRefusalFileCard(
  error,
  { machine = null, technical = false, deviceNoun = 'device' } = {},
) {
  if (!isSealRefusal(error)) return null;
  const target = error.details?.target || machine || sealRefusalTarget(error);
  const body = plainErrorMessage(error, `Can't reach ${target} right now.`, {
    technical,
    deviceNoun,
  });
  return { heading: "Couldn't reach this file", body };
}

/** The machine a sealed-session refusal is about: always its target, never the relay. */
function sealRefusalTarget(error) {
  return joinNames([error?.details?.target || error?.machine].flat()) || 'that machine';
}

/** A plain sentence for a sealed-session refusal. */
function sealRefusalHeading(error) {
  const target = sealRefusalTarget(error);
  const relay = shortName(error?.details?.relay);
  switch (error?.details?.cause) {
    case 'relay_too_old':
      return relay
        ? `${relay} needs a newer Legion to reach ${target} for you.`
        : `The machine on the way to ${target} needs a newer Legion.`;
    case 'target_too_old':
      return `${target} needs a newer Legion to be reached through another machine.`;
    default:
      return `${target} only takes sealed connections, and no machine on the way can pass one along yet.`;
  }
}

/** What a message in a machine's own terms is about, where its code alone would say something untrue. */
function refusedValue(code, message, machine) {
  if (code === 'invalid_args') {
    if (/is not a repository proj\.clone fetches from/.test(message)) {
      return 'That is not the address of a repository. It starts with https://, ssh:// or git@.';
    }
    if (!/unknown field|missing field|missing required|invalid type|expected one of|does not take|JSON object/.test(message)) {
      return `${machine || 'This machine'} can't do that with these details.`;
    }
  }
  const [, program] = /`([^`\s]+)` is not installed/.exec(message) || [];
  if (program) return `${program} is not installed on ${machine || 'this machine'}.`;
  if (code === 'conflict' && !/\bchang|\bmatch\b/.test(message)) {
    return `Something on ${machine || 'this machine'} is in the way of that.`;
  }
  return null;
}

/**
 * Formats an error (or explicit title/message/hint) for display according to Technical details mode.
 * Returns `{ heading, detail, machinePrefix, canRepair }`.
 */
export function formatErrorForDisplay({
  error = null,
  title = null,
  message = null,
  hint = undefined,
  technical = false,
  deviceNoun = 'device',
} = {}) {
  // When nobody knows whether it was done, nothing says that it was not. A machine that did answer
  // (an upload's second try is `unsure` too) keeps the words for its code.
  if (error?.unsure && error.code === 'timeout') return { heading: error.message, detail: null, machinePrefix: '', canRepair: false };
  const reason = error?.details?.reason;
  const code = String(error?.code || '').toLowerCase();
  const canRepair = isPairingError(error);

  const rawHeading = title || (error ? error.message : message) || '';
  const rawDetail = hint !== undefined ? hint : (error ? error.hint : null);
  // A sealed-session refusal is about its target, whichever machine the error names.
  // Where several failed alike, `error.machine` is the list of them.
  const machines = [isSealRefusal(error) ? sealRefusalTarget(error) : error?.machine].flat().filter(Boolean).map(String);
  const who = joinNames(machines);

  if (technical) {
    const techParts = [];
    if (rawDetail) techParts.push(rawDetail);
    if (reason && error && !title) {
      const metaParts = [];
      if (code) metaParts.push(`code: ${code}`);
      metaParts.push(`reason: ${reason}`);
      techParts.push(`(${metaParts.join(', ')})`);
    }
    return {
      heading: rawHeading,
      detail: techParts.length > 0 ? techParts.join(' ') : null,
      machinePrefix: who && !title ? `${who}: ` : '',
      canRepair,
    };
  }

  // Plain mode: calm sentences without codes, reasons, raw tool names, backticks,
  // config file paths, or CLI hints.
  if (!title && error) {
    if (code === 'denied' && reason === 'device_removed_or_unknown') {
      return {
        heading: `${who || 'This machine'} no longer lets this ${deviceNoun} in.`,
        detail: null,
        machinePrefix: '',
        canRepair,
      };
    }

    if (code === 'denied' && reason === 'auth_failed') {
      return {
        heading: `${who || 'This machine'} did not accept this ${deviceNoun}.`,
        detail: null,
        machinePrefix: '',
        canRepair,
      };
    }

    // The one error where pressing on can be the wrong thing to do, so it says when it is right.
    if (code === 'denied' && reason === 'host_key_mismatch') {
      return {
        heading: `This may not be ${who || 'the machine you paired with'}.`,
        detail: 'Its identity changed since you paired. Pair again only if it was set up anew.',
        machinePrefix: '',
        canRepair,
      };
    }

    if (isSealRefusal(error)) {
      return {
        heading: sealRefusalHeading(error),
        detail: null,
        machinePrefix: '',
        canRepair: false,
      };
    }

    // Names only: what each of them is doing is for Technical details.
    if (code === 'busy' && (error.details?.state || error.details?.reasons)) {
      const names = (error.details.reasons || []).map(busyReasonLabel).filter(Boolean);
      const named = who || 'This machine';
      return {
        heading: names.length > 0 ? `${named} is busy: ${names.join(', ')}.` : `Nothing says whether ${named} is busy.`,
        detail: null,
        machinePrefix: '',
        canRepair: false,
      };
    }

    const unlisted = /no machine called (\S+) in fleet\.toml/.exec(error.message || '');
    if (unlisted) {
      return { heading: `There is no machine called ${unlisted[1]}.`, detail: null, machinePrefix: '', canRepair: false };
    }

    if (/no space left on device|not enough space on the disk/i.test(error.message || '')) {
      // Of a download it is this device's disk, which the error does not say.
      return { heading: 'There is no space left on the disk.', detail: null, machinePrefix: '', canRepair: false };
    }

    if (reason === 'unknown_machine') {
      const target = shortName(error.details?.target) || who || 'that machine';
      return {
        heading: `This ${deviceNoun} doesn't know a machine called ${target}.`,
        detail: null,
        machinePrefix: '',
        canRepair: false,
      };
    }

    if ((code === 'unreachable' || code === 'timeout') && !error.details?.git) {
      const target = shortName(error.details?.target) || who;
      return {
        heading: plainMessageForCode(code, { machine: target }),
        detail: null,
        machinePrefix: '',
        canRepair: false,
      };
    }
  }

  const forcePlainByCode =
    !title &&
    error &&
    (code === 'needs_newer_legion' ||
      code === 'unknown_tool' ||
      code === 'exists');

  // "proj.add: that is no name" says enough without the name of the tool.
  let heading = code === 'invalid_args' && !title ? rawHeading.replace(/^[a-z]+\.[a-z_]+: /, '') : rawHeading;
  let machinePrefix = '';
  let suppressHint = false;

  if (forcePlainByCode) {
    heading = plainMessageForCode(code, { machine: who, deviceNoun });
    suppressHint = true;
  } else if (containsTechnicalText(heading)) {
    heading = error?.code
      ? refusedValue(code, rawHeading, who) ?? plainMessageForCode(code, { machine: who, deviceNoun })
      : 'Something went wrong.';
    suppressHint = true;
  } else if (who && !title && heading && !machines.some((name) => heading.toLowerCase().includes(name.toLowerCase()))) {
    machinePrefix = `${who}: `;
  }

  let detail = suppressHint ? null : rawDetail || null;
  if (detail && (isTerminalHint(detail) || containsTechnicalText(detail))) {
    detail = null;
  }

  return {
    heading,
    detail,
    machinePrefix,
    canRepair,
  };
}

/**
 * Returns a single plain-language sentence for toast banners and inline error slots.
 */
export function plainErrorMessage(
  error,
  fallback = 'Something went wrong.',
  { technical = false, deviceNoun = 'device' } = {},
) {
  if (!error) return fallback;
  if (typeof error === 'string') {
    if (!technical && containsTechnicalText(error)) return fallback;
    return error || fallback;
  }
  const formatted = formatErrorForDisplay({ error, technical, deviceNoun });
  if (!formatted.heading) return fallback;
  return `${formatted.machinePrefix}${formatted.heading}`;
}
