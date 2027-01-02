#!/usr/bin/env node
/* The low-quota bubble and its sound in the real widget window code (ui/widget/widget.js
 * with the shared scripts), outside a browser: a stub page and a stub app that counts sounds.
 *   node --test scripts/widget-meme.test.js        (also run by CI) */
'use strict';

const test = require('node:test');
const assert = require('node:assert');
const fs = require('fs');
const path = require('path');
const vm = require('vm');

const UI = path.join(__dirname, '..', 'ui');
const SCRIPTS = ['shared/i18n.js', 'shared/util.js', 'shared/logos.js', 'shared/render.js', 'widget/widget.js'];

const antigravity = (...used) => ({
  id: 'antigravity', name: 'Antigravity', enabled: true, detected: true, source: 'api', logFiles: 0, tokens: {},
  windows: used.map((usedPercent, i) => ({ id: ['5h', '7d'][i], label: ['5H', 'WK'][i], usedPercent })),
});
const LOW = antigravity(97, 30);
const GONE = antigravity(100, 30);
const FINE = antigravity(10, 30);
const MISSING = antigravity();

/** A widget window of its own, on a clock the test moves. */
async function open(first, patch) {
  const opts = { logo: true, name: true, label: true, bar: true, percent: true };
  const settings = {
    language: 'ko', mode: 'floating', docked: true, scale: 1, opacity: 1, providers: {}, alertThresholds: [80, 95],
    valueMode: 'used', moods: false, notifications: true, taskbar: opts, floating: opts, ...patch,
  };
  const on = {};
  const w = { sounds: 0, now: Date.now() };
  const root = {
    style: {}, innerHTML: '', addEventListener() {},
    firstElementChild: { getBoundingClientRect: () => ({ width: 300, height: 100 }) },
  };
  const page = {
    agentMeter: {
      init: async () => ({ usage: { providers: [first] }, settings }),
      on: (channel, cb) => (on[channel] = cb),
      widgetResize() {},
      memeSound: async () => void w.sounds++,
    },
    AM_THEME: { apply() {} },
    document: { documentElement: {}, getElementById: () => root, addEventListener() {} },
    Date: class extends Date {
      constructor(...a) {
        super(...(a.length ? a : [w.now]));
      }
      static now() {
        return w.now;
      }
    },
    setTimeout: () => 0, clearTimeout() {}, setInterval: () => 0,
  };
  page.window = page.self = page;
  vm.createContext(page);
  for (const f of SCRIPTS) vm.runInContext(fs.readFileSync(path.join(UI, f), 'utf8'), page, { filename: f });
  await new Promise(setImmediate); // init() has answered and the first render is done
  /** The next usage snapshot, 15 s later like the app's log polls. */
  w.poll = (p) => {
    w.now += 15_000;
    on.usage({ providers: [p] });
  };
  w.set = (more) => on.settings({ ...settings, ...more });
  w.bubble = () => /class="meme( done)?"/.test(root.innerHTML);
  w.chaos = () => /class="w floating chaos-/.test(root.innerHTML);
  return w;
}

for (const mode of ['floating', 'taskbar']) {
  test(`${mode}: the same low limit warns once, also across samples without a reading`, async () => {
    const w = await open(LOW, { mode });
    assert.ok(w.bubble(), 'the first low reading shows the bubble');
    assert.equal(w.sounds, 1);
    for (const p of [LOW, MISSING, LOW, LOW, MISSING, MISSING, LOW]) {
      w.poll(p);
      assert.ok(!w.bubble(), 'no second bubble');
    }
    assert.equal(w.sounds, 1);
  });

  test(`${mode}: a limit that recovered or was reset warns again the next time`, async () => {
    const w = await open(LOW, { mode });
    w.poll(FINE);
    w.poll(LOW);
    assert.ok(w.bubble());
    assert.equal(w.sounds, 2);
    const reset = antigravity(0);
    reset.windows[0].stale = true;
    w.poll(reset);
    w.poll(LOW);
    assert.equal(w.sounds, 3);
    w.poll(GONE);
    assert.equal(w.sounds, 4, 'running out entirely is news of its own');
  });

  test(`${mode}: no sound with notifications off, the bubble still shows`, async () => {
    const w = await open(LOW, { mode, notifications: false });
    assert.ok(w.bubble());
    w.poll(FINE);
    w.poll(LOW);
    assert.ok(w.bubble());
    assert.equal(w.sounds, 0);
    // turned on later: nothing to catch up on, the next crossing is heard
    w.set({ notifications: true });
    assert.equal(w.sounds, 0);
    w.poll(FINE);
    w.poll(LOW);
    assert.equal(w.sounds, 1);
  });
}

test('moods: a limit at 0% gets its chaos once, also across samples without a reading', async () => {
  const w = await open(GONE, { moods: true });
  assert.ok(w.chaos());
  w.poll(GONE); // the chaos is over: the 0% bubble follows
  assert.ok(!w.chaos() && w.bubble());
  assert.equal(w.sounds, 1);
  for (const p of [MISSING, GONE, GONE, MISSING, GONE]) {
    w.poll(p);
    assert.ok(!w.chaos() && !w.bubble());
  }
  assert.equal(w.sounds, 1);
});
