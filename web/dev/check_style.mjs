#!/usr/bin/env node
// Dev only: proves that web/style.css uses nothing beside its three scales.
//   bun web/dev/check_style.mjs      or      node web/dev/check_style.mjs
// - spacing: every padding, margin and gap is 0, auto, a --s-* property (4/8/12/16/20/24/32),
//   a safe-area inset, the desktop gutter or panel width, or a calc() of those;
// - type: every font size is a --t-* or --m-* property;
// - radii: every border-radius is a --r-* property (6/8/10/14), 0 or 50 %.
// Exits 1 and lists the offending declarations otherwise.
import { readFileSync } from 'node:fs';

const css = readFileSync(new URL('../style.css', import.meta.url), 'utf8').replace(/\/\*[\s\S]*?\*\//g, (c) => c.replace(/[^\n]/g, ' '));
const bad = [];
const lineOf = (index) => css.slice(0, index).split('\n').length;
const SPACE = /^(?:padding|margin|gap|row-gap|column-gap)(?:-(?:top|right|bottom|left|block|inline|block-start|block-end|inline-start|inline-end))?$/;
const SCALE = { '--s-4': '4px', '--s-8': '8px', '--s-12': '12px', '--s-16': '16px', '--s-20': '20px', '--s-24': '24px', '--s-32': '32px',
  '--t-caps': '11px', '--t-small': '12.5px', '--t-body': '13.5px', '--t-lead': '15px', '--t-title': '20px', '--t-display': '26px', '--t-field': '16px',
  '--m-11': '11px', '--m-12': '12.5px', '--m-14': '14px', '--m-20': '20px', '--m-24': '24px', '--m-34': '34px', '--m-56': '56px',
  '--r-control': '6px', '--r-row': '8px', '--r-panel': '10px', '--r-dialog': '14px' };

for (const m of css.matchAll(/(?<![\w-])(--[\w-]+|[a-z-]+)\s*:\s*([^;{}]+)[;}]/g)) {
  const [, prop, raw] = m, value = raw.trim(), at = lineOf(m.index);
  if (prop in SCALE) {
    if (value !== SCALE[prop]) bad.push(`${at}: ${prop} is ${value}, the scale says ${SCALE[prop]}`);
    continue;
  }
  if (prop.startsWith('--')) continue;
  if (SPACE.test(prop)) {
    // what is left after the allowed parts must hold no length
    const rest = value.replace(/var\(--(?:s-(?:4|8|12|16|20|24|32)|safe-[tblr]|pad|gutter|sheet-w)\)/g, '').replace(/\b(?:auto|calc|max|min)\b/g, '');
    if (/\d(?:px|rem|em|%|vw|vh)|(?<![\w.-])[1-9]\d*(?![\w.%])/.test(rest.replace(/\*\s*-?1\b/g, ''))) bad.push(`${at}: ${prop}: ${value}`);
  } else if (prop === 'font-size') {
    if (!/^var\(--(?:t|m)-[\w]+\)$/.test(value)) bad.push(`${at}: font-size: ${value}`);
  } else if (prop === 'font') {
    if (/\d(?:px|rem|em|pt)/.test(value)) bad.push(`${at}: font: ${value}`);
  } else if (prop === 'border-radius') {
    if (!/^(?:(?:var\(--r-(?:control|row|panel|dialog)\)|0|50%)\s*)+$/.test(value)) bad.push(`${at}: border-radius: ${value}`);
  }
}
const sizes = new Set([...css.matchAll(/font(?:-size)?\s*:[^;]*var\(--((?:t|m)-[\w]+)\)/g)].map((m) => m[1]));
console.log(`spacing: 4 8 12 16 20 24 32 · type sizes in use: ${[...sizes].sort().join(' ')} · radii: 6 8 10 14`);
console.log(bad.length ? `${bad.length} declaration(s) off the scales:\n${bad.join('\n')}` : 'style.css: every padding, margin, gap, font size and radius is on its scale');
process.exit(bad.length ? 1 : 0);
