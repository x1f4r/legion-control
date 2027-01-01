import assert from 'node:assert/strict';
import test from 'node:test';
import { select } from '../scripts/ios-sim-select.mjs';

const device = (name, isAvailable = true) => ({ name, udid: `id of ${name}`, isAvailable });
const runtime = version => `com.apple.CoreSimulator.SimRuntime.${version}`;

test('the newest iOS that has both devices is tried on a plain iPhone and a full-size iPad', () => {
  const devices = {
    [runtime('iOS-9-3')]: [device('iPhone 6'), device('iPad Air')],
    [runtime('iOS-26-2')]: ['iPhone 17 Pro', 'iPhone Air', 'iPhone 17e', 'iPhone 17', 'iPad mini (A17 Pro)', 'iPad (A16)', 'iPad Air 11-inch (M3)'].map(name => device(name)),
    [runtime('iOS-26-10')]: [device('iPhone 18'), device('iPad Air 11-inch (M4)', false)],
    [runtime('tvOS-27-0')]: [device('Apple TV')],
  };
  assert.deepEqual(select({ devices }, ['iphone', 'ipad']).map(({ kind, name }) => [kind, name]),
    [['iphone', 'iPhone 17'], ['ipad', 'iPad Air 11-inch (M3)']]);
  assert.deepEqual(select({ devices }, ['ipad']).map(({ udid }) => udid), ['id of iPad Air 11-inch (M3)']);
  assert.throws(() => select({ devices: { [runtime('iOS-26-10')]: [device('iPhone 18')] } }, ['iphone']), /both an iPhone and an iPad/);
});
