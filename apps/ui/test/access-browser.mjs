// Headless Chromium tests for fingers, keyboards and large text: a press that bounces, where the
// focus goes, where Back leads and what still fits.

import assert from 'node:assert/strict';
import { browserTest, holdAnswer, launchBrowser, letAnswer, startStaticUiServer } from './browser-helpers.mjs';

const PHONE = { viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true };
const SMALL = { viewport: { width: 320, height: 568 }, hasTouch: true, isMobile: true };
const DESK = { viewport: { width: 1180, height: 760 } };

function accessTest(name, size, run) {
  browserTest(`access: ${name}`, async (_t, tracker) => {
    const server = await startStaticUiServer();
    const browser = await launchBrowser();
    try {
      const page = tracker.attach(await (await browser.newContext(size)).newPage());
      page.setDefaultTimeout(8000);
      await run(page, (hash, mock = '1') => page.goto(`${server.url}/?mock=${mock}${hash}`), tracker);
    } finally {
      await browser.close();
      await server.stop();
    }
  });
}

const settled = (page, hash) => page.waitForFunction((h) => window.location.hash === h, hash);

accessTest('a press that bounces never forces a restart', DESK, async (page, open) => {
  const calls = () =>
    page.evaluate(() =>
      window.__LEGION_MOCK_CALLS__.filter((c) => c.tool === 'power.restart' && !c.args.dry_run).map((c) => Boolean(c.args.force)),
    );
  await open('#/machines/tower');
  await page.locator('.power-button').click();
  await page.getByRole('button', { name: 'Restart', exact: true }).click();
  const go = page.locator('.sheet .btn.danger');
  await go.focus();
  // A held Enter repeats.
  for (let i = 0; i < 10; i += 1) {
    await page.keyboard.down('Enter');
    await page.waitForTimeout(40);
  }
  await page.keyboard.up('Enter');
  await page.locator('.sheet .notice.bad').waitFor();
  assert.deepEqual(await calls(), [false]);
  assert.ok(await page.locator('.sheet .notice.bad').evaluate((el) => el.parentElement === document.activeElement));
  await page.waitForFunction(() => !document.querySelector('.sheet .btn.danger').disabled);
  await page.keyboard.press('Enter');
  assert.deepEqual(await calls(), [false], 'the refusal has the focus, not the button that forces');
  await go.click();
  await page.locator('.sheet').waitFor({ state: 'detached' });
  assert.deepEqual(await calls(), [false, true]);
});

accessTest('access that changes on a machine shows at the next refresh', PHONE, async (page, open) => {
  const give = (roles) =>
    page.evaluate((next) => {
      window.__LEGION_MOCK_ROLES__ = next;
      window.dispatchEvent(new Event('online'));
    }, roles);
  const add = page.getByRole('button', { name: 'New folder' });
  for (const machine of ['tower', 'studio']) {
    await open(`#/files/${machine}//home/me`);
    await page.locator('main .list .row', { hasText: 'Pictures' }).waitFor();
    await page.getByRole('button', { name: 'More', exact: true }).first().click();
    await add.waitFor();
    await give({ [machine]: 'observer' });
    await add.waitFor({ state: 'detached' });
    await give({ [machine]: 'owner' });
    await add.waitFor();
  }
  await open('#/machines/tower/command');
  const field = page.getByRole('textbox', { name: 'Command', exact: true });
  await field.waitFor();
  await give({ tower: 'observer' });
  await field.waitFor({ state: 'detached' });
  await give({ tower: 'owner' });
  await field.waitFor();
});

accessTest('a new folder can be left to a machine that takes long, and says later what came of it', PHONE, async (page, open) => {
  await open('#/files/tower//home/me');
  await page.locator('main .list .row', { hasText: 'Pictures' }).waitFor();
  await holdAnswer(page, 'fs.mkdir');
  await page.getByRole('button', { name: 'More', exact: true }).first().click();
  await page.getByRole('button', { name: 'New folder' }).click();
  await page.getByLabel('Folder name').fill('Trip');
  await page.getByRole('button', { name: 'Create' }).click();
  assert.ok(await page.getByRole('button', { name: 'Cancel' }).isDisabled());
  await page.locator('.sheet .actions').getByRole('button', { name: 'Close' }).click();
  await page.locator('.sheet').waitFor({ state: 'detached' });
  await letAnswer(page);
  await page.getByText('Folder created.').waitFor();
  await page.locator('main .list .row', { hasText: 'Trip' }).waitFor();
});

accessTest('arrow keys pass through every section of a machine', DESK, async (page, open) => {
  await open('#/machines/tower');
  await page.getByRole('tab', { name: 'Overview' }).focus();
  for (const name of ['Files', 'Command', 'Services', 'Projects', 'Activity']) {
    await page.keyboard.press('ArrowRight');
    await page.locator('[role=tab][aria-selected=true]', { hasText: name }).waitFor();
    assert.equal(await page.evaluate(() => document.activeElement.textContent.trim()), name);
  }
  await page.getByRole('tab', { name: 'Command' }).click();
  await page.waitForFunction(() => document.activeElement?.getAttribute('aria-label') === 'Command');
});

accessTest('Back leads up, never down again, and the focus returns to the link', PHONE, async (page, open) => {
  await open('#/machines');
  await page.locator('a[href="#/settings"]').first().click();
  for (const id of ['history', 'agents']) {
    const link = page.locator(`main a[href="#/settings/${id}"]`);
    await link.focus();
    await page.keyboard.press('Enter');
    await settled(page, `#/settings/${id}`);
    await page.locator('.top .back').click();
    await settled(page, '#/settings');
    await page.waitForFunction((h) => document.activeElement?.getAttribute('href') === h, `#/settings/${id}`);
  }
  await page.goBack();
  await settled(page, '#/machines');

  // Opened from a link there is nothing to go back to, and still no way down again.
  await open('#/settings/history');
  await page.reload();
  await page.locator('.top .back').click();
  await settled(page, '#/settings');
});

accessTest('a second Enter on a page that just opened changes nothing', PHONE, async (page, open) => {
  await open('#/settings/connections', 'fleet,requests');
  await page.evaluate(() => (window.__LEGION_MOCK_CALLS__ = []));
  await page.getByRole('link', { name: /^Kitchen tablet/ }).focus();
  await page.keyboard.press('Enter');
  await page.getByRole('button', { name: 'Allow' }).waitFor();
  await page.waitForFunction(() => document.activeElement.matches('main'));
  await page.keyboard.press('Enter');
  await page.waitForTimeout(200);
  assert.deepEqual(await page.evaluate(() => window.__LEGION_MOCK_CALLS__.filter((c) => c.tool === 'device.set')), []);
  await page.keyboard.press('Tab');
  assert.equal(await page.evaluate(() => document.activeElement.textContent.trim()), 'Allow');

  // Nor does it go to the button of another machine that has the same name.
  await open('#/machines/pi/services', 'fleet');
  await page.evaluate(() => { location.hash = '#/machines/tower/services'; });
  const more = page.getByRole('button', { name: 'More for backup-nightly' });
  await more.waitFor();
  await page.getByRole('button', { name: 'Restart sshd' }).focus();
  await page.goBack();
  await more.waitFor({ state: 'detached' });
  await page.waitForFunction(() => document.activeElement.matches('main'));
});

accessTest('the time an invite has left stands beside its name', PHONE, async (page, open) => {
  await open('#/settings/connections', 'fleet,requests');
  const row = page.locator('.value-row', { hasText: 'Invite, ' });
  const [name, time] = await Promise.all(['.title', '.value'].map((part) => row.locator(part).boundingBox()));
  assert.ok(time.y < name.y + name.height, 'the time is below the name');
});

accessTest('moving the focused file hands the focus to its neighbour', DESK, async (page, open) => {
  await open('#/files/tower/~');
  const file = page.locator('a[data-entry-path="/home/me/notes.txt"]');
  await file.focus();
  await page.keyboard.press('Space');
  await page.getByRole('button', { name: 'Send to' }).first().click();
  const sheet = page.locator('.sheet');
  await sheet.getByText('Another folder on this machine').click();
  await sheet.getByRole('radio', { name: 'Move', exact: true }).click();
  await sheet.getByRole('button', { name: 'Move here' }).click();
  await sheet.waitFor({ state: 'detached' });
  await file.waitFor({ state: 'detached' });
  await page.waitForFunction(() => document.activeElement?.dataset.entryPath);
});

accessTest('Back closes a sheet and keeps the screen', PHONE, async (page, open, tracker) => {
  const sheet = page.locator('.sheet');
  await open('#/settings');
  await page.locator('a[href="#/settings/tokens"]').click();
  const make = page.getByRole('button', { name: 'Make a token' });
  await make.click();
  await sheet.waitFor();
  await page.goBack();
  await sheet.waitFor({ state: 'detached' });
  await settled(page, '#/settings/tokens');

  tracker.setStep('a token that is shown once stays until Done');
  await make.click();
  await sheet.getByLabel('Name').fill('night-laptop');
  await sheet.getByRole('button', { name: 'Make it' }).click();
  await sheet.locator('.manage-secret').waitFor();
  for (let i = 0; i < 2; i += 1) {
    await page.goBack();
    await page.waitForTimeout(150);
    assert.ok(await sheet.locator('.manage-secret').isVisible());
  }
  await page.keyboard.press('Escape');
  await sheet.getByRole('button', { name: 'Done' }).click();
  await sheet.waitFor({ state: 'detached' });
  await settled(page, '#/settings/tokens');
  await page.waitForTimeout(100);
  await page.goBack();
  await settled(page, '#/settings');
});

accessTest('one Back leaves the page of a device that was removed', PHONE, async (page, open) => {
  await open('#/settings', 'multi');
  await page.locator('a[href="#/settings/connections"]').click();
  await page.locator('a[href*="/incoming/"]').first().click();
  await page.getByRole('button', { name: /^Remove/ }).first().click();
  await page.locator('.sheet .btn.danger').click();
  await settled(page, '#/settings/connections');
  await page.goBack();
  await settled(page, '#/settings');
});

accessTest('a device whose access is disputed asks for a choice only where there is one', PHONE, async (page, open) => {
  for (const [mock, says] of [['multi,requests', /none here\.$/], ['fleet,requests', /none here\. Choose which it gets\.$/]]) {
    await open('#/settings/connections', mock);
    await page.locator('a[href*="/incoming/"]', { hasText: 'Test laptop' }).click();
    await page.getByText(says).waitFor();
    assert.equal(Boolean(await page.getByRole('radio').count()), mock.startsWith('fleet'));
  }
});

accessTest('one Back leaves the page of a folder that is not synced any more', PHONE, async (page, open) => {
  await open('#/machines');
  await page.evaluate(() => { location.hash = '#/files'; });
  await page.locator('a[href*="@sync/sync-documents"]').click();
  await page.getByRole('button', { name: 'Stop syncing' }).click();
  await page.locator('.sheet .btn.danger').click();
  await settled(page, '#/files');
  await page.goBack();
  await settled(page, '#/machines');
});

accessTest('one Back leaves the pairing form after pairing', PHONE, async (page, open) => {
  await open('#/settings', 'fleet');
  await page.locator('a[href="#/settings/connections"]').click();
  await page.getByRole('link', { name: 'Pair a machine' }).click();
  await page.getByRole('button', { name: 'Paste invite' }).click();
  await page.locator('textarea').fill(`legion-invite-1.${Buffer.from(JSON.stringify({ node: 'tower' })).toString('base64')}`);
  await page.getByRole('button', { name: /^Pair/ }).last().click();
  await settled(page, '#/settings/connections');
  await page.getByText(/^Paired with tower/).waitFor();
  await page.goBack();
  await settled(page, '#/settings');
});

accessTest('an invite is shown again until it is cancelled', PHONE, async (page, open) => {
  const invite = page.getByRole('link', { name: 'Let a device in' });
  const code = page.locator('.invite-line code');
  await open('#/settings/connections', 'fleet');
  await invite.click();
  await page.getByLabel('Name').fill('Tablet');
  await page.getByRole('button', { name: 'Make invite' }).click();
  const made = await code.innerText();
  await page.goBack();
  await invite.click();
  await code.waitFor();
  assert.equal(await code.innerText(), made);
  await page.goBack();
  await page.getByRole('button', { name: 'Cancel the invite for Tablet' }).click();
  await page.getByRole('button', { name: 'Cancel the invite for Tablet' }).waitFor({ state: 'detached' });
  await invite.click();
  await page.getByRole('button', { name: 'Make invite' }).waitFor();
  assert.equal(await code.count(), 0);
});

accessTest('the path of a file leads to its folder', PHONE, async (page, open) => {
  await open('#/files/tower//home/me/Documents/Passport.pdf', 'multi');
  await page.getByText('Passport.pdf is not a folder').waitFor();
  assert.equal(await page.getByRole('button', { name: 'Try again' }).count(), 0);
  await page.getByRole('button', { name: /^Go to .*Documents/ }).click();
  await page.locator('[data-entry-path="/home/me/Documents/Passport.pdf"]').waitFor();
});

accessTest('the page of a machine that is not connected says so', PHONE, async (page, open) => {
  const errors = [];
  page.on('pageerror', (err) => errors.push(err.message));
  await open('#/settings/connections/node/nobody');
  await page.getByText('This machine is no longer in your connections.').waitFor();
  await page.locator('.top .back').click();
  await settled(page, '#/settings/connections');
  await open('#/machines/ghost');
  await page.getByText('There is no machine called ghost.').waitFor();
  assert.deepEqual(errors, []);
});

accessTest('a command stays with the machine it was typed for', DESK, async (page, open) => {
  await open('#/machines/tower/command');
  const line = page.getByLabel('Command', { exact: true });
  await line.fill('rm -rf build');
  await page.locator('a.machine', { hasText: 'pi' }).click();
  await page.locator('.pane-title', { hasText: 'pi' }).waitFor();
  await page.getByRole('tab', { name: 'Command' }).click();
  await line.waitFor();
  assert.equal(await line.inputValue(), '');
  await page.locator('a.machine', { hasText: 'tower' }).click();
  await page.getByRole('tab', { name: 'Command' }).click();
  await page.waitForFunction(() => document.querySelector('.prompt input')?.value === 'rm -rf build');
});

accessTest('text at twice the size keeps its words', PHONE, async (page, open, tracker) => {
  for (const [width, hash] of [390, 320].flatMap((w) =>
    ['#/machines/tower', '#/machines/tower/command', '#/settings', '#/settings/history'].map((h) => [w, h]),
  )) {
    tracker.setStep(`${hash} at ${width}`);
    await page.setViewportSize({ width, height: 640 });
    await open(hash);
    await page.locator('main .seg, main .ov-full, .composer-keep').first().waitFor();
    await page.evaluate(() => {
      for (const [k, v] of [['base', 30], ['sub', 26], ['small', 23], ['title', 44], ['heading', 36]]) {
        document.documentElement.style.setProperty(`--text-${k}`, `${v}px`);
      }
    });
    await page.waitForTimeout(200);
    const cut = await page.evaluate(() =>
      [...document.querySelectorAll(':is(main :is(.seg button, .ov-label, .ov-value, .ov-aside, .ov-figure, .manage-entry .title, .state), .composer-keep)')]
        .filter((el) => el.scrollWidth > el.clientWidth + 1 || el.getBoundingClientRect().right > window.innerWidth + 1)
        .map((el) => el.textContent.trim()),
    );
    assert.deepEqual(cut, [], hash);
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth));
  }
});

accessTest('two running jobs have two names to stop', PHONE, async (page, open) => {
  await open('#/machines/tower');
  const stops = page.locator('.act-ctl button');
  await stops.nth(1).waitFor();
  const names = await stops.evaluateAll((list) => list.map((el) => el.getAttribute('aria-label')));
  assert.equal(new Set(names).size, names.length, names.join(', '));
});

accessTest('every accent takes a finger', PHONE, async (page, open) => {
  await open('#/settings');
  await page.locator('.swatch').first().waitFor();
  const sizes = await page.locator('.swatch').evaluateAll((list) => list.map((el) => [el.offsetWidth, el.offsetHeight]));
  assert.ok(sizes.length > 3);
  for (const [w, h] of sizes) assert.ok(w >= 44 && h >= 44, `${w} x ${h}`);
});

accessTest('deleting from the menu of a file hands the focus to its neighbour', DESK, async (page, open) => {
  for (const [hash, name] of [['#/files/tower/~', 'Videos'], ['#/machines/tower/files', 'Music']]) {
    const row = page.locator(`a[data-entry-path$="/${name}"]`);
    await open(hash, 'multi');
    await row.click({ button: 'right' });
    await page.getByRole('button', { name: 'Delete' }).click();
    await page.locator('.sheet .btn.danger').click();
    await row.waitFor({ state: 'detached' });
    await page.waitForFunction(() => document.activeElement?.dataset.entryPath);
  }
});

accessTest('Back in the header returns to the folder it left', PHONE, async (page, open) => {
  for (const hash of ['#/files/tower/~', '#/machines/tower/files']) {
    await open(hash, 'multi');
    await page.locator('a[data-entry-path$="/docs"]').press('Enter');
    await page.waitForFunction(() => window.location.hash.endsWith('docs'));
    await page.locator('.top .back').press('Enter');
    await settled(page, hash);
    await page.waitForFunction(() => document.activeElement?.dataset.entryPath?.endsWith('/docs'));
  }
});

accessTest('a list with nothing above it stays under its title', DESK, async (page, open) => {
  for (const [hash, mock] of [['@favourites', 'multi'], ['@recent', 'multi'], ['pi/~', 'none'], ['ghost/~', 'multi']]) {
    await open(`#/files/${hash}`, mock);
    await page.locator('.split-right .split-body :is(.list, .empty)').first().waitFor();
    const [title, body] = await page.evaluate(() =>
      ['.split-title', '.split-body'].map((s) => document.querySelector(`.split-right ${s}`).getBoundingClientRect().left),
    );
    assert.equal(body, title, hash);
  }
});

accessTest('a machine that refuses this device is never called off', PHONE, async (page, open) => {
  for (const hash of ['#/machines/pi', '#/machines/pi/services', '#/machines/pi/files', '#/files/pi/~']) {
    await open(hash, 'none');
    await page.getByText('pi refused this device.').waitFor();
    assert.equal(await page.locator('.top small').count(), 0, `${hash} says it once`);
    assert.equal(await page.getByText(/ is off/).count(), 0, hash);
    assert.equal(await page.locator('.power-button, .dock').count(), 0, hash);
  }
  await open('#/files/ghost/~', 'multi');
  await page.getByText('There is no machine called ghost.').waitFor();
});

accessTest('a machine that is off says the same in every section, and wakes from each', PHONE, async (page, open) => {
  const said = [];
  for (const tab of ['', '/files', '/command', '/services', '/projects', '/activity']) {
    await open(`#/machines/laptop${tab}`, 'multi');
    await page.getByRole('button', { name: 'Wake laptop' }).waitFor();
    said.push(await page.locator('main .empty').innerText());
  }
  assert.deepEqual(new Set(said), new Set([said[0]]));
  // A search of its files says it too, and goes on once it is awake.
  await open('#/files/@search?m=laptop&p=~&q=a', 'multi');
  await page.getByRole('button', { name: 'Wake laptop' }).click();
  await page.getByText('laptop is waking up.').waitFor();
  await page.locator('.search-group .row').first().waitFor();

  // With the own machine off, what this device may do is not known. That is not "not allowed".
  await open('#/machines/laptop/files', 'multi,aoff');
  await page.getByRole('button', { name: 'Wake laptop' }).waitFor();
});

accessTest('files are searched as they are typed in a wide window, and the field keeps the focus', DESK, async (page, open) => {
  for (const [hash, label] of [
    ['#/files', 'Search all machines'],
    ['#/files/tower/~', 'Search in Home'],
    ['#/machines/tower/files', 'Search in Home'],
  ]) {
    await open(hash, 'multi');
    await page.getByLabel(label).click();
    await page.keyboard.type('beach', { delay: 20 });
    await page.getByRole('link', { name: /Beach\.mp4/ }).first().waitFor();
    await page.keyboard.press('Home');
    await page.keyboard.type('x');
    await page.waitForFunction(() => window.location.hash.endsWith('q=xbeach'));
    assert.deepEqual(
      await page.evaluate(() => [document.activeElement.ariaLabel, document.activeElement.value, document.activeElement.selectionStart]),
      [label, 'xbeach', 1],
      hash,
    );
    // Emptied, it gives back what stood there, and the next word can be typed at once.
    await page.keyboard.press('ControlOrMeta+a');
    await page.keyboard.press('Backspace');
    await page.waitForFunction((h) => decodeURIComponent(window.location.hash) === h, hash);
    await page.getByRole('group', { name: 'Kind' }).waitFor({ state: 'detached' });
    assert.equal(await page.evaluate(() => document.activeElement.ariaLabel), label);
    await page.keyboard.type('notes', { delay: 20 });
    await page.waitForFunction(() => window.location.hash.endsWith('q=notes'));
    await page.goBack();
    await page.waitForFunction((h) => decodeURIComponent(window.location.hash) === h, hash);
  }

  // A search that was opened by its address goes to its folder.
  await open('#/files/@search?m=tower&p=~&q=beach', 'multi');
  await page.getByLabel('Search in Home').fill('');
  await page.waitForFunction(() => decodeURIComponent(window.location.hash) === '#/files/tower/~');

  // A word that the keyboard is still putting together goes on in the results.
  const keyboard = await page.context().newCDPSession(page);
  for (const hash of ['#/files/tower/~', '#/machines/tower/files']) {
    await open(hash, 'multi');
    await page.getByLabel('Search in Home').click();
    for (const text of ['b', 'be', 'beach']) {
      await keyboard.send('Input.imeSetComposition', { text, selectionStart: text.length, selectionEnd: text.length });
    }
    await keyboard.send('Input.insertText', { text: 'beach' });
    await page.getByRole('link', { name: /Beach\.mp4/ }).first().waitFor();
    assert.match(page.url(), /q=beach$/, hash);
  }
});

accessTest('a phone that is turned keeps the search, the place in a list and the open log', PHONE, async (page, open) => {
  const turn = async () => {
    const { width, height } = page.viewportSize();
    await page.setViewportSize({ width: height, height: width });
    await page.locator(height > width ? '.split' : '.top').waitFor();
  };
  await open('#/files', 'multi');
  await page.getByLabel('Search all machines').pressSequentially('beach');
  await page.getByRole('link', { name: /Beach\.mp4/ }).first().waitFor();
  await turn();
  assert.equal(await page.getByLabel('Search all machines').inputValue(), 'beach');
  await turn();

  await open('#/machines', 'multi,longlist');
  await page.locator('.machine').nth(9).waitFor();
  await page.locator('main.scroll-container').evaluate((el) => el.scrollTo(0, 300));
  await page.waitForTimeout(100);
  await turn();
  await page.waitForFunction(() => document.querySelector('.split-left .split-body').scrollTop === 300);
  assert.equal(await page.locator('.split-right .split-body').evaluate((el) => el.scrollTop), 0);
  await turn();

  await open('#/machines/tower/services', 'multi');
  await page.locator('.item-open').nth(1).click();
  await page.locator('.item-more').waitFor();
  await turn();
  await page.locator('.item-more').waitFor();

  await open('#/machines/tower/projects', 'multi');
  await page.getByRole('button', { name: /^Pull/ }).first().click();
  await page.getByText('Already up to date.').waitFor();
  await turn();
  await page.getByText('Already up to date.').waitFor();

  await open('#/activity', 'multi');
  await page.locator('.act').first().waitFor();
  await page.evaluate(() => {
    for (let i = 0; i < 12; i += 1) window.__LEGION_MOCK_START_JOB__('tower', `step ${i}`);
  });
  await page.getByLabel('Filter activity').fill('step 11');
  await turn();
  assert.equal(await page.getByLabel('Filter activity').inputValue(), 'step 11');
});

accessTest('what could not be read comes by itself once it can', PHONE, async (page, open) => {
  await open('#/settings', 'multi');
  for (const hash of ['#/machines/tower/services', '#/files/tower/~']) {
    await page.evaluate(() => {
      window.__LEGION_MOCK_FAIL_TOOLS__ = ['svc.list', 'fs.list'];
    });
    await open(hash, 'multi');
    await page.getByRole('button', { name: 'Try again' }).waitFor();
    await page.evaluate(() => {
      window.__LEGION_MOCK_FAIL_TOOLS__ = [];
    });
    await page.locator('main .list').waitFor();
    assert.equal(await page.locator('.notice').count(), 0);
  }

  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['pi:fs.find'];
  });
  await open('#/files/@search?q=beach', 'multi');
  await page.getByText('Could not search pi.').waitFor();
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = [];
  });
  await page.getByText('Could not search pi.').waitFor({ state: 'detached', timeout: 9000 });

  // One that refuses is not asked again, and does not keep the others from it.
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool, on }) => {
      if (tool === 'job.list' && on === 'pi') throw { code: 'denied', message: 'No', machine: on };
    };
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['tower:job.list'];
  });
  await open('#/activity', 'multi');
  await page.getByText('Could not read pi and tower').waitFor();
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = [];
  });
  await page.getByText('Could not read pi, so').waitFor({ timeout: 9000 });
});

accessTest('a pull goes on while the person looks elsewhere', DESK, async (page, open) => {
  await open('#/machines/tower/projects', 'multi');
  await page.getByRole('button', { name: /^Pull/ }).first().waitFor();
  await holdAnswer(page, 'proj.pull');
  await page.getByRole('button', { name: /^Pull/ }).first().click();
  await page.getByText('Pulling…').waitFor();
  await page.getByRole('tab', { name: 'Services' }).click();
  await page.locator('.split-right .list').first().waitFor();
  await page.getByRole('tab', { name: 'Projects' }).click();
  await page.getByText('Pulling…').waitFor();
  await letAnswer(page);
  await page.getByText('Already up to date.').waitFor();
});

accessTest('a device that is cut off says so once and calls no machine off', PHONE, async (page, open) => {
  const cut = (on) =>
    page.evaluate((lost) => {
      window.__LEGION_MOCK_CALL_GATE__ = lost
        ? async () => {
            throw { code: 'unreachable', message: 'Could not reach the server.', hint: null, machine: null };
          }
        : null;
      if (lost) window.dispatchEvent(new Event('offline'));
    }, on);
  await open('#/machines', 'multi');
  const head = page.locator('header h1');
  await head.getByText('3 are on, 2 are off').waitFor();
  await cut(true);
  await page.getByText('No machine can be reached right now.').waitFor({ timeout: 20_000 });
  assert.equal(await head.innerText(), 'Machines');
  assert.equal(await page.locator('.machine.off').count(), 2);
  await cut(false);
  await head.getByText('3 are on, 2 are off').waitFor({ timeout: 20_000 });
  assert.equal(await page.locator('.notice').count(), 0);
});

// Started without a network: each says the same once, with one button, and fills in by itself.
for (const [hash, shape, there] of [
  ['#/files/pi/~', PHONE, '[data-entry-path]'],
  ['#/files/pi/~', DESK, '[data-entry-path]'],
  ['#/machines/pi/files', DESK, '[data-entry-path]'],
  ['#/files/pi/~%2FDocuments?view=~%2FDocuments%2Fshopping.txt', PHONE, '.viewer.reader-viewer'],
  ['#/settings/tokens', PHONE, '.manage .list'],
  ['#/settings/history', PHONE, '.manage .list'],
  ['#/settings/checkup', DESK, '.manage .list'],
  ['#/settings/update', PHONE, '.manage .list'],
  ['#/actions/copy', PHONE, '.action-form'],
  ['#/actions/sleep', DESK, '.picker .row'],
]) {
  accessTest(`a device that is cut off from the start: ${hash}, ${shape === DESK ? 'wide' : 'phone'}`, shape, async (page, open) => {
    await page.addInitScript(() => {
      window.__LEGION_MOCK_CALL_GATE__ = async () => {
        throw { code: 'unreachable', message: 'Could not reach the server.', hint: null, machine: null };
      };
    });
    await open(hash, 'multi');
    const said = page.locator('.cut-off:visible, .cut-bar:visible');
    await said.first().waitFor({ timeout: 20_000 });
    const isViewer = hash.includes('?view=');
    if (!isViewer) assert.equal(await page.getByRole('button', { name: 'Try again' }).count(), 1);
    assert.equal(await page.locator('.dot:visible:not(.off)').count(), 0);
    await page.evaluate(() => {
      window.__LEGION_MOCK_CALL_GATE__ = null;
    });
    await page.locator(there).first().waitFor({ timeout: 20_000 });
    await said.first().waitFor({ state: 'hidden', timeout: 20_000 });
  });
}

accessTest('a connection says so where its access could not be read', DESK, async (page, open) => {
  await page.addInitScript(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['tools'];
    // What an owner may do is known without the list of tools.
    window.__LEGION_MOCK_ROLES__ = { tower: 'operator', pi: 'operator' };
  });
  for (const name of ['tower', 'pi']) {
    await open(`#/settings/connections/node/${name}`, 'multi');
    await page.locator('.facts', { hasText: 'Could not be read' }).waitFor();
  }
});

accessTest('the places beside a folder stay where they are when their machine goes off', DESK, async (page, open) => {
  await open('#/files/tower/~%2FPictures', 'multi');
  const pinned = page.locator('.files-home .tile').first();
  await pinned.waitFor();
  const before = await pinned.boundingBox();
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = async ({ on }) => {
      if (!on || on === 'tower') throw { code: 'unreachable', message: 'Could not reach the server.', hint: null, machine: null };
    };
  });
  await page.locator('.split-right').getByText('tower is off.').waitFor({ timeout: 20_000 });
  assert.deepEqual(await pinned.boundingBox(), before);
});

accessTest('a file that did not come opens when its machine is back, and then says nothing of it', PHONE, async (page, open) => {
  const gate = (kind) =>
    page.evaluate((how) => {
      window.__LEGION_MOCK_CALL_GATE__ = async ({ tool }) => {
        if (how === 'lost') throw { code: 'unreachable', message: 'Could not reach the server.', hint: null, machine: null };
        if (how === 'slow' && tool === 'fs.read') await new Promise(() => {});
      };
    }, kind);
  const show = (name) =>
    page.evaluate((file) => {
      window.location.hash = `#/files/tower/~%2FFormats?view=~%2FFormats%2F${file}`;
    }, name);
  const viewer = page.locator('.viewer');
  await open('#/files/tower/~%2FFormats', 'multi,formats');
  await page.locator('[data-entry-path]').first().waitFor();
  await gate('lost');
  // Without an extension, only its contents tell that it is text.
  await show('README');
  await viewer.getByText(/reach(ed)? .*right now/).waitFor();
  await gate('');
  await viewer.locator('.viewer-text').waitFor({ timeout: 20_000 });
  await gate('slow');
  await show('installer.apk');
  await viewer.getByText('installer.apk').first().waitFor();
  await show('README');
  await viewer.getByText('Loading…').waitFor();
});

accessTest('sending offers no machine as on while none is heard', DESK, async (page, open) => {
  await open('#/files/pi/~%2FDocuments', 'multi');
  await page.locator('[data-entry-path]').first().waitFor();
  await page.evaluate(() => {
    window.__LEGION_MOCK_CALL_GATE__ = async () => {
      throw { code: 'unreachable', message: 'Could not reach the server.', hint: null, machine: null };
    };
    window.dispatchEvent(new Event('offline'));
  });
  await page.locator('.cut-bar').waitFor({ timeout: 20_000 });
  await page.locator('[data-entry-path]').first().click({ button: 'right' });
  await page.getByText('Send to', { exact: false }).first().click();
  const sheet = page.locator('.sheet');
  await sheet.getByText('Not reachable').first().waitFor();
  assert.equal(await sheet.locator('.dot:not(.off)').count(), 0);
});

accessTest('a service goes on starting while the person looks elsewhere', DESK, async (page, open) => {
  await open('#/machines/tower/services', 'multi');
  const start = page.getByRole('button', { name: 'Start backup-nightly' });
  await start.waitFor();
  await holdAnswer(page, 'svc.start');
  await start.click();
  const away = async () => {
    await page.getByRole('tab', { name: 'Overview' }).click();
    await page.locator('.overview').waitFor();
  };
  await away();
  await page.getByRole('tab', { name: 'Services' }).click();
  await page.getByText('Starting…').waitFor();
  await start.press('Enter');
  assert.equal(await page.evaluate(() => window.__LEGION_MOCK_CALLS__.filter((c) => c.tool === 'svc.start').length), 1);
  await letAnswer(page);
  await page.getByRole('button', { name: 'Restart backup-nightly' }).waitFor();
});

accessTest('a restart that was called off is gone from the Overview too', PHONE, async (page, open) => {
  await open('#/machines/pi', 'multi');
  await page.getByText('Using it now').waitFor();
  await page.locator('.power-button').click();
  await page.getByText('Restart', { exact: true }).click();
  await page.locator('.sheet').getByRole('button', { name: /^Restart/ }).click();
  await page.getByText(/^Restarting/).first().waitFor();
  await page.getByRole('button', { name: 'Cancel' }).click();
  await page.getByText('pi stays on').waitFor();
  await page.getByText(/^Restarting/).first().waitFor({ state: 'detached' });
});

accessTest('tools that could not be read at the start come once the machine lists them', PHONE, async (page, open) => {
  await page.addInitScript(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['tower:tools'];
  });
  await open('#/actions/copy', 'multi');
  await page.locator('.notice').waitFor();
  assert.equal(await page.getByText('That action is not available here.').count(), 0, 'not known yet');
  await page.evaluate(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = [];
  });
  await page.getByRole('button', { name: 'Run' }).waitFor({ timeout: 20_000 });
});

accessTest('a machine that stops answering leaves the pane, the selection and the marked result where they are', DESK, async (page, open) => {
  const towerAway = () =>
    page.evaluate(() => {
      // Another machine goes on telling about the fleet.
      window.__LEGION_MOCK__.setMachineReachable('tower', false);
    });
  await open('#/files', 'multi');
  await page.locator('.split-right [data-entry-path]').first().waitFor();
  await towerAway();
  await page.getByText('tower is off.').waitFor({ timeout: 20_000 });
  await open('#/actions', 'multi');
  await page.getByRole('combobox').fill('restart');
  const marked = page.locator('[role=option][aria-selected=true]');
  while (!/Restart pi/.test(await marked.innerText())) await page.keyboard.press('ArrowDown');
  await page.evaluate(() => window.__LEGION_MOCK__.setMachineReachable('pi', false));
  await page.getByRole('option', { name: 'Restart pi' }).waitFor({ state: 'detached', timeout: 20_000 });
  assert.equal(await marked.count(), 0);
});

accessTest('the focus comes back to what started the work on a project', DESK, async (page, open) => {
  await open('#/machines/tower/projects', 'multi');
  const run = page.getByRole('button', { name: /^Run check, / }).first();
  await run.waitFor();
  const name = await run.getAttribute('aria-label');
  await run.press('Enter');
  await page.getByText(/^Ran check in/).waitFor();
  await page.waitForFunction((label) => document.activeElement?.getAttribute('aria-label') === label, name);

  // From the menu, the button of the menu keeps it, also while the work runs.
  const more = page.getByRole('button', { name: 'More for legion' });
  await more.press('Enter');
  await page.locator('.sheet, .menu').getByRole('button', { name: 'Run test', exact: true }).press('Enter');
  await page.getByText(/^Ran test in/).waitFor();
  await page.waitForTimeout(150);
  assert.equal(await page.evaluate(() => document.activeElement.getAttribute('aria-label')), 'More for legion');
});

accessTest('large text on a small phone cuts off no state and no figure', SMALL, async (page, open) => {
  for (const [hash, mock, words] of [
    ['#/machines', 'multi', '.machine-word'],
    ['#/machines/tower', 'multi', '.ov-prog .ov-figure'],
    ['#/settings/connections', 'fleet', '.value-row .title, .value-row .value'],
  ]) {
    await open(hash, mock);
    await page.evaluate(() => {
      const sheet = new CSSStyleSheet();
      sheet.replaceSync(':root{--text-base:30px;--text-sub:26px;--text-small:24px}');
      document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet];
    });
    await page.locator(words).first().waitFor();
    const cut = await page.evaluate(
      (selector) =>
        [...document.querySelectorAll(selector)]
          .filter((el) => el.scrollWidth > el.clientWidth + 1 || el.getBoundingClientRect().right > window.innerWidth)
          .map((el) => el.textContent),
      words,
    );
    assert.deepEqual(cut, [], hash);
  }
});

accessTest('a question closed while it runs still says what went wrong', DESK, async (page, open) => {
  await open('#/machines/tower', 'multi');
  await page.locator('.power-button').click();
  await page.getByRole('button', { name: 'Sleep', exact: true }).click();
  await holdAnswer(page, 'power.sleep');
  await page.locator('.sheet .btn.danger').click();
  await page.locator('.sheet .btn.danger[aria-busy="true"]', { hasText: 'Sleep' }).waitFor();
  await page.keyboard.press('Escape');
  await page.locator('.sheet').waitFor({ state: 'detached' });
  await letAnswer(page);
  await page.locator('.toast-banner.error', { hasText: 'tower is busy: Build' }).waitFor();
});

accessTest('a sheet opened while another one leaves stays', DESK, async (page, open) => {
  await open('#/machines');
  await page.locator('.machine').first().waitFor();
  const result = await page.evaluate(async () => {
    const { openDialog } = await import('/lib/history.js');
    let closed = 0;
    const gone = openDialog(() => {});
    gone();
    await new Promise((r) => setTimeout(r));
    const leave = openDialog(() => {
      closed += 1;
    });
    await new Promise((r) => setTimeout(r, 300));
    const entry = Boolean(window.history.state?.legionDialog);
    window.history.back();
    await new Promise((r) => setTimeout(r, 300));
    const byBack = closed;
    leave();
    return { entry, byBack };
  });
  assert.deepEqual(result, { entry: true, byBack: 1 });
});

accessTest('a row that is chosen looks chosen under the pointer too', DESK, async (page, open) => {
  await open('#/activity', 'multi');
  const row = page.locator('.split-left a.row').first();
  await row.click();
  await page.locator('.split-left a.row.selected').waitFor();
  const colour = () =>
    row.evaluate((el) => [el, el.parentElement].map((each) => getComputedStyle(each).backgroundColor).join(' '));
  await page.waitForTimeout(300);
  const under = await colour();
  await page.mouse.move(900, 700);
  await page.waitForTimeout(300);
  assert.equal(under, await colour());
});

accessTest('a synced folder opens in the app', DESK, async (page, open) => {
  await open('#/files/@sync/sync-camera', 'multi');
  await page.locator('.sync-folder').waitFor();
  await page.getByRole('button', { name: /two versions/ }).click();
  await page.locator('.sheet').waitFor();
  const lost = await page.evaluate(() => window.__LEGION_MOCK_CALLS__.filter((c) => c.tool.startsWith('sync.') && !c.on).length);
  assert.equal(lost, 0);
});

for (const [where, hash] of [['Activity', '#/activity'], ['the Activity of that machine', '#/machines/pi/activity']]) {
  accessTest(`what starts on another machine shows up in ${where}`, DESK, async (page, open) => {
    await open(hash, 'multi,calm');
    await page.waitForFunction(() => window.__LEGION_MOCK_CALLS__?.some((c) => c.tool === 'job.list' && c.args.limit && c.on === 'pi'));
    await page.evaluate(() => window.__LEGION_MOCK_START_JOB__('pi', 'nightly-backup'));
    // Nobody touches the page. The fleet is asked every 15 seconds, and that is how it gets known.
    await page.locator('.row', { hasText: /nightly.backup/i }).first().waitFor({ timeout: 30_000 });
  });
}

accessTest('how a command ended is said, not only shown', DESK, async (page, open) => {
  await open('#/machines/tower/command', 'multi');
  const said = page.locator('p.sr-only[role="status"]');
  await said.waitFor({ state: 'attached' });
  assert.equal(await said.textContent(), '');
  await page.getByLabel('Command', { exact: true }).fill('pwd');
  await page.keyboard.press('Enter');
  await page.waitForFunction(() => document.querySelector('p.sr-only[role="status"]').textContent === 'Done');
});

accessTest('a device list that did not arrive locks nobody out in words', PHONE, async (page, open) => {
  await page.addInitScript(() => {
    window.__LEGION_MOCK_FAIL_TOOLS__ = ['device.list'];
  });
  await open('#/settings/connections/incoming/phone', 'multi');
  await page.getByText('did not list its devices').waitFor();
  assert.equal(await page.getByText('no longer let in').count(), 0);
});

accessTest('turning the phone waits for the sheet that is being filled in', PHONE, async (page, open) => {
  await open('#/settings/custom-tools', 'multi');
  await page.getByRole('button', { name: 'New tool' }).first().click();
  const name = page.locator('.sheet input').first();
  await name.fill('backup');
  await page.setViewportSize({ width: 844, height: 390 });
  await page.waitForTimeout(500);
  assert.equal(await name.inputValue(), 'backup');
  await page.keyboard.press('Escape');
  await page.locator('.split').waitFor();
});

accessTest('Enter and a second click never stop a command, Stop does', DESK, async (page, open) => {
  await page.addInitScript(() => {
    window.aborts = 0;
    const abort = AbortController.prototype.abort;
    AbortController.prototype.abort = function (...args) {
      if (window.__LEGION_MOCK_CALL_GATE__) window.aborts += 1;
      return abort.apply(this, args);
    };
  });
  const aborts = () => page.evaluate(() => window.aborts);
  await open('#/machines/tower/command');
  const line = page.getByLabel('Command', { exact: true });
  await line.fill('sleep 9');
  await holdAnswer(page, 'exec.run');
  await page.getByRole('button', { name: 'Run', exact: true }).dblclick({ delay: 10 });
  await page.getByRole('button', { name: 'Stop', exact: true }).waitFor();
  await line.fill('ls');
  await line.press('Enter');
  await page.waitForTimeout(200);
  assert.equal(await aborts(), 0);
  assert.equal(await line.inputValue(), 'ls');
  await page.getByRole('button', { name: 'Stop', exact: true }).click({ delay: 20 });
  assert.equal(await aborts(), 1);
});

accessTest('a command says only what it will do while it starts and runs', DESK, async (page, open) => {
  await open('#/machines/tower/command');
  const line = page.getByLabel('Command', { exact: true });
  const keep = page.getByLabel('Keep running after I leave');
  await line.fill('sleep 9');
  await holdAnswer(page, 'exec.run');
  await line.press('Enter');
  await page.getByRole('button', { name: 'Stop', exact: true }).waitFor();
  assert.ok(await keep.isDisabled(), 'leaving still ends it');
  await letAnswer(page, 'exec.run');
  await page.waitForFunction(() => !document.querySelector('.composer-keep input').disabled);
  await keep.check();
  await line.fill('make');
  await holdAnswer(page, 'job.start');
  await page.getByLabel('Name for background task').press('Enter');
  await page.getByRole('button', { name: 'Starting', exact: true }).waitFor();
  assert.equal(await page.getByRole('button', { name: 'Stop', exact: true }).count(), 0, 'nothing to stop yet');
  await letAnswer(page, 'job.start');
  await page.getByRole('button', { name: /^Follow output of / }).waitFor();
});

accessTest('a background command whose answer was lost is asked for again, and starts once', DESK, async (page, open) => {
  await open('#/machines/tower/command');
  await page.evaluate(() => {
    window.starts = [];
    window.__LEGION_MOCK_CALL_GATE__ = ({ tool, args, on }) => {
      if (tool !== 'job.start') return;
      window.starts.push(args.key);
      if (window.starts.length === 1) throw { code: 'unreachable', message: 'connection reset', hint: null, machine: on };
    };
  });
  await page.getByLabel('Keep running after I leave').check();
  await page.getByLabel('Command', { exact: true }).fill('make');
  await page.getByRole('button', { name: 'Run', exact: true }).click();
  await page.getByRole('button', { name: /^Follow output of / }).waitFor();
  const [first, second, ...more] = await page.evaluate(() => window.starts);
  assert.ok(first && first === second && more.length === 0, 'one key for both');
});

accessTest('a tool starts from its fields only, and nothing in it changes while it runs', DESK, async (page, open) => {
  await open('#/actions/all/exec.run', 'multi,tech');
  await page.locator('#tool-target-on').selectOption('multi');
  await page.locator('#arg-cmd').fill('ls');
  await holdAnswer(page, 'exec.run');
  await page.getByLabel('Edit arguments as raw JSON').press('Enter');
  const stop = page.getByRole('button', { name: 'Stop', exact: true });
  await page.waitForTimeout(200);
  assert.equal(await stop.count(), 0, 'a switch beside the fields runs nothing');
  await page.locator('#arg-cmd').press('Enter');
  await stop.waitFor();
  assert.equal(await page.locator('[data-typed] :is(input, select, textarea, .chip-btn):enabled').count(), 0);
  await letAnswer(page, 'exec.run');
});

accessTest('Send to works by keyboard, and choosing a folder keeps the place', DESK, async (page, open) => {
  const focused = (selector) => page.waitForFunction((s) => document.activeElement?.matches(s), selector);
  await open('#/files/tower/~');
  await page.locator('a[data-entry-path="/home/me/notes.txt"]').focus();
  await page.keyboard.press('Space');
  await page.getByRole('button', { name: 'Send to' }).first().click();
  const sheet = page.locator('.sheet');
  const chosen = () => sheet.getByRole('radiogroup', { name: 'Destination' }).locator('[aria-checked=true] .title').textContent();
  await sheet.getByRole('radio', { name: /^pi/ }).focus();
  await page.keyboard.press('ArrowDown');
  assert.equal(await chosen(), 'studio');
  await focused('[role=radio][aria-checked=true]');
  await page.keyboard.press('Tab');
  await focused('[aria-label="Wake laptop"]');
  const change = sheet.locator('[data-step=folder]');
  await change.focus();
  await page.keyboard.press('Enter');
  await sheet.getByRole('heading', { name: 'Folder on studio' }).waitFor();
  await focused('.sheet');
  await sheet.getByRole('button', { name: /^Use / }).focus();
  await page.keyboard.press('Enter');
  await focused('[data-step=folder]');
});

for (const viewport of [{ width: 844, height: 390 }, { width: 320, height: 568 }]) {
  accessTest(`the buttons a sheet ends with stay in view at ${viewport.width}`, { ...PHONE, viewport }, async (page, open) => {
    const inView = async () => {
      await page.waitForTimeout(400);
      return page.locator('.sheet > .actions .btn').evaluateAll((list) =>
        list.length > 0 && list.every((el) => {
          const box = el.getBoundingClientRect();
          return [box.top + 3, box.bottom - 3].every((y) => el.contains(document.elementFromPoint(box.left + box.width / 2, y)));
        }));
    };
    const large = () => page.evaluate(() => { document.documentElement.dataset.text = 'large'; });
    await open('#/files/@search?q=holiday');
    await page.getByRole('button', { name: /^More/ }).first().click();
    await large();
    assert.ok(await inView(), 'More filters');
    await open('#/files/tower//home/me/Videos/Holiday', 'multi');
    await page.locator('a[data-entry-path$="/Raw"]').dispatchEvent('contextmenu', { button: 2 });
    await page.locator('.sheet .row', { hasText: 'Send to' }).click();
    await large();
    assert.ok(await inView(), 'Send to');
  });
}

accessTest('a double click never confirms what it opened, and turns a switch twice', DESK, async (page, open) => {
  await open('#/machines/tower', 'multi');
  await page.locator('.ov-prog').first().click();
  const stop = page.locator('.sheet .btn.danger');
  await stop.waitFor();
  await page.waitForTimeout(600);
  await stop.dblclick({ delay: 10 });
  await page.getByText('Anything unsaved').waitFor();
  assert.equal(await page.evaluate(() => window.__LEGION_MOCK_CALLS__.filter((c) => c.tool === 'sys.kill').length), 0);
  await open('#/settings/appearance');
  const row = page.locator('label.switch').first();
  const was = await row.locator('input').isChecked();
  await row.locator('span').first().dblclick({ delay: 10 });
  await page.waitForTimeout(200);
  assert.equal(await row.locator('input').isChecked(), was);
});

accessTest('a stroke across the command line does not end what runs', PHONE, async (page, open) => {
  const stroke = async () => {
    const touch = await page.context().newCDPSession(page);
    const send = (type, x) => touch.send('Input.dispatchTouchEvent', { type, touchPoints: x ? [{ x, y: 400 }] : [] });
    await send('touchStart', 300);
    for (let x = 270; x >= 100; x -= 30) await send('touchMove', x);
    await send('touchEnd');
  };
  await open('#/machines/tower/command');
  await page.getByLabel('Command', { exact: true }).fill('sleep 9');
  await holdAnswer(page, 'exec.run');
  await page.keyboard.press('Enter');
  await page.getByRole('button', { name: 'Stop', exact: true }).waitFor();
  await stroke();
  await page.waitForTimeout(300);
  assert.match(page.url(), /command$/);
  await letAnswer(page, 'exec.run');
  await page.getByRole('button', { name: 'Stop', exact: true }).waitFor({ state: 'detached' });
  await stroke();
  await page.waitForURL(/services$/);
});

accessTest('the keyboard stays beside what it removed', DESK, async (page, open) => {
  const focused = (selector) => page.waitForFunction((s) => document.activeElement?.matches(s), selector);
  const confirm = async () => {
    await page.locator('.sheet .btn.danger').focus();
    await page.keyboard.press('Enter');
    await page.locator('.sheet').waitFor({ state: 'detached' });
  };
  await open('#/settings/tokens', 'multi');
  const remove = page.getByRole('button', { name: /^Remove / });
  await remove.first().waitFor();
  for (let left = (await remove.count()) - 1; left >= 0; left -= 1) {
    await remove.first().focus();
    await page.keyboard.press('Enter');
    await confirm();
    await page.waitForFunction((n) => document.querySelectorAll('button[aria-label^="Remove "]').length === n, left);
    await focused(left > 0 ? 'button[aria-label^="Remove "]' : 'a, button, .scroll-container');
  }
  await open('#/settings/connections', 'multi');
  await page.locator('a[href*="/incoming/"]').nth(1).focus();
  await page.keyboard.press('Enter');
  await page.getByRole('button', { name: 'Remove', exact: true }).focus();
  await page.keyboard.press('Enter');
  await confirm();
  await settled(page, '#/settings/connections');
  await focused('.split-right a.row');
});

accessTest('what a machine does not let this device do is not offered there', DESK, async (page, open) => {
  await page.addInitScript(() => {
    window.__LEGION_MOCK_ROLES__ = { pi: 'observer' };
  });
  await open('#/machines/pi', 'multi');
  await page.locator('.power-button').click();
  await page.getByText('Power controls are not allowed on this device').waitFor();
  await open('#/actions', 'multi');
  await page.getByRole('combobox').fill('restart');
  await page.getByRole('option', { name: 'Restart studio' }).waitFor();
  assert.equal(await page.getByRole('option', { name: 'Restart pi' }).count(), 0);
});

accessTest('a power sheet says what runs only once the machine said it', DESK, async (page, open) => {
  await open('#/machines/tower', 'multi');
  for (const [answers, said] of [[true, '2 jobs are running'], [false, 'Could not read what is running on it.']]) {
    await page.locator('.power-button').click();
    await page.locator('button:enabled', { hasText: /^Shut down$/ }).waitFor();
    await page.evaluate((ok) => {
      window.__LEGION_MOCK_CALL_GATE__ = ({ tool, on }) => {
        if (tool !== 'job.list' && tool !== 'power.status') return null;
        return window.answered.then(() => (ok ? null : Promise.reject({ code: 'denied', message: 'no', hint: null, machine: on })));
      };
      window.answered = new Promise((resolve) => {
        window.answer = resolve;
      });
    }, answers);
    await page.getByText('Shut down', { exact: true }).last().click();
    const sheet = page.getByRole('dialog');
    await sheet.getByText('Looking at what runs there…').waitFor();
    await page.evaluate(() => window.answer());
    await sheet.getByText(said).waitFor();
    await page.evaluate(() => {
      window.__LEGION_MOCK_CALL_GATE__ = null;
    });
    await sheet.getByRole('button', { name: 'Cancel' }).click();
    await sheet.waitFor({ state: 'detached' });
  }
});
