#!/usr/bin/env node
// Run legion end to end between two nodes on this machine, the second one reached over real ssh.
//
//   node scripts/legion-e2e.mjs --bin <built legion> --work <directory> --far <ssh alias>
//       --gate <ssh alias> --far-home <directory> --far-bin <path> [--skip <steps>] [--real-power]
//
// The first node ("near") is installed from --bin with the platform's install script into --work
// and talks to the second ("far") only through `ssh <alias>`, so every routed call opens a fresh
// login session on the far side and goes through the fixed remote command shapes, the far side's
// login shell and, for files, `legion stream`. The far node is the same account reached through
// sshd with LEGION_HOME set to --far-home; --gate is a second key whose authorized_keys line forces
// `legion gate --as e2e:gate` with the binary at --far-bin, where fleet.install puts it. The
// workflow .github/workflows/legion-e2e.yml sets all of that up and explains the choices per OS.
//
// With --real-power, and only then, the far node really schedules a restart and a shutdown and
// calls them off again (steps l): that is for a throwaway CI runner, never a machine anyone uses,
// so it requires CI=true and, on GitHub Actions, a GitHub-hosted runner.
//
// Each step prints what it checks and the run stops at the first failure, naming the step. What
// is worth keeping when it fails (both audit logs, the doctor's answers, every call this script
// made and what came back) goes to <work>/artifacts; nothing in it is key material.
import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { isDeepStrictEqual } from 'node:util';
import zlib from 'node:zlib';

const repository = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const windows = process.platform === 'win32';
const expectedOs = { linux: 'linux', darwin: 'macos', win32: 'windows' }[process.platform];

// Every argument that crosses a hop, as data: spaces, both quotes, what sh, cmd and PowerShell
// expand or split on, backslashes (also at the end, where Windows quoting is easiest to get
// wrong), non-ASCII text in three scripts and an emoji outside the Basic Multilingual Plane.
const TRICKY = [
  'plain',
  'with space',
  ' leading and trailing ',
  '',
  'double"quote',
  "single'quote",
  '$HOME ${PATH} $(id) `id`',
  '%PATH% %% %USERPROFILE%',
  'a & b && c || d | e ; f',
  '<in >out 2>&1',
  '^caret !bang (paren) {brace} [bracket] *star ?what #hash ~tilde',
  'back\\slash \\\\server\\share',
  'trailing backslash\\',
  'quote at end\\"',
  'ünïcødé ✓ Straße 日本語 Ελληνικά 😀',
  'tab\there',
];
const TRICKY_TEXT = TRICKY.join(' | ');

function usage(message) {
  if (message) console.error(`legion-e2e: ${message}`);
  console.error('Usage: node scripts/legion-e2e.mjs --bin <legion> --work <dir> --far <alias> --gate <alias> --far-home <dir> --far-bin <path> [--far-auth-keys <path>] [--far-host-key <path>] [--far-port <port>] [--far-shell cmd|powershell] [--only <steps>] [--skip <steps>] [--real-power]');
  process.exit(2);
}

function parseArgs(argv) {
  const options = {};
  for (let i = 0; i < argv.length; i += 1) {
    const key = argv[i];
    if (key === '--real-power') {
      options['real-power'] = true;
      continue;
    }
    if (!key.startsWith('--') || i + 1 >= argv.length) usage(`unexpected argument ${key}`);
    options[key.slice(2)] = argv[(i += 1)];
  }
  for (const required of ['bin', 'work', 'far', 'gate', 'far-home', 'far-bin']) {
    if (!options[required]) usage(`--${required} is required`);
  }
  const farPort = options['far-port'] === undefined ? 22 : Number(options['far-port']);
  if (!Number.isInteger(farPort) || farPort < 1 || farPort > 65535) {
    usage(`--far-port must be 1..65535, not ${options['far-port']}`);
  }
  const farShell = options['far-shell'] ?? null;
  if (farShell !== null && farShell !== 'cmd' && farShell !== 'powershell') {
    usage(`--far-shell must be cmd or powershell, not ${farShell}`);
  }
  return {
    bin: path.resolve(options.bin),
    work: path.resolve(options.work),
    far: options.far,
    gate: options.gate,
    farHome: path.resolve(options['far-home']),
    farBin: options['far-bin'],
    farAuthKeys: options['far-auth-keys'] ? path.resolve(options['far-auth-keys']) : null,
    farHostKey: options['far-host-key'] ? path.resolve(options['far-host-key']) : null,
    farPort,
    farShell,
    // Step names or their letters (`a,b`) to run exclusively; empty means all steps.
    only: (options.only ?? '').split(',').map(s => s.trim()).filter(Boolean),
    // Step names or their letters (`h,i3`) to leave out, for a machine without, say, systemd.
    skip: (options.skip ?? '').split(',').map(s => s.trim()).filter(Boolean),
    realPower: options['real-power'] === true,
  };
}

/**
 * Verifies that the forced command on the line carrying `marker` inside Windows
 * `administrators_authorized_keys` matches the expected DefaultShell form (`powershell` requires
 * `command="& '`, `cmd` forbids `command="& '`). Returns `null` when valid or a failure message.
 */
export function windowsForcedCommandError(authKeysContents, marker, shell) {
  if (!shell) return null;
  const line = authKeysContents.split(/\r?\n/).find(l => l.includes(marker));
  if (!line) {
    return `administrators_authorized_keys does not contain a line with ${marker}`;
  }
  const isPowerShellForm = line.includes('command="& \'');
  if (shell === 'powershell' && !isPowerShellForm) {
    return `Windows PowerShell leg expected PowerShell forced command (command="& '...") for ${marker}, got: ${line}`;
  }
  if (shell === 'cmd' && (!line.includes('command="') || isPowerShellForm)) {
    return `Windows cmd leg expected cmd.exe forced command (not PowerShell) for ${marker}, got: ${line}`;
  }
  return null;
}

/**
 * Why --real-power may not run here, or null when it may: it restarts the machine this runs on if
 * calling the restart off fails. A CI runner is thrown away after the job; anyone else's machine
 * is not, so require CI=true and refuse self-hosted or unknown runners on GitHub Actions.
 */
export function realPowerRefusal(options, env) {
  if (options.realPower && env.CI !== 'true') {
    return '--real-power really schedules a restart and a shutdown of this machine and calls them off; if calling off failed, this machine would go down. It runs only where CI=true says the machine is a throwaway CI runner.';
  }
  if (options.realPower && env.GITHUB_ACTIONS === 'true' && env.RUNNER_ENVIRONMENT !== 'github-hosted') {
    return '--real-power on GitHub Actions requires a GitHub-hosted runner.';
  }
  return null;
}

// Only shorten the countdown on disposable GitHub-hosted pull request runners. Six blocking
// calls at most, from scheduling through verifying cancellation, leave 30 s for emergency abort.
export function realPowerTiming(maximum, env) {
  check(Number.isInteger(maximum) && maximum >= 90, 'power.restart does not allow a safe delay', maximum);
  if (env.CI === 'true' && env.GITHUB_ACTIONS === 'true' &&
      env.RUNNER_ENVIRONMENT === 'github-hosted' && env.GITHUB_EVENT_NAME === 'pull_request') {
    return { maximum, delay: 90, timeout: 10_000 };
  }
  return { maximum, delay: maximum, timeout: undefined };
}

// What a delayed restart is made of: the power tools, the job check they ask, the detached
// processes and shells under them, and the binary that starts the runner.
const POWER_CODE = [
  'crates/legion-tools/src/power', 'crates/legion-tools/src/job', 'crates/legion-os/',
  'crates/legion-cli/src/main.rs', 'Cargo.lock', 'rust-toolchain.toml',
  'scripts/legion-e2e.mjs', '.github/workflows/legion-e2e.yml',
];

/**
 * Whether step l4 waits until the cancelled restart and shutdown would have happened. By then l2
 * and l3 have already seen the only thing that could act gone: the runner process on Unix, and
 * Windows' own scheduled shutdown. So a pull request that touches none of that code skips the wait
 * of about two minutes. So does the one that tries cmd: Windows holds the shutdown whatever shell
 * asked for it, and the one that tries PowerShell waits. `changed` is null when the changed files
 * are unknown, and then it waits.
 */
export function waitsOutPower(env, changed) {
  if (env.GITHUB_EVENT_NAME !== 'pull_request') return true;
  if (env.E2E_SHELL === 'cmd') return false;
  if (!changed?.length) return true;
  return changed.some(file => POWER_CODE.some(prefix => file.startsWith(prefix)));
}

/** The files a pull request changes, from the merge commit GitHub checks out, or null. */
function changedFiles() {
  const result = spawnSync('git', ['diff', '--name-only', '--no-renames', 'HEAD^1', 'HEAD'], { cwd: repository, encoding: 'utf8', windowsHide: true });
  return result.status === 0 ? result.stdout.split('\n').filter(Boolean) : null;
}

/**
 * The operating system's own way of stopping what the far node may have scheduled: Windows'
 * `shutdown /a`; on Unix killing the far node's delayed runner, by the mode and the directory only
 * it is started with (`legion power-delay <far LEGION_HOME>/state/power <id>`), so the pattern
 * cannot match this script, whose own command line has neither next to the other.
 */
export function emergencyAbort(isWindows, farHome) {
  if (isWindows) return ['shutdown', ['/a']];
  const runnerDir = path.join(farHome, 'state', 'power');
  const pattern = `power-delay ${runnerDir.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')} `;
  return ['pkill', ['-f', '--', pattern]];
}

/**
 * The step that keeps a step needing `needs` (prefixes of step names) from running: one that
 * failed, or one that did not run itself, skipped as asked or for want of another.
 */
export function blockerOf(needs, failedNames, skippedNames) {
  return [...failedNames, ...skippedNames].find(other => needs.some(prefix => other.startsWith(prefix)));
}

/** Whether `name` should run given optional `--only` and `--skip` step-prefix lists. */
export function shouldRunStep(name, only = [], skip = []) {
  if (only.length > 0 && !only.some(prefix => name.startsWith(prefix))) return false;
  if (skip.some(prefix => name.startsWith(prefix))) return false;
  return true;
}

/** Builds a minimal valid RGB PNG (width x height) for real decode-worker e2e checks. */
export function buildTestPng(width = 64, height = 48) {
  const crcTable = new Uint32Array(256);
  for (let n = 0; n < 256; n += 1) {
    let c = n;
    for (let k = 0; k < 8; k += 1) {
      c = (c & 1) ? (0xedb88320 ^ (c >>> 1)) : (c >>> 1);
    }
    crcTable[n] = c >>> 0;
  }
  const crc32 = (buf) => {
    let c = 0xffffffff;
    for (let i = 0; i < buf.length; i += 1) {
      c = crcTable[(c ^ buf[i]) & 0xff] ^ (c >>> 8);
    }
    return (c ^ 0xffffffff) >>> 0;
  };
  const chunk = (type, payload) => {
    const typeBuf = Buffer.from(type, 'ascii');
    const len = Buffer.alloc(4);
    len.writeUInt32BE(payload.length, 0);
    const crc = Buffer.alloc(4);
    crc.writeUInt32BE(crc32(Buffer.concat([typeBuf, payload])), 0);
    return Buffer.concat([len, typeBuf, payload, crc]);
  };
  const ihdr = Buffer.alloc(13);
  ihdr.writeUInt32BE(width, 0);
  ihdr.writeUInt32BE(height, 4);
  ihdr[8] = 8; // 8-bit depth
  ihdr[9] = 2; // RGB color type
  const raw = Buffer.alloc(height * (1 + width * 3));
  for (let y = 0; y < height; y += 1) {
    const row = y * (1 + width * 3);
    raw[row] = 0; // filter type None
    for (let x = 0; x < width; x += 1) {
      const p = row + 1 + x * 3;
      raw[p] = (x * 4) & 0xff;
      raw[p + 1] = (y * 5) & 0xff;
      raw[p + 2] = ((x + y) * 3) & 0xff;
    }
  }
  const sig = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  return Buffer.concat([
    sig,
    chunk('IHDR', ihdr),
    chunk('IDAT', zlib.deflateSync(raw)),
    chunk('IEND', Buffer.alloc(0)),
  ]);
}

/** Verifies decoded thumbnail bytes match the reported image MIME magic header. */
export function hasImageMagic(buf, mime) {
  if (!Buffer.isBuffer(buf) || buf.length < 8) return false;
  if (mime === 'image/jpeg') return buf[0] === 0xff && buf[1] === 0xd8 && buf[2] === 0xff;
  if (mime === 'image/png') {
    return buf[0] === 0x89 && buf[1] === 0x50 && buf[2] === 0x4e && buf[3] === 0x47
      && buf[4] === 0x0d && buf[5] === 0x0a && buf[6] === 0x1a && buf[7] === 0x0a;
  }
  if (mime === 'image/webp') {
    return buf.length >= 12
      && buf.subarray(0, 4).toString('ascii') === 'RIFF'
      && buf.subarray(8, 12).toString('ascii') === 'WEBP';
  }
  return false;
}

/**
 * Validates one `fs.thumb` reply for a single probe image: no dev unsandboxed override, one `ok`
 * result with an image MIME type, positive dimensions no larger than `requestedSize`, and base64
 * bytes matching that format's magic header. Returns `{ mime, width, height, byteLength }` or
 * throws a descriptive Error.
 */
export function validateThumbReply(thumb, requestedSize) {
  if (thumb?.details?.sandbox === 'disabled') {
    throw new Error('fs.thumb reported dev unsandboxed override');
  }
  if (!Array.isArray(thumb?.results) || thumb.results.length !== 1) {
    throw new Error('fs.thumb returned unexpected results array');
  }
  const entry = thumb.results[0];
  const img = entry?.ok;
  if (!img || typeof img !== 'object') {
    throw new Error(`fs.thumb failed to decode probe PNG: ${JSON.stringify(entry)}`);
  }
  if (typeof img.mime !== 'string' || !img.mime.startsWith('image/')) {
    throw new Error(`fs.thumb did not return an image MIME type: ${JSON.stringify(img)}`);
  }
  if (typeof img.content !== 'string' || img.content.length === 0) {
    throw new Error('fs.thumb returned empty image content');
  }
  if (
    !Number.isInteger(img.width) || img.width <= 0 || img.width > requestedSize
    || !Number.isInteger(img.height) || img.height <= 0 || img.height > requestedSize
  ) {
    throw new Error(`fs.thumb returned out-of-range dimensions ${img.width}x${img.height} (requested <= ${requestedSize})`);
  }
  const bytes = Buffer.from(img.content, 'base64');
  if (!hasImageMagic(bytes, img.mime)) {
    throw new Error(`fs.thumb reply is not a valid ${img.mime} image (head=${bytes.subarray(0, 12).toString('hex')})`);
  }
  return { mime: img.mime, width: img.width, height: img.height, byteLength: bytes.length };
}

const knownSecrets = new Set();

function rememberSecret(value) {
  if (typeof value === 'string' && value.length >= 16) knownSecrets.add(value);
}

/** Redacts pairing invite strings, decoded key seeds, and PEM private keys from logs and failure text. */
export function redactSecrets(text, extraSecrets = knownSecrets) {
  if (typeof text !== 'string') return text;
  let out = text
    .replace(/legion-invite-1\.[A-Za-z0-9_-]+/g, 'legion-invite-1.<redacted>')
    .replace(
      /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----/g,
      '<redacted private key>',
    );
  for (const secret of extraSecrets) {
    if (typeof secret === 'string' && secret.length > 0 && out.includes(secret)) {
      out = out.split(secret).join('<redacted>');
    }
  }
  return out;
}

/** Decodes a `legion-invite-1.<base64url>` invite text into its JSON payload object. */
export function decodeInvite(inviteText) {
  const prefix = 'legion-invite-1.';
  if (typeof inviteText !== 'string' || !inviteText.startsWith(prefix)) {
    throw new Error('invite does not start with legion-invite-1.');
  }
  rememberSecret(inviteText);
  const jsonText = Buffer.from(inviteText.slice(prefix.length), 'base64url').toString('utf8');
  const payload = JSON.parse(jsonText);
  rememberSecret(payload?.key);
  return payload;
}

/** Encodes a 32-byte Ed25519 seed into an unencrypted OpenSSH (`openssh-key-v1`) PEM private key. */
export function buildOpenSshEd25519Key(seed32, comment = 'legion-e2e') {
  if (!Buffer.isBuffer(seed32) || seed32.length !== 32) {
    throw new Error('Ed25519 seed must be a 32-byte Buffer');
  }
  const pkcs8Prefix = Buffer.from('302e020100300506032b657004220420', 'hex');
  const privKey = crypto.createPrivateKey({
    key: Buffer.concat([pkcs8Prefix, seed32]),
    format: 'der',
    type: 'pkcs8',
  });
  const spki = crypto.createPublicKey(privKey).export({ format: 'der', type: 'spki' });
  const pub32 = spki.subarray(-32);

  const sshStr = (buf) => {
    const data = Buffer.isBuffer(buf) ? buf : Buffer.from(buf, 'utf8');
    const len = Buffer.alloc(4);
    len.writeUInt32BE(data.length, 0);
    return Buffer.concat([len, data]);
  };
  const u32 = (n) => {
    const b = Buffer.alloc(4);
    b.writeUInt32BE(n, 0);
    return b;
  };

  const pubBlob = Buffer.concat([sshStr('ssh-ed25519'), sshStr(pub32)]);
  const check = Buffer.from([0x11, 0x22, 0x33, 0x44]);
  const privParts = [
    check,
    check,
    sshStr('ssh-ed25519'),
    sshStr(pub32),
    sshStr(Buffer.concat([seed32, pub32])),
    sshStr(comment),
  ];
  let priv = Buffer.concat(privParts);
  const padBytes = [];
  for (let p = 1; (priv.length + padBytes.length) % 8 !== 0; p += 1) padBytes.push(p);
  if (padBytes.length > 0) priv = Buffer.concat([priv, Buffer.from(padBytes)]);

  const blob = Buffer.concat([
    Buffer.from('openssh-key-v1\0', 'ascii'),
    sshStr('none'),
    sshStr('none'),
    sshStr(Buffer.alloc(0)),
    u32(1),
    sshStr(pubBlob),
    sshStr(priv),
  ]);
  const lines = blob.toString('base64').match(/.{1,70}/g) ?? [];
  return `-----BEGIN OPENSSH PRIVATE KEY-----\n${lines.join('\n')}\n-----END OPENSSH PRIVATE KEY-----\n`;
}

// Imported by its tests, the script does nothing but define; run, it parses its arguments and
// goes. Compared through realpath, as scripts/check-syntax.mjs does.
const real = (file) => { try { return fs.realpathSync(file); } catch { return path.resolve(file); } };
const isMain = process.argv[1] !== undefined && real(process.argv[1]) === real(fileURLToPath(import.meta.url));
const opts = isMain ? parseArgs(process.argv.slice(2)) : { work: '.', farHome: '.', farPort: 22, only: [], skip: [], realPower: false };
if (isMain && realPowerRefusal(opts, process.env)) usage(realPowerRefusal(opts, process.env));
const run = crypto.randomBytes(4).toString('hex');
const farRoot = `~/legion-e2e-${run}`;
const artifacts = path.join(opts.work, 'artifacts');
const nearHome = path.join(opts.work, 'near');
const data = path.join(opts.work, 'data');
const transcript = [];
let near = null;

class Failure extends Error {}

function check(condition, message, detail) {
  if (!condition) {
    const raw = detail === undefined ? message : `${message}\n${typeof detail === 'string' ? detail : JSON.stringify(detail, null, 2)}`;
    throw new Failure(redactSecrets(raw));
  }
}

function clip(text, limit = 4000) {
  const value = String(text ?? '');
  return value.length > limit ? `${value.slice(0, limit)}... (${value.length - limit} more characters)` : value;
}

function record(entry) {
  transcript.push({
    ...entry,
    args: Array.isArray(entry.args) ? entry.args.map(arg => redactSecrets(String(arg))) : entry.args,
    stdin: redactSecrets(entry.stdin),
    stdout: redactSecrets(entry.stdout),
    stderr: redactSecrets(entry.stderr),
  });
}

/** The environment every near-node process gets: its own LEGION_HOME and nothing else of ours. */
function nearEnv(extra = {}) {
  const env = { ...process.env, ...extra };
  for (const name of Object.keys(env)) {
    if (name.startsWith('LEGION_') && !(name in extra)) delete env[name];
  }
  env.LEGION_HOME = nearHome;
  return env;
}

/** Runs a program to completion and returns its exit code and output, recording the call. */
function exec(program, args, { input, env, timeout = 180_000 } = {}) {
  const started = Date.now();
  const result = spawnSync(program, args, {
    input: input ?? '',
    env: env ?? process.env,
    encoding: 'utf8',
    maxBuffer: 256 * 1024 * 1024,
    timeout,
    windowsHide: true,
  });
  const entry = {
    program,
    args,
    stdin: input ? clip(input, 2000) : undefined,
    status: result.status,
    signal: result.signal,
    error: result.error ? String(result.error) : undefined,
    ms: Date.now() - started,
    stdout: clip(result.stdout),
    stderr: clip(result.stderr),
  };
  record(entry);
  if (result.error) {
    throw new Failure(`${path.basename(program)} ${args.join(' ')} could not run: ${result.error.message}`);
  }
  return { status: result.status, stdout: result.stdout, stderr: result.stderr, entry };
}

/**
 * Calls a tool through the near node's command line. Arguments travel as JSON on stdin, so no
 * value is ever on a command line. Returns `{ ok, value }` or `{ ok: false, error }`.
 */
function call(tool, args = {}, { on, as, timeout } = {}) {
  const argv = [tool, '--args', '-', '--json'];
  if (on) argv.push('--on', on);
  if (as) argv.push('--as', as);
  return parseOutcome(exec(near, argv, { input: JSON.stringify(args), env: nearEnv(), timeout }), tool);
}

function parseOutcome(result, what) {
  const lines = result.stdout.split('\n').filter(line => line.trim() !== '');
  let value;
  try {
    value = JSON.parse(lines.at(-1));
  } catch {
    throw new Failure(redactSecrets(`${what} exited ${result.status} without a JSON answer on stdout.\nstdout: ${clip(result.stdout)}\nstderr: ${clip(result.stderr)}`));
  }
  if (result.status === 0) return { ok: true, value, stderr: result.stderr };
  if (result.status === 1) return { ok: false, error: value, stderr: result.stderr };
  throw new Failure(redactSecrets(`${what} exited ${result.status}.\nstdout: ${clip(result.stdout)}\nstderr: ${clip(result.stderr)}`));
}

function ok(tool, args, options) {
  const outcome = call(tool, args, options);
  check(outcome.ok, `${tool}${options?.on ? ` --on ${options.on}` : ''}${options?.as ? ` --as ${options.as}` : ''} failed`, outcome.error);
  return outcome.value;
}

function refused(tool, args, options, code = 'denied') {
  const outcome = call(tool, args, options);
  check(!outcome.ok, `${tool}${options?.on ? ` --on ${options.on}` : ''}${options?.as ? ` --as ${options.as}` : ''} succeeded but must be refused`, outcome.value);
  check(outcome.error.code === code, `${tool} was refused with ${outcome.error.code}, expected ${code}`, outcome.error);
  return outcome.error;
}

/** `legion cp` with flags, as a person would type it. */
function cp(from, to, flags = []) {
  const outcome = parseOutcome(exec(near, ['cp', from, to, ...flags, '--json'], { env: nearEnv(), timeout: 600_000 }), 'legion cp');
  check(outcome.ok, `legion cp ${from} ${to} ${flags.join(' ')} failed`, outcome.error);
  return outcome.value;
}

function sha256(file) {
  return crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
}

/** Every entry under `root`: relative path (with /), kind, and for files size and SHA-256. */
function tree(root) {
  const entries = [];
  const walk = (dir, prefix) => {
    for (const name of fs.readdirSync(dir).sort()) {
      const full = path.join(dir, name);
      const rel = prefix ? `${prefix}/${name}` : name;
      const stat = fs.lstatSync(full);
      if (stat.isDirectory()) {
        entries.push({ path: rel, kind: 'dir' });
        walk(full, rel);
      } else {
        entries.push({ path: rel, kind: 'file', size: stat.size, sha256: sha256(full) });
      }
    }
  };
  walk(root, '');
  return entries;
}

function sameVersion(a, b) {
  return a.trim() === b.trim();
}

function sleep(ms) {
  return new Promise(resolve => setTimeout(resolve, ms));
}

/** A timer to race against, which `clear` stops so it cannot keep the process alive. */
function timer(ms) {
  let handle;
  const promise = new Promise(resolve => { handle = setTimeout(resolve, ms); });
  return { promise, clear: () => clearTimeout(handle) };
}

/** Runs a PowerShell script without any quoting through a command line. */
function powershell(script, env) {
  const encoded = Buffer.from(script, 'utf16le').toString('base64');
  const result = exec('powershell.exe', ['-NoProfile', '-NonInteractive', '-EncodedCommand', encoded], { env });
  check(result.status === 0, 'PowerShell failed', result.stderr || result.stdout);
  return result.stdout;
}

/** The current user's PATH as the registry keeps it, unexpanded, or null when there is none. */
function userPath() {
  const out = powershell("$k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment'); $v = $k.GetValue('Path', $null, 'DoNotExpandEnvironmentNames'); if ($null -eq $v) { 'none' } else { $k.GetValueKind('Path').ToString() + ' ' + [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes([string]$v)) }").trim();
  if (out === 'none') return null;
  const [kind, encoded] = out.split(' ');
  return { kind, value: Buffer.from(encoded ?? '', 'base64').toString('utf8') };
}

function restoreUserPath(saved) {
  const script = saved === null
    ? "$k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true); $k.DeleteValue('Path', $false)"
    : "$k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true); $k.SetValue('Path', $env:E2E_PATH_VALUE, [Enum]::Parse([Microsoft.Win32.RegistryValueKind], $env:E2E_PATH_KIND))";
  powershell(script, { ...process.env, E2E_PATH_VALUE: saved?.value ?? '', E2E_PATH_KIND: saved?.kind ?? '' });
}

/** A command for `exec.run cmd` / extension `cmd` that writes an environment variable verbatim. */
function printEnvCommand(name) {
  return windows ? `[Console]::Out.Write($env:${name})` : `printf '%s' "$${name}"`;
}

/** A command for `exec.run cmd` that copies its standard input to its standard output. */
function catCommand() {
  return windows ? '[Console]::Out.Write([Console]::In.ReadToEnd())' : 'cat';
}

// Node prints its own argv as JSON; the far side runs the same node binary this script runs
// under, since both nodes are on this machine.
const NODE = process.execPath;
const ECHO_ARGS = 'process.stdout.write(JSON.stringify(process.argv.slice(1)))';

// A step runs unless a step it needs failed. Installing, initialising and reaching far (a and b)
// are needed by everything, so a failure there ends the run; past them, every failure is
// reported and the steps that do not depend on it still run, so one run shows every defect.
const steps = [];
function step(name, body, needs = []) {
  steps.push({ name, body, needs, fatal: /^[ab]/.test(name) });
}

// --- a. install, init, doctor -------------------------------------------------------------------

step('a1 install the built binary with the platform install script', () => {
  const expected = exec(opts.bin, ['--version']).stdout.trim();
  check(/^legion \d+\.\d+\.\d+/.test(expected), `${opts.bin} --version printed something unexpected`, expected);
  if (windows) {
    const local = path.join(opts.work, 'install-local');
    fs.mkdirSync(local, { recursive: true });
    const before = userPath();
    const installDir = path.join(local, 'legion');
    // The far node is this same account, and sshd builds its sessions' environment from the
    // account's registry: left in place, the installer's PATH entry would make the far side find
    // the near node's binary. It is put back whatever happens here; the check below sees the
    // installer do its part first.
    try {
      const script = path.join(repository, 'install', 'legion.ps1');
      const result = exec('powershell.exe', ['-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', script, '-From', opts.bin], { env: { ...process.env, LOCALAPPDATA: local } });
      check(result.status === 0, 'install/legion.ps1 -From failed', result.stderr || result.stdout);
      const after = userPath();
      check(after && after.value.split(';').some(entry => entry.toLowerCase() === installDir.toLowerCase()), `install/legion.ps1 did not add ${installDir} to the user's PATH`, after);
    } finally {
      restoreUserPath(before);
    }
    near = path.join(installDir, 'legion.exe');
  } else {
    const home = path.join(opts.work, 'install-home');
    fs.mkdirSync(home, { recursive: true });
    const result = exec('sh', [path.join(repository, 'install', 'legion.sh'), '--from', opts.bin], { env: { ...process.env, HOME: home } });
    check(result.status === 0, 'install/legion.sh --from failed', result.stderr || result.stdout);
    near = path.join(home, '.local', 'bin', 'legion');
  }
  check(fs.existsSync(near), `the installer did not put legion at ${near}`);
  const installed = exec(near, ['--version']).stdout.trim();
  check(sameVersion(installed, expected), `the installed binary says ${installed}, the built one ${expected}`);
  return installed;
});

step('a2 legion init names the near node and writes its files under its own LEGION_HOME', () => {
  const outcome = parseOutcome(exec(near, ['init', '--name', 'near', '--json'], { env: nearEnv() }), 'legion init');
  check(outcome.ok, 'legion init failed', outcome.error);
  check(outcome.value.node === 'near', 'legion init did not name the node near', outcome.value);
  for (const file of ['node.toml', 'policy.toml']) {
    check(fs.existsSync(path.join(nearHome, 'config', file)), `legion init did not create ${file} under ${nearHome}`, outcome.value);
  }
});

step('a3 meta.doctor finds nothing wrong on a fresh node', () => {
  const doctor = ok('meta.doctor', {});
  fs.writeFileSync(path.join(artifacts, 'doctor-near-fresh.json'), JSON.stringify(doctor, null, 2));
  const failing = doctor.checks.filter(c => !c.ok);
  check(doctor.ok === true && failing.length === 0, 'meta.doctor reported problems', failing);
  return doctor.checks.filter(c => c.warning).map(c => `warning: ${c.name}`).join(', ') || 'no warnings';
});

// --- b. fleet.install and ping -------------------------------------------------------------------

step('b1 fleet.add the far machine by its ssh alias', () => {
  const added = ok('fleet.add', { name: 'far', ssh: opts.far });
  check(added.added === true, 'fleet.add did not add far', added);
});

step('b2 fleet.ping says far is unreachable before legion is installed there', () => {
  const ping = ok('fleet.ping', { machines: ['far'] }, { timeout: 120_000 });
  const far = ping.results.find(r => r.machine === 'far');
  check(far && far.reachable === false, 'far answered before legion was installed on it; something else answers there', ping);
  return far.error?.code;
});

let install;
step('b3 fleet.install from= copies the built binary to far and verifies it there', () => {
  install = ok('fleet.install', { machine: 'far', from: opts.bin }, { timeout: 300_000 });
  check(install.os === expectedOs, `fleet.install detected ${install.os}, this is ${expectedOs}`, install);
  check(install.dry_run !== true, 'fleet.install reported a dry run', install);
  const version = exec(opts.bin, ['--version']).stdout.trim().split(' ')[1];
  check(install.installed_version === version, `fleet.install installed ${install.installed_version}, expected ${version}`, install);
  const same = windows ? install.path.toLowerCase() === opts.farBin.toLowerCase() : install.path === opts.farBin;
  check(same, `fleet.install put legion at ${install.path}; the gate key expects ${opts.farBin}`, install);
  return `${install.os} ${install.arch} ${install.target} at ${install.path}`;
});

step('b4 fleet.ping reaches far over ssh', () => {
  const ping = ok('fleet.ping', {});
  const far = ping.results.find(r => r.machine === 'far');
  check(far && far.reachable === true, 'far is not reachable after fleet.install', ping);
  check(far.os === expectedOs, `far reports os ${far.os}`, far);
  return `${far.latency_ms} ms`;
});

step('b5 init --on far names the far node, in the LEGION_HOME sshd gives it', () => {
  const outcome = parseOutcome(exec(near, ['init', '--name', 'far', '--on', 'far', '--json'], { env: nearEnv() }), 'legion init --on far');
  check(outcome.ok, 'legion init --on far failed', outcome.error);
  check(outcome.value.node === 'far', 'init --on far did not name the node far', outcome.value);
  const nodeToml = path.join(opts.farHome, 'config', 'node.toml');
  check(fs.existsSync(nodeToml), `the far node did not write ${nodeToml}: its sessions did not get LEGION_HOME=${opts.farHome}`, outcome.value);
  check(fs.readFileSync(path.join(nearHome, 'config', 'node.toml'), 'utf8').includes('near'), 'the near node.toml changed');
});

function assertActiveDecodeSandbox(doctor, where) {
  const sandbox = doctor.checks.find(c => c.name === 'decode worker sandbox');
  check(
    sandbox && sandbox.ok === true && !sandbox.warning && /sandbox active\b/i.test(sandbox.detail ?? ''),
    `meta.doctor on ${where} did not report an active decode worker sandbox`,
    sandbox ?? doctor.checks,
  );
  return sandbox.detail;
}

step('b6 meta.doctor on near now pings far too', () => {
  const doctor = ok('meta.doctor', {});
  fs.writeFileSync(path.join(artifacts, 'doctor-near.json'), JSON.stringify(doctor, null, 2));
  const failing = doctor.checks.filter(c => !c.ok);
  check(doctor.ok === true && failing.length === 0, 'meta.doctor reported problems', failing);
  check(doctor.checks.some(c => /far/.test(`${c.name} ${c.detail}`)), 'meta.doctor did not check far', doctor.checks);
  assertActiveDecodeSandbox(doctor, 'near');
  const farDoctor = ok('meta.doctor', {}, { on: 'far' });
  fs.writeFileSync(path.join(artifacts, 'doctor-far.json'), JSON.stringify(farDoctor, null, 2));
  check(farDoctor.node === 'far', 'meta.doctor --on far did not run on far', farDoctor);
  const farFailing = farDoctor.checks.filter(c => !c.ok);
  check(farFailing.length === 0, 'meta.doctor --on far reported problems', farFailing);
  return assertActiveDecodeSandbox(farDoctor, 'far');
});

step('b7 fs.thumb --on far decodes a real PNG through the sandboxed worker over sshd', () => {
  const requestedSize = 128;
  const localPng = path.join(data, 'sandbox-probe.png');
  fs.writeFileSync(localPng, buildTestPng(64, 48));
  const remotePng = `${farRoot}/sandbox/sandbox-probe.png`;
  const sent = cp(localPng, `far:${remotePng}`);
  check(sent.files_sent === 1, 'legion cp did not copy probe PNG to far', sent);
  const thumb = ok('fs.thumb', { paths: [remotePng], size: requestedSize }, { on: 'far' });
  let verified;
  try {
    verified = validateThumbReply(thumb, requestedSize);
  } catch (err) {
    throw new Failure(redactSecrets(`${err.message}\n${JSON.stringify(thumb, null, 2)}`));
  }
  return `${verified.mime} ${verified.width}x${verified.height} (${verified.byteLength} bytes)`;
});

// --- l. power for real, called off ---------------------------------------------------------------
//
// Schedule a real restart and a real shutdown of this runner and call each off with power.cancel.
// On Windows this is the operating system's own `shutdown /r /t <n>` accepted and its own
// `shutdown /a` calling it off. On Linux and macOS the delayed runner really started, detached, and
// really stopped.
//
// These steps come early because of l4, the last of all: it waits past the time they were due to
// see the machine still up on the same boot, except on a pull request that leaves the power code
// alone (waitsOutPower), and every step in between is part of that wait.
//
// If calling off ever fails, the runner restarts or powers off under this job: the job then ends
// red with GitHub saying it lost communication with the runner, or that the runner received a
// shutdown signal, and no verdict from this script. That is what a broken power.cancel looks
// like here. To make it unlikely, calls during a short countdown are bounded and every way out of these
// steps first calls the operating system's own abort (abortPowerOutright) whatever Legion said.

/** Calls the operating system's own abort for what the far node may have scheduled. */
function abortPowerOutright() {
  if (!opts.realPower) return;
  const [program, args] = emergencyAbort(windows, opts.farHome);
  const result = spawnSync(program, args, { encoding: 'utf8', windowsHide: true });
  record({ program, args, status: result.status, stdout: clip(result.stdout), stderr: clip(result.stderr), note: 'emergency abort' });
}

// Interrupted or told to stop (a cancelled job, a timeout), the script calls the operating
// system's own abort before it goes, as every other way out of the power steps does.
for (const signal of isMain ? ['SIGINT', 'SIGTERM', 'SIGHUP'] : []) {
  process.on(signal, () => {
    abortPowerOutright();
    console.error(`legion e2e: stopped by ${signal}; anything the far node had scheduled was aborted.`);
    process.exit(signal === 'SIGINT' ? 130 : 143);
  });
}

/**
 * Runs `body` with a far node that counts as not busy and, on Unix, acts through sudo when asked.
 * Nothing is left scheduled after it, and the far node is as the other steps expect it again.
 */
async function withFarPower(sudo, body) {
  const nodeToml = lines => ok('fs.write', { path: path.join(opts.farHome, 'config', 'node.toml'), content: `${lines.join('\n')}\n` }, { on: 'far' });
  nodeToml(['name = "far"', 'busy = "none"', ...(sudo ? ['', '[power]', 'sudo = true'] : [])]);
  try {
    return await body();
  } finally {
    abortPowerOutright();
    nodeToml(['name = "far"']);
  }
}

/** The delay_s maximum power.restart and power.shutdown take, from the binary's own schema. */
function longestDelay() {
  const result = exec(near, ['help', 'power.restart', '--json'], { env: nearEnv() });
  return JSON.parse(result.stdout).input_schema.properties.delay_s.maximum;
}

/**
 * The runner processes the far node has, by the directory only its own are started with: tests that
 * run beside this script start others.
 */
function runners(options = { on: 'far' }) {
  const { procs } = ok('sys.procs', { filter: path.join(opts.farHome, 'state', 'power'), limit: 50 }, options);
  return procs.filter(({ cmd }) => cmd.includes('power-delay'));
}

const realPower = { boot: null, lastDue: 0, said: [] };

/** Schedules `action` for real, sees it pending, calls it off and checks that it is gone. */
async function scheduleAndCallOff(action) {
  const tool = `power.${action}`;
  const before = ok('power.status', {}, { on: 'far' });
  check(before.pending === undefined, `something is already pending on far before ${tool}`, before);
  if (!windows) check(runners().length === 0, 'a delayed runner is already running on far');
  const { delay, timeout, maximum } = realPower.timing;
  const scheduling = { on: 'far', timeout };
  const expected = seconds => ({
    linux: ['sudo', '-n', 'systemctl', action === 'restart' ? 'reboot' : 'poweroff'],
    macos: ['sudo', '-n', 'shutdown', action === 'restart' ? '-r' : '-h', 'now'],
    windows: ['shutdown', action === 'restart' ? '/r' : '/s', '/t', String(seconds)],
  })[expectedOs];
  if (delay !== maximum) {
    const plan = ok(tool, { delay_s: maximum, dry_run: true }, { on: 'far' });
    check(plan.dry_run === true && plan.scheduled === false && plan.in_s === maximum,
      `${tool} did not plan the maximum delay of ${maximum} s`, plan);
    check(isDeepStrictEqual(plan.commands.at(-1), expected(maximum)), `${tool} planned the wrong command`, plan);
  }
  const done = ok(tool, { delay_s: delay }, scheduling);
  check(done.scheduled === true && done.in_s === delay, `${tool} was not scheduled ${delay} s out`, done);
  const argv = done.commands.at(-1);
  check(isDeepStrictEqual(argv, expected(delay)), `${tool} scheduled ${JSON.stringify(argv)}, expected ${JSON.stringify(expected(delay))}`, done);
  realPower.lastDue = Math.max(realPower.lastDue, Date.now() + delay * 1000);

  const pending = ok('power.status', {}, scheduling);
  check(pending.pending?.action === action && isDeepStrictEqual(pending.pending?.argv, argv), `power.status does not show the ${action} pending with its command`, pending);
  if (!windows) {
    const started = runners(scheduling);
    check(started.length >= 1, `no delayed runner is running on far for the ${action}`, started);
  }

  const cancelled = ok('power.cancel', {}, scheduling);
  check(cancelled.cancelled === true && cancelled.action === action && cancelled.id === pending.pending.id, `power.cancel did not call the ${action} off`, cancelled);
  realPower.said.push(`${action}: ${cancelled.detail}`);

  const after = ok('power.status', {}, scheduling);
  check(after.pending === undefined, `power.status still shows something pending after power.cancel`, after);
  check(after.last?.id === pending.pending.id && after.last?.fate === 'cancelled' && after.last?.cancelled_by === 'owner', `power.status does not show the ${action} as the last action, cancelled by owner`, after);
  if (windows) {
    // Windows' own word that nothing is left to abort.
    const again = ok('exec.run', { argv: ['shutdown', '/a'] }, scheduling);
    const said = `${again.stdout}${again.stderr}`.trim();
    check(again.exit_code === 1116, `a second shutdown /a did not find nothing to abort: exit ${again.exit_code}`, again);
    realPower.said.push(`second shutdown /a: exit ${again.exit_code}: ${said}`);
  } else {
    const left = runners(scheduling);
    check(left.length === 0, `the delayed runner for the ${action} is still running after power.cancel`, left);
  }
  const twice = ok('power.cancel', {}, { on: 'far' });
  check(twice.cancelled === false, 'a second power.cancel claims to have called something off', twice);
  return cancelled.detail;
}

step('l1 without [power] sudo, a restart this account may not do is refused rather than scheduled', async () => {
  if (!opts.realPower) return 'not run: needs --real-power';
  realPower.timing = realPowerTiming(longestDelay(), process.env);
  const { delay, timeout } = realPower.timing;
  const scheduling = { on: 'far', timeout };
  realPower.boot = ok('power.status', {}, { on: 'far' }).boot_id;
  return withFarPower(false, () => {
    const outcome = call('power.restart', { delay_s: delay }, scheduling);
    if (outcome.ok) {
      // This account may restart the machine without sudo (Windows' administrator, or a logind
      // that says yes): then it is a real restart to call off at once.
      check(outcome.value.scheduled === true, 'power.restart neither refused nor scheduled', outcome.value);
      realPower.lastDue = Math.max(realPower.lastDue, Date.now() + delay * 1000);
      const cancelled = ok('power.cancel', {}, scheduling);
      check(cancelled.cancelled === true, 'power.cancel did not call off the restart scheduled without sudo', cancelled);
      check(expectedOs !== 'macos', 'macOS scheduled shutdown -r without root or sudo', outcome.value);
      return `allowed without sudo, and called off: ${cancelled.detail}`;
    }
    const error = outcome.error;
    check(error.code === 'denied' && /sudo/.test(error.hint ?? ''), 'the refusal is not a denied with a hint about sudo', error);
    check(ok('power.status', {}, { on: 'far' }).pending === undefined, 'a refused restart left something pending');
    return `${error.message} (hint: ${error.hint})`;
  });
});

step('l2 a real restart is pending with its real command and power.cancel calls it off', async () => {
  if (!opts.realPower) return 'not run: needs --real-power';
  return withFarPower(!windows, () => scheduleAndCallOff('restart'));
}, ['l1']);

step('l3 the same for a real shutdown', async () => {
  if (!opts.realPower) return 'not run: needs --real-power';
  return withFarPower(!windows, () => scheduleAndCallOff('shutdown'));
}, ['l2']);

// --- c. routed calls -----------------------------------------------------------------------------

step('c1 meta.version --on far answers as far', () => {
  const version = ok('meta.version', {}, { on: 'far' });
  check(version.node === 'far' && version.os === expectedOs, 'meta.version --on far answered wrongly', version);
});

step('c2 sys.info --on far', () => {
  const info = ok('sys.info', {}, { on: 'far' });
  check(info.os && typeof info.hostname === 'string' && info.hostname.length > 0, 'sys.info --on far has no host name', info);
  return `${info.hostname}, ${info.os.name ?? JSON.stringify(info.os)}`;
});

step('c3 exec.run argv --on far passes every argument through byte for byte', () => {
  const result = ok('exec.run', { argv: [NODE, '-e', ECHO_ARGS, ...TRICKY] }, { on: 'far' });
  check(result.exit_code === 0, 'the echo program failed on far', result);
  check(result.stdout === JSON.stringify(TRICKY), 'the arguments came back changed', { sent: TRICKY, received: result.stdout });
});

step('c4 exec.run cmd --on far keeps an environment value byte for byte', () => {
  const echoed = ok('exec.run', { cmd: printEnvCommand('E2E_VALUE'), env: { E2E_VALUE: TRICKY_TEXT } }, { on: 'far' });
  check(echoed.exit_code === 0, 'the shell command failed on far', echoed);
  check(echoed.stdout === TRICKY_TEXT, 'the environment value came back changed', { sent: TRICKY_TEXT, received: echoed.stdout });
});

step('c5 exec.run cmd --on far keeps stdin byte for byte', () => {
  const input = `${TRICKY_TEXT}\nsecond line\n`;
  const copied = ok('exec.run', { cmd: catCommand(), stdin: input }, { on: 'far' });
  check(copied.exit_code === 0, 'the stdin copy failed on far', copied);
  check(copied.stdout === input, 'stdin came back changed', { sent: input, received: copied.stdout });
});

step('c6 --on all fans out to near and far', () => {
  const outcome = parseOutcome(exec(near, ['meta.version', '--on', 'all', '--json'], { env: nearEnv() }), 'meta.version --on all');
  check(outcome.ok, 'meta.version --on all failed', outcome.error);
  const results = outcome.value.results;
  check(results?.near?.ok?.node === 'near' && results?.far?.ok?.node === 'far', 'fan-out did not answer from both nodes', outcome.value);
});

// --- d. files ------------------------------------------------------------------------------------

const textDir = `${farRoot}/files/dir with space/ünïcødé ✓`;
const textFile = `${textDir}/naïve & “quoted” $name %x%.txt`;
const textContent = 'line one\nzweite Zeile: Grüße ✓ 日本語\nthird line\n';

step('d1 fs.write --on far to a name with spaces and non-ASCII characters', () => {
  const written = ok('fs.write', { path: textFile, content: textContent, parents: true }, { on: 'far' });
  check(written.size === Buffer.byteLength(textContent), 'fs.write reported the wrong size', written);
});

step('d2 fs.read --on far returns the same bytes', () => {
  const read = ok('fs.read', { path: textFile }, { on: 'far' });
  check(read.content === textContent, 'fs.read returned different content', { sent: textContent, received: read.content });
}, ['d1']);

step('d3 fs.edit --on far changes one string and keeps the line endings', () => {
  ok('fs.edit', { path: textFile, old: 'zweite Zeile', new: 'second line' }, { on: 'far' });
  const read = ok('fs.read', { path: textFile }, { on: 'far' });
  const expected = textContent.replace('zweite Zeile', 'second line');
  check(read.content === expected, 'fs.edit did not leave the expected content', { expected, received: read.content });
  const listed = ok('fs.list', { path: textDir }, { on: 'far' });
  check(listed.entries.some(e => e.name === 'naïve & “quoted” $name %x%.txt'), 'fs.list does not show the file under its name', listed);
}, ['d1']);

const bigLocal = path.join(data, 'big.bin');
const bigBack = path.join(data, 'big-back.bin');
step('d4 legion cp a 20 MB file to far and back, with the same SHA-256', () => {
  fs.writeFileSync(bigLocal, crypto.randomBytes(20 * 1024 * 1024));
  const there = cp(bigLocal, `far:${farRoot}/big/big.bin`);
  check(there.files_sent === 1 && there.bytes_sent === 20 * 1024 * 1024, 'legion cp to far did not send the whole file once', there);
  const back = cp(`far:${farRoot}/big/big.bin`, bigBack);
  check(back.files_sent === 1, 'legion cp from far did not send the file', back);
  check(sha256(bigBack) === sha256(bigLocal), 'the file that came back differs from the one sent');
  return `${there.duration_ms} ms there, ${back.duration_ms} ms back`;
});

const treeLocal = path.join(data, 'tree');
const treeBack = path.join(data, 'tree-back');
const fixedTime = new Date('2026-01-02T03:04:05Z');
step('d5 legion cp a tree with nested and empty directories, then back', () => {
  const files = {
    'top.txt': 'top\n',
    'a/b/c/deep.txt': 'deep\n',
    'a/b/sibling.txt': 'sibling\n',
    'ü dir/ñ file with space.txt': 'non-ASCII names\n',
    'zero.bin': '',
    'same-size.txt': 'AAAA\n',
  };
  for (const [rel, content] of Object.entries(files)) {
    const file = path.join(treeLocal, ...rel.split('/'));
    fs.mkdirSync(path.dirname(file), { recursive: true });
    fs.writeFileSync(file, content);
    fs.utimesSync(file, fixedTime, fixedTime);
  }
  fs.mkdirSync(path.join(treeLocal, 'empty'), { recursive: true });
  fs.mkdirSync(path.join(treeLocal, 'a', 'empty too'), { recursive: true });
  const there = cp(treeLocal, `far:${farRoot}/tree`);
  check(there.files_sent === Object.keys(files).length, `legion cp sent ${there.files_sent} files, expected ${Object.keys(files).length}`, there);
  const back = cp(`far:${farRoot}/tree`, treeBack);
  check(isDeepStrictEqual(tree(treeBack), tree(treeLocal)), 'the tree that came back differs', { sent: tree(treeLocal), received: tree(treeBack) });
});

step('d6 a second legion cp of the same tree sends nothing', () => {
  const again = cp(treeLocal, `far:${farRoot}/tree`);
  check(again.files_sent === 0 && again.bytes_sent === 0, 'the second run sent files again', again);
}, ['d5']);

step('d7 legion cp --delete removes what the source no longer has', () => {
  fs.rmSync(path.join(treeLocal, 'a', 'b', 'c'), { recursive: true });
  fs.rmSync(path.join(treeLocal, 'empty'), { recursive: true });
  const synced = cp(treeLocal, `far:${farRoot}/tree`, ['--delete']);
  check(synced.deleted >= 2, 'legion cp --delete did not delete the removed file and directories', synced);
  const gone = call('fs.stat', { path: `${farRoot}/tree/a/b/c/deep.txt` }, { on: 'far' });
  check(!gone.ok && gone.error.code === 'not_found', 'a deleted file is still on far', gone);
  const goneDir = call('fs.stat', { path: `${farRoot}/tree/empty` }, { on: 'far' });
  check(!goneDir.ok && goneDir.error.code === 'not_found', 'a deleted directory is still on far', goneDir);
  check(ok('fs.stat', { path: `${farRoot}/tree/a/empty too` }, { on: 'far' }).kind === 'dir', 'an empty directory that is still in the source was deleted');
}, ['d5']);

step('d8 legion cp --checksum sends a file whose size and time did not change', () => {
  const file = path.join(treeLocal, 'same-size.txt');
  fs.writeFileSync(file, 'BBBB\n');
  fs.utimesSync(file, fixedTime, fixedTime);
  const quick = cp(treeLocal, `far:${farRoot}/tree`);
  check(quick.files_sent === 0, 'without --checksum a file with the same size and time was sent', quick);
  const thorough = cp(treeLocal, `far:${farRoot}/tree`, ['--checksum']);
  check(thorough.files_sent === 1, 'legion cp --checksum did not send the changed file', thorough);
  const read = ok('fs.read', { path: `${farRoot}/tree/same-size.txt` }, { on: 'far' });
  check(read.content === 'BBBB\n', 'far does not have the new content', read);
}, ['d5']);

step('d9 favourites follow fs.move and external renames across near and far', async () => {
  // 1. Star a file on near, rename it with fs.move on near, and verify far receives the new path
  //    through the push that fs.move triggers itself (no explicit fleet.sync).
  const nearPlan = path.join(data, 'fav-plan.md');
  const nearRoadmap = path.join(data, 'fav-roadmap.md');
  fs.writeFileSync(nearPlan, '# Plan\n');
  ok('fav.add', { path: nearPlan, label: 'Plan', pinned: true });
  const mv = ok('fs.move', { from: nearPlan, to: nearRoadmap });
  check(mv.favorites_moved === 1, 'fs.move on near did not rewrite the starred file', mv);
  const farList1 = ok('fav.list', { machine: 'near' }, { on: 'far' });
  const movedEntry = (farList1.entries || []).find((e) => e.path === nearRoadmap);
  check(
    Boolean(movedEntry) && movedEntry.pinned === true && movedEntry.label === 'Plan',
    'far did not receive the rewritten favourite path from fs.move push alone',
    farList1,
  );
  check(
    !(farList1.entries || []).some((e) => e.path === nearPlan),
    'old favourite path lingered on far after fs.move push',
    farList1,
  );

  // 2. Star a file on far from near, rename it outside Legion on far, and verify both nodes converge.
  const farRealDir = path.join(os.homedir(), `legion-e2e-${run}`);
  const extAReal = path.join(farRealDir, 'fav-ext-a.md');
  const extBReal = path.join(farRealDir, 'fav-ext-b.md');
  const extAStr = `${farRoot}/fav-ext-a.md`;
  const extBStr = `${farRoot}/fav-ext-b.md`;
  ok('fs.write', { path: extAStr, content: 'external rename\n' }, { on: 'far' });
  ok('fav.add', { machine: 'far', path: extAStr, pinned: false });
  ok('fleet.sync', { direction: 'push', documents: ['favorites.toml'] });
  // Ensure far records the file's identity in its sidecar before the external rename.
  ok('fav.list', { machine: 'far' }, { on: 'far' });
  fs.renameSync(extAReal, extBReal);
  let followedOnFar = false;
  for (let i = 0; i < 25; i += 1) {
    const farList = ok('fav.list', { machine: 'far' }, { on: 'far' });
    if ((farList.entries || []).some((e) => e.path === extBStr)) {
      followedOnFar = true;
      break;
    }
    await sleep(250);
  }
  check(followedOnFar, 'far did not follow the external rename by identity');
  ok('fleet.sync', { direction: 'pull', from: 'far', documents: ['favorites.toml'] });
  const nearList2 = ok('fav.list', { machine: 'far' });
  check(
    (nearList2.entries || []).some((e) => e.path === extBStr),
    'near did not converge to the followed favourite path after pull from far',
    nearList2,
  );
  check(
    !(nearList2.entries || []).some((e) => e.path === extAStr),
    'old externally renamed favourite path lingered on near',
    nearList2,
  );
}, ['d1']);

// --- e. jobs -------------------------------------------------------------------------------------

let printJob;
// The job prints its second line only once this file exists, so how long a slow runner takes
// between steps cannot decide what the job has printed when it is looked at. It gives up after
// two minutes, so a run that never creates the file leaves nothing behind.
const jobGate = path.join(data, 'job-gate');
step('e1 job.start --on far a command that prints, waits for a file and prints again', () => {
  const script = "const fs = require('node:fs'); console.log('first'); const started = Date.now(); const tick = setInterval(() => { if (fs.existsSync(process.argv[1])) { clearInterval(tick); console.log('second'); } else if (Date.now() - started > 120000) { process.exit(3); } }, 100)";
  printJob = ok('job.start', { argv: [NODE, '-e', script, jobGate], name: 'e2e-print' }, { on: 'far' });
  check(printJob.id && ['starting', 'running'].includes(printJob.state), 'job.start did not start the job', printJob);
  return printJob.id;
});

step('e2 from new sessions, job.status and job.logs see it running with its first line', async () => {
  const status = ok('job.status', { id: printJob.id }, { on: 'far' });
  check(['starting', 'running'].includes(status.state), `the job is ${status.state} right after it started`, status);
  let logs;
  for (let i = 0; i < 60; i += 1) {
    logs = ok('job.logs', { id: printJob.id }, { on: 'far' });
    if (logs.content.includes('first')) break;
    await sleep(250);
  }
  check(logs.content.includes('first') && !logs.content.includes('second'), 'job.logs did not show only the first line while the job ran', logs);
}, ['e1']);

step('e3 job.wait --on far sees it finish with both lines once the file is there', () => {
  fs.writeFileSync(jobGate, 'go\n');
  const waited = ok('job.wait', { id: printJob.id, timeout_s: 60 }, { on: 'far', timeout: 120_000 });
  check(waited.state === 'succeeded' && waited.exit_code === 0 && waited.timed_out === false, 'the job did not succeed', waited);
  const logs = ok('job.logs', { id: printJob.id }, { on: 'far' });
  check(/first\r?\nsecond\r?\n$/.test(logs.content), 'job.logs does not have both lines in order', logs);
}, ['e1']);

step('e4 job.cancel --on far leaves no process of the job behind', async () => {
  const marker = `legion-e2e-cancel-${run}`;
  const job = ok('job.start', { argv: [NODE, '-e', 'setTimeout(() => {}, 600000)', marker], name: 'e2e-cancel' }, { on: 'far' });
  let procs;
  for (let i = 0; i < 40; i += 1) {
    procs = ok('sys.procs', { filter: marker, limit: 50 }, { on: 'far' });
    if (procs.procs.length > 0) break;
    await sleep(250);
  }
  check(procs.procs.length > 0, 'sys.procs --on far never showed the job running', procs);
  const cancelled = ok('job.cancel', { id: job.id }, { on: 'far', timeout: 120_000 });
  check(cancelled.state === 'cancelled', 'job.cancel did not report the job cancelled', cancelled);
  const after = ok('sys.procs', { filter: marker, limit: 50 }, { on: 'far' });
  check(after.procs.length === 0, 'processes of the cancelled job are still running', after.procs);
  const status = ok('job.status', { id: job.id }, { on: 'far' });
  check(status.state === 'cancelled', `job.status says ${status.state} after job.cancel`, status);
});

step('e5 job.start --on far with a shell command string keeps an environment value byte for byte', () => {
  const job = ok('job.start', { cmd: printEnvCommand('E2E_JOB_TEXT'), env: { E2E_JOB_TEXT: TRICKY_TEXT }, name: 'e2e-shell' }, { on: 'far' });
  const waited = ok('job.wait', { id: job.id, timeout_s: 120 }, { on: 'far', timeout: 180_000 });
  check(waited.state === 'succeeded' && waited.exit_code === 0, 'the shell job did not succeed', waited);
  const logs = ok('job.logs', { id: job.id }, { on: 'far' });
  check(logs.content === TRICKY_TEXT, 'the shell job printed something else', { sent: TRICKY_TEXT, received: logs.content });
});

// --- f. permissions across the hop ---------------------------------------------------------------

const policy = `# Written by scripts/legion-e2e.mjs.
default = "owner"

[roles.observer]
allow = ["effect:read"]
deny = ["audit.*"]
paths = ["~/**"]

[roles.editor]
allow = ["effect:read", "effect:write"]
deny = ["audit.*"]
paths = ["${farRoot}/projects/**"]

[principals."e2e:observer"]
role = "observer"

[principals."e2e:editor"]
role = "editor"

[principals."e2e:gate"]
role = "editor"
`;

step('f1 config.write the same policy on both nodes', () => {
  ok('config.write', { document: 'policy.toml', content: policy });
  ok('config.write', { document: 'policy.toml', content: policy }, { on: 'far' });
  ok('fs.write', { path: `${farRoot}/projects/readme.txt`, content: 'readable\n', parents: true }, { on: 'far' });
  const whoami = ok('meta.whoami', {}, { on: 'far', as: 'e2e:editor' });
  check(whoami.principal === 'e2e:editor' && whoami.role === 'editor' && whoami.node === 'far', 'far does not see the editor principal', whoami);
});

step('f2 what each role may do across the hop succeeds', () => {
  const read = ok('fs.read', { path: `${farRoot}/projects/readme.txt` }, { on: 'far', as: 'e2e:observer' });
  check(read.content === 'readable\n', 'observer read the wrong content', read);
  ok('fs.write', { path: `${farRoot}/projects/edited.txt`, content: 'by the editor\n' }, { on: 'far', as: 'e2e:editor' });
}, ['f1']);

step('f3 what each role may not do across the hop is refused', () => {
  const write = refused('fs.write', { path: `${farRoot}/projects/nope.txt`, content: 'x' }, { on: 'far', as: 'e2e:observer' });
  const outside = refused('fs.write', { path: `${farRoot}/outside.txt`, content: 'x' }, { on: 'far', as: 'e2e:editor' });
  check(outside.machine === 'far', 'the write outside paths was not refused by far itself', outside);
  const secret = refused('fs.read', { path: '~/.ssh/config' }, { on: 'far', as: 'e2e:observer' });
  check(secret.machine === 'far' && /secret/i.test(secret.message), 'the secret location was not refused as one by far', secret);
  refused('exec.run', { argv: [NODE, '-e', '0'] }, { on: 'far', as: 'e2e:editor' });
  refused('meta.version', {}, { on: 'far', as: 'e2e:stranger' });
  return `observer write: ${write.machine}; outside paths, secret: far`;
}, ['f1']);

step('f4 both audit logs show the forwarded calls under the right principal', () => {
  const nearAudit = ok('audit.tail', { principal: 'e2e:editor', tool: 'fs.write', limit: 50 });
  const farAudit = ok('audit.tail', { principal: 'e2e:editor', tool: 'fs.write', limit: 50 }, { on: 'far' });
  for (const [where, audit] of [['near', nearAudit], ['far', farAudit]]) {
    const outcomes = audit.entries.map(e => e.outcome);
    check(outcomes.includes('ok') && outcomes.includes('denied'), `${where}'s audit log lacks the editor's allowed and refused writes`, audit.entries);
  }
  check(nearAudit.entries.every(e => e.target === 'far'), "near's audit does not name far as the target", nearAudit.entries);
  check(farAudit.entries.every(e => e.door === 'rpc'), "far's audit does not show the calls arriving over rpc", farAudit.entries);
  const secret = ok('audit.tail', { principal: 'e2e:observer', tool: 'fs.read', outcome: 'denied' }, { on: 'far' });
  check(secret.entries.length > 0, "far's audit log lacks the observer's refused read", secret);
}, ['f2', 'f3']);

// --- g. restricted key ---------------------------------------------------------------------------

step('g1 a key forced to legion gate is pinned to its principal', () => {
  ok('fleet.add', { name: 'fargate', ssh: opts.gate });
  const whoami = ok('meta.whoami', {}, { on: 'fargate' });
  check(whoami.principal === 'e2e:gate' && whoami.role === 'editor', 'the gated session is not pinned to e2e:gate', whoami);
  const claimed = ok('meta.whoami', {}, { on: 'fargate', as: 'owner' });
  check(claimed.principal === 'e2e:gate', 'asking for owner through the gated key was not ignored', claimed);
}, ['f1']);

step('g2 through the gated key, what the role allows works, files included', () => {
  ok('fs.write', { path: `${farRoot}/projects/through-gate.txt`, content: 'gated\n' }, { on: 'fargate' });
  const small = path.join(data, 'gate-small.txt');
  fs.writeFileSync(small, 'sent through the gate ✓\n');
  cp(small, `fargate:${farRoot}/projects/gate-small.txt`);
  const back = path.join(data, 'gate-small-back.txt');
  cp(`fargate:${farRoot}/projects/gate-small.txt`, back);
  check(sha256(back) === sha256(small), 'the file sent through the gate came back changed');
}, ['g1']);

step('g3 through the gated key, everything else is refused', () => {
  refused('fs.write', { path: `${farRoot}/outside-gate.txt`, content: 'x' }, { on: 'fargate' });
  refused('exec.run', { argv: [NODE, '-e', '0'] }, { on: 'fargate' });
  refused('fs.read', { path: '~/.ssh/config' }, { on: 'fargate' });
  const audit = ok('audit.tail', { principal: 'e2e:gate', limit: 50 }, { on: 'far' });
  const outcomes = new Set(audit.entries.map(e => e.outcome));
  check(outcomes.has('ok') && outcomes.has('denied'), "far's audit log does not show the gated calls", audit.entries);
}, ['g1']);

step('g4 the gated key refuses to run an arbitrary command', () => {
  for (const command of ['whoami', 'legion rpc --as owner', `${windows ? 'cmd /c echo' : 'echo'} pwned`]) {
    const result = exec('ssh', ['-T', '-o', 'BatchMode=yes', opts.gate, command], { timeout: 60_000 });
    check(result.status !== 0, `ssh ${opts.gate} ${command} succeeded`, result.entry);
    check(result.stderr.includes('legion gate:') && !result.stdout.includes('pwned'), `ssh ${opts.gate} ${command} was not refused by legion gate`, result.entry);
  }
}, ['f1']);

step('g5 through the gated key (sshd forced command), meta.doctor reports an active decode worker sandbox and fs.thumb decodes a real PNG', () => {
  const gateDoctor = ok('meta.doctor', { quick: true }, { on: 'fargate' });
  fs.writeFileSync(path.join(artifacts, 'doctor-fargate.json'), JSON.stringify(gateDoctor, null, 2));
  check(gateDoctor.node === 'far', 'meta.doctor --on fargate did not run on far', gateDoctor);
  const gateFailing = gateDoctor.checks.filter(c => !c.ok);
  check(gateFailing.length === 0, 'meta.doctor --on fargate reported problems', gateFailing);
  const sandboxDetail = assertActiveDecodeSandbox(gateDoctor, 'fargate');

  const requestedSize = 128;
  const localPng = path.join(data, 'gate-sandbox-probe.png');
  fs.writeFileSync(localPng, buildTestPng(80, 48));
  const remotePng = `${farRoot}/projects/gate-sandbox-probe.png`;
  const sent = cp(localPng, `fargate:${remotePng}`);
  check(sent.files_sent === 1, 'legion cp through fargate did not copy probe PNG', sent);
  const thumb = ok('fs.thumb', { paths: [remotePng], size: requestedSize }, { on: 'fargate' });
  let verified;
  try {
    verified = validateThumbReply(thumb, requestedSize);
  } catch (err) {
    throw new Failure(redactSecrets(`${err.message}\n${JSON.stringify(thumb, null, 2)}`));
  }
  return `${sandboxDetail} | ${verified.mime} ${verified.width}x${verified.height} (${verified.byteLength} bytes)`;
}, ['g1']);

// Device pairing over real sshd: on Unix, far points [devices] at the throwaway sshd's files; on
// Windows, [devices] is left unset so far exercises %ProgramData%\ssh\administrators_authorized_keys
// (with its Administrators/SYSTEM ACL) and %ProgramData%\ssh\ssh_host_*_key.pub directly.
const pairState = {
  dir: null,
  invite: null,
  payload: null,
  tempKey: null,
  deviceKey: null,
  knownHosts: null,
  deviceName: null,
  configuredFarNode: false,
};

function lockDownPrivateKey(filePath) {
  if (windows) {
    const acl = exec('icacls.exe', [filePath, '/inheritance:r', '/grant:r', `${process.env.USERNAME}:F`]);
    check(acl.status === 0, `icacls failed on ${filePath}`, acl.stderr || acl.stdout);
  } else {
    fs.chmodSync(filePath, 0o600);
  }
}

function sshDirect(keyPath, knownHostsPath, user, port, remoteCommand, input = '') {
  const khArg = windows ? knownHostsPath.replace(/\\/g, '/') : knownHostsPath;
  const keyArg = windows ? keyPath.replace(/\\/g, '/') : keyPath;
  const args = [
    '-T',
    '-o', 'BatchMode=yes',
    '-o', 'IdentitiesOnly=yes',
    '-o', 'StrictHostKeyChecking=yes',
    '-o', `UserKnownHostsFile=${khArg}`,
    '-o', 'GlobalKnownHostsFile=none',
    '-o', 'ControlMaster=no',
    '-o', 'ConnectTimeout=15',
    '-o', 'LogLevel=ERROR',
    '-p', String(port),
    '-i', keyArg,
    `${user}@127.0.0.1`,
  ];
  if (remoteCommand !== undefined) args.push(remoteCommand);
  return exec('ssh', args, { input, timeout: 60_000 });
}

step('g5 device.invite --on far creates a single-use invite with pinned host keys', () => {
  if (!windows && opts.farAuthKeys && opts.farHostKey) {
    const lit = (p) => `'${p.replace(/'/g, "''")}'`;
    const content = `name = "far"\n\n[devices]\nauthorized_keys = ${lit(opts.farAuthKeys)}\nhost_keys = [${lit(opts.farHostKey)}]\nhosts = ["127.0.0.1"]\nport = ${opts.farPort}\n`;
    ok('fs.write', { path: path.join(opts.farHome, 'config', 'node.toml'), content }, { on: 'far' });
    pairState.configuredFarNode = true;
  }
  const invited = ok('device.invite', { principal: 'e2e:gate', host: '127.0.0.1', port: opts.farPort }, { on: 'far' });
  check(typeof invited.invite === 'string' && invited.invite.startsWith('legion-invite-1.'), 'device.invite did not return an invite string', invited);
  const payload = decodeInvite(invited.invite);
  check(payload.v === 1 && payload.node === 'far' && payload.principal === 'e2e:gate', 'decoded invite payload mismatch', payload);
  check(payload.port === opts.farPort, `invite port was ${payload.port}, expected ${opts.farPort}`, payload);
  check(Array.isArray(payload.host_keys) && payload.host_keys.length >= 1, 'invite has no pinned host keys', payload);
  check(Buffer.from(payload.key, 'base64').length === 32, 'invite key is not a 32-byte seed');

  const listed = ok('device.list', {}, { on: 'far' });
  check(listed.invites.some(inv => inv.id === payload.id && inv.principal === 'e2e:gate'), 'device.list --on far does not show the pending invite', listed);

  const ep = ok('device.endpoint', {}, { on: 'far' });
  check(
    ep.node === 'far'
      && ep.port === opts.farPort
      && Array.isArray(ep.hosts)
      && ep.hosts.length >= 1
      && Array.isArray(ep.host_keys)
      && isDeepStrictEqual(ep.host_keys, payload.host_keys),
    'device.endpoint --on far did not match device.invite host keys',
    { ep, payload },
  );
  if (windows && opts.farShell) {
    const adminAuth = path.join(process.env.ProgramData ?? 'C:\\ProgramData', 'ssh', 'administrators_authorized_keys');
    const err = windowsForcedCommandError(fs.readFileSync(adminAuth, 'utf8'), `legion-invite:${payload.id}`, opts.farShell);
    check(err === null, err ?? '');
  }

  pairState.invite = invited;
  pairState.payload = payload;
  return `${payload.host_keys.length} host key(s), port ${payload.port}`;
}, ['f1']);

step('g6 connecting with the temporary invite key enrols a fresh device key over real ssh', () => {
  const { payload } = pairState;
  pairState.dir = path.join(opts.work, 'pair-keys');
  fs.rmSync(pairState.dir, { recursive: true, force: true });
  fs.mkdirSync(pairState.dir, { recursive: true });

  pairState.tempKey = path.join(pairState.dir, 'temp_invite_key');
  fs.writeFileSync(pairState.tempKey, buildOpenSshEd25519Key(Buffer.from(payload.key, 'base64'), 'legion-e2e-invite'));
  lockDownPrivateKey(pairState.tempKey);

  pairState.knownHosts = path.join(pairState.dir, 'known_hosts');
  const khHost = payload.port === 22 ? '127.0.0.1' : `[127.0.0.1]:${payload.port}`;
  fs.writeFileSync(pairState.knownHosts, `${payload.host_keys.map(k => `${khHost} ${k}`).join('\n')}\n`);

  pairState.deviceKey = path.join(pairState.dir, 'device_ed25519');
  const gen = exec('ssh-keygen', ['-q', '-t', 'ed25519', '-N', '', '-C', 'e2e-paired', '-f', pairState.deviceKey]);
  check(gen.status === 0, 'ssh-keygen failed for paired device key', gen.stderr || gen.stdout);
  lockDownPrivateKey(pairState.deviceKey);
  const devicePub = fs.readFileSync(`${pairState.deviceKey}.pub`, 'utf8').trim();

  const requestLine = `${JSON.stringify({ enrol: 1, id: payload.id, public_key: devicePub, name: 'E2E Phone' })}\n`;
  // Pass an arbitrary remote command to confirm `legion gate --enrol` ignores SSH_ORIGINAL_COMMAND.
  const enrol = sshDirect(pairState.tempKey, pairState.knownHosts, payload.user, payload.port, 'ignored-command', requestLine);
  check(enrol.status === 0, `ssh enrolment failed with exit ${enrol.status}`, { stdout: enrol.stdout, stderr: enrol.stderr });
  const reply = JSON.parse(enrol.stdout.trim());
  check(
    reply.ok === true && reply.node === 'far' && reply.principal === 'e2e:gate' && reply.role === 'editor' && reply.device === 'e2e-phone',
    'unexpected enrolment reply',
    reply,
  );
  pairState.deviceName = reply.device;
  if (windows) {
    const adminAuth = path.join(process.env.ProgramData ?? 'C:\\ProgramData', 'ssh', 'administrators_authorized_keys');
    check(fs.existsSync(adminAuth), `${adminAuth} does not exist after pairing on Windows`);
    const contents = fs.readFileSync(adminAuth, 'utf8');
    check(contents.includes('legion-device:e2e-phone'), `${adminAuth} does not contain the enrolled device line`);
    if (opts.farShell) {
      const err = windowsForcedCommandError(contents, 'legion-device:e2e-phone', opts.farShell);
      check(err === null, err ?? '');
    }
  }
  return `device ${reply.device} (${reply.role})`;
}, ['g5']);

step('g7 the paired device key speaks legion rpc as e2e:gate, refuses other commands, and invalidates the invite key', () => {
  const { payload, tempKey, deviceKey, knownHosts } = pairState;
  const rpcInput = [
    JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'hello', params: { client: 'legion-e2e-pair', version: '1', protocol: 1 } }),
    JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'call', params: { tool: 'meta.whoami', args: {}, as: 'owner' } }),
    JSON.stringify({ jsonrpc: '2.0', id: 3, method: 'call', params: { tool: 'fs.write', args: { path: `${farRoot}/projects/paired.txt`, content: 'paired\n' } } }),
    JSON.stringify({ jsonrpc: '2.0', id: 4, method: 'call', params: { tool: 'exec.run', args: { argv: [NODE, '-e', '0'] } } }),
  ].join('\n') + '\n';
  const rpc = sshDirect(deviceKey, knownHosts, payload.user, payload.port, 'legion rpc', rpcInput);
  check(rpc.status === 0, `paired legion rpc exited ${rpc.status}`, { stdout: rpc.stdout, stderr: rpc.stderr });
  const replies = new Map();
  for (const line of rpc.stdout.split(/\r?\n/)) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    try {
      const msg = JSON.parse(trimmed);
      if (msg.id !== undefined && msg.method === undefined) replies.set(msg.id, msg);
    } catch {
      // Skip any login banner lines before JSON-RPC replies.
    }
  }
  check(replies.get(1)?.result?.node === 'far', 'paired hello did not answer as far', replies.get(1));
  check(
    replies.get(2)?.result?.principal === 'e2e:gate' && replies.get(2)?.result?.role === 'editor' && replies.get(2)?.result?.door === 'ssh',
    'paired session is not pinned to e2e:gate via ssh door',
    replies.get(2),
  );
  check(replies.get(3)?.result?.size === 7, 'paired allowed fs.write failed', replies.get(3));
  check(replies.get(4)?.error?.data?.code === 'denied', 'paired exec.run was not denied', replies.get(4));

  for (const cmd of ['whoami', `${windows ? 'cmd /c echo' : 'echo'} pwned`]) {
    const bad = sshDirect(deviceKey, knownHosts, payload.user, payload.port, cmd);
    check(bad.status !== 0, `paired key allowed arbitrary command: ${cmd}`, bad.entry);
    check(bad.stderr.includes('legion gate:') && !bad.stdout.includes('pwned'), `paired key did not refuse ${cmd} via legion gate`, bad.entry);
  }

  const reuse = sshDirect(tempKey, knownHosts, payload.user, payload.port, 'legion rpc');
  check(reuse.status !== 0, 'temporary invite key still authenticated after enrolment');
}, ['g6']);

step('g8 device.list shows the paired device and device.remove revokes its ssh key', () => {
  const { payload, deviceKey, knownHosts, deviceName } = pairState;
  try {
    const listed = ok('device.list', {}, { on: 'far' });
    check(listed.invites.length === 0, 'used invite is still listed', listed);
    const dev = listed.devices.find(d => d.name === deviceName && d.principal === 'e2e:gate');
    check(dev && typeof dev.fingerprint === 'string' && dev.fingerprint.startsWith('SHA256:'), 'paired device missing from device.list', listed);

    const removed = ok('device.remove', { name: deviceName }, { on: 'far' });
    check(removed.removed === true && removed.kind === 'device', 'device.remove did not remove the device', removed);

    const revoked = sshDirect(deviceKey, knownHosts, payload.user, payload.port, 'legion rpc');
    check(revoked.status !== 0, 'revoked device key still authenticated');
  } finally {
    if (pairState.configuredFarNode) {
      ok('fs.write', { path: path.join(opts.farHome, 'config', 'node.toml'), content: 'name = "far"\n' }, { on: 'far' });
      pairState.configuredFarNode = false;
    }
    if (pairState.dir) fs.rmSync(pairState.dir, { recursive: true, force: true });
  }
}, ['g6']);

step('g8b role-based pairing, device.set, and fleet.sync devices.toml pull and push across near and far', () => {
  const dir = path.join(opts.work, 'pair-fleet-keys');
  const nearAuth = path.join(dir, 'near_authorized_keys');
  const nearNodeTomlPath = path.join(nearHome, 'config', 'node.toml');
  const origNearNodeToml = fs.readFileSync(nearNodeTomlPath, 'utf8');
  let configuredFar = false;
  let enrolledOnFar = false;
  let enrolledOnNear = false;
  try {
    fs.rmSync(dir, { recursive: true, force: true });
    fs.mkdirSync(dir, { recursive: true });
    const lit = (p) => `'${p.replace(/'/g, "''")}'`;
    if (!windows && opts.farAuthKeys && opts.farHostKey) {
      const farContent = `name = "far"\n\n[devices]\nauthorized_keys = ${lit(opts.farAuthKeys)}\nhost_keys = [${lit(opts.farHostKey)}]\nhosts = ["127.0.0.1"]\nport = ${opts.farPort}\n`;
      ok('fs.write', { path: path.join(opts.farHome, 'config', 'node.toml'), content: farContent }, { on: 'far' });
      configuredFar = true;
    }
    const nearHostKey = path.join(dir, 'near_host_ed25519_key');
    const genNearHost = exec('ssh-keygen', ['-q', '-t', 'ed25519', '-N', '', '-C', 'near-host', '-f', nearHostKey]);
    check(genNearHost.status === 0, 'ssh-keygen failed for near host key', genNearHost.stderr || genNearHost.stdout);
    fs.writeFileSync(
      nearNodeTomlPath,
      `name = "near"\n\n[devices]\nauthorized_keys = ${lit(nearAuth)}\nhost_keys = [${lit(`${nearHostKey}.pub`)}]\n`,
    );

    const invited = ok(
      'device.invite',
      { name: 'E2E Fleet', role: 'observer', host: '127.0.0.1', port: opts.farPort },
      { on: 'far' },
    );
    check(
      invited.principal === 'device:e2e-fleet' && invited.role === 'observer',
      'role-based device.invite did not create device:e2e-fleet (observer)',
      invited,
    );
    const payload = decodeInvite(invited.invite);

    const tempKey = path.join(dir, 'temp_fleet_key');
    fs.writeFileSync(tempKey, buildOpenSshEd25519Key(Buffer.from(payload.key, 'base64'), 'legion-e2e-fleet-invite'));
    lockDownPrivateKey(tempKey);

    const knownHosts = path.join(dir, 'known_hosts');
    const khHost = payload.port === 22 ? '127.0.0.1' : `[127.0.0.1]:${payload.port}`;
    fs.writeFileSync(knownHosts, `${payload.host_keys.map(k => `${khHost} ${k}`).join('\n')}\n`);

    const deviceKey = path.join(dir, 'fleet_device_ed25519');
    const gen = exec('ssh-keygen', ['-q', '-t', 'ed25519', '-N', '', '-C', 'e2e-fleet', '-f', deviceKey]);
    check(gen.status === 0, 'ssh-keygen failed for fleet device key', gen.stderr || gen.stdout);
    lockDownPrivateKey(deviceKey);
    const devicePub = fs.readFileSync(`${deviceKey}.pub`, 'utf8').trim();

    const reqLine = `${JSON.stringify({ enrol: 1, id: payload.id, public_key: devicePub, name: 'ignored' })}\n`;
    const enrol = sshDirect(tempKey, knownHosts, payload.user, payload.port, 'ignored', reqLine);
    check(enrol.status === 0, `fleet ssh enrolment failed with exit ${enrol.status}`, { stdout: enrol.stdout, stderr: enrol.stderr });
    const reply = JSON.parse(enrol.stdout.trim());
    check(
      reply.ok === true && reply.principal === 'device:e2e-fleet' && reply.role === 'observer' && reply.device === 'e2e-fleet',
      'unexpected fleet enrolment reply',
      reply,
    );
    enrolledOnFar = true;

    // Upgrade role observer -> editor via device.set on far and verify write succeeds over SSH.
    const updated = ok('device.set', { name: 'e2e-fleet', role: 'editor' }, { on: 'far' });
    check(
      updated.role === 'editor' && updated.previous_role === 'observer',
      'device.set did not update e2e-fleet from observer to editor',
      updated,
    );
    const rpcInput = [
      JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'call', params: { tool: 'device.endpoint', args: {} } }),
      JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'call', params: { tool: 'fs.write', args: { path: `${farRoot}/projects/fleet-paired.txt`, content: 'fleet\n' } } }),
    ].join('\n') + '\n';
    const rpc = sshDirect(deviceKey, knownHosts, payload.user, payload.port, 'legion rpc', rpcInput);
    check(rpc.status === 0, `fleet paired rpc exited ${rpc.status}`, { stdout: rpc.stdout, stderr: rpc.stderr });
    const replies = new Map();
    for (const line of rpc.stdout.split(/\r?\n/)) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      try {
        const msg = JSON.parse(trimmed);
        if (msg.id !== undefined && msg.method === undefined) replies.set(msg.id, msg);
      } catch {
        // Ignore non-JSON preamble lines.
      }
    }
    check(replies.get(1)?.result?.node === 'far', 'device.endpoint via paired device failed', replies.get(1));
    check(replies.get(2)?.result?.size === 6, 'fs.write after device.set role=editor failed', replies.get(2));

    // Pull devices.toml from far to near and confirm near derives authorized_keys and device:e2e-fleet.
    const pulled = ok('fleet.sync', { direction: 'pull', from: 'far', documents: ['devices.toml'] });
    check(
      pulled.results?.far?.['devices.toml']?.status === 'pulled',
      'fleet.sync pull of devices.toml from far did not pull',
      pulled,
    );
    const nearList = ok('device.list', {});
    check(
      nearList.devices.some(d => d.name === 'e2e-fleet' && d.principal === 'device:e2e-fleet' && d.role === 'editor'),
      'near device.list does not show pulled e2e-fleet (editor)',
      nearList,
    );
    check(
      fs.existsSync(nearAuth) && fs.readFileSync(nearAuth, 'utf8').includes('legion-device:e2e-fleet'),
      'near authorized_keys does not contain derived legion-device:e2e-fleet line',
    );

    // Remove on far, pull tombstone to near, and confirm both sides revoke it.
    ok('device.remove', { name: 'e2e-fleet' }, { on: 'far' });
    enrolledOnFar = false;
    const pulledRm = ok('fleet.sync', { direction: 'pull', from: 'far', documents: ['devices.toml'] });
    check(
      pulledRm.results?.far?.['devices.toml']?.status === 'pulled',
      'fleet.sync pull of tombstone from far did not pull',
      pulledRm,
    );
    const nearAfter = ok('device.list', {});
    check(
      !nearAfter.devices.some(d => d.name === 'e2e-fleet'),
      'e2e-fleet remained in near device.list after pulling tombstone',
      nearAfter,
    );
    check(
      !fs.readFileSync(nearAuth, 'utf8').includes('legion-device:e2e-fleet'),
      'near authorized_keys kept legion-device:e2e-fleet after pulling tombstone',
    );
    const revoked = sshDirect(deviceKey, knownHosts, payload.user, payload.port, 'legion rpc');
    check(revoked.status !== 0, 'revoked e2e-fleet key still authenticated on far');

    // Reverse direction (near -> far): enrol on near and push to far so far reconciles directly
    // into its real authorized_keys (administrators_authorized_keys on Windows, sshd authorized_keys
    // on macOS/Linux), upgrades role on push, and revokes on tombstone push.
    const nearInvited = ok('device.invite', { name: 'E2E Pushed', role: 'observer', host: '127.0.0.1', port: 22 });
    const nearPayload = decodeInvite(nearInvited.invite);
    const pushedKey = path.join(dir, 'pushed_device_ed25519');
    const genPushed = exec('ssh-keygen', ['-q', '-t', 'ed25519', '-N', '', '-C', 'e2e-pushed', '-f', pushedKey]);
    check(genPushed.status === 0, 'ssh-keygen failed for near-pushed device key', genPushed.stderr || genPushed.stdout);
    lockDownPrivateKey(pushedKey);
    const pushedPub = fs.readFileSync(`${pushedKey}.pub`, 'utf8').trim();
    const nearReqLine = `${JSON.stringify({ enrol: 1, id: nearPayload.id, public_key: pushedPub, name: 'ignored' })}\n`;
    const nearEnrol = exec(near, ['gate', '--enrol', nearPayload.id, '--home', nearHome], {
      env: nearEnv(),
      input: nearReqLine,
      timeout: 60_000,
    });
    check(nearEnrol.status === 0, `local near enrolment failed with exit ${nearEnrol.status}`, {
      stdout: nearEnrol.stdout,
      stderr: nearEnrol.stderr,
    });
    const nearReply = JSON.parse(nearEnrol.stdout.trim());
    check(
      nearReply.ok === true
        && nearReply.principal === 'device:e2e-pushed'
        && nearReply.role === 'observer'
        && nearReply.device === 'e2e-pushed'
        && nearReply.fleet?.far?.status === 'synced',
      'near enrolment did not auto-push e2e-pushed to far',
      nearReply,
    );
    enrolledOnNear = true;

    const farAuthPath = windows
      ? path.join(process.env.ProgramData ?? 'C:\\ProgramData', 'ssh', 'administrators_authorized_keys')
      : opts.farAuthKeys;
    if (farAuthPath) {
      const contents = fs.readFileSync(farAuthPath, 'utf8');
      check(contents.includes('legion-device:e2e-pushed'), `${farAuthPath} does not contain pushed legion-device:e2e-pushed line`);
      if (windows && opts.farShell) {
        const err = windowsForcedCommandError(contents, 'legion-device:e2e-pushed', opts.farShell);
        check(err === null, err ?? '');
      }
    }

    const parseRpcReplies = (stdout) => {
      const map = new Map();
      for (const line of stdout.split(/\r?\n/)) {
        const trimmed = line.trim();
        if (!trimmed) continue;
        try {
          const msg = JSON.parse(trimmed);
          if (msg.id !== undefined && msg.method === undefined) map.set(msg.id, msg);
        } catch {
          // Ignore non-JSON preamble lines.
        }
      }
      return map;
    };

    const obsRpc = sshDirect(
      pushedKey,
      knownHosts,
      payload.user,
      payload.port,
      'legion rpc',
      [
        JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'call', params: { tool: 'meta.whoami', args: {} } }),
        JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'call', params: { tool: 'fs.write', args: { path: `${farRoot}/projects/pushed-nope.txt`, content: 'no\n' } } }),
      ].join('\n') + '\n',
    );
    check(obsRpc.status === 0, `pushed observer rpc to far exited ${obsRpc.status}`, { stdout: obsRpc.stdout, stderr: obsRpc.stderr });
    const obsReplies = parseRpcReplies(obsRpc.stdout);
    check(
      obsReplies.get(1)?.result?.node === 'far'
        && obsReplies.get(1)?.result?.principal === 'device:e2e-pushed'
        && obsReplies.get(1)?.result?.role === 'observer'
        && obsReplies.get(1)?.result?.door === 'ssh',
      'pushed device did not authenticate on far as device:e2e-pushed (observer)',
      obsReplies.get(1),
    );
    check(obsReplies.get(2)?.error?.data?.code === 'denied', 'pushed observer was not denied fs.write on far', obsReplies.get(2));

    // Upgrade role observer -> editor on near (auto-pushes to far) and verify write now succeeds on far.
    const setPushed = ok('device.set', { name: 'e2e-pushed', role: 'editor' });
    check(
      setPushed.role === 'editor' && setPushed.fleet?.far?.status === 'synced',
      'device.set on near did not push role upgrade to far',
      setPushed,
    );
    const edRpc = sshDirect(
      pushedKey,
      knownHosts,
      payload.user,
      payload.port,
      'legion rpc',
      `${JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'call', params: { tool: 'fs.write', args: { path: `${farRoot}/projects/pushed-from-near.txt`, content: 'pushed\n' } } })}\n`,
    );
    check(edRpc.status === 0, `pushed editor rpc to far exited ${edRpc.status}`, { stdout: edRpc.stdout, stderr: edRpc.stderr });
    const edReplies = parseRpcReplies(edRpc.stdout);
    check(edReplies.get(1)?.result?.size === 7, 'fs.write on far failed after device.set push from near', edReplies.get(1));

    // Remove on near (auto-pushes tombstone to far) and confirm far drops the key and refuses SSH.
    const rmPushed = ok('device.remove', { name: 'e2e-pushed' });
    enrolledOnNear = false;
    check(
      rmPushed.removed === true && rmPushed.fleet?.far?.status === 'synced',
      'device.remove on near did not push tombstone to far',
      rmPushed,
    );
    if (farAuthPath) {
      check(
        !fs.readFileSync(farAuthPath, 'utf8').includes('legion-device:e2e-pushed'),
        `${farAuthPath} still contained legion-device:e2e-pushed after tombstone push from near`,
      );
    }
    const pushedRevoked = sshDirect(pushedKey, knownHosts, payload.user, payload.port, 'legion rpc');
    check(pushedRevoked.status !== 0, 'revoked e2e-pushed key still authenticated on far');

    return 'role pairing, device.set, and bidirectional devices.toml pull and push reconcile verified';
  } finally {
    if (enrolledOnNear) {
      call('device.remove', { name: 'e2e-pushed' });
    }
    if (enrolledOnFar) {
      call('device.remove', { name: 'e2e-fleet' }, { on: 'far' });
    }
    if (configuredFar) {
      ok('fs.write', { path: path.join(opts.farHome, 'config', 'node.toml'), content: 'name = "far"\n' }, { on: 'far' });
    }
    fs.writeFileSync(nearNodeTomlPath, origNearNodeToml);
    fs.rmSync(dir, { recursive: true, force: true });
  }
}, ['g8']);

step('g9 on Windows, pairing works from a legion.exe and LEGION_HOME path containing spaces under the configured DefaultShell', () => {
  if (!windows) return 'not applicable on Unix';
  const spaceDir = path.join(opts.work, 'Far Space');
  const spaceHome = path.join(opts.work, 'Far Space Home');
  const spaceKeys = path.join(opts.work, 'pair-space-keys');
  const spaceBin = path.join(spaceDir, 'legion.exe');
  const spaceEnv = { ...process.env, LEGION_HOME: spaceHome };
  let enrolledDevice = null;
  try {
    fs.rmSync(spaceDir, { recursive: true, force: true });
    fs.rmSync(spaceHome, { recursive: true, force: true });
    fs.rmSync(spaceKeys, { recursive: true, force: true });
    fs.mkdirSync(spaceDir, { recursive: true });
    fs.mkdirSync(path.join(spaceHome, 'config'), { recursive: true });
    fs.mkdirSync(spaceKeys, { recursive: true });
    fs.copyFileSync(opts.bin, spaceBin);
    fs.writeFileSync(path.join(spaceHome, 'config', 'node.toml'), 'name = "far-space"\n');
    fs.writeFileSync(
      path.join(spaceHome, 'config', 'policy.toml'),
      'default = "owner"\n\n[roles.editor]\nallow = ["effect:read"]\n\n[principals."e2e:gate"]\nrole = "editor"\n',
    );

    const invOutcome = parseOutcome(
      exec(spaceBin, ['device.invite', 'principal=e2e:gate', 'host=127.0.0.1', `port=${opts.farPort}`, '--json'], { env: spaceEnv }),
      'space device.invite',
    );
    check(invOutcome.ok, 'device.invite from path with space failed', invOutcome.error);
    const payload = decodeInvite(invOutcome.value.invite);
    check(payload.node === 'far-space', 'space invite node mismatch', payload);

    const adminAuth = path.join(process.env.ProgramData ?? 'C:\\ProgramData', 'ssh', 'administrators_authorized_keys');
    const authAfterInvite = fs.readFileSync(adminAuth, 'utf8');
    check(authAfterInvite.includes('--account'), 'Windows administrators_authorized_keys invite line missing --account');
    check(authAfterInvite.includes('--home'), 'Windows administrators_authorized_keys invite line missing --home');
    if (opts.farShell) {
      const err = windowsForcedCommandError(authAfterInvite, `legion-invite:${payload.id}`, opts.farShell);
      check(err === null, err ?? '');
    }

    const tempKey = path.join(spaceKeys, 'temp_invite_key');
    fs.writeFileSync(tempKey, buildOpenSshEd25519Key(Buffer.from(payload.key, 'base64'), 'legion-e2e-space-invite'));
    lockDownPrivateKey(tempKey);

    const knownHosts = path.join(spaceKeys, 'known_hosts');
    const khHost = payload.port === 22 ? '127.0.0.1' : `[127.0.0.1]:${payload.port}`;
    fs.writeFileSync(knownHosts, `${payload.host_keys.map(k => `${khHost} ${k}`).join('\n')}\n`);

    const deviceKey = path.join(spaceKeys, 'device_ed25519');
    const gen = exec('ssh-keygen', ['-q', '-t', 'ed25519', '-N', '', '-C', 'e2e-space', '-f', deviceKey]);
    check(gen.status === 0, 'ssh-keygen failed for space-path device key', gen.stderr || gen.stdout);
    lockDownPrivateKey(deviceKey);
    const devicePub = fs.readFileSync(`${deviceKey}.pub`, 'utf8').trim();

    const reqLine = `${JSON.stringify({ enrol: 1, id: payload.id, public_key: devicePub, name: 'Space Phone' })}\n`;
    const enrol = sshDirect(tempKey, knownHosts, payload.user, payload.port, 'ignored', reqLine);
    check(enrol.status === 0, `space-path ssh enrolment failed with exit ${enrol.status}`, { stdout: enrol.stdout, stderr: enrol.stderr });
    const reply = JSON.parse(enrol.stdout.trim());
    check(reply.ok === true && reply.node === 'far-space' && reply.principal === 'e2e:gate', 'unexpected space-path enrolment reply', reply);
    enrolledDevice = reply.device;
    if (opts.farShell) {
      const authAfterEnrol = fs.readFileSync(adminAuth, 'utf8');
      const err = windowsForcedCommandError(authAfterEnrol, `legion-device:${enrolledDevice}`, opts.farShell);
      check(err === null, err ?? '');
    }

    const rpcInput = [
      JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'hello', params: { client: 'legion-e2e-space', version: '1', protocol: 1 } }),
      JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'call', params: { tool: 'meta.whoami', args: {} } }),
    ].join('\n') + '\n';
    const rpc = sshDirect(deviceKey, knownHosts, payload.user, payload.port, 'legion rpc', rpcInput);
    check(rpc.status === 0, `space-path paired rpc exited ${rpc.status}`, { stdout: rpc.stdout, stderr: rpc.stderr });
    const replies = new Map();
    for (const line of rpc.stdout.split(/\r?\n/)) {
      const trimmed = line.trim();
      if (!trimmed) continue;
      try {
        const msg = JSON.parse(trimmed);
        if (msg.id !== undefined && msg.method === undefined) replies.set(msg.id, msg);
      } catch {
        // Ignore non-JSON preamble lines.
      }
    }
    check(replies.get(1)?.result?.node === 'far-space', 'space-path hello did not answer as far-space', replies.get(1));
    check(replies.get(2)?.result?.principal === 'e2e:gate', 'space-path whoami did not stay pinned to e2e:gate', replies.get(2));

    const rmOutcome = parseOutcome(
      exec(spaceBin, ['device.remove', `name=${enrolledDevice}`, '--json'], { env: spaceEnv }),
      'space device.remove',
    );
    check(rmOutcome.ok && rmOutcome.value.removed === true, 'space-path device.remove failed', rmOutcome.error);
    enrolledDevice = null;

    const afterRevoke = sshDirect(deviceKey, knownHosts, payload.user, payload.port, 'legion rpc');
    check(afterRevoke.status !== 0, 'revoked space-path device key still authenticated');
    return `paired and revoked via ${spaceBin}`;
  } finally {
    if (enrolledDevice) {
      spawnSync(spaceBin, ['device.remove', `name=${enrolledDevice}`, '--json'], { env: spaceEnv, windowsHide: true });
    }
    fs.rmSync(spaceKeys, { recursive: true, force: true });
    fs.rmSync(spaceHome, { recursive: true, force: true });
    fs.rmSync(spaceDir, { recursive: true, force: true });
  }
}, ['g8']);

// --- h. services ---------------------------------------------------------------------------------

const backends = { linux: 'systemd', macos: 'launchd', windows: 'windows' };
// Services every machine of the platform runs, by the name its service manager knows them by
// (on macOS a launchd label, which is not always the plist's file name: mDNSResponder's file
// carries the label com.apple.mDNSResponder.reloaded).
const knownServices = {
  linux: ['systemd-journald.service', 'dbus.service'],
  macos: ['com.apple.notifyd', 'com.apple.logd', 'com.apple.mDNSResponder.reloaded'],
  windows: ['sshd', 'EventLog'],
}[expectedOs];

step('h1 svc.list --on far lists the platform\'s services', () => {
  const list = ok('svc.list', { scope: 'system', limit: 200 }, { on: 'far' });
  check(list.backend === backends[expectedOs], `svc.list used ${list.backend}`, list);
  check(list.services.length > 0, 'svc.list returned no services', list);
  return `${list.services.length} services from ${list.backend}`;
});

step('h2 svc.status --on far of a well-known service svc.list shows running', () => {
  let name;
  for (const candidate of knownServices) {
    const listed = ok('svc.list', { scope: 'system', filter: candidate, state: 'running', limit: 1000 }, { on: 'far' });
    if (listed.services.some(s => s.name === candidate)) {
      name = candidate;
      break;
    }
  }
  check(name, `svc.list --on far shows none of ${knownServices.join(', ')} running`);
  const status = ok('svc.status', { name, scope: 'system' }, { on: 'far' });
  check(status.backend === backends[expectedOs] && status.state === 'running', `svc.status does not report ${name} running, though svc.list does`, status);
  const unscoped = ok('svc.status', { name }, { on: 'far' });
  check(unscoped.scope === 'system' && unscoped.state === 'running', `svc.status ${name} without a scope did not find the running system service`, unscoped);
  return name;
});

// --- i. power, read-only and dry runs ------------------------------------------------------------

step('i1 power.status --on far', () => {
  const status = ok('power.status', {}, { on: 'far' });
  check(typeof status.boot_id === 'string' && status.boot_id.length > 0, 'power.status --on far has no boot id', status);
  return `busy: ${status.busy?.state ?? JSON.stringify(status.busy)}`;
});

step('i2 power.restart --on far dry_run=true returns the platform\'s command and does nothing', () => {
  const plan = ok('power.restart', { dry_run: true, force: true }, { on: 'far' });
  check(plan.dry_run === true && plan.scheduled === false, 'power.restart did not stay a dry run', plan);
  const flat = plan.commands.map(argv => argv.join(' '));
  const expected = { linux: /systemctl( -i)? reboot/, macos: /shutdown -r/, windows: /shutdown \/r/ }[expectedOs];
  check(flat.some(command => expected.test(command)), `power.restart did not plan ${expected}`, plan);
  return flat.join('; ');
});

step('i3 power.shutdown --on far dry_run=true returns the platform\'s command and does nothing', () => {
  const plan = ok('power.shutdown', { dry_run: true, force: true }, { on: 'far' });
  check(plan.dry_run === true && plan.scheduled === false, 'power.shutdown did not stay a dry run', plan);
  const flat = plan.commands.map(argv => argv.join(' '));
  const expected = { linux: /systemctl( -i)? poweroff/, macos: /shutdown -h/, windows: /shutdown \/s/ }[expectedOs];
  check(flat.some(command => expected.test(command)), `power.shutdown did not plan ${expected}`, plan);
  const status = ok('power.status', {}, { on: 'far' });
  check(status.boot_id === plan.boot_id, 'the far node restarted', { plan, status });
  return flat.join('; ');
});

// --- j. MCP --------------------------------------------------------------------------------------

/** Talks to `legion mcp --compact` with raw JSON lines and returns each answer by id. */
async function mcpSession(messages) {
  const child = spawn(near, ['mcp', '--compact'], { env: nearEnv(), stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true });
  const answers = new Map();
  let buffer = '';
  let stderr = '';
  const waiting = new Map();
  child.stderr.setEncoding('utf8');
  child.stderr.on('data', chunk => { stderr += chunk; });
  child.stdout.setEncoding('utf8');
  child.stdout.on('data', chunk => {
    buffer += chunk;
    let index;
    while ((index = buffer.indexOf('\n')) >= 0) {
      const line = buffer.slice(0, index).trim();
      buffer = buffer.slice(index + 1);
      if (!line) continue;
      const message = JSON.parse(line);
      if (message.id !== undefined) {
        answers.set(message.id, message);
        waiting.get(message.id)?.();
      }
    }
  });
  const exited = new Promise(resolve => child.on('exit', code => resolve(code)));
  try {
    for (const message of messages) {
      child.stdin.write(`${JSON.stringify(message)}\n`);
      if (message.id === undefined) continue;
      if (!answers.has(message.id)) {
        const limit = timer(120_000);
        try {
          await Promise.race([
            new Promise(resolve => waiting.set(message.id, resolve)),
            limit.promise.then(() => { throw new Failure(`legion mcp did not answer ${message.method} in time.\nstderr: ${clip(stderr)}`); }),
            exited.then(code => { throw new Failure(`legion mcp exited ${code} before answering ${message.method}.\nstderr: ${clip(stderr)}`); }),
          ]);
        } finally {
          limit.clear();
        }
      }
    }
  } finally {
    child.stdin.end();
    const grace = timer(10_000);
    await Promise.race([exited, grace.promise]);
    grace.clear();
    if (child.exitCode === null) child.kill();
    record({ program: near, args: ['mcp', '--compact'], stdin: messages.map(m => JSON.stringify(m)).join('\n'), stdout: clip(JSON.stringify([...answers.values()])), stderr: clip(stderr) });
  }
  return answers;
}

step('j1 legion mcp --compact runs sys.info on far through legion_read', async () => {
  const before = ok('audit.tail', { tool: 'sys.info', limit: 1000 }, { on: 'far' }).entries.length;
  const answers = await mcpSession([
    { jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'legion-e2e', version: '1' } } },
    { jsonrpc: '2.0', method: 'notifications/initialized' },
    { jsonrpc: '2.0', id: 2, method: 'tools/list' },
    { jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'legion_read', arguments: { tool: 'sys.info', on: 'far' } } },
    { jsonrpc: '2.0', id: 4, method: 'tools/call', params: { name: 'legion_read', arguments: { tool: 'meta.version', on: 'far' } } },
  ]);
  const names = answers.get(2)?.result?.tools?.map(t => t.name) ?? [];
  check(names.includes('legion_read'), 'tools/list does not offer legion_read', answers.get(2));
  for (const id of [3, 4]) {
    const result = answers.get(id)?.result;
    check(result && !result.isError, `tools/call ${id} failed`, answers.get(id));
  }
  const info = JSON.parse(answers.get(3).result.content[0].text);
  check(info.hostname, 'legion_read sys.info returned no host name', info);
  const version = JSON.parse(answers.get(4).result.content[0].text);
  check(version.node === 'far', 'legion_read meta.version on far did not answer as far', version);
  const after = ok('audit.tail', { tool: 'sys.info', limit: 1000 }, { on: 'far' }).entries;
  check(after.length > before, "far's audit log does not show the sys.info call from MCP", after.slice(-3));
  const nearAudit = ok('audit.tail', { tool: 'sys.info', limit: 5 }).entries;
  check(nearAudit.some(e => e.door === 'mcp' && e.target === 'far'), "near's audit log does not show the MCP call forwarded to far", nearAudit);
});

// --- k. extension tools --------------------------------------------------------------------------

step('k1 an extension tool on far gets a metacharacter-laden argument as data', () => {
  const script = "let s=''; process.stdin.setEncoding('utf8'); process.stdin.on('data', d => { s += d; }); process.stdin.on('end', () => process.stdout.write(JSON.stringify({ env: process.env.LEGION_ARG_TEXT, stdin: JSON.parse(s), tool: process.env.LEGION_TOOL, node: process.env.LEGION_NODE })))";
  ok('ext.define', {
    name: 'e2e.echo',
    description: 'Echo the text argument back as the environment and stdin carried it.',
    effect: 'read',
    run: [NODE, '-e', script],
    params: { text: { type: 'string', description: 'Any text.' } },
  }, { on: 'far' });
  const echoed = ok('e2e.echo', { text: TRICKY_TEXT }, { on: 'far' });
  check(echoed.env === TRICKY_TEXT, 'LEGION_ARG_TEXT arrived changed', { sent: TRICKY_TEXT, received: echoed.env });
  check(echoed.stdin?.text === TRICKY_TEXT, 'the JSON on stdin arrived changed', echoed);
  check(echoed.tool === 'e2e.echo' && echoed.node === 'far', 'the extension did not run as e2e.echo on far', echoed);
});

step('k2 an extension tool with a shell command on far prints the argument verbatim', () => {
  ok('ext.define', {
    name: 'e2e.shell',
    description: 'Print the text argument through the platform shell.',
    effect: 'read',
    cmd: printEnvCommand('LEGION_ARG_TEXT'),
    params: { text: { type: 'string', description: 'Any text.' } },
  }, { on: 'far' });
  const printed = ok('e2e.shell', { text: TRICKY_TEXT }, { on: 'far', as: 'e2e:observer' });
  check(printed.output === TRICKY_TEXT, 'the shell printed something else', { sent: TRICKY_TEXT, received: printed.output });
});

// --- l. power for real, the end of it ------------------------------------------------------------

step('l4 far still answers on the same boot, after the time they were due when power code changed', async () => {
  if (!opts.realPower) return 'not run: needs --real-power';
  const wait = waitsOutPower(process.env, changedFiles());
  try {
    // A little past the later of the two, then once more to be sure nothing was merely late.
    while (wait && Date.now() < realPower.lastDue + 30_000) {
      const status = ok('power.status', {}, { on: 'far' });
      check(status.boot_id === realPower.boot, 'far booted again while the cancelled actions were due', status);
      await sleep(Math.min(60_000, Math.max(1000, realPower.lastDue + 30_000 - Date.now())));
    }
    const status = ok('power.status', {}, { on: 'far' });
    check(status.boot_id === realPower.boot && status.pending === undefined, 'far is not on the same boot with nothing pending after the cancelled actions were due', status);
    const version = ok('meta.version', {}, { on: 'far' });
    check(version.node === 'far', 'far does not answer as far', version);
    for (const line of realPower.said) console.log(`    ${line}`);
    if (!wait) return `on boot ${status.boot_id} with nothing pending; the due time was not waited out, because no power code changed or the run with PowerShell does it`;
    return `still up on boot ${status.boot_id}, ${Math.round((Date.now() - realPower.lastDue) / 1000)} s past the last due time`;
  } finally {
    abortPowerOutright();
  }
}, ['l2']);

// --- run -----------------------------------------------------------------------------------------

function collect() {
  if (pairState.dir) fs.rmSync(pairState.dir, { recursive: true, force: true });
  fs.mkdirSync(artifacts, { recursive: true });
  for (const [name, home] of [['near', nearHome], ['far', opts.farHome]]) {
    const audit = path.join(home, 'state', 'audit.jsonl');
    if (fs.existsSync(audit)) fs.copyFileSync(audit, path.join(artifacts, `audit-${name}.jsonl`));
  }
  fs.writeFileSync(path.join(artifacts, 'calls.json'), JSON.stringify(transcript, null, 2));
}

async function main() {
  fs.rmSync(nearHome, { recursive: true, force: true });
  fs.rmSync(data, { recursive: true, force: true });
  fs.mkdirSync(artifacts, { recursive: true });
  fs.mkdirSync(data, { recursive: true });
  console.log(`legion e2e: ${expectedOs}, far is ssh ${opts.far}, gated key ssh ${opts.gate}, files under ${farRoot}`);
  const failed = [];
  const skipped = [];
  for (const { name, body, needs, fatal } of steps) {
    if (!shouldRunStep(name, opts.only, opts.skip)) {
      skipped.push(name);
      process.stdout.write(`--- ${name}: skipped as asked\n`);
      continue;
    }
    const blocker = blockerOf(needs, failed.map(f => f.name), skipped);
    if (blocker) {
      skipped.push(name);
      process.stdout.write(`--- ${name}: skipped, it needs "${blocker}"\n`);
      continue;
    }
    const started = Date.now();
    process.stdout.write(`==> ${name}\n`);
    try {
      const note = await body();
      process.stdout.write(`    ok (${Date.now() - started} ms)${note ? `: ${note}` : ''}\n`);
    } catch (error) {
      const message = redactSecrets(error instanceof Failure ? error.message : String(error?.stack ?? error));
      failed.push({ name, message });
      process.stdout.write(`    FAILED (${Date.now() - started} ms):\n${message.replace(/^/gm, '      ')}\n`);
      if (fatal) break;
    }
  }
  abortPowerOutright();
  collect();
  if (failed.length > 0) {
    console.error(`\nlegion e2e FAILED on ${os.type()} at ${failed.length} step(s):`);
    for (const { name, message } of failed) console.error(`  - ${name}: ${message.split('\n')[0]}`);
    if (skipped.length > 0) console.error(`${skipped.length} step(s) did not run.`);
    console.error(`Every call and its output is in ${path.join(artifacts, 'calls.json')}.`);
    process.exit(1);
  }
  console.log(`\nlegion e2e passed: ${steps.length - skipped.length} steps${skipped.length ? `, ${skipped.length} skipped as asked` : ''}.`);
}

// Said outright: a timer or a child left behind by a step would otherwise keep the run, and the
// runner it holds, waiting after the verdict.
if (isMain) {
  try {
    await main();
    process.exit(0);
  } catch (error) {
    abortPowerOutright();
    console.error(`legion e2e: the driver itself failed: ${redactSecrets(String(error?.stack ?? error))}`);
    process.exit(1);
  }
}
