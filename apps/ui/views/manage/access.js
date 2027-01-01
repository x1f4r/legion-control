// Giving something else a way into Legion with a role of its own: a principal in policy.toml.

import { principalRole, withPrincipalRole } from '../../lib/manage.js';

const readPolicy = (link, machine) => link.call('config.read', { document: 'policy.toml' }, { on: machine });

/**
 * The role `principal` has by machine, where policy.toml names it and could be read. One machine
 * asks another one under the same name, so what it may do there is up to that one's roles.
 */
export async function readPrincipalRoles(link, machines, principal) {
  const roles = await Promise.all(
    machines.map((m) => readPolicy(link, m).then((read) => principalRole(read?.content, principal), () => null)),
  );
  return new Map(machines.map((m, i) => [m, roles[i]]).filter(([, role]) => role !== null));
}

/**
 * Makes sure `principal` has `role` on `machine`, then does `work`, which needs it to be there, and
 * takes the role back when that fails. `was` is the role the person was told it has so far: whoever
 * has another one already is not changed.
 */
export async function withAccess({ link, machine, principal, role, was = null, taken }, work) {
  if (principal === 'owner') return work();
  const read = await readPolicy(link, machine);
  const has = principalRole(read?.content, principal);
  if (has !== null && has !== role && has !== was) throw { code: 'conflict', hint: null, machine, ...taken };
  const content = withPrincipalRole(read?.content, principal, role);
  if (content === null) {
    throw {
      code: 'conflict',
      message: `${principal} is already set up on ${machine} in a way that cannot be changed from here.`,
      hint: 'Edit `policy.toml` on that machine, or choose another name.',
      machine,
    };
  }
  if (content === read?.content) return work();
  const write = (text, guard) => link.call('config.write', { document: 'policy.toml', content: text, ...guard }, { on: machine });
  const guard = read?.exists === false ? { expect_absent: true } : read?.hash ? { expect_hash: read.hash } : {};
  const written = await write(content, guard);
  try {
    return await work();
  } catch (error) {
    // Only as long as nobody else changed it, and without hiding why the work failed.
    if (written?.hash) await write(read?.content || '', { expect_hash: written.hash }).catch(() => {});
    throw error;
  }
}
