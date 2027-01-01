// Mock answers for the screens in views/manage, shaped like the real tools' results.
//   calm   - nothing to settle: every check passes, settings are the same, every version is newest
//   spread - studio has newer roles and devices, pi older roles, other favourites and a name of its own
//   slowly - these tools answer after a second and a half, to see the first load

const isoAgo = (sec) => new Date(Date.now() - sec * 1000).toISOString();
const isoIn = (sec) => new Date(Date.now() + sec * 1000).toISOString();

const tool = (name, effect, description, properties = {}, required = []) => ({
  name,
  effect,
  description,
  input_schema: { type: 'object', properties, ...(required.length ? { required } : {}) },
});
const text = (description) => ({ type: 'string', description });
const flag = (description) => ({ type: 'boolean', default: false, description });
const names = (description) => ({ type: 'array', items: { type: 'string' }, description });

const AGENTS = { type: 'string', enum: ['claude', 'codex', 'antigravity', 'opencode'], description: 'Which agent.' };
const EFFECTS = ['read', 'write', 'exec', 'destroy', 'power', 'admin'];

// Replaces a tool of the same name in the mock's list, or adds it.
export const MANAGE_TOOLS = [
  tool('agent.add', 'admin', 'Register Legion with an AI coding agent using the agent\'s own CLI.', {
    agent: AGENTS,
    as: text('Principal every call from this agent acts as.'),
    compact: { type: 'boolean', default: true, description: 'Expose four meta-tools instead of every tool.' },
    allow_owner: flag('Allow registering the agent as owner.'),
    dry_run: flag('Return the command without running it.'),
  }, ['agent', 'as']),
  tool('agent.list', 'admin', 'Check each known AI coding agent on this machine.'),
  tool('agent.remove', 'admin', 'Remove Legion from an AI coding agent.', { agent: AGENTS, dry_run: flag('Return the command without running it.') }, ['agent']),
  tool('ext.define', 'admin', 'Define or replace an extension tool in tools.d.', {
    name: text('Tool name as family.verb.'),
    description: text('What the tool does.'),
    effect: { type: 'string', enum: EFFECTS, description: 'What the tool can do to the machine.' },
    run: names('Exact program and arguments.'),
    cmd: text('Command line for the platform shell.'),
    params: { type: 'object', description: 'Parameters the tool accepts.' },
    timeout_s: { type: 'number', description: 'Seconds before the command is stopped.' },
    cwd: text('Working directory.'),
    replace: flag('Overwrite an existing extension.'),
  }, ['name', 'description', 'effect']),
  tool('ext.list', 'read', 'List extension tools loaded from tools.d.'),
  tool('ext.remove', 'admin', 'Remove an extension tool.', { name: text('The tool\'s name.') }, ['name']),
  tool('ext.show', 'read', 'Show one extension tool\'s definition.', { name: text('The tool\'s name.') }, ['name']),
  tool('fleet.add', 'admin', 'Add or replace a machine entry in fleet.toml.', {
    name: text('Machine name.'),
    ssh: text('SSH target accepted by the system ssh client.'),
    via: text('Relay machine in fleet.toml.'),
    program: text('Remote legion binary name or path.'),
    os: { type: 'string', enum: ['unix', 'windows'], description: 'Operating system hint.' },
    mac: text('Hardware MAC address for waking the machine.'),
    wake_via: names('Helper machines that can wake this machine.'),
  }, ['name']),
  tool('fleet.discover', 'read', 'Discover peer machines from Tailscale.', { add: flag('Add every addable machine.') }),
  tool('fleet.install', 'admin', 'Install or upgrade Legion on a machine over ssh.', {
    machine: text('Name of the machine in fleet.toml.'),
    version: text('Release version to install.'),
    dry_run: flag('Report what would be copied.'),
  }, ['machine']),
  tool('fleet.remove', 'admin', 'Remove a machine entry from fleet.toml.', { name: text('Name of the machine.') }, ['name']),
  tool('fleet.sync', 'admin', 'Compare, push, or pull shared configuration documents across machines.', {
    machines: names('Machines to sync with.'),
    documents: names('Shared documents to sync.'),
    direction: { type: 'string', enum: ['status', 'push', 'pull'], default: 'status', description: 'Which way.' },
    from: text('Source machine to pull from.'),
    force: flag('Overwrite conflicts.'),
    dry_run: flag('Report what would happen.'),
  }),
  tool('fs.grep', 'read', 'Search text files for a regular expression.', {
    path: text('File or directory to search.'),
    pattern: text('Regular expression pattern.'),
    glob: text('Glob filter.'),
    ignore_case: flag('Match without distinguishing letter case.'),
    limit: { type: 'integer', default: 100, minimum: 1, maximum: 1000, description: 'Maximum number of matches.' },
  }, ['path', 'pattern']),
  tool('meta.doctor', 'read', 'Check that this node is healthy.', {
    only: { type: 'string', enum: ['health', 'setup'], description: 'Run only one group of checks.' },
    quick: flag('Skip checking whether remote machines answer.'),
    acknowledge: text('Acknowledge a recorded health failure.'),
  }),
  tool('meta.update', 'admin', 'Replace this node\'s legion binary with a signed release.', {
    version: text('Release version to install.'),
    dry_run: flag('Report what would be replaced.'),
    allow_downgrade: flag('Permit an older version.'),
  }),
  tool('proj.add', 'write', 'Record a project in projects.toml, or change one.', {
    name: text('The project\'s name.'),
    path: text('Where it lives on this machine.'),
    repo: text('Where proj.clone fetches it from.'),
    description: text('One line saying what it is.'),
  }, ['name']),
  tool('proj.discover', 'read', 'Find git working trees under a directory.', {
    root: text('The directory to search.'),
    max_depth: { type: 'integer', minimum: 0, maximum: 6, description: 'How many levels to look.' },
    add: flag('Record the ones not yet listed.'),
  }, ['root']),
  tool('proj.remove', 'write', 'Forget where a project lives on this machine.', {
    name: text('The project\'s name.'),
    everywhere: flag('Forget it on every machine.'),
  }, ['name']),
  tool('token.add', 'admin', 'Make a bearer token for legion serve, standing for one principal in policy.toml.', {
    name: text('Token name.'),
    principal: text('Principal name.'),
    expires_days: { type: 'integer', minimum: 0, description: 'Days until expiry.' },
    allow_owner: flag('Allow a token for the owner role.'),
  }, ['name', 'principal']),
  tool('token.list', 'admin', 'List the tokens legion serve accepts.'),
  tool('token.remove', 'admin', 'Remove a token.', { name: text('The token\'s name.') }, ['name']),
];

export function withManageTools(list) {
  const mine = new Map(MANAGE_TOOLS.map((t) => [t.name, t]));
  const replaced = list.map((t) => mine.get(t.name) || t);
  const have = new Set(list.map((t) => t.name));
  return [...replaced, ...MANAGE_TOOLS.filter((t) => !have.has(t.name))].sort((a, b) => (a.name < b.name ? -1 : 1));
}

/** What policy.toml says on every machine until something is written to it. */
export const MOCK_POLICY = [
  'default = "nobody"',
  '',
  '[principals.phone]',
  'role = "operator"',
  '',
  '[principals."token:work-laptop"]',
  'role = "operator"',
  '',
  '[principals."agent:codex"]',
  'role = "observer"',
  '',
  '[roles.observer]',
  'allow = ["effect:read"]',
  '',
  '[roles.editor]',
  'allow = ["effect:read", "effect:write"]',
  '',
  '[roles.operator]',
  'allow = ["effect:read", "effect:write", "effect:exec", "effect:power"]',
  '',
].join('\n');

const check = (id, group, name, detail, extra = {}) => ({ id, group, name, ok: true, detail, ...extra });

const FILES = {
  tower: [
    ['/home/me/projects/website/src/nav.js', [12, 40, 41, 77], (w) => `const label = pick('${w}', tabs);`],
    ['/home/me/projects/website/README.md', [3], (w) => `How the ${w} is put together, and where each part lives.`],
    ['/home/me/Documents/a-rather-long-name-for-a-note-about-the-plans-for-next-spring.md', [18, 19], (w) => `- ask about the ${w} before the end of the month, and about everything that goes with it`],
  ],
  studio: [['/home/me/projects/legion/docs/notes.md', [7], (w) => `The ${w} moved to another machine.`]],
};

export function createMockManage({ machines, flags, activeNodeRef }) {
  const calm = flags.has('calm');
  const versions = Object.fromEntries(Object.keys(machines).map((m) => [m, '0.1.0']));
  const servesAgain = new Set();
  const cleared = new Set();
  const policies = new Map();
  const added = new Map();
  const removed = new Set();
  const edited = new Map();
  const agents = {
    tower: { claude: 'yes', codex: 'no', antigravity: 'unknown', opencode: 'no' },
    studio: { claude: 'no', codex: 'no' },
  };
  const tokens = {
    tower: [
      { name: 'work-laptop', principal: 'token:work-laptop', created: isoAgo(86400 * 40), expires: isoIn(86400 * 12), expired: false },
      { name: 'old-tablet', principal: 'phone', created: isoAgo(86400 * 400), expires: isoAgo(86400 * 35), expired: true },
    ],
    studio: [{ name: 'dashboard', principal: 'owner', created: isoAgo(86400 * 3), expired: false }],
  };
  if (calm) for (const m of Object.keys(tokens)) delete tokens[m];
  const custom = {
    tower: calm
      ? []
      : [
          { name: 'custom.free_the_gpu', description: 'Stops whatever holds graphics memory.', effect: 'exec', cmd: 'systemctl --user stop render.service', params: {} },
          { name: 'site.publish', description: 'Builds the website and puts it online.', effect: 'write', cmd: './publish.sh "$LEGION_ARG_BRANCH"', params: { branch: { type: 'string', required: true } }, cwd: '~/projects/website' },
        ],
  };
  const gitFolders = {
    tower: [
      ['/home/me/projects/website', 'website', 'https://git.example/me/website.git'],
      ['/home/me/projects/recipes', 'recipes', 'https://git.example/me/recipes.git'],
      ['/home/me/projects/scratch', 'scratch', null],
    ],
  };
  const sync = new Map();
  if (!calm) {
    sync.set('pi', { 'projects.toml': 'changed_here', 'devices.toml': 'only_here' });
    sync.set('studio', { 'policy.toml': 'both', 'tools.d/custom.free_the_gpu.toml': 'only_here', 'fleet.toml': 'changed_there' });
  }
  // By machine, the name it got from its computer. Any push gives it the name of the list instead.
  const unnamed = new Map();
  if (flags.has('spread')) {
    sync.clear();
    sync.set('pi', { 'favorites.toml': 'both', 'policy.toml': 'changed_here' });
    sync.set('studio', { 'policy.toml': 'changed_there', 'devices.toml': 'changed_there' });
    unnamed.set('pi', 'raspberrypi');
  }
  const DOCS = ['devices.toml', 'favorites.toml', 'fleet.toml', 'policy.toml', 'projects.toml'];
  const silent = (machine) => ({
    code: 'unreachable',
    message: `Could not open a legion session on ${machine}: the connection closed before hello (exit status 127).`,
    hint: 'Remote stderr: sh: legion: not found',
    machine,
  });

  function checks(name) {
    const list = [
      check('config.dir', 'health', 'configuration directory', '/home/me/.config/legion exists and is readable.'),
      check('install', 'setup', 'installation', 'Installed at /home/me/.local/bin/legion as a standalone binary.'),
      check('policy.exec', 'setup', 'policy exec roles', 'Role operator allows `exec` tools, so it is as strong as the account.', {
        warning: true,
        hint: 'Only assign roles with `exec` to principals you trust with the whole account.',
      }),
      check('disk', 'health', 'storage', '/ has 2.6 TB free of 2.8 TB.'),
      check('clock', 'health', 'clock', 'The clock is kept by a time service.'),
      check('seal', 'health', 'sealed connections', 'This machine can take sealed connections.'),
    ];
    const put = (c) => {
      const at = list.findIndex((x) => x.id === c.id);
      if (at >= 0) list[at] = c;
      else list.push(c);
    };
    if (calm) return list;
    if (name === 'tower' && !servesAgain.has(name)) {
      put(check('serve', 'health', 'browser access', 'legion-serve.service is enabled but not running (failed).', {
        warning: true,
        hint: 'Start it with `systemctl --user start legion-serve.service`.',
        fix: { kind: 'start_serve', allowed: true },
      }));
    }
    if (name === 'pi') {
      put(check('disk', 'health', 'storage', '/ is full (38 MB free of 128 GB) and holds Legion\'s state directory.', {
        ok: false,
        hint: 'Free up space on /, or move data to another disk.',
      }));
      if (versions.pi === '0.1.0') {
        put(check('update', 'health', 'legion version', 'Legion 0.2.0 is stored here and newer than this one.', {
          warning: true,
          hint: 'Run `legion meta.update`.',
          fix: { kind: 'update', allowed: true },
        }));
      }
      if (!cleared.has(name)) {
        put(check('devices.rollback', 'health', 'config rollback failures', 'A change to the paired devices could not be undone after it failed.', {
          ok: false,
          hint: 'Compare `policy.toml` and `devices.toml`, then run `legion meta.doctor acknowledge=devices-rollback`.',
        }));
      }
    }
    if (name === 'studio') {
      put(check('clock', 'health', 'clock', 'The system clock is not synchronised by a time service.', {
        warning: true,
        hint: 'Turn on automatic time in the system settings.',
      }));
    }
    return list;
  }

  function history(name) {
    const entry = (sec, toolName, args, more = {}) => ({
      time: isoAgo(sec),
      principal: 'owner',
      door: 'ssh',
      device: 'My phone',
      tool: toolName,
      target: name,
      outcome: 'ok',
      duration: 0.04,
      args,
      ...more,
    });
    const look = Array.from({ length: 12 }, (_, i) => entry(30 + i * 15, 'sys.info', {}));
    if (name === 'pi') {
      return [entry(5400, 'svc.restart', { name: 'sshd.service', scope: 'system' }), entry(90000, 'fs.write', { path: '/srv/notes/today.md', content: '<1.2 KB>' })];
    }
    if (name !== 'tower') return [];
    return [
      entry(200000, 'power.restart', { into: 'windows' }),
      entry(99000, 'token.add', { name: 'work-laptop', principal: 'token:work-laptop' }, { device: undefined, door: 'cli' }),
      entry(8000, 'fs.remove', { path: '/home/me/Downloads/old' }, { principal: 'agent:claude', door: 'mcp', device: undefined, outcome: 'denied', message: 'agent:claude may not use fs.remove: its role editor does not allow effect:destroy.' }),
      ...Array.from({ length: 7 }, (_, i) => entry(7000 - i * 20, 'exec.run', { cmd: 'npm test' }, { principal: 'agent:claude', door: 'mcp', device: undefined, duration: 14.2 })),
      entry(3000, 'svc.restart', { name: 'backup-nightly.service' }, { outcome: 'failed', message: 'backup-nightly.service did not start.' }),
      entry(1200, 'fs.move', { from: '/home/me/Downloads/IMG_4012.JPG', to: '/home/me/Photos/2026/IMG_4012.JPG' }),
      ...look.reverse(),
    ];
  }

  function syncStatus(peers) {
    const results = {};
    for (const m of peers) {
      const known = sync.get(m) || {};
      if (!machines[m]?.reachable) {
        results[m] = Object.fromEntries(DOCS.map((d) => [d, { status: 'error', error: silent(m) }]));
      } else {
        results[m] = Object.fromEntries([...new Set([...DOCS, ...Object.keys(known)])].map((d) => [d, { status: known[d] || 'same' }]));
      }
    }
    return results;
  }

  const fail = (code, message, machine, hint = null) => {
    throw { code, message, hint, machine };
  };

  const policyOf = (name) => policies.get(name) ?? MOCK_POLICY;
  const hashOf = (text) => `blake3:mock${text.length}-${[...text].reduce((sum, c) => (sum * 31 + c.charCodeAt(0)) % 1e9, 7)}`;
  function mustKnow(name, principal) {
    if (principal === 'owner' || policyOf(name).includes(`[principals."${principal}"]`) || policyOf(name).includes(`[principals.${principal}]`)) return;
    fail('not_found', `policy.toml does not name ${principal}, so a token for it could do nothing.`, name);
  }

  /** Copies documents one way as a real node does: what came in differs from every other machine next. */
  function copy(results, peers, { direction, documents, force, dry_run: dry }) {
    const merged = ['devices.toml', 'favorites.toml'];
    for (const m of peers) {
      for (const d of Object.keys(results[m])) {
        const was = results[m][d].status;
        if (documents && !documents.includes(d)) delete results[m][d];
        else if (window.__LEGION_MOCK_FAIL_TOOLS__?.includes(`${m}:${d}`)) results[m][d] = { status: 'error', error: { code: 'denied', message: `${m} refused it.`, hint: null, machine: m } };
        else if (was === 'both' && !force && !merged.includes(d)) results[m][d] = { status: 'conflict', detail: 'Changed on both machines.' };
        else if (was === 'changed_there' && direction === 'push' && !force && !merged.includes(d)) results[m][d] = { status: 'conflict', detail: 'Changed there.' };
        else if (!['same', 'error'].includes(was)) {
          results[m][d] = { status: direction === 'push' ? 'pushed' : 'pulled' };
          if (dry) continue;
          const left = { ...sync.get(m) };
          delete left[d];
          // A push of the device list does not bring the other one's devices here, nor does a pull send any.
          if (d === 'devices.toml' && direction === 'push' && ['both', 'changed_there'].includes(was)) left[d] = 'changed_there';
          if (merged.includes(d) && direction === 'pull' && was === 'both') left[d] = 'changed_here';
          sync.set(m, left);
          if (direction !== 'pull') continue;
          for (const other of Object.keys(machines)) {
            if (other !== m && other !== activeNodeRef() && !sync.get(other)?.[d]) sync.set(other, { ...sync.get(other), [d]: 'changed_here' });
          }
        }
      }
    }
  }

  function nodeNames(peers, { direction, dry_run: dry }) {
    const names = {};
    for (const m of peers) {
      const reported = unnamed.get(m);
      if (!reported || !machines[m]?.reachable) continue;
      names[m] = { status: direction === 'push' ? 'set' : 'name_mismatch', expected: m, reported, source: 'host' };
      if (direction === 'push' && !dry) unnamed.delete(m);
    }
    return Object.keys(names).length ? { node_names: names } : {};
  }

  /** `undefined` leaves the call to the rest of the mock. */
  function answer(name, toolName, args = {}) {
    switch (toolName) {
      case 'meta.version':
        return versions[name] && versions[name] !== '0.1.0'
          ? { name: 'legion', version: versions[name], build: 'mock11111111', protocol: 1, node: name, os: machines[name].sys.os.family, arch: machines[name].sys.os.arch }
          : undefined;
      case 'meta.doctor': {
        if (args.acknowledge) cleared.add(name);
        const list = checks(name);
        return { ok: list.every((c) => c.ok), node: name, now: isoAgo(0), legion: { version: versions[name], sequence: 42, install: 'standalone' }, checks: list };
      }
      case 'meta.update': {
        if (name === 'studio' && !calm) {
          throw {
            code: 'unsupported',
            message: 'Cannot self-update /usr/bin/legion: this legion installation is managed by deb (apt).',
            hint: 'Upgrade the package with apt instead.',
            details: { managed_by: 'deb', path: '/usr/bin/legion' },
            machine: name,
          };
        }
        const before = versions[name];
        const next = calm ? before : '0.2.0';
        if (!args.dry_run) versions[name] = next;
        return { previous_version: before, installed_version: next, target: 'x86_64-unknown-linux-musl', path: '/home/me/.local/bin/legion', dry_run: Boolean(args.dry_run), updated: !args.dry_run };
      }
      case 'svc.start':
        if (args.name !== 'legion-serve.service') return undefined;
        servesAgain.add(name);
        return { name: args.name, state: 'running' };
      case 'audit.tail':
        return { entries: history(name).slice(-(args.limit || 20)), truncated: false, skipped: 0 };
      case 'agent.list':
        return {
          agents: ['claude', 'codex', 'antigravity', 'opencode'].map((a) => {
            const registered = agents[name]?.[a];
            return { agent: a, program: a === 'antigravity' ? 'agy' : a, installed: registered === 'yes' || registered === 'no', ...(registered === 'yes' || registered === 'no' ? { path: `/home/me/.local/bin/${a}` } : {}), registered: registered || 'unknown' };
          }),
        };
      case 'agent.add':
      case 'agent.remove':
        if (toolName === 'agent.add') mustKnow(name, args.as);
        agents[name] = { ...agents[name], [args.agent]: toolName === 'agent.add' ? 'yes' : 'no' };
        return { agent: args.agent, command: [args.agent, 'mcp', toolName === 'agent.add' ? 'add' : 'remove', 'legion'], registered: toolName === 'agent.add' };
      case 'token.list':
        return { tokens: tokens[name] || [] };
      case 'token.add':
        mustKnow(name, args.principal);
        if ((tokens[name] || []).some((t) => t.name === args.name)) fail('exists', `There is already a token called ${args.name}.`, name);
        tokens[name] = [...(tokens[name] || []), { name: args.name, principal: args.principal, created: isoAgo(0), ...(args.expires_days ? { expires: isoIn(86400 * args.expires_days) } : {}), expired: false }];
        return { name: args.name, principal: args.principal, token: 'lgn_mock_8f3k2m9x7q4w1z6c5v0b' };
      case 'token.remove':
        tokens[name] = (tokens[name] || []).filter((t) => t.name !== args.name);
        return { name: args.name, removed: true };
      case 'ext.list':
        return {
          note: '',
          tools: (custom[name] || []).map((t) => ({ name: t.name, description: t.description, effect: t.effect, mode: t.cmd ? 'cmd' : 'run', file: `tools.d/${t.name}.toml`, params: Object.keys(t.params || {}) })),
          broken: name === 'pi' && !calm ? [{ file: '/home/me/.config/legion/tools.d/lights.toml', reason: 'expected `=`, found newline', line: 4 }] : [],
        };
      case 'ext.show':
        return { ...((custom[name] || []).find((t) => t.name === args.name) || fail('not_found', `No tool called ${args.name}.`, name)), file: `tools.d/${args.name}.toml` };
      case 'ext.define':
        custom[name] = [...(custom[name] || []).filter((t) => t.name !== args.name), { params: {}, ...args }];
        return { name: args.name, file: `tools.d/${args.name}.toml`, created: true };
      case 'ext.remove':
        custom[name] = (custom[name] || []).filter((t) => t.name !== args.name);
        return { name: args.name, removed: true };
      case 'config.read': {
        if (args.document === 'policy.toml' && !flags.has('denyread')) return { document: args.document, exists: true, hash: hashOf(policyOf(name)), content: policyOf(name) };
        if (args.document !== 'fleet.toml') return undefined;
        return { document: 'fleet.toml', exists: true, hash: 'blake3:mock', content: ['tower', 'pi', 'studio', 'laptop', 'nas'].map((m) => `[machines.${m}]\nssh = "${m}.example"\n`).join('\n') };
      }
      case 'config.write':
        if (args.document === 'policy.toml') {
          if (args.expect_hash && args.expect_hash !== hashOf(policyOf(name))) fail('conflict', 'policy.toml changed since it was read.', name);
          policies.set(name, args.content);
        }
        return { document: args.document, hash: hashOf(String(args.content)) };
      case 'fleet.discover': {
        const list = [
          { name: 'desk', ssh: 'desk.example.ts.net', os: 'windows', online: true },
          { name: 'attic', ssh: 'attic.example.ts.net', os: 'linux', online: false },
        ];
        return { candidates: calm ? [] : list.map((c) => ({ ...c, already_listed: added.has(c.name), tagged: false, addable: true })) };
      }
      case 'fleet.add':
        if (!args.name || !(args.ssh || args.via || args.command || args.systems)) fail('invalid_args', 'Give a name, and one of ssh, command, systems or via.', name);
        if (machines[args.name]) edited.set(args.name, args);
        else added.set(args.name, { ...args, answers: args.name !== 'desk' });
        removed.delete(args.name);
        return { name: args.name, added: true };
      case 'fleet.remove':
        added.delete(args.name);
        removed.add(args.name);
        return { name: args.name, removed: true };
      case 'fleet.install': {
        const entry = added.get(args.machine);
        if (entry) entry.answers = true;
        return new Promise((done) =>
          setTimeout(() => done({ machine: args.machine, os: 'windows', arch: 'x86_64', installed_version: '0.2.0', path: 'legion.exe', problems: [] }), 900),
        );
      }
      case 'fleet.ping': {
        const asked = (args.machines || []).filter((m) => added.has(m));
        if (asked.length === 0) return undefined;
        return { results: asked.map((m) => (added.get(m).answers ? { machine: m, reachable: true, node: m, version: '0.2.0', os: 'linux', arch: 'x86_64', latency_ms: 9 } : { machine: m, reachable: false, error: silent(m) })) };
      }
      case 'fleet.sync': {
        const peers = (args.machines || (args.from ? [args.from] : Object.keys(machines))).filter((m) => m !== activeNodeRef() && !machines[m]?.neverSeen);
        const results = syncStatus(peers);
        if (args.direction && args.direction !== 'status') copy(results, peers, args);
        return { node: name, direction: args.direction || 'status', dry_run: Boolean(args.dry_run), results, ...nodeNames(peers, args) };
      }
      case 'proj.discover': {
        const listed = new Set((machines[name].projects || []).map((p) => p.path));
        return { found: (gitFolders[name] || []).map(([path, project, repo]) => ({ path, name: project, ...(repo ? { repo } : {}), already_listed: listed.has(path) })), truncated: false };
      }
      case 'proj.add': {
        const list = (machines[name].projects = machines[name].projects || []);
        const old = list.find((p) => p.name === args.name);
        if (old) Object.assign(old, args);
        else list.push({ elsewhere: [], tasks: [], present: Boolean(args.path), ...args });
        return { name: args.name };
      }
      case 'proj.remove':
        machines[name].projects = (machines[name].projects || []).filter((p) => p.name !== args.name);
        return { name: args.name, removed: true };
      case 'fs.grep': {
        const word = String(args.pattern || '').replace(/\\(.)/g, '$1');
        if (word === 'nothing') return { matches: [], files_searched: 412, truncated: false };
        return {
          matches: (FILES[name] || []).flatMap(([path, lines, line]) => lines.map((n) => ({ path, line: n, text: `    ${line(word)}` }))),
          files_searched: 412,
          truncated: false,
        };
      }
      default:
        return (custom[name] || []).some((t) => t.name === toolName)
          ? { exit_code: 0, stdout: 'Done.\n', stderr: '', duration: 0.6, truncated: false }
          : undefined;
    }
  }

  /** What the person added, changed or removed, on top of the fixed machines. */
  function patchFleetList(result) {
    const list = result.machines
      .filter((m) => !removed.has(m.name))
      .map((m) => {
        const e = edited.get(m.name);
        return e ? { ...m, systems: [{ name: 'default', via: 'ssh', target: e.ssh }], ...(e.mac ? { mac: e.mac } : {}) } : m;
      });
    for (const [name, e] of added) {
      if (!list.some((m) => m.name === name)) list.push({ name, this_node: false, systems: [{ name: 'default', via: 'ssh', target: e.ssh }], ...(e.mac ? { mac: e.mac } : {}), wake_via: [] });
    }
    return { ...result, machines: list };
  }

  const MINE = new Set(MANAGE_TOOLS.map((t) => t.name));
  return {
    answer(name, toolName, args) {
      const value = answer(name, toolName, args);
      if (value === undefined || !flags.has('slowly') || !MINE.has(toolName)) return value;
      return new Promise((done) => setTimeout(() => done(value), 1500));
    },
    patchFleetList,
    customTools: (name) =>
      (custom[name] || []).map((t) => ({
        name: t.name,
        effect: t.effect,
        description: t.description,
        input_schema: {
          type: 'object',
          properties: Object.fromEntries(Object.entries(t.params || {}).map(([key, p]) => [key, { type: p.type || 'string', description: p.description || '' }])),
          required: Object.keys(t.params || {}).filter((key) => t.params[key].required),
        },
      })),
  };
}
