import assert from 'node:assert/strict';
import test from 'node:test';

import { createJobWatch, frameTheme, jobNews, shortcutCommand, startedJobs } from '../desktop-shell.js';

const press = (key, mods = {}) => ({ key, ctrlKey: true, ...mods });

test('Ctrl shortcuts do on Windows and Linux what the macOS menu bar does', () => {
  assert.equal(shortcutCommand(press('1')), 'machines');
  assert.equal(shortcutCommand(press('3')), 'activity');
  assert.equal(shortcutCommand(press('4')), null);
  assert.equal(shortcutCommand(press(',')), 'settings');
  assert.equal(shortcutCommand(press('W')), 'close');
  assert.equal(shortcutCommand(press('q')), 'close');
  assert.equal(shortcutCommand(press('+', { shiftKey: true })), 'zoom-in');
  assert.equal(shortcutCommand(press('=')), 'zoom-in');
  assert.equal(shortcutCommand(press('-', { repeat: true })), 'zoom-out');
  assert.equal(shortcutCommand(press('0')), 'zoom-reset');
  assert.equal(shortcutCommand({ key: 'F11' }), 'fullscreen');
});

test('keys that mean something else are left alone', () => {
  for (const event of [
    press('5'),
    press('k'),
    press('c'),
    press('1', { altKey: true }),
    press('1', { shiftKey: true }),
    press('w', { repeat: true }),
    press('w', { isComposing: true }),
    press('w', { defaultPrevented: true }),
    { key: '1' },
    { key: '1', metaKey: true },
    { key: 'F11', altKey: true },
  ]) {
    assert.equal(shortcutCommand(event), null, JSON.stringify(event));
  }
  // The menu bar answers there.
  assert.equal(shortcutCommand({ key: '1', metaKey: true }, { mac: true }), null);
  assert.equal(shortcutCommand(press('w'), { mac: true }), null);
});

test('the frame learns what was picked and how it comes out', () => {
  assert.deepEqual(frameTheme(undefined, false), { theme: 'system', dark: true });
  assert.deepEqual(frameTheme(undefined, true), { theme: 'system', dark: false });
  assert.deepEqual(frameTheme('light', false), { theme: 'light', dark: false });
  assert.deepEqual(frameTheme('dark', true), { theme: 'dark', dark: true });
});

test('a job started here is followed to its end and told once', async () => {
  const [job] = startedJobs('job.start', { name: 'Backup' }, { id: 'j1', state: 'running' }, 'tower');
  assert.deepEqual(job, { id: 'j1', machine: 'tower', name: 'Backup' });
  // Without a name it is called as in Activity: by its program, never by a piece of a value.
  const nameOf = (cmd, name) => startedJobs('job.start', { cmd }, { id: 'j2', name }, 'tower')[0].name;
  assert.equal(nameOf('A=1 make all', 'A=1'), 'make');
  assert.equal(nameOf("PASS='a secret' make", "PASS='a"), 'Command');
  assert.deepEqual(startedJobs('sys.info', {}, { id: 'x' }, 'tower'), []);

  const answers = [{ state: 'running' }, new Error('away'), { state: 'succeeded' }];
  const told = [];
  const follow = createJobWatch({
    status: async () => {
      const answer = answers.shift();
      if (answer instanceof Error) throw answer;
      return answer;
    },
    notify: async (news) => told.push(news),
    wait: async () => {},
  });
  await Promise.all([follow(job), follow(job)]);
  assert.deepEqual(told, [{ title: 'Finished on tower', body: 'Backup' }]);
  assert.equal(answers.length, 0);
});

test('a job somebody stopped is no news, and a silent machine is given up', async () => {
  assert.equal(jobNews({ id: 'j' }, { state: 'cancelled' }), null);
  assert.deepEqual(jobNews({ id: 'j', machine: 'pi', name: 'build' }, { state: 'failed' }), {
    title: 'Failed on pi',
    body: 'build',
  });
  let asked = 0;
  const follow = createJobWatch({
    status: async () => {
      asked += 1;
      throw new Error('away');
    },
    notify: () => assert.fail('nothing is known to have ended'),
    patience: 3,
    wait: async () => {},
  });
  await follow({ id: 'j', machine: 'pi' });
  assert.equal(asked, 3);
});
