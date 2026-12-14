#!/usr/bin/env node
/* The settings page's mood preview reaches the floating widget (ui/shared/render.js),
 * outside a browser: the dashboard steps through the repertoire and sends the kind it
 * landed on, and previewPlay must start that very reaction in the widget's own renderer.
 *   node --test scripts/render-fx-preview.test.js        (also run by CI) */
'use strict';

const test = require('node:test');
const assert = require('node:assert');
const path = require('path');

global.self = {};
for (const f of ['i18n.js', 'util.js', 'logos.js', 'render.js']) {
  require(path.join(__dirname, '..', 'ui', 'shared', f));
}
const R = global.self.AM_RENDER;
const I18N = global.self.AM_I18N;

const settings = {
  providers: {},
  taskbar: { logo: true, label: true, bar: true, percent: true },
  floating: { logo: true, name: true },
  alertThresholds: [80, 95],
  valueMode: 'used',
  opacity: 1,
  moods: true,
};
const claude = { id: 'claude', name: 'Claude', enabled: true, detected: true, windows: [], logFiles: 0, tokens: {} };
const usage = { providers: [claude] };
/** The floating card, with the svg markers for logos and icons cut out. */
const card = (at) => R.widget({ mode: 'floating', usage, settings, now: at }).replace(/<svg[\s\S]*?<\/svg>/g, '');

for (const lang of ['ko', 'en']) {
  test(`${lang}: a named poke plays in this window's card`, () => {
    I18N.setLang(lang);
    const at = Date.now();
    assert.equal(R.previewPlay('poke', 'claude', 'blush', at), true);
    const html = card(at + 200);
    assert.match(html, /class="prov mood poke-blush"/, 'the card carries the poke reaction');
    assert.ok(html.includes(I18N.t('w.poke.blush')), 'with its line');
    assert.ok(R.fxNext(at + 200) > 0, 'the widget is told when to re-render');
    // and it is gone once its time is up
    assert.doesNotMatch(card(at + R.MOOD_MS + 1), /class="prov mood/);
  });

  test(`${lang}: a named encounter plays, and chaos gets its own stages`, () => {
    I18N.setLang(lang);
    const at = Date.now();
    assert.equal(R.previewPlay('enc', 'claude', 'sweat', at), true);
    assert.match(card(at + 200), /class="prov mood enc-sweat"/);
    assert.equal(R.previewPlay('enc', 'claude', 'chaos', at), true);
    assert.match(card(at + 200), /class="w floating chaos-bounce"/);
    assert.match(card(at + 3000), /class="w floating chaos-still"/);
    assert.doesNotMatch(card(at + R.CHAOS_MS.line + 1), /class="w floating chaos/);
  });

  test(`${lang}: the strip stays calm, and an unknown kind is refused`, () => {
    I18N.setLang(lang);
    const at = Date.now();
    R.previewPlay('poke', 'claude', 'shyheart', at);
    assert.doesNotMatch(R.widget({ mode: 'taskbar', usage, settings, now: at + 200 }).replace(/<svg[\s\S]*?<\/svg>/g, ''), /mood/);
    R.previewPlay('enc', 'claude', 'sleep', at);
    assert.equal(R.previewPlay('poke', 'claude', 'nonsense', at), false);
    assert.equal(R.previewPlay('enc', 'claude', 'nonsense', at), false);
    // the refused ones leave the encounter that was already playing alone
    assert.match(card(at + 200), /class="prov mood enc-sleep"/);
  });
}

test('the dashboard steps through one kind per press, and hands it over', () => {
  const at = Date.now();
  const pokes = new Set();
  for (let i = 0; i < R.POKES.length; i++) {
    const kind = R.previewPoke('claude', at);
    pokes.add(kind);
    assert.equal(R.previewPlay('poke', 'claude', kind, at), true, `the widget takes ${kind}`);
    assert.match(card(at + 100), new RegExp(`class="prov mood poke-${kind}"`));
  }
  assert.equal(pokes.size, R.POKES.length, 'every poke comes up once');
  const encs = new Set();
  for (let i = 0; i < R.ENCOUNTERS.length + 1; i++) encs.add(R.previewEncounter('claude', at));
  assert.ok(encs.has('chaos'), 'the preview includes chaos, which never comes at random');
});

test('every mood shows a stroke icon beside the name, never an emoji', () => {
  const at = Date.now();
  for (const [src, list] of [['poke', R.POKES], ['enc', R.ENCOUNTERS]]) {
    for (const m of list) {
      assert.equal(R.previewPlay(src, 'claude', m.id, at), true);
      const html = R.widget({ mode: 'floating', usage, settings, now: at + 100 });
      const mark = /<span class="mo"[^>]*>([\s\S]*?)<\/span>/.exec(html);
      assert.ok(mark, `${m.id} has its mark`);
      assert.match(mark[1], /^<svg viewBox="0 0 24 24">[\s\S]+<\/svg>$/, `${m.id} is drawn as an svg`);
      assert.doesNotMatch(html, /\p{Extended_Pictographic}/u, `${m.id} renders no emoji`);
    }
  }
});
