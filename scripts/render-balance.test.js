#!/usr/bin/env node
/* DeepSeek balance in the widget renderer (ui/shared/render.js), outside a browser.
 *   node --test scripts/render-balance.test.js        (also run by CI) */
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
const tr = (k) => I18N.t(k);

const now = Date.now();
const settings = {
  providers: { deepseek: { visible: true, apiKeyMask: 'sk-…f3a9' } },
  taskbar: { logo: true, label: true, bar: true, percent: true },
  floating: { logo: true, name: true },
  alertThresholds: [80, 95],
  valueMode: 'remaining',
  opacity: 1,
  moods: false,
};
const deepseek = (balance) => ({
  id: 'deepseek', name: 'DeepSeek', enabled: true, detected: true, windows: [], logFiles: 0, tokens: {}, balance,
});
/** The rendered widget without SVG markup (logos and icons). */
const widget = (mode, p) => R.widget({ mode, usage: { providers: [p] }, settings, now }).replace(/<svg[\s\S]*?<\/svg>/g, '');

for (const lang of ['ko', 'en']) {
  test(`${lang}: {"is_available": false, "balance_infos": []} reads as unavailable, not pending`, () => {
    I18N.setLang(lang);
    // as the app sends it: an unavailable account, nothing in any currency, the warning on
    const p = deepseek({ at: now, available: false, infos: [], low: '' });
    for (const mode of ['floating', 'taskbar']) {
      const html = widget(mode, p);
      assert.ok(html.includes(tr('bal.unavailableShort')), `${mode}: says unavailable`);
      assert.ok(!html.includes(tr('bal.waiting')) && !html.includes(tr('bal.noKey')), `${mode}: not "checking"`);
      assert.match(html, /class="bal low"/, `${mode}: shown as a warning`);
    }
    const tip = R.tooltip(p, settings, now);
    assert.ok(tip.includes(`! ${tr('bal.low')}`), 'the low-balance warning stays in the tooltip');
    assert.ok(tip.includes(`! ${tr('bal.unavailable')}`));
    assert.ok(tip.includes(tr('bal.none')));
    // infos missing entirely is treated the same way
    assert.ok(widget('floating', deepseek({ at: now, available: false })).includes(tr('bal.unavailableShort')));
  });

  test(`${lang}: an available account without currency lines says "no balance", without a warning`, () => {
    I18N.setLang(lang);
    const p = deepseek({ at: now, available: true, infos: [] });
    const html = widget('floating', p);
    assert.ok(html.includes(tr('bal.noneShort')));
    assert.ok(!/class="bal low"/.test(html));
    assert.ok(!R.tooltip(p, settings, now).includes(`! ${tr('bal.low')}`));
  });

  test(`${lang}: balances per currency and the waiting state still render`, () => {
    I18N.setLang(lang);
    const p = deepseek({
      at: now,
      available: true,
      low: 'USD',
      infos: [
        { currency: 'CNY', total: 110, granted: 10, toppedUp: 100 },
        { currency: 'USD', total: 3.5, granted: 0, toppedUp: 3.5 },
      ],
    });
    const card = widget('floating', p);
    assert.ok(card.includes('110.00') && card.includes('3.50'));
    assert.match(card, /<div class="bal low"><span class="cur">USD<\/span>/);
    assert.ok(widget('taskbar', p).includes('<small>CNY</small>110.00'));
    // a key but no answer yet: "checking", not "unavailable"
    const waiting = widget('floating', deepseek(null));
    assert.ok(waiting.includes(tr('bal.waiting')));
    assert.ok(!waiting.includes(tr('bal.unavailableShort')));
  });
}
