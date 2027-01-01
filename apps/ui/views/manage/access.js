// Giving something else a way into Legion with a role of its own: a principal in policy.toml.

import { principalFor, withPrincipalRole } from '../../lib/manage.js';

/**
 * Makes sure `<kind>:<name>` exists on `machine` with this role and returns its name. The owner
 * role, which no principal needs, is `owner` itself.
 */
export async function grantRole(link, machine, kind, name, role) {
  if (role === 'owner') return 'owner';
  const principal = principalFor(kind, name);
  const read = await link.call('config.read', { document: 'policy.toml' }, { on: machine });
  const content = withPrincipalRole(read?.content, principal, role);
  if (content === null) {
    throw {
      code: 'conflict',
      message: `${principal} is already set up on ${machine} in a way that cannot be changed from here.`,
      hint: 'Edit `policy.toml` on that machine, or choose another name.',
      machine,
    };
  }
  if (content !== read?.content) {
    const guard = read?.exists === false ? { expect_absent: true } : read?.hash ? { expect_hash: read.hash } : {};
    await link.call('config.write', { document: 'policy.toml', content, ...guard }, { on: machine });
  }
  return principal;
}
