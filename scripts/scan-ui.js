#!/usr/bin/env node
/* Scans the UI for "vibecoded" tells before they reach a release, in the spirit of unvibe
 * (https://github.com/OstvarH/unvibe): emoji where an icon belongs, shouty type, spacing off
 * the 4px grid, loud hairlines, glows, hover lifts and the like.
 *
 *   node scripts/scan-ui.js [path...] [--json]      (default path: ui/)
 *
 * Exits 1 when anything is found, so CI can gate on it. A line that has to break a rule on
 * purpose says so with a comment on that line (or the line right above it) that holds
 * "unvibe-ok" and the reason, e.g. `animation: am-pulse 1.6s infinite; unvibe-ok: live dot`
 * inside a CSS comment. Zero dependencies; Node 18+. */
'use strict';

const fs = require('fs');
const path = require('path');

const ROOT = path.join(__dirname, '..');
const EXTS = new Set(['.css', '.js', '.html']);
const SKIP_DIRS = new Set(['node_modules', '.git', 'dist', 'build', 'target', 'vendor']);

// ------------------------------------------------------------------ helpers

/** Same-line or line-above escape hatch. */
function allowed(lines, i) {
  return /unvibe-ok/.test(lines[i] || '') || /unvibe-ok/.test(lines[i - 1] || '');
}

/** A comment line in JS/CSS (only whole-line comments: enough to keep notes out of the scan). */
function isCommentLine(line) {
  return /^\s*(\/\/|\/\*|\*)/.test(line);
}

function parseColor(s) {
  let m = s.match(/^#([0-9a-f]{3,8})$/i);
  if (m) {
    let h = m[1];
    if (h.length === 3 || h.length === 4) h = h.split('').map((c) => c + c).join('');
    const n = (i) => parseInt(h.slice(i, i + 2), 16);
    return { r: n(0), g: n(2), b: n(4), a: h.length === 8 ? n(6) / 255 : 1 };
  }
  m = s.match(/^rgba?\(\s*([\d.]+)[\s,]+([\d.]+)[\s,]+([\d.]+)(?:\s*[,/]\s*([\d.]+%?))?\s*\)$/i);
  if (m) {
    let a = m[4] === undefined ? 1 : parseFloat(m[4]);
    if (m[4] && m[4].endsWith('%')) a /= 100;
    return { r: +m[1], g: +m[2], b: +m[3], a };
  }
  return null;
}

function hsl({ r, g, b }) {
  r /= 255;
  g /= 255;
  b /= 255;
  const max = Math.max(r, g, b);
  const min = Math.min(r, g, b);
  const l = (max + min) / 2;
  const d = max - min;
  if (!d) return { h: 0, s: 0, l };
  const s = d / (1 - Math.abs(2 * l - 1));
  let h;
  if (max === r) h = ((g - b) / d) % 6;
  else if (max === g) h = (b - r) / d + 2;
  else h = (r - g) / d + 4;
  return { h: (h * 60 + 360) % 360, s, l };
}

const COLOR_RE = /#[0-9a-f]{3,8}\b|rgba?\([^)]*\)/gi;
const colorsIn = (v) => (v.match(COLOR_RE) || []).map(parseColor).filter(Boolean);
const chromatic = (c) => hsl(c).s > 0.25 && c.a > 0.05;

/** The CSS rules of a stylesheet: selector + declarations, each with its line number. */
function cssRules(text) {
  const rules = [];
  const stack = [];
  let buf = '';
  let line = 1;
  let bufLine = 1;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (ch === '/' && text[i + 1] === '*') {
      const end = text.indexOf('*/', i + 2);
      const stop = end < 0 ? text.length : end + 2;
      for (let j = i; j < stop; j++) if (text[j] === '\n') line++;
      i = stop - 1;
      continue;
    }
    if (ch === '\n') line++;
    if (ch === '{') {
      stack.push({ selector: buf.trim(), line: bufLine, decls: [] });
      buf = '';
      bufLine = line;
    } else if (ch === ';' || ch === '}') {
      const top = stack[stack.length - 1];
      const raw = buf.trim();
      const colon = raw.indexOf(':');
      if (top && colon > 0) top.decls.push({ prop: raw.slice(0, colon).trim().toLowerCase(), value: raw.slice(colon + 1).trim(), line: bufLine });
      buf = '';
      bufLine = line;
      if (ch === '}' && stack.length) rules.push(stack.pop());
    } else {
      if (!buf.trim()) bufLine = line;
      buf += ch;
    }
  }
  return rules;
}

// ------------------------------------------------------------------ rules

const TYPE_SCALE = new Set([11, 12, 13, 14, 15, 16, 18, 20, 22, 24, 28, 30, 32, 36, 40, 48, 56, 60, 64, 72]);

function scanCss(file, text, report) {
  const lines = text.split('\n');
  const add = (line, group, rule, msg) => {
    if (!allowed(lines, line - 1)) report(file, line, group, rule, msg, lines[line - 1]);
  };
  for (const r of cssRules(text)) {
    const size = r.decls.find((d) => d.prop === 'font-size');
    const px = size && /^([\d.]+)px$/.exec(size.value);
    const sizePx = px ? parseFloat(px[1]) : null;
    const upper = r.decls.some((d) => d.prop === 'text-transform' && d.value === 'uppercase');
    for (const d of r.decls) {
      const { prop, value, line } = d;
      // type
      if (prop === 'text-transform' && value === 'uppercase') add(line, 'type', 'uppercase', 'Uppercase labels shout; use sentence case');
      if (prop === 'font-weight' && (/^(bold|bolder)$/.test(value) || +value >= 800)) add(line, 'type', 'heavy-weight', `Weight ${value}: keep to 400/500/600/700`);
      if (prop === 'font-size' && sizePx !== null) {
        if (sizePx < 11) add(line, 'type', 'tiny-text', `${sizePx}px is below 11px`);
        else if (!TYPE_SCALE.has(sizePx)) add(line, 'type', 'off-scale-type', `${sizePx}px is off the type scale (11-16, 18, 20, 24 …)`);
      }
      if (prop === 'letter-spacing') {
        const em = /^(-?[\d.]+)em$/.exec(value);
        if (em && +em[1] < 0 && (sizePx === null || sizePx < 36)) add(line, 'type', 'negative-tracking', 'Negative tracking only from 36px up');
        if (em && +em[1] > 0 && upper) add(line, 'type', 'upper-tracking', 'Tracked uppercase label');
      }
      if (prop === 'font-style' && value === 'italic') add(line, 'type', 'italic', 'Italic emphasis');
      // rhythm: spacing on the 4px grid (1-2px hairline nudges and negative optical offsets are fine)
      if (/^(margin|padding)(-(top|right|bottom|left|inline|block)(-(start|end))?)?$|^(row-|column-)?gap$/.test(prop)) {
        const off = (value.match(/-?[\d.]+px/g) || []).map(parseFloat).filter((n) => n > 2 && n % 4 !== 0);
        if (off.length) add(line, 'rhythm', 'off-grid', `${off.join('px, ')}px is off the 4px grid`);
      }
      // color
      if (/^border(-(top|right|bottom|left))?(-color)?$|^outline(-color)?$|^--line/.test(prop)) {
        for (const c of colorsIn(value)) {
          const { l } = hsl(c);
          if (l > 0.9 && c.a > 0.1 && c.a < 1) add(line, 'color', 'loud-hairline', `Hairline at ${Math.round(c.a * 100)}% white; keep it 6-10%`);
        }
      }
      if (/gradient\(/.test(value)) {
        const hues = colorsIn(value).filter(chromatic).map((c) => hsl(c).h);
        const spread = hues.length > 1 && hues.some((h) => hues.some((k) => Math.min(Math.abs(h - k), 360 - Math.abs(h - k)) > 25));
        if (spread) add(line, 'color', 'hue-gradient', 'Gradient across hues; shift tone within one neutral instead');
        if (/radial-gradient/.test(value) && hues.length) add(line, 'color', 'radial-wash', 'Colored radial wash');
      }
      if (prop === 'background-clip' && value === 'text') add(line, 'color', 'gradient-text', 'Gradient text');
      if (/^(box-shadow|text-shadow)$/.test(prop) || (prop === 'filter' && /drop-shadow/.test(value))) {
        // a blurred shadow in a saturated color glows; spread-only rings (0 0 0 1px) are fine
        for (const part of value.split(/,(?![^(]*\))/)) {
          const lens = part
            .replace(COLOR_RE, ' ')
            .replace(/drop-shadow\(|\)|inset/g, ' ')
            .split(/\s+/)
            .filter((t) => /^-?[\d.]+(px)?$/.test(t))
            .map(parseFloat);
          const blur = lens[2] || 0;
          if (blur >= 4 && colorsIn(part).some(chromatic)) add(line, 'color', 'glow', 'Colored glow');
        }
      }
      // motion
      if ((prop === 'transition' && /^all\b/.test(value)) || (prop === 'transition-property' && value === 'all')) add(line, 'motion', 'transition-all', 'transition: all; name the properties');
      if (/:hover/.test(r.selector) && prop === 'transform') {
        const lift = /translateY\(\s*-([\d.]+)px/.exec(value);
        const grow = /scale\(\s*([\d.]+)/.exec(value);
        if ((lift && +lift[1] >= 1) || (grow && +grow[1] > 1.001)) add(line, 'motion', 'hover-lift', 'Hover lift/scale');
      }
      if (/^animation(-iteration-count)?$/.test(prop) && /\binfinite\b/.test(value)) add(line, 'motion', 'looping-motion', 'Looping animation; only for things that are live');
    }
  }
}

const EMOJI_RE = /\p{Extended_Pictographic}/gu;
// arrows (U+2190-21FF) and ©®™‼ are typography, not emoji
const NOT_EMOJI = (ch) => {
  const cp = ch.codePointAt(0);
  return (cp >= 0x2190 && cp <= 0x21ff) || [0xa9, 0xae, 0x2122, 0x203c].includes(cp);
};
const EXCLAIM_RE = /[\p{L}\p{N})\]]!+(?=[\s'"`<?]|$)/u;
const BADGE_RE = />\s*(NEW|BETA|PRO|HOT)\s*</;
const HYPE_RE = /\b(supercharge|seamless(ly)?|unlock|magic(al)?|revolutioni[sz]e|game-?changing|next-gen|cutting-edge|effortless(ly)?|unleash|blazing(ly)? fast|ai-powered)\b/i;

function scanText(file, text, report) {
  const lines = text.split('\n');
  lines.forEach((l, i) => {
    if (isCommentLine(l) || allowed(lines, i)) return;
    const add = (group, rule, msg) => report(file, i + 1, group, rule, msg, l);
    const emoji = [...l.matchAll(EMOJI_RE)].map((m) => m[0]).filter((c) => !NOT_EMOJI(c));
    if (emoji.length) add('icons', 'emoji', `Emoji ${emoji.join(' ')}: use a stroke icon (or drop it from copy)`);
    if (/\.(js|html)$/.test(file)) {
      // copy only: string literals and markup text, not JS operators
      const copy = [...l.matchAll(/'((?:[^'\\]|\\.)*)'|`((?:[^`\\]|\\.)*)`|>([^<>]+)</g)].map((m) => m[1] || m[2] || m[3] || '');
      if (copy.some((s) => EXCLAIM_RE.test(s))) add('words', 'exclamation', 'Exclamation mark in UI copy');
      if (copy.some((s) => HYPE_RE.test(s))) add('words', 'hype', 'Hype word in UI copy');
      if (BADGE_RE.test(l)) add('components', 'badge', 'Shouty badge (NEW/BETA/PRO/HOT)');
    }
  });
}

// ------------------------------------------------------------------ run

function walk(p, out) {
  const st = fs.statSync(p);
  if (st.isDirectory()) {
    if (SKIP_DIRS.has(path.basename(p))) return;
    for (const e of fs.readdirSync(p).sort()) walk(path.join(p, e), out);
  } else if (EXTS.has(path.extname(p)) && !/\.(test|spec|min)\./.test(p)) out.push(p);
}

function scan(paths) {
  const files = [];
  for (const p of paths) walk(path.resolve(p), files);
  const findings = [];
  const report = (file, line, group, rule, message, excerpt) =>
    findings.push({ file: path.relative(ROOT, file).split(path.sep).join('/'), line, group, rule, message, excerpt: (excerpt || '').trim().slice(0, 120) });
  for (const f of files) {
    const text = fs.readFileSync(f, 'utf8');
    if (f.endsWith('.css')) scanCss(f, text, report);
    scanText(f, text, report);
  }
  return { files: files.length, findings };
}

if (require.main === module) {
  const args = process.argv.slice(2);
  const json = args.includes('--json');
  const paths = args.filter((a) => !a.startsWith('--'));
  const { files, findings } = scan(paths.length ? paths : [path.join(ROOT, 'ui')]);
  if (json) {
    console.log(JSON.stringify({ files, findings }, null, 2));
  } else if (!findings.length) {
    console.log(`scan-ui: ${files} files, no tells`);
  } else {
    const groups = {};
    for (const f of findings) (groups[f.group] = groups[f.group] || []).push(f);
    for (const [g, list] of Object.entries(groups)) {
      console.log(`\n${g} (${list.length})`);
      for (const f of list) console.log(`  ${f.file}:${f.line}  ${f.rule}  ${f.message}\n      ${f.excerpt}`);
    }
    console.log(`\nscan-ui: ${findings.length} finding(s) in ${files} files. Fix them, or mark a deliberate one with an "unvibe-ok: <reason>" comment.`);
  }
  process.exitCode = findings.length ? 1 : 0;
}

module.exports = { scan, scanCss, scanText, cssRules };
