#!/usr/bin/env node
/* The UI tells scanner (scripts/scan-ui.js): each rule fires on its tell, stays quiet on the
 * calm version, honours "unvibe-ok", and the shipped ui/ scans clean.
 *   node --test scripts/scan-ui.test.js        (also run by CI) */
'use strict';

const test = require('node:test');
const assert = require('node:assert');
const path = require('path');
const { scan, scanCss, scanText } = require('./scan-ui.js');

function rules(kind, file, text) {
  const out = [];
  (kind === 'css' ? scanCss : scanText)(file, text, (f, line, group, rule) => out.push(rule));
  return out;
}
const css = (text) => rules('css', 'x.css', text);
const js = (text) => rules('text', 'x.js', text);

test('type: shouty, heavy, tiny and off-scale text', () => {
  assert.deepEqual(css('.a { text-transform: uppercase; letter-spacing: 0.08em; }'), ['uppercase', 'upper-tracking']);
  assert.deepEqual(css('.a { font-weight: 800; }'), ['heavy-weight']);
  assert.deepEqual(css('.a { font-weight: 700; }'), []);
  assert.deepEqual(css('.a { font-weight: bold; }'), ['heavy-weight']);
  assert.deepEqual(css('.a { font-weight: 600; }'), []);
  assert.deepEqual(css('.a { font-size: 10px; }'), ['tiny-text']);
  assert.deepEqual(css('.a { font-size: 12.5px; }'), ['off-scale-type']);
  assert.deepEqual(css('.a { font-size: 13px; letter-spacing: -0.02em; }'), ['negative-tracking']);
  assert.deepEqual(css('.a { font-size: 48px; letter-spacing: -0.02em; }'), []);
});

test('rhythm: spacing on the 4px grid', () => {
  assert.deepEqual(css('.a { padding: 7px 10px; gap: 6px; }'), ['off-grid', 'off-grid']);
  assert.deepEqual(css('.a { padding: 8px 12px; margin: 1px 0 -3px; gap: 2px; }'), []);
});

test('color: loud hairlines, hue gradients, glows', () => {
  assert.deepEqual(css('.a { border: 1px solid rgba(255, 255, 255, 0.2); }'), ['loud-hairline']);
  assert.deepEqual(css('.a { border: 1px solid rgba(255, 255, 255, 0.08); }'), []);
  assert.deepEqual(css('.a { background: linear-gradient(90deg, #7c3aed, #ec4899); }'), ['hue-gradient']);
  assert.deepEqual(css('.a { background: linear-gradient(#2b2b2b, #242424); }'), []);
  assert.deepEqual(css('.a { box-shadow: 0 0 24px rgba(240, 92, 26, 0.6); }'), ['glow']);
  assert.deepEqual(css('.a { box-shadow: 0 0 0 1px rgba(240, 92, 26, 0.45), 0 8px 24px rgba(0, 0, 0, 0.35); }'), []);
});

test('motion: transition-all, hover lifts, loops', () => {
  assert.deepEqual(css('.a { transition: all 0.2s; }'), ['transition-all']);
  assert.deepEqual(css('.a:hover { transform: translateY(-4px) scale(1.02); }'), ['hover-lift']);
  assert.deepEqual(css('.a { animation: spin 1s infinite; }'), ['looping-motion']);
  assert.deepEqual(css('.a {\n  animation: spin 1s infinite; /* unvibe-ok: live */\n}'), []);
});

test('icons and words: emoji, exclamation marks, badges', () => {
  assert.deepEqual(js("const icon = '⚠ ';"), ['emoji']);
  assert.deepEqual(js("const arrow = 'Strip ↔ Card';"), []);
  assert.deepEqual(js("t('saved': 'Saved!')"), ['exclamation']);
  assert.deepEqual(js('if (!a && b !== c) run();'), []);
  assert.deepEqual(js('// a note with ⚠ in a comment'), []);
  assert.deepEqual(rules('text', 'x.html', '<span class="badge">NEW</span>'), ['badge']);
});

test('the shipped UI scans clean', () => {
  const { files, findings } = scan([path.join(__dirname, '..', 'ui')]);
  assert.ok(files > 10, 'it found the UI');
  assert.deepEqual(findings.map((f) => `${f.file}:${f.line} ${f.rule}`), []);
});
