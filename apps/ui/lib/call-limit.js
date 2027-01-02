// How long a machine may take to answer. app.js puts this around its link, so it holds for every
// call the interface makes, whichever screen makes it. Uploads have limits of their own.

import { isAnswerLost, outcomeUnknown, within } from './errors.js';

/** Questions and small changes, which are answered at once or not at all. */
const QUICK_MS = 30_000;
/**
 * Everything else, also a tool nobody put into a list here: ending the wait stops the work, so one
 * that is not known may take its time, but no screen waits for ever.
 */
const LONG_MS = 15 * 60_000;

/** Tools that change nothing, so they can be asked again. */
export const QUESTIONS = new Set([
  'agent.list',
  'audit.tail',
  'config.list',
  'config.read',
  'device.endpoint',
  'device.list',
  'device.roles',
  'ext.list',
  'ext.show',
  'fav.list',
  'fleet.discover',
  'fleet.list',
  'fleet.ping',
  'fs.find',
  'fs.grep',
  'fs.hash',
  'fs.list',
  'fs.manifest',
  'fs.read',
  'fs.stat',
  'fs.tags',
  'fs.thumb',
  'job.list',
  'job.logs',
  'job.status',
  'job.wait',
  'meta.doctor',
  'meta.tools',
  'meta.version',
  'meta.whoami',
  'power.status',
  'proj.discover',
  'proj.list',
  'proj.status',
  'svc.list',
  'svc.logs',
  'svc.status',
  'sync.bin',
  'sync.conflicts',
  'sync.list',
  'sync.status',
  'sys.info',
  'sys.procs',
  'token.list',
  'update.list',
  'update.read',
]);

/** Questions that search, count or ask other programs first. */
const SLOW_QUESTIONS = new Set([
  'agent.list',
  'fleet.discover',
  'fs.find',
  'fs.grep',
  'fs.hash',
  'fs.manifest',
  'fs.thumb',
  'meta.doctor',
  'proj.discover',
  'proj.status',
]);

const SMALL_CHANGES = new Set([
  'config.write',
  'device.invite',
  'device.remove',
  'device.set',
  'ext.define',
  'ext.remove',
  'fav.add',
  'fav.remove',
  'fav.set',
  'fleet.remove',
  'fs.edit',
  'fs.mkdir',
  'fs.write',
  'job.cancel',
  'power.cancel',
  'proj.add',
  'proj.remove',
  'sync.add',
  'sync.delete',
  'sync.pause',
  'sync.resolve',
  'sync.restore',
  'sync.resume',
  'sys.kill',
  'token.add',
  'token.remove',
]);

/** Work that is as long as what it is given. It ends by itself, or when the person stops it. */
const ENDLESS = new Set(['exec.run', 'fs.copy', 'fs.move', 'fs.transfer', 'job.wait', 'proj.clone', 'proj.pull', 'proj.run']);

const folderOf = (path) => String(path).replace(/[^\\/]*$/, '');

/** Milliseconds, or 0 for no limit. What tells how it goes while it runs (`onEvent`) has none. */
export function limitOf(tool, args = {}, { onEvent } = {}) {
  if (onEvent) return 0;
  const isRename = tool === 'fs.move' && folderOf(args?.from) === folderOf(args?.to);
  if (isRename || (tool === 'fs.transfer' && args?.background)) return QUICK_MS;
  if (ENDLESS.has(tool)) return 0;
  return SMALL_CHANGES.has(tool) || (QUESTIONS.has(tool) && !SLOW_QUESTIONS.has(tool)) ? QUICK_MS : LONG_MS;
}

/** The error `late` of a call that was given up on, which for a change leaves open what came of it. */
export const lateError = (tool, args, late) =>
  QUESTIONS.has(tool) || args?.dry_run ? late : { ...late, code: 'timeout', message: outcomeUnknown(late.machine), unsure: true };

/** `link`, with every question and every call to a machine ended when it takes too long. */
export function withLimits(link) {
  const quick = (name) =>
    typeof link[name] === 'function' && {
      [name]: (req) => within(QUICK_MS, req?.machine ?? req?.on, (signal) => link[name]({ ...req, signal }), req?.signal),
    };
  return {
    ...link,
    ...quick('tools'),
    ...quick('contentUrl'),
    async call(tool, args, options) {
      const ms = limitOf(tool, args, options || {});
      const on = typeof options?.on === 'string' && options.on !== 'all' ? options.on : null;
      try {
        if (!ms) return await link.call(tool, args, options);
        return await within(ms, on, (signal) => link.call(tool, args, { ...options, signal }), options?.signal);
      } catch (error) {
        // A connection that broke after the call was sent leaves as much open as silence does.
        const isLost = error?.silent || (error?.code === 'unreachable' && isAnswerLost(error));
        throw isLost ? lateError(tool, args, { ...error, machine: error.machine || on }) : error;
      }
    },
  };
}
