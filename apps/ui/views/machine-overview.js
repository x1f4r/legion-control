// Machine Overview: what the machine is doing now, the programs using it, and stopping them.

import { html, useEffect, useRef, useState } from '../vendor/preact-htm.js';
import { Meter, Notice, OlderMachineNote, Sheet } from './common.js';
import { ActivityRow } from './activity.js';
import {
  formatFriendlyRelativeTime,
  formatFriendlyUptime,
  formatMachineDetailSubtitle,
} from '../lib/activity.js';
import {
  formatBusyReasonLines,
  formatBytes,
  osLabel,
} from '../lib/format.js';
import {
  buildOverviewMeters,
  createOverviewPoller,
  formatOverviewStateLine,
  isOverviewBusy,
  selectBusyPrograms,
} from '../lib/machine-monitor.js';
import { isForegroundVisible, subscribeForegroundVisibility } from '../lib/resume.js';
import { routeHref } from '../lib/route.js';

function targetFor(machineName, nodeName) {
  return machineName || nodeName || undefined;
}

// ── Program detail and Stop / Force stop sheet ───────────────────────────────────────────────

function ProgramSheet({ program, machine, on, link, capsStore = null, canKill, technical, onStopped, onClose }) {
  const [step, setStep] = useState('detail'); // 'detail' | 'confirm' | 'stopping' | 'still_running' | 'refused'
  const [stillTargets, setStillTargets] = useState([]);
  const [refusals, setRefusals] = useState([]);
  const [error, setError] = useState(null);

  if (!program) return null;

  const isSelf = Boolean(program.self);
  const title = program.count > 1 ? `${program.name} × ${program.count}` : program.name;
  const members = Array.isArray(program.members) ? program.members : [];
  const pidList = members.map((m) => m.pid).filter((p) => Number.isFinite(p));
  const verifiedTargets = members
    .filter((m) => Number.isFinite(m.pid) && typeof m.start_time === 'string' && m.start_time)
    .map((m) => ({ pid: m.pid, start_time: m.start_time }));

  async function sendStop(targets, force) {
    setStep('stopping');
    setError(null);
    setRefusals([]);
    try {
      const args =
        targets.length > 0
          ? { targets, force }
          : { pid: pidList[0], force };
      const res = capsStore
        ? (await capsStore.call('sys.kill', args, { on })).value
        : await link.call('sys.kill', args, { on });
      const items = Array.isArray(res?.results) ? res.results : [];
      if (items.length === 0) {
        if (res?.stopped === false) {
          setStillTargets(targets);
          setStep('still_running');
        } else {
          if (onStopped) onStopped();
          onClose();
        }
        return;
      }

      const targetByPid = new Map(targets.map((t) => [t.pid, t]));
      const remaining = [];
      const refusedMsgs = [];
      const seenMsg = new Set();
      for (const item of items) {
        if (item.status === 'still_running') {
          const matched = targetByPid.get(item.pid);
          if (matched) remaining.push(matched);
        } else if (item.status === 'refused') {
          const msg = item.message || 'This program could not be stopped.';
          if (!seenMsg.has(msg)) {
            seenMsg.add(msg);
            refusedMsgs.push(msg);
          }
        }
      }

      if (remaining.length > 0) {
        setStillTargets(remaining);
        setRefusals(refusedMsgs);
        setStep('still_running');
      } else if (refusedMsgs.length > 0) {
        setRefusals(refusedMsgs);
        setStep('refused');
      } else {
        if (onStopped) onStopped();
        onClose();
      }
    } catch (err) {
      setError(err);
      setStep(force ? 'still_running' : 'detail');
    }
  }

  return html`
    <${Sheet} title=${title} onClose=${onClose}>
      ${step === 'confirm'
        ? html`
            <p>Stop ${program.name} on ${machine.name}? Anything unsaved in it is lost.</p>
            <div class="actions">
              <button type="button" class="btn" onClick=${() => setStep('detail')}>Cancel</button>
              <button
                type="button"
                class="btn danger full"
                onClick=${() => sendStop(verifiedTargets, false)}
              >
                Stop ${program.name}
              </button>
            </div>
          `
        : html`
            <div class="list">
              <dl class=${technical ? 'kv' : 'kv plain'}>
                <dt>${technical ? 'cpu' : 'Processor'}</dt>
                <dd>
                  ${technical
                    ? `${Math.round(program.wholeCpuPct)}% (${program.cpu_pct}% across cores)`
                    : `${Math.round(program.wholeCpuPct)}%`}
                </dd>
                <dt>${technical ? 'memory' : 'Memory'}</dt>
                <dd>
                  ${formatBytes(program.memory)}
                  ${program.memPct >= 1 ? ` (${Math.round(program.memPct)}%)` : ''}
                </dd>
                ${program.gpuMemBytes > 0
                  ? html`
                      <dt>${technical ? 'gpu_memory' : 'Graphics memory'}</dt>
                      <dd>${formatBytes(program.gpuMemBytes)}</dd>
                    `
                  : null}
                ${program.earliestStartTime
                  ? html`
                      <dt>${technical ? 'started' : 'Running since'}</dt>
                      <dd>${formatFriendlyRelativeTime(program.earliestStartTime)}</dd>
                    `
                  : null}
                ${program.user
                  ? html`
                      <dt>${technical ? 'user' : 'Running as'}</dt>
                      <dd>${program.user}</dd>
                    `
                  : null}
                ${technical && program.cmd
                  ? html`
                      <dt>command</dt>
                      <dd>${program.cmd}</dd>
                    `
                  : null}
                ${technical && pidList.length > 0
                  ? html`
                      <dt>pids</dt>
                      <dd>
                        ${pidList.join(', ')}
                        ${program.more > 0 ? ` (+${program.more} more)` : ''}
                      </dd>
                    `
                  : null}
              </dl>
            </div>

            ${error ? html`<${Notice} error=${error} />` : null}

            ${refusals.map(
              (msg, idx) => html`
                <div class="notice bad" key=${idx} role="status">
                  <strong>${msg}</strong>
                </div>
              `,
            )}

            ${step === 'still_running'
              ? html`
                  <div class="notice" role="status">
                    <strong>${program.name} is still running.</strong>
                    <span>It did not stop on its own. You can force it to stop now.</span>
                  </div>
                `
              : null}

            ${isSelf
              ? html`
                  <div class="notice neutral" role="status">
                    <strong>Legion cannot stop this program.</strong>
                    <span>Legion is running inside it.</span>
                  </div>
                  <div class="actions">
                    <button type="button" class="btn full" onClick=${onClose}>Close</button>
                  </div>
                `
              : !canKill
                ? html`
                    <div class="notice neutral" role="status">
                      <strong>Stopping programs is not allowed on this device.</strong>
                    </div>
                    <div class="actions">
                      <button type="button" class="btn full" onClick=${onClose}>Close</button>
                    </div>
                  `
                : step === 'still_running'
                  ? html`
                      <div class="actions">
                        <button type="button" class="btn" onClick=${onClose}>Close</button>
                        <button
                          type="button"
                          class="btn danger full"
                          onClick=${() => sendStop(stillTargets, true)}
                        >
                          Force stop
                        </button>
                      </div>
                    `
                  : step === 'refused'
                    ? html`
                        <div class="actions">
                          <button type="button" class="btn full" onClick=${onClose}>Close</button>
                        </div>
                      `
                    : html`
                        <div class="actions">
                          <button
                            type="button"
                            class="btn"
                            disabled=${step === 'stopping'}
                            onClick=${onClose}
                          >
                            Close
                          </button>
                          <button
                            type="button"
                            class="btn danger full"
                            disabled=${step === 'stopping' || (verifiedTargets.length === 0 && pidList.length === 0)}
                            onClick=${() => setStep('confirm')}
                          >
                            ${step === 'stopping' ? 'Stopping…' : 'Stop'}
                          </button>
                        </div>
                      `}
          `}
    <//>
  `;
}

// ── Overview tab ─────────────────────────────────────────────────────────────────────────────

export function OverviewTab({
  machine,
  nodeInfo,
  link,
  capsStore = null,
  allowedSet,
  technical,
  wide,
  hideWideChrome = false,
  wakePending,
  onRegisterRefresh = null,
  onEnsureAwake,
  onStopJob,
  onRefreshFleet,
  onUpdateMachineSys,
}) {
  const [, setCapsRev] = useState(0);
  const [liveSys, setLiveSys] = useState(() => machine.sys || null);
  const [liveProcs, setLiveProcs] = useState(null);
  const [stale, setStale] = useState(false);
  const [selectedProgram, setSelectedProgram] = useState(null);
  const pollerRef = useRef(null);
  const on = targetFor(machine.name, nodeInfo?.node);

  useEffect(() => {
    if (!capsStore || !machine?.reachable || !machine?.name) return undefined;
    const unsub = capsStore.subscribe(() => setCapsRev((n) => n + 1));
    capsStore.ensure(machine.name).catch(() => {});
    return unsub;
  }, [capsStore, machine?.name, machine?.reachable]);

  useEffect(() => {
    setLiveSys(machine.sys || null);
  }, [machine.name, machine.sys]);

  useEffect(() => {
    setLiveProcs(null);
    setSelectedProgram(null);
    setStale(false);
    if (!machine.reachable || !link) return undefined;

    let mounted = true;
    const poller = createOverviewPoller({
      isVisible: () => isForegroundVisible(link),
      onStaleChange(nextStale) {
        if (mounted) setStale(nextStale);
      },
      async fetchTick() {
        if (capsStore && !capsStore.isKnown(machine.name)) {
          await capsStore.ensure(machine.name).catch(() => null);
          if (!mounted) return false;
        }
        const supportsGroupProcs = capsStore
          ? capsStore.acceptsArg(machine.name, 'sys.procs', 'group')
          : true;

        const infoCall = capsStore
          ? capsStore.call('sys.info', {}, { on }).then((r) => r.value)
          : link.call('sys.info', {}, { on });
        const procsCall = supportsGroupProcs
          ? capsStore
            ? capsStore.call('sys.procs', { group: true, limit: 12 }, { on }).then((r) => r.value)
            : link.call('sys.procs', { group: true, limit: 12 }, { on })
          : Promise.resolve(null);

        const [sysRes, procsRes] = await Promise.allSettled([infoCall, procsCall]);
        if (!mounted) return false;
        let gotAny = false;
        if (sysRes.status === 'fulfilled' && sysRes.value) {
          gotAny = true;
          setLiveSys(sysRes.value);
          if (typeof onUpdateMachineSys === 'function') {
            onUpdateMachineSys(machine.name, sysRes.value);
          }
        }
        if (supportsGroupProcs && procsRes.status === 'fulfilled' && Array.isArray(procsRes.value?.procs)) {
          gotAny = true;
          setLiveProcs(procsRes.value.procs);
        }
        return gotAny;
      },
    });
    pollerRef.current = poller;
    poller.start({ immediate: true });

    const unsubVis = subscribeForegroundVisibility(link, () => poller.onVisibilityChange());
    return () => {
      mounted = false;
      poller.stop();
      pollerRef.current = null;
      unsubVis();
    };
  }, [machine.name, machine.reachable, link, capsStore, on]);

  useEffect(() => {
    if (typeof onRegisterRefresh !== 'function' || wide) return undefined;
    return onRegisterRefresh(async () => {
      await Promise.all([
        pollerRef.current ? pollerRef.current.refreshNow() : Promise.resolve(),
        onRefreshFleet ? onRefreshFleet() : Promise.resolve(),
      ]);
    });
  }, [onRegisterRefresh, wide, onRefreshFleet, machine.name, machine.reachable]);

  if (machine.status === 'asking' || machine.asking) {
    return html`<div class="empty">Checking ${machine.name}…</div>`;
  }

  if (!machine.reachable) {
    const sub = formatMachineDetailSubtitle(machine, Date.now(), { wakePending });
    const canWake = !wakePending && machine.canWake && allowedSet?.has('power.wake');
    return html`
      <div>
        <div class="notice">
          <strong>${wakePending ? `${machine.name} is waking up.` : `${machine.name} is off.`}</strong>
          <span>
            ${wakePending
              ? sub
              : `${sub !== 'Off' ? `${sub}. ` : ''}${
                  canWake
                    ? 'You can switch it on from here.'
                    : machine.canWake
                      ? 'This device is not allowed to wake machines.'
                      : 'Wake-on-LAN is not set up for this machine.'
                }`}
          </span>
        </div>
        ${canWake
          ? html`
              <div class="actions">
                <button
                  type="button"
                  class="btn primary"
                  onClick=${() => {
                    if (onEnsureAwake) {
                      onEnsureAwake(machine, { kind: 'wake', immediate: true, forgettable: true });
                    }
                  }}
                >
                  Wake ${machine.name}
                </button>
              </div>
            `
          : null}
      </div>
    `;
  }

  const sys = liveSys || machine.sys;
  const meters = buildOverviewMeters(sys, { technical });
  const busyPrograms = selectBusyPrograms(liveProcs || [], sys);
  const runningJobs = Array.isArray(machine.jobs) ? machine.jobs : [];
  const canCancel = allowedSet ? allowedSet.has('job.cancel') : true;
  const canKill = allowedSet ? allowedSet.has('sys.kill') : true;
  const activeBusy = isOverviewBusy(sys);
  const stateLine = formatOverviewStateLine(sys);

  const busyReasonLines = formatBusyReasonLines(machine.busyReasons);
  const busySummary = machine.busy
    ? busyReasonLines.length > 0
      ? null
      : machine.runningJobs > 0
        ? `${machine.runningJobs} ${machine.runningJobs === 1 ? 'thing' : 'things'} running`
        : 'Busy'
    : machine.busyState === 'unmonitored'
      ? 'Not monitored'
      : 'Idle';

  const systemLine = [
    sys?.os?.family ? osLabel(sys.os.family) : null,
    technical ? sys?.os?.kernel || sys?.os?.version : sys?.os?.version || null,
    technical && sys?.os?.arch ? `· ${sys.os.arch}` : null,
  ]
    .filter(Boolean)
    .join(' ')
    .replace(' ·', ' ·');

  const capsEntry = capsStore && machine?.name ? capsStore.get(machine.name) : null;
  const missingFeatures = capsStore && machine?.name ? capsStore.missingFeatures(machine.name) : [];
  const capsKnown = capsStore ? capsStore.isKnown(machine.name) : true;
  const canGroupProcs = capsStore ? capsKnown && capsStore.acceptsArg(machine.name, 'sys.procs', 'group') : true;
  const canKillTargets = capsStore ? capsKnown && capsStore.acceptsArg(machine.name, 'sys.kill', 'targets') : true;

  const hasAboutRows =
    Boolean(systemLine) ||
    busyReasonLines.length > 0 ||
    (technical && (sys?.uptime_s != null || Boolean(machine.version) || Boolean(busySummary)));

  return html`
    <div>
      ${wide && !hideWideChrome
        ? html`
            <div class=${stale ? 'machine-state stale-values' : 'machine-state'}>
              <span class=${activeBusy ? 'dot busy' : 'dot'} aria-hidden="true"></span>
              <span>${stateLine}</span>
            </div>
          `
        : null}

      ${missingFeatures.length > 0
        ? html`
            <${OlderMachineNote}
              machine=${machine.name}
              version=${capsEntry?.version || machine.version || null}
              build=${capsEntry?.build || machine.build || null}
              missing=${missingFeatures}
              technical=${technical}
            />
          `
        : null}

      ${meters.length > 0
        ? html`
            ${!(wide && hideWideChrome && missingFeatures.length === 0)
              ? html`<p class="label">Health</p>`
              : null}
            <div class=${stale ? 'list stale-values' : 'list'}>
              ${meters.map(
                (m) => html`
                  <div class=${m.amber ? 'gauge warn' : 'gauge'} key=${m.id}>
                    <header>
                      <span>
                        ${m.label}
                        ${m.subLabel ? html` <span class="mono dim">${m.subLabel}</span>` : null}
                      </span>
                      <span>${m.detail}</span>
                    </header>
                    <${Meter} value=${m.pct} level=${m.amber ? 'warn' : ''} />
                  </div>
                `,
              )}
            </div>
          `
        : null}

      ${canGroupProcs
        ? html`
            <p class="label">Using it now</p>
            <div class=${stale ? 'list stale-values' : 'list'}>
              ${liveProcs === null
                ? html`
                    <div class="row off">
                      <span class="body"><span class="sub">Checking…</span></span>
                    </div>
                  `
                : busyPrograms.length === 0
                  ? html`
                      <div class="row off">
                        <span class="body"><span class="sub">Nothing much is running.</span></span>
                      </div>
                    `
                  : busyPrograms.map(
                      (prog) => html`
                        <button
                          type="button"
                          class="row"
                          key=${`${prog.name}:${prog.user || ''}`}
                          onClick=${() => setSelectedProgram(prog)}
                        >
                          <span class="body">
                            <span class="title">
                              ${prog.name}
                              ${prog.count > 1 ? html`<span class="proc-count">× ${prog.count}</span>` : null}
                            </span>
                            <span class="sub">${prog.primaryText}</span>
                          </span>
                          <span class="chev" aria-hidden="true">›</span>
                        </button>
                      `,
                    )}
            </div>
          `
        : null}
      ${runningJobs.length > 0
        ? html`
            <p class="label">Running now</p>
            <div class="list">
              ${runningJobs.map(
                (job) => html`
                  <${ActivityRow}
                    key=${job.id}
                    job=${{ ...job, machine: machine.name }}
                    href=${routeHref({
                      section: 'machines',
                      machine: machine.name,
                      tab: 'activity',
                      jobId: job.id,
                    })}
                    includeMachine=${false}
                    technical=${technical}
                    canCancel=${canCancel}
                    onStop=${onStopJob}
                  />
                `,
              )}
            </div>
          `
        : null}

      ${hasAboutRows
        ? html`
            <p class="label">About</p>
            <div class="list">
              <dl class=${technical ? 'kv' : 'kv plain'}>
                ${systemLine
                  ? html`
                      <dt>${technical ? 'system' : 'System'}</dt>
                      <dd>${systemLine}</dd>
                    `
                  : null}
                ${technical && sys?.uptime_s != null
                  ? html`
                      <dt>up</dt>
                      <dd>${formatFriendlyUptime(sys.uptime_s)}</dd>
                    `
                  : null}
                ${technical && machine.version
                  ? html`
                      <dt>legion</dt>
                      <dd>${machine.version}</dd>
                    `
                  : null}
                ${busyReasonLines.length > 0
                  ? html`
                      <dt>${technical ? 'busy' : 'Busy'}</dt>
                      <dd class="allows-lines">
                        ${busyReasonLines.map((line, i) => html`<span key=${i}>${line}</span>`)}
                      </dd>
                    `
                  : technical
                    ? html`
                        <dt>busy</dt>
                        <dd>${busySummary}</dd>
                      `
                    : null}
              </dl>
            </div>
          `
        : null}

      ${selectedProgram
        ? html`
            <${ProgramSheet}
              program=${selectedProgram}
              machine=${machine}
              on=${on}
              link=${link}
              capsStore=${capsStore}
              canKill=${canKill && canKillTargets}
              technical=${technical}
              onStopped=${() => pollerRef.current?.refreshNow()}
              onClose=${() => setSelectedProgram(null)}
            />
          `
        : null}
    </div>
  `;
}
