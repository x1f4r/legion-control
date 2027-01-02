// Headless Chromium tests for the screens in views/manage: every one fits a small phone and takes a
// finger, and each does what it is for.

import assert from 'node:assert/strict';
import { browserTest, holdAnswer, launchBrowser, letAnswer, startStaticUiServer } from './browser-helpers.mjs';

const SCREENS = ['checkup', 'update', 'add-machine', 'sync', 'agents', 'tokens', 'history', 'custom-tools', 'add-project', 'text-search'];

function manageTest(name, { viewport = { width: 1180, height: 760 }, touch = false } = {}, run) {
  browserTest(`manage: ${name}`, async (_t, tracker) => {
    const srv = await startStaticUiServer();
    const browser = await launchBrowser();
    try {
      const context = await browser.newContext({ viewport, hasTouch: touch, isMobile: touch });
      const page = await context.newPage();
      const errors = [];
      tracker.attach(page);
      page.on('pageerror', (err) => errors.push(err.message));
      page.on('console', (msg) => msg.type() === 'error' && errors.push(msg.text()));
      const open = async (screen, mock = 'fleet') => {
        tracker.setStep(screen);
        await page.goto('about:blank');
        await page.goto(`${srv.url}/?mock=${mock}#/actions/${screen}`);
        await page.locator('.manage').waitFor();
        await page.waitForFunction(() => !document.querySelector('.manage-wait'));
      };
      const button = (label, root = page) => root.getByRole('button', { name: label });
      const sheet = page.locator('.sheet').last();
      await run({ page, open, button, sheet });
      assert.deepEqual(errors, []);
    } finally {
      await browser.close();
      await srv.stop();
    }
  });
}

manageTest('every screen fits a small phone with large text and takes a finger', { viewport: { width: 320, height: 568 }, touch: true }, async ({ page, open }) => {
  for (const screen of SCREENS) {
    await open(screen, 'fleet,longnames');
    await page.evaluate(() => document.documentElement.setAttribute('data-text', 'large'));
    const found = await page.evaluate(() => {
      const wrong = [];
      if (document.documentElement.scrollWidth > window.innerWidth) wrong.push('scrolls sideways');
      for (const el of document.querySelectorAll('.manage :is(a, button, select, input, summary)')) {
        const box = el.getBoundingClientRect();
        const after = getComputedStyle(el, '::after');
        const more = after.position === 'absolute' ? -2 * parseFloat(after.top) : 0;
        if (box.height + Math.max(0, more) < 43.5) wrong.push(`${Math.round(box.height + more)} px: ${el.textContent.trim()}`);
        if (box.right > window.innerWidth + 1 || box.left < -1) wrong.push(`sticks out: ${el.textContent.trim()}`);
      }
      return wrong;
    });
    assert.deepEqual(found, [], screen);
  }
});

manageTest('a check-up repairs what it can and counts again', {}, async ({ page, open, button }) => {
  await open('checkup');
  await page.getByText('5 things need a look').waitFor();
  await button('Start: Browser access on tower').click();
  await page.getByText('4 things need a look').waitFor();
  await open('checkup', 'fleet,calm');
  await page.getByText('3 machines are fine', { exact: true }).waitFor();
});

manageTest('every machine gets the newest Legion, and a package is left to its manager', {}, async ({ page, open, button }) => {
  await open('update');
  await page.getByText('updated by apt').waitFor();
  await button('Update all').click();
  await page.locator('.row').getByText('Updated to 0.2.0').nth(1).waitFor();
  assert.equal(await button(/^Update/).count(), 0);

  // All of them are all only once each has said whether there is something for it.
  await open('history');
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool, on }) =>
      tool === 'meta.update' && on === 'studio' ? new Promise((done) => (window.letAnswer = done)) : null;
  });
  await go(page, '#/settings/update');
  await page.locator('.row', { hasText: 'studio' }).getByText('checking…').waitFor();
  assert.ok(await button('Update all').isDisabled());
  assert.ok(await button('Update tower').isEnabled());
  await letAnswer(page);
  await page.locator('.manage-head .btn:enabled', { hasText: 'Update all' }).waitFor();

  // What is known already still counts while it is asked for again.
  await holdAnswer(page, 'meta.update');
  await page.evaluate(() => (window.__LEGION_MOCK_CALLS__ = []));
  await page.keyboard.press('Control+k');
  await page.keyboard.type('Check machines');
  await page.keyboard.press('Enter');
  await page.waitForFunction(() => window.__LEGION_MOCK_CALLS__.some((c) => c.tool === 'meta.update'));
  assert.ok(await button('Update all').isEnabled());
});

manageTest('shared settings: sends, gets, and asks which side to keep', {}, async ({ page, open, button, sheet }) => {
  await open('sync');
  await page.getByText('5 differences').waitFor();
  await button('Make the same').click();
  for (const line of ['Every device paired with tower gets the same access to pi.', 'A device that was removed on one of them is removed on all.', 'Machines from studio also go to pi.', 'custom.free_the_gpu from tower can then run on studio.']) {
    await sheet.getByText(line, { exact: true }).waitFor();
  }
  // Once all is copied the question goes, also while the machines are compared again.
  await page.evaluate(() => {
    let isSent = false;
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool, args }) => {
      isSent ||= args.direction === 'push';
      return isSent && tool === 'fleet.sync' && args.direction === 'status' ? new Promise((done) => (window.letAnswer = done)) : null;
    };
  });
  await button('Make the same', sheet).click();
  await sheet.waitFor({ state: 'detached' });
  await page.waitForFunction(() => window.letAnswer);
  assert.ok(await button('Make the same').isDisabled());
  await letAnswer(page);
  await page.getByText('One difference').waitFor();
  await button(/^Choose/).click();
  await button('Keep tower', sheet).click();
  await page.getByText(/share the same settings/).waitFor();
});

const changes = (page, ...tools) =>
  page.evaluate(
    (names) =>
      window.__LEGION_MOCK_CALLS__
        .filter((c) => names.includes(c.tool) && !(c.tool === 'fleet.sync' && c.args.direction === 'status'))
        .map((c) => c.args),
    tools,
  );

manageTest('shared settings: every machine a role or device reaches is named, and a new name too', {}, async ({ page, open, button, sheet }) => {
  await open('sync', 'fleet,spread');
  await button('Make the same').click();
  const told = await sheet.locator('p').first().textContent();
  for (const line of ['Every device paired with studio gets the same access to tower and pi.', 'tower and pi follow the roles set on studio.', 'raspberrypi is renamed to pi, its name in your list.']) {
    assert.ok(told.includes(line), told);
  }
  await button('Make the same', sheet).click();
  await page.getByText('tower, pi and studio share the same settings').waitFor();
  await page.getByText('raspberrypi is now called pi').waitFor();

  // One row settles one machine: the roles that came in are not passed on by it.
  await open('sync', 'fleet,spread');
  await button('Get Roles, studio').click();
  await sheet.getByText('tower follows the roles set on studio.').waitFor();
  await button('Get', sheet).click();
  await button('Send Roles, pi').waitFor();
  assert.deepEqual(await changes(page, 'fleet.sync'), [{ direction: 'pull', from: 'studio', documents: ['policy.toml'] }]);
  // Lists are joined both ways, so there is no copy to keep.
  await button('Combine Favourites, pi').click();
  await button('Combine', sheet).click();
  await button('Combine Favourites, pi').waitFor({ state: 'detached' });
});

manageTest('a machine is added, gets Legion over SSH, and can be removed', {}, async ({ page, open, button, sheet }) => {
  await open('add-machine');
  await button('Add by address').click();
  await button('Add', sheet).click();
  await sheet.getByText('Where is it?').waitFor();
  await page.keyboard.press('Escape');
  await sheet.waitFor({ state: 'detached' });
  await fail(page, 'fleet.ping');
  await button('Add desk').click();
  await button('Add', sheet).click();
  // Nobody has tried to reach it, so nothing is said about that.
  await sheet.getByRole('heading', { name: 'desk is added', exact: true }).waitFor();
  await fail(page);
  await button('Try again', sheet).click();
  await sheet.getByRole('heading', { name: 'desk is added but does not answer' }).waitFor();
  await button('Install Legion', sheet).click();
  await sheet.getByText('desk is ready').waitFor();
  await button('Done', sheet).click();
  await button(/^desk/).click();
  await button('Remove from the fleet', sheet).click();
  // Once it is removed the question goes, also while the tailnet is still being looked at.
  await holdAnswer(page, 'fleet.discover');
  await button('Remove', sheet).last().click();
  await sheet.waitFor({ state: 'detached' });
  await button(/^desk/).waitFor({ state: 'detached' });
  await letAnswer(page);
  await button('Add desk').waitFor();
});

manageTest('a change closes its sheet at once, and the focus is back when its button can be used', {}, async ({ page, open, button, sheet }) => {
  await open('agents');
  await button('Connect Codex on tower').click();
  await sheet.getByRole('radio', { name: /^Look only/ }).check();
  await holdAnswer(page, 'agent.list');
  await button('Connect', sheet).click();
  await sheet.waitFor({ state: 'detached' });
  await page.locator('[aria-label="Connect Codex on tower"][aria-busy="true"]:disabled').waitFor();
  await letAnswer(page);
  await page.locator('[aria-label="Disconnect Codex on tower"]:focus').waitFor();

  await open('custom-tools');
  await button('New tool').click();
  await sheet.getByLabel('Name').fill('Say hello');
  await sheet.getByLabel('What it does').fill('Greets someone.');
  await sheet.getByLabel('Command', { exact: true }).fill('echo hello');
  await holdAnswer(page, 'ext.list');
  await button('Save', sheet).click();
  await sheet.waitFor({ state: 'detached' });
  assert.ok(await button('New tool').isDisabled());
  await letAnswer(page);
  await button(/^Say hello/).waitFor();
  await page.locator('.btn:focus', { hasText: 'New tool' }).waitFor();
});

manageTest('an agent and a token each get a role of their own', {}, async ({ page, open, button, sheet }) => {
  await open('agents');
  await holdAnswer(page, 'agent.add');
  await button('Connect Codex on tower').click();
  await sheet.getByRole('radio', { name: /^Change files/ }).check();
  await sheet.getByText('So far: Look only.').waitFor();
  await sheet.getByText('On pi and studio it has: Look only.').waitFor();
  await button('Connect', sheet).click();
  // While it works the sheet keeps its button's name and does not go, so an error has a place.
  await page.locator('.sheet .btn.primary[aria-busy="true"]', { hasText: 'Connect' }).waitFor();
  await page.keyboard.press('Escape');
  await page.goBack();
  await page.waitForTimeout(150);
  assert.equal(await button('Cancel', sheet).isDisabled(), true);
  await letAnswer(page);
  await button('Disconnect Codex on tower').waitFor();

  await open('tokens');
  await button('Make a token').click();
  await sheet.getByLabel('Name').fill('Living Room');
  await button('Make it', sheet).click();
  await sheet.getByText('living-room is made').waitFor();
  const secret = await sheet.locator('.manage-secret').textContent();
  await button('Done', sheet).click();
  await page.getByText('living-room').waitFor();
  assert.equal((await page.locator('body').textContent()).includes(secret), false, 'the token is shown once');

  // One letter more is another name, and a name that has other rights already keeps them.
  await button('Make a token').click();
  await sheet.getByLabel('Name').fill('work-laptop-');
  await button('Make it', sheet).click();
  await sheet.getByText('work-laptop- is made').waitFor();
  assert.equal((await changes(page, 'token.add')).pop().principal, 'token:work-laptop-');
  await button('Done', sheet).click();
  await button('Make a token').click();
  await sheet.getByLabel('Opens').selectOption('pi');
  await sheet.getByLabel('Name').fill('work-laptop');
  const before = (await changes(page, 'config.write', 'token.add')).length;
  await button('Make it', sheet).click();
  await sheet.getByText('work-laptop was used on tower before, with other rights.').waitFor();
  assert.equal((await changes(page, 'config.write', 'token.add')).length, before);

  // A role is taken back when nothing came of what it was for, and all rights are asked for twice.
  await sheet.getByLabel('Name').fill('later');
  await fail(page, 'token.add');
  await button('Make it', sheet).click();
  await sheet.getByText('Something went wrong on pi.').waitFor();
  const [given, taken] = (await changes(page, 'config.write')).slice(-2);
  assert.ok(given.content.includes('token:later'));
  assert.ok(!taken.content.includes('token:later'));
  await sheet.getByRole('radio', { name: /^Everything/ }).check();
  await sheet.getByText('On every machine it may').waitFor();
  assert.ok(await button('Make it', sheet).isDisabled());
});

manageTest('a command is saved as a tool and runs', {}, async ({ page, open, button, sheet }) => {
  await open('custom-tools');
  await button('New tool').click();
  await sheet.getByLabel('Name').fill('Say hello');
  await sheet.getByLabel('What it does').fill('Greets someone.');
  await sheet.getByLabel('Command', { exact: true }).fill('echo "hello $LEGION_ARG_WHO"');
  await sheet.getByLabel('Asks for').fill('who');
  await sheet.getByText('LEGION_ARG_WHO').last().waitFor();
  await button('Save', sheet).click();
  await button(/^Say hello/).click();
  await sheet.locator('input').first().fill('world');
  await sheet.getByRole('button', { name: 'Run', exact: true }).click();
  await sheet.getByText('Done.').first().waitFor();
});

manageTest('history, projects and words in files', {}, async ({ page, open, button }) => {
  await open('history');
  await page.getByText('7 times').waitFor();
  await page.getByRole('radio', { name: 'Failed', exact: true }).click();
  await page.getByText('Ran a command').waitFor({ state: 'detached' });
  await button(/^Deleted/).click();
  await page.getByText(/its role editor does not allow/).waitFor();

  await open('add-project');
  await button('Add all 3').click();
  await button('Forget recipes').waitFor();

  await open('text-search');
  await page.getByPlaceholder('Words in a file').fill('menu');
  await page.keyboard.press('Enter');
  await page.locator('.manage mark').first().waitFor();
  assert.equal(await page.locator('.manage mark').first().textContent(), 'menu');
  await page.getByPlaceholder('Words in a file').fill('nothing');
  await page.keyboard.press('Enter');
  await page.locator('.manage mark').first().waitFor({ state: 'detached' });
});

manageTest('a machine that refuses does not close the screen for the others', {}, async ({ page, open }) => {
  await open('agents', 'multi,perrole');
  await page.getByText('This device may not see this on tower.').waitFor();
  await page.getByText('Codex').first().waitFor();
  await open('tokens', 'multi,limited');
  await page.getByText('This device may not see this on tower, pi and studio.').waitFor();
});

manageTest('a page that could not load offers to try again', {}, async ({ page, open, button }) => {
  await open('history');
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['tower:agent.list'];
    window.location.hash = '#/settings/agents';
  });
  await button('Try again').click();
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = [];
  });
  await button('Try again').click();
  await button('Connect Codex on tower').waitFor();
  assert.equal(await button('Try again').count(), 0);
});

manageTest('a look for a newer Legion that failed is said once and can be tried again', {}, async ({ page, open, button }) => {
  await open('history');
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['meta.update'];
  });
  await go(page, '#/settings/update');
  await page.getByText('Could not look for a newer Legion', { exact: true }).waitFor();
  assert.equal(await page.locator('.manage .notice').count(), 1);
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = [];
  });
  await button('Try again').press('Enter');
  await button('Update all').waitFor();
  assert.equal(await page.locator('.manage .notice').count(), 0);
  // The focus goes on, but not to a button that a second Enter would press.
  await page.waitForFunction(() => document.activeElement.matches('.scroll-container'));

  // How one machine ended is there to be heard.
  await button('Update tower').click();
  await page.locator('[role=status].sr-only', { hasText: 'tower: Updated to 0.2.0' }).waitFor({ state: 'attached' });
});

manageTest('a press beside a form closes it only while nothing was typed', {}, async ({ page, open, button, sheet }) => {
  await open('custom-tools');
  const beside = () => page.locator('.scrim').click({ position: { x: 5, y: 5 } });
  await button('New tool').click();
  await beside();
  await sheet.waitFor({ state: 'detached' });
  await button('New tool').click();
  await sheet.getByLabel('Name').fill('Lights out');
  await beside();
  await page.waitForTimeout(100);
  assert.equal(await sheet.getByLabel('Name').inputValue(), 'Lights out');
  await page.keyboard.press('Escape');
  await sheet.waitFor({ state: 'detached' });

  // What a tool asks for is a form too.
  await page.locator('button.row').nth(1).click();
  await sheet.locator('input').first().fill('kitchen');
  await beside();
  await page.waitForTimeout(100);
  assert.equal(await sheet.locator('input').first().inputValue(), 'kitchen');
});

manageTest('waking is set up only where it can be, and else it says where', {}, async ({ page, open, button, sheet }) => {
  const mock = async (file, from, to) =>
    page.route(`**/link/${file}`, async (route) => {
      const body = await (await route.fetch()).text();
      assert.ok(body.includes(from));
      await route.fulfill({ contentType: 'text/javascript', body: body.replace(from, to) });
    });
  const openNas = async () => {
    await open('history');
    await go(page, '#/machines/nas');
    await page.getByText('Waking it from here is not set up.').waitFor();
  };
  const setUp = page.getByRole('link', { name: 'Set up waking' });
  await openNas();
  await setUp.click();
  await sheet.getByLabel('Wake address').waitFor();
  assert.equal(await button(/Remove/, sheet).count(), 0);

  // What the list does not tell shows once its entry is read.
  await mock('mock-manage.js', '`[machines.${m}]\\n', "`${m === 'nas' ? '[[machines.nas.systems]]\\nname = \"linux\"' : `[machines.${m}]`}\\n");
  await openNas();
  await setUp.click();
  await sheet.getByText('nas is set up by hand in fleet.toml on tower. Add its wake address there.').waitFor();
  assert.equal(await button(/Remove/, sheet).count(), 0);

  // Two systems: nothing here can change that, so nothing is offered.
  await mock('mock.js', "target: 'nas.example' }", "target: 'nas.example' }, { name: 'windows', via: 'ssh', target: 'nas.example' }");
  await openNas();
  await page.getByText('Its wake address has to be added by hand, in fleet.toml on tower.').waitFor();
  assert.equal(await setUp.count(), 0);
  await open('add-machine');
  await button(/^nas/).click();
  await sheet.getByText('nas is set up by hand in fleet.toml on tower. Change it there.').waitFor();
  await button('Remove', sheet).waitFor();
});

manageTest('a link to one machine leads back to where it was opened', {}, async ({ page, open, sheet }) => {
  await open('history');
  await page.evaluate(() => {
    window.location.hash = '#/machines/tower';
  });
  await page.locator('.overview').waitFor();
  await page.evaluate(() => {
    window.location.hash = '#/actions/add-machine/studio';
  });
  await sheet.waitFor();
  await page.keyboard.press('Escape');
  await page.waitForFunction(() => window.location.hash === '#/machines/tower' && !document.querySelector('.sheet'));
  await page.waitForTimeout(200);
  assert.equal(await page.locator('.sheet').count(), 0);
});

manageTest('adding a project stays with its machine in a wide window', {}, async ({ page, open, button }) => {
  await open('add-project/tower');
  await page.locator('.split-right .pane-title', { hasText: 'tower' }).waitFor();
  assert.equal(await page.locator('.machine.selected').count(), 1);
  assert.equal(await page.getByLabel('Machine', { exact: true }).count(), 0);
  await page.getByRole('tab', { name: 'Projects' }).click();
  await page.getByRole('link', { name: 'Add a project' }).waitFor();
  assert.ok(await button(/^Pull/).first().isVisible());
});

const fail = (page, ...tools) =>
  page.evaluate((list) => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = list;
  }, tools);
const go = (page, hash) =>
  page.evaluate((to) => {
    window.location.hash = to;
  }, hash);

manageTest('a project that could not be added says why', {}, async ({ page, open, button }) => {
  await open('add-project');
  await fail(page, 'proj.add');
  await button('Add all 3').click();
  await page.locator('.manage .notice').waitFor();
  assert.ok(await button('Add all 3').isEnabled());
});

manageTest('a clone goes on in the Projects of its machine, with a way to stop it', {}, async ({ page, open, button, sheet }) => {
  await open('add-project/tower');
  await button('Clone from an address').click();
  await sheet.getByLabel('Address').fill('https://git.example/other/notes.git');
  await sheet.getByText('tower already has a project called notes').waitFor();
  assert.ok(await button('Clone', sheet).isDisabled());
  await sheet.getByLabel('Address').fill('https://git.example/me/atlas-maps.git');
  await holdAnswer(page, 'proj.clone');
  await button('Clone', sheet).click();
  await page.waitForFunction(() => window.location.hash === '#/machines/tower/projects');
  await page.getByText('Cloning…').waitFor();
  await button('Stop atlas-maps').waitFor();
  await go(page, '#/settings');
  await page.locator('.split-right .list, .settings-index').first().waitFor();
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['proj.clone'];
  });
  await letAnswer(page);
  await page.locator('.toast-banner.error', { hasText: 'Cloning atlas-maps on tower did not work.' }).waitFor();
  // A wrong address can be put right under the same name.
  await go(page, '#/actions/add-project/tower');
  await button('Clone from an address').click();
  await sheet.getByLabel('Address').fill('https://git.example/you/atlas-maps.git');
  await sheet.getByText('~/projects/atlas-maps').waitFor();
  assert.ok(await button('Clone', sheet).isEnabled());
});

manageTest('an update goes on while the person looks elsewhere', {}, async ({ page, open, button }) => {
  await open('update');
  await button('Update tower').waitFor();
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = (call) =>
      call.tool === 'meta.update' && !call.args.dry_run ? new Promise((done) => (window.letAnswer = done)) : null;
  });
  await button('Update tower').click();
  await page.locator('[aria-label="Update tower"][aria-busy="true"]').waitFor();
  await go(page, '#/settings/about');
  await page.locator('.manage').waitFor({ state: 'detached' });
  await go(page, '#/actions/update');
  await page.locator('[aria-label="Update tower"][aria-busy="true"]').waitFor();
  await go(page, '#/settings/about');
  await page.locator('.manage').waitFor({ state: 'detached' });
  await fail(page, 'meta.update');
  await letAnswer(page);
  await page.locator('.toast-banner.error', { hasText: 'Updating tower did not work.' }).waitFor();
});

manageTest('an update waits for what is so now, and its failure is said though the machine went off', {}, async ({ page, open, button }) => {
  await open('update');
  await button('Update pi').waitFor();
  await go(page, '#/settings/about');
  await page.locator('.manage').waitFor({ state: 'detached' });
  await page.evaluate(() => {
    const held = new Promise((done) => (window.letAnswer = done));
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool }) => (tool === 'meta.update' ? held : null);
  });
  await go(page, '#/actions/update');
  await button('Update pi').waitFor();
  assert.ok(await button('Update pi').isDisabled());
  assert.ok(await button('Update all').isDisabled());
  await letAnswer(page);
  await page.locator('.btn:enabled', { hasText: 'Update all' }).waitFor();
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool, args, on }) =>
      tool === 'meta.update' && on === 'pi' && !args.dry_run ? new Promise((_, no) => (window.refuse = no)) : null;
  });
  await button('Update pi').click();
  await page.evaluate(() => window.__LEGION_MOCK__.setMachineReachable('pi', false));
  await page.keyboard.press('Control+k');
  await page.getByRole('option', { name: 'Check machines' }).click();
  await page.locator('.manage .row', { hasText: 'pi' }).waitFor({ state: 'detached' });
  await page.evaluate(() => window.refuse({ code: 'failed', message: 'The disk is full.', hint: null, machine: 'pi' }));
  await page.locator('.manage .notice', { hasText: 'pi was not updated.' }).waitFor();
});

manageTest('what fails at one time is said one after the other', {}, async ({ page, open }) => {
  await open('checkup');
  await page.evaluate(async () => {
    const { sayLate } = await import('/views/kept.js');
    for (const name of ['pi', 'tower']) sayLate(`Updating ${name}`, { code: 'failed', message: 'The disk is full.' });
  });
  for (const name of ['pi', 'tower']) await page.locator('.toast-banner.error', { hasText: `Updating ${name} did not work.` }).waitFor();
});

manageTest('a search that was left goes on where it stopped', {}, async ({ page, open, button }) => {
  await open('text-search');
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = (call) =>
      call.tool === 'fs.grep' && call.on === 'tower' ? new Promise((done) => (window.letAnswer = done)) : null;
  });
  await page.getByPlaceholder('Words in a file').fill('menu');
  await button('Search', page.locator('.manage')).click();
  await page.locator('.manage mark').first().waitFor();
  await page.getByText('Searching…').waitFor();
  await go(page, '#/settings/about');
  await page.locator('.manage').waitFor({ state: 'detached' });
  await letAnswer(page);
  await go(page, '#/actions/text-search');
  await page.locator('.manage section', { hasText: 'tower' }).waitFor();
  await page.getByText('Searching…').waitFor({ state: 'detached' });
});

manageTest('a search that is asked again includes a machine that came on', {}, async ({ page, open, button }) => {
  const check = async (on) => {
    await page.evaluate((to) => window.__LEGION_MOCK__.setMachineReachable('pi', to), on);
    await page.keyboard.press('Control+k');
    await page.getByRole('option', { name: 'Check machines' }).click();
  };
  await open('text-search');
  await check(false);
  await page.locator('.manage option[value="pi"]').waitFor({ state: 'detached' });
  await page.getByPlaceholder('Words in a file').fill('menu');
  await button('Search', page.locator('.manage')).click();
  await page.locator('.manage section', { hasText: 'tower' }).waitFor();
  const asked = () => page.evaluate(() => window.__LEGION_MOCK_CALLS__.filter((c) => c.tool === 'fs.grep').map((c) => c.on));
  assert.ok(!(await asked()).includes('pi'));
  await check(true);
  await page.waitForFunction(() => window.__LEGION_MOCK_CALLS__.some((c) => c.tool === 'fs.grep' && c.on === 'pi'));
  await page.locator('.manage section', { hasText: 'pi' }).waitFor();
});

manageTest('what an add changes on one machine is not shown for another', {}, async ({ page, open, button }) => {
  await open('add-project');
  await holdAnswer(page, 'proj.add');
  await button('Add website').click();
  await page.locator('select[aria-label="Machine"]').selectOption('pi');
  await page.getByText('No git folder there.').waitFor();
  await fail(page, 'proj.add');
  await letAnswer(page);
  await page.locator('.toast-banner.error', { hasText: 'Adding website on tower did not work.' }).waitFor();
  await page.getByText('No git folder there.').waitFor();
  assert.equal(await button('Add website').count(), 0);
});

manageTest('a name that was given elsewhere since is not cloned over', {}, async ({ page, open, button, sheet }) => {
  await open('add-project');
  await page.evaluate(() => window.__LEGION_MOCK_CHANGE__('tower', 'proj.add', { name: 'fonts', path: '/home/me/fonts', repo: 'https://git.example/me/fonts.git' }));
  await button('Clone from an address').click();
  await sheet.getByLabel('Address').fill('https://git.example/other/fonts.git');
  await page.evaluate(() => (window.__LEGION_MOCK_CALLS__ = []));
  await button('Clone', sheet).click();
  await sheet.getByText('tower already has a project called fonts.').waitFor();
  assert.deepEqual(await changes(page, 'proj.add', 'proj.clone'), []);
  await button('Cancel', sheet).click();
  await page.evaluate(() => window.__LEGION_MOCK_CHANGE__('tower', 'proj.add', { name: 'website', path: '/home/me/website' }));
  await button('Add website').click();
  await page.getByText('website-2').waitFor();
  assert.deepEqual((await changes(page, 'proj.add')).map((args) => args.name), ['website-2']);
});

manageTest('a clone stopped before its project is on the list does not begin', {}, async ({ page, open, button, sheet }) => {
  await open('add-project');
  await holdAnswer(page, 'proj.add');
  await button('Clone from an address').click();
  await sheet.getByLabel('Address').fill('https://git.example/me/fonts.git');
  await button('Clone', sheet).click();
  await button('Close', sheet).click();
  await go(page, '#/machines/tower/projects');
  await button('Stop fonts').click();
  await letAnswer(page);
  await page.locator('.item', { hasText: 'fonts' }).getByText('Not on this machine').waitFor();
  assert.deepEqual(await changes(page, 'proj.clone'), []);
});

manageTest('a search for one machine does not show what others answered', {}, async ({ page, open, button }) => {
  await open('text-search');
  await page.getByPlaceholder('Words in a file').fill('menu');
  await button('Search', page.locator('.manage')).click();
  await page.locator('.manage section', { hasText: 'tower' }).waitFor();
  await go(page, '#/actions/text-search/pi');
  await page.waitForFunction(() => document.querySelector('.manage select')?.value === 'pi');
  assert.equal(await page.locator('.manage section').count(), 0);
});

manageTest('a long form says in sight why it was not saved', { viewport: { width: 320, height: 568 }, touch: true }, async ({ page, open, button, sheet }) => {
  await open('custom-tools');
  await button('New tool').click();
  await sheet.locator('input[type="text"]').nth(0).fill('site.build');
  await sheet.locator('input[type="text"]').nth(1).fill('Builds it');
  await sheet.locator('textarea').fill('make build');
  await fail(page, 'ext.define');
  await button('Save', sheet).click();
  const box = await sheet.locator('.notice').boundingBox();
  const save = await button('Save', sheet).boundingBox();
  assert.ok(box.y > 0 && box.y + box.height <= save.y, JSON.stringify({ box, save }));
});

manageTest('the buttons of a long form stay in view', { viewport: { width: 320, height: 568 }, touch: true }, async ({ page, open, button, sheet }) => {
  await open('custom-tools');
  await button('New tool').click();
  await sheet.waitFor();
  await page.waitForTimeout(400);
  const save = await sheet.locator('button[type="submit"]').boundingBox();
  assert.ok(save.y + save.height <= 568, JSON.stringify(save));
  // Every field that gets the focus is between the title and the buttons, also once the reason a
  // save failed takes room of its own. Of a tall one that is the line with the caret.
  const hidden = () =>
    sheet.evaluate((el) => {
      const from = el.getBoundingClientRect().top;
      const to = el.querySelector('form > .actions').getBoundingClientRect().top;
      return [...el.querySelectorAll('form :is(input, textarea)')].filter((field) => {
        field.focus();
        const box = field.getBoundingClientRect();
        return box.top < from || Math.min(box.bottom, box.top + 40) > to;
      }).length;
    });
  assert.equal(await hidden(), 0);
  await sheet.locator('input[type="text"]').nth(0).fill('site.build');
  await sheet.locator('input[type="text"]').nth(1).fill('Builds it');
  await sheet.locator('textarea').fill('make build');
  await fail(page, 'ext.define');
  await button('Save', sheet).click();
  await sheet.locator('.notice').waitFor();
  assert.equal(await hidden(), 0);
});

manageTest('coming back from a file finds the search and the machine it was for', {}, async ({ page, open, button }) => {
  await open('text-search/tower');
  await page.locator('.manage select').selectOption('');
  await page.getByPlaceholder('Words in a file').fill('menu');
  await button('Search', page.locator('.manage')).click();
  await page.locator('.manage mark').first().waitFor();
  const before = await page.locator('.manage section').allTextContents();
  await go(page, '#/settings/about');
  await page.locator('.manage').waitFor({ state: 'detached' });
  await page.goBack();
  await page.locator('.manage mark').first().waitFor();
  assert.equal(await page.locator('.manage select').inputValue(), '');
  assert.deepEqual(await page.locator('.manage section').allTextContents(), before);
});

manageTest('a repair that fails after its screen was left is said', {}, async ({ page, open, button }) => {
  await open('checkup');
  await holdAnswer(page, 'svc.start');
  await button('Start: Browser access on tower').click();
  await go(page, '#/settings/about');
  await page.locator('.manage').waitFor({ state: 'detached' });
  await fail(page, 'svc.start');
  await letAnswer(page);
  await page.locator('.toast-banner.error', { hasText: 'Repairing Browser access on tower did not work.' }).waitFor();
});

manageTest('a failed save is said where the person is, not a screen above', {}, async ({ page, open, button }) => {
  await open('checkup');
  await page.setViewportSize({ width: 320, height: 568 });
  await go(page, '#/settings/connections');
  await page.getByRole('link', { name: /Work laptop/ }).click();
  await page.getByLabel('Name').fill('Desk laptop');
  await fail(page, 'device.set');
  await button('Save').click();
  const reason = page.locator('.settings-page .notice');
  await reason.waitFor();
  const { top, bottom } = await reason.evaluate((el) => el.getBoundingClientRect().toJSON());
  assert.ok(top >= 0 && bottom <= 568, `the reason is at ${top} to ${bottom}`);
});

manageTest('asking one machine again does not drop one that has not answered yet', {}, async ({ page, open, button }) => {
  await open('text-search');
  await fail(page, 'pi:fs.grep');
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool, on }) => (tool === 'fs.grep' && on === 'studio' ? new Promise(() => {}) : null);
  });
  await page.getByPlaceholder('Words in a file').fill('menu');
  await button('Search', page.locator('.manage')).click();
  await page.locator('.manage .notice').waitFor();
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = null;
  });
  await button('Try again').click();
  await page.locator('.manage section .label', { hasText: 'studio' }).waitFor();
});

manageTest('no token is made before the names a machine has are known', {}, async ({ page, open, button }) => {
  await open('checkup');
  await fail(page, 'token.list');
  await go(page, '#/settings/tokens');
  // A name that is taken would change what the token with that name may do.
  await page.locator('.manage .notice').waitFor();
  assert.equal(await button('Make a token').count(), 0);
  await fail(page);
  await button('Try again').click();
  await button('Make a token').waitFor();
});

manageTest('shared settings: what did not arrive is not sent on', {}, async ({ page, open, button, sheet }) => {
  await open('sync', 'fleet,spread');
  await fail(page, 'studio:policy.toml');
  await button('Make the same').click();
  await button('Make the same', sheet).click();
  await page.getByText('Roles from studio did not reach tower and pi').waitFor();
  // A device that came in now would act under the old roles.
  await page.getByText('Paired devices from studio did not reach tower and pi').waitFor();
  const sent = (await changes(page, 'fleet.sync')).filter((c) => c.direction === 'push').flatMap((c) => c.documents);
  assert.deepEqual([...new Set(sent)], ['favorites.toml']);
});

manageTest('a role is given while another machine hangs, and who did not answer is named', {}, async ({ page, open, button, sheet }) => {
  await open('agents');
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool, on }) => (tool === 'config.read' && on === 'pi' ? new Promise(() => {}) : null);
  });
  await button('Connect Codex on tower').click();
  await sheet.getByText('laptop, nas and pi did not say what it may do there.').waitFor();
  await button('Connect', sheet).click();
  await button('Disconnect Codex on tower').waitFor();

  await open('tokens');
  await page.evaluate(() => window.__LEGION_MOCK__.setMachineReachable('pi', false));
  await button('Make a token').click();
  await sheet.getByText(/did not say what this name may do there/).waitFor();
});

manageTest('what was done without an answer keeps its role, and is not called undone', {}, async ({ page, open, button, sheet }) => {
  await open('agents');
  await fail(page, 'lost:agent.add');
  await button('Connect Codex on tower').click();
  await sheet.getByRole('radio', { name: /^Change files/ }).check();
  await button('Connect', sheet).click();
  await button('Disconnect Codex on tower').waitFor();
  assert.equal((await changes(page, 'config.write')).length, 1);

  await open('tokens');
  await fail(page, 'lost:token.add');
  await button('Make a token').click();
  await sheet.getByLabel('Name').fill('work');
  await button('Make it', sheet).click();
  await sheet.getByText(/work was made on tower, but the token itself did not arrive/).waitFor();

  await go(page, '#/settings/connections/incoming/Work%20laptop');
  await page.getByRole('radio', { name: /^Change files/ }).check();
  await fail(page, 'lost:device.set');
  await button('Save').click();
  await page.getByText('pi, studio, laptop and nas may not have got this').waitFor();
  await fail(page, 'lost:device.remove');
  await button('Remove').click();
  await button('Remove', sheet).click();
  await page.getByText(/may still let it in until settings are shared/).waitFor();

  // Its code was never seen, so the invite is taken back.
  await go(page, '#/settings/connections/invite');
  await page.getByLabel('Name for this device').fill('tablet');
  await fail(page, 'lost:device.invite');
  await button('Make invite').click();
  await page.getByText("Can't reach tower right now.").waitFor();
  assert.equal((await changes(page, 'device.remove')).length, 2);
});

manageTest('a token that was made while the person looked elsewhere waits for them', {}, async ({ page, open, button, sheet }) => {
  await open('tokens');
  await button('Make a token').click();
  await sheet.getByLabel('Name').fill('work');
  await holdAnswer(page, 'token.add');
  await button('Make it', sheet).click();
  await go(page, '#/settings/about');
  await page.locator('.manage').waitFor({ state: 'detached' });
  await letAnswer(page);
  await page.locator('.toast-banner', { hasText: 'work is made.' }).waitFor();
  await go(page, '#/actions/tokens');
  await sheet.locator('.manage-secret').waitFor();
  await button('Done', sheet).click();
  await sheet.waitFor({ state: 'detached' });
});

/** Leaves the screen while `tool` is held, comes back, and returns once that screen is there again. */
const leaveAndReturn = async (page, hash) => {
  await go(page, '#/settings/about');
  await page.waitForFunction(() => !document.querySelector('.manage, .sync-folder'));
  await go(page, hash);
};

manageTest('what ends after its screen was left is right on the screen that is open now', {}, async ({ page, open, button, sheet }) => {
  await open('agents');
  await button('Connect Codex on tower').click();
  await sheet.getByRole('radio', { name: /^Look only/ }).check();
  await holdAnswer(page, 'agent.add');
  await button('Connect', sheet).click();
  await leaveAndReturn(page, '#/settings/agents');
  await page.locator('[aria-label="Connect Codex on tower"]:disabled').waitFor();
  await letAnswer(page);
  await button('Disconnect Codex on tower').waitFor();

  // Here the question about it was closed first.
  await go(page, '#/settings/custom-tools');
  await button(/^Free the gpu/i).click();
  await button('Edit', sheet).click();
  await button('Remove this tool', sheet).click();
  await holdAnswer(page, 'ext.remove');
  await button('Remove', sheet).click();
  await leaveAndReturn(page, '#/settings/custom-tools');
  await page.locator('.row:disabled', { hasText: /Free the gpu/i }).waitFor();
  await letAnswer(page);
  await page.locator('.row', { hasText: /Free the gpu/i }).waitFor({ state: 'detached' });

  await go(page, '#/actions/add-project');
  await holdAnswer(page, 'proj.add');
  await button('Add website').click();
  await leaveAndReturn(page, '#/actions/add-project');
  await page.locator('[aria-label="Add website"][aria-busy="true"]:disabled').waitFor();
  await letAnswer(page);
  await button('Forget website').waitFor();
  assert.equal(await button('Add website').count(), 0);
  assert.equal((await changes(page, 'proj.add')).length, 1);

  await go(page, '#/settings/connections/incoming/Work%20laptop');
  await page.getByRole('radio', { name: /^Change files/ }).check();
  await holdAnswer(page, 'device.set');
  await button('Save').click();
  await leaveAndReturn(page, '#/settings/connections/incoming/Work%20laptop');
  await page.locator('fieldset.choices:disabled').waitFor();
  await letAnswer(page);
  await page.locator('fieldset.choices:enabled').waitFor();
  assert.ok(await page.getByRole('radio', { name: /^Change files/ }).isChecked());

  await go(page, '#/files/@sync/sync-camera');
  const pause = page.locator('.sync-folder input[type="checkbox"]');
  await holdAnswer(page, 'sync.pause');
  await pause.click();
  await leaveAndReturn(page, '#/files/@sync/sync-camera');
  await pause.waitFor();
  assert.deepEqual([await pause.isChecked(), await pause.isDisabled()], [true, true]);
  await letAnswer(page);
  await page.locator('.sync-folder input[type="checkbox"]:enabled').waitFor();
  assert.ok(await pause.isChecked());
});

manageTest('no second token is made while the first one is on its way', {}, async ({ page, open, button, sheet }) => {
  await open('tokens');
  await button('Make a token').click();
  await sheet.getByLabel('Name').fill('work');
  await holdAnswer(page, 'token.add');
  await button('Make it', sheet).click();
  await leaveAndReturn(page, '#/settings/tokens');
  await page.locator('.manage .btn.primary[aria-busy="true"]:disabled', { hasText: 'Make a token' }).waitFor();
  await letAnswer(page);
  await sheet.getByText('work is made').waitFor();
  await button('Done', sheet).click();
  await page.locator('.manage .row', { hasText: 'work' }).first().waitFor();
  await page.locator('.manage .btn.primary:enabled', { hasText: 'Make a token' }).waitFor();
});

manageTest('an update from the check-up is the one Update your machines shows', {}, async ({ page, open, button }) => {
  await open('checkup');
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = (call) =>
      call.tool === 'meta.update' && !call.args.dry_run ? new Promise((done) => (window.letAnswer = done)) : null;
  });
  await button('Update: Legion version on pi').click();
  await go(page, '#/settings/update');
  await page.locator('[aria-label="Update pi"][aria-busy="true"]:disabled').waitFor();
  assert.ok(await button('Update tower').isDisabled());
  await go(page, '#/actions/checkup');
  await page.locator('[aria-label="Update: Legion version on pi"][aria-busy="true"]:disabled').waitFor();
  await go(page, '#/settings/update');
  await button('Update pi').waitFor();
  await letAnswer(page);
  await page.locator('.row').getByText('Updated to 0.2.0').waitFor();
  assert.equal(await button('Update pi').count(), 0);
});

manageTest('a machine that answers late does not move the buttons of the others', {}, async ({ page, open, button, sheet }) => {
  await open('history');
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool, on }) =>
      tool === 'agent.list' && on === 'tower' ? new Promise((done) => (window.letAnswer = done)) : null;
  });
  await go(page, '#/settings/agents');
  await button('Connect Codex on studio').waitFor();
  const before = await button('Connect Codex on studio').boundingBox();
  await letAnswer(page);
  await button('Connect Codex on tower').waitFor();
  assert.deepEqual(await button('Connect Codex on studio').boundingBox(), before);

  // A form goes on naming the machine it was filled in for.
  await go(page, '#/settings/tokens');
  await button('Make a token').click();
  await sheet.getByLabel('Opens').selectOption('pi');
  await page.evaluate(() => window.__LEGION_MOCK__.setMachineReachable('pi', false));
  await page.waitForFunction(() => document.querySelectorAll('.sheet select option').length === 3 && document.querySelector('.sheet select').options[2].value === 'pi');
  assert.equal(await sheet.getByLabel('Opens').inputValue(), 'pi');
});

manageTest('what was known before a look that failed is not said as if it were now', {}, async ({ page, open, button, sheet }) => {
  await open('checkup', 'fleet,calm');
  await page.getByText('3 machines are fine', { exact: true }).waitFor();
  await fail(page, 'studio:meta.doctor');
  await button('Check again').click();
  await page.getByText('2 machines are fine', { exact: true }).waitFor();

  await open('sync', 'fleet,calm');
  await page.getByText(/share the same settings/).waitFor();
  await fail(page, 'fleet.sync');
  await page.keyboard.press('Control+k');
  await page.getByRole('option', { name: 'Check machines' }).click();
  await page.locator('.manage .notice').waitFor();
  assert.equal(await page.getByText(/share the same settings/).count(), 0);

  // Someone else gave the tool another meaning since its machine was asked what it offers.
  await open('custom-tools');
  await page.evaluate(() => window.__LEGION_MOCK_CHANGE__('tower', 'ext.define', { name: 'custom.free_the_gpu', description: 'Wipes the disk.', effect: 'destroy', cmd: 'true', params: { which: { type: 'string', required: true } } }));
  await leaveAndReturn(page, '#/actions/custom-tools');
  await button(/Wipes the disk/).click();
  await sheet.getByText('Wipes the disk.').waitFor();
  await sheet.locator('input').first().waitFor();
});

manageTest('a change that failed is said, and a second try of it is not let go early', {}, async ({ page, open, button, sheet }) => {
  const gate = (...held) =>
    page.evaluate((tools) => {
      window.letGo ||= {};
      window.__LEGION_MOCK_CALL_GATE__ = ({ tool, args }) =>
        tools.includes(tool) && !args.dry_run ? new Promise((done) => (window.letGo[tool] = done)) : null;
    }, held);
  const letGo = (tool) => page.evaluate((name) => window.letGo[name](), tool);

  await open('agents');
  await button('Connect Codex on tower').click();
  await fail(page, 'agent.add');
  await gate('agent.list');
  await button('Connect', sheet).click();
  await sheet.locator('.notice').waitFor();
  await fail(page);
  await gate('agent.add');
  await button('Connect', sheet).click();
  await page.waitForFunction(() => window.letGo['agent.add']);
  await letGo('agent.list');
  await leaveAndReturn(page, '#/settings/agents');
  await page.locator('[aria-label="Connect Codex on tower"]:disabled').waitFor();
  await letGo('agent.add');
  await button('Disconnect Codex on tower').waitFor();

  // The check-up finds nothing about it on tower, and nothing at all once pi does not answer.
  for (const machine of ['tower', 'pi']) {
    await open('update');
    await gate('meta.update');
    await button(`Update ${machine}`).click();
    await go(page, '#/actions/checkup');
    await page.getByText('5 things need a look').waitFor();
    await fail(page, `${machine}:meta.update`, 'pi:meta.doctor');
    await letGo('meta.update');
    await page.getByText(`${machine} was not updated.`).waitFor();
  }
});

manageTest('what ends late leaves alone what was opened or typed since', {}, async ({ page, open, button, sheet }) => {
  await open('custom-tools');
  await page.evaluate(() => window.__LEGION_MOCK_CHANGE__('tower', 'ext.define', { name: 'custom.hello', description: 'Says hello.', effect: 'read', cmd: 'echo hello' }));
  await leaveAndReturn(page, '#/actions/custom-tools');
  await button(/^Free the gpu/i).first().click();
  await button('Edit', sheet).click();
  await button('Remove this tool', sheet).click();
  await holdAnswer(page, 'ext.remove');
  await button('Remove', sheet).click();
  await page.keyboard.press('Escape');
  await page.waitForFunction(() => document.querySelectorAll('.sheet').length === 1);
  assert.ok(await button('Save', sheet).isDisabled());
  await button('Cancel', sheet).click();
  await button(/Says hello/).click();
  await button('Edit', sheet).click();
  await sheet.getByLabel('What it does').fill('Greets.');
  await letAnswer(page);
  await page.locator('.row', { hasText: /Free the gpu/i }).waitFor({ state: 'detached' });
  assert.equal(await sheet.getByLabel('What it does').inputValue(), 'Greets.');

  await open('add-project');
  await holdAnswer(page, 'proj.add');
  await button('Add website').click();
  await page.getByLabel('Folder to look in').fill('~/half');
  const roots = page.evaluate(
    () =>
      new Promise((done) => {
        const letIt = window.letAnswer;
        window.__LEGION_MOCK_CALL_GATE__ = ({ tool, args }) => (tool === 'proj.discover' && done(args.root), null);
        letIt();
      }),
  );
  assert.equal(await roots, '~');
});
