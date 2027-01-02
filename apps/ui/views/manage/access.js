// Giving something else a way into Legion with a role of its own: a principal in policy.toml.

import { useEffect, useState } from '../../vendor/preact-htm.js';
import { plainErrorMessage } from '../../lib/errors.js';
import { joinNames, makeSure, principalRole, readFrom, withPrincipalRole } from '../../lib/manage.js';

const readPolicy = (link, machine) => readFrom(link, machine, 'config.read', { document: 'policy.toml' });

/** How long anyone waits for the roles of a machine that is not the one this is about. */
const PATIENCE_MS = 3000;

/**
 * What policy.toml says on each of `machines`, to look up what a name may do there: one machine asks
 * another one under the same name. `policies` has null for one that is off or did not say, `unread`
 * names these and the ones that take too long, and `waiting` ends with the patience.
 */
export function usePolicies({ link, machines }) {
  const [policies, setPolicies] = useState(() => new Map(machines.filter((m) => !m.reachable).map((m) => [m.name, null])));
  const [late, setLate] = useState(false);
  useEffect(() => {
    let live = true;
    const put = (name, text) => live && setPolicies((was) => new Map(was).set(name, text));
    for (const { name } of machines.filter((m) => m.reachable)) {
      readPolicy(link, name).then((read) => put(name, read?.content || ''), () => put(name, null));
    }
    const timer = setTimeout(() => setLate(true), PATIENCE_MS);
    return () => {
      live = false;
      clearTimeout(timer);
    };
  }, [link]);
  const open = machines.map((m) => m.name).filter((name) => !policies.has(name));
  return {
    policies,
    unread: [...[...policies].filter(([, text]) => text === null).map(([name]) => name), ...(late ? open : [])],
    waiting: !late && open.length > 0,
  };
}

/** The line about the machines that did not say what `who` may do there. */
export const describeUnread = (unread, who) => unread.length > 0 && `${joinNames(unread)} did not say what ${who} may do there.`;

/**
 * Makes sure `principal` has `role` on `machine`, then does `work`, which needs it to be there, and
 * takes the role back when that was not done. `was` is the role the person was told it has so far:
 * whoever has another one already is not changed.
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
  // `guard`: only as long as nobody else changed it.
  const write = (text, guard) =>
    makeSure(
      machine,
      () => link.call('config.write', { document: 'policy.toml', content: text, ...guard }, { on: machine }),
      async () => {
        const now = await readPolicy(link, machine);
        return now?.content === text && now;
      },
    );
  const written = await write(content, read?.exists === false ? { expect_absent: true } : { expect_hash: read?.hash });
  try {
    return await work();
  } catch (error) {
    // What may have been done after all needs its role.
    if (error?.unsure) throw error;
    await write(read?.content || '', { expect_hash: written.hash }).catch(() => {
      const message = `${plainErrorMessage(error)} What it may do on ${machine} stays as you chose it.`;
      throw { code: 'failed', message, hint: null, machine };
    });
    throw error;
  }
}
