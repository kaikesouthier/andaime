// What the three drawings share: `?theme=light|dark`, small figures (as in the hero), icons, and a
// way to put things on the canvas by their coordinates.
document.documentElement.dataset.theme = new URLSearchParams(location.search).get('theme') ?? 'dark';

const ARMS = {
  work: 'M0-18 5-15 9.5-17', carry: 'M0-17.5 4-13.5 9-13.5', plan: 'M0-17.5 5-14 8-16', stand: 'M0-17.5 3.6-13.5 3-9.5', guide: 'M0-18 5-22 8-27M0-17.5-3.4-13-3-9', lift: 'M-1-18 5-22 8-27M1-17 6-20 10-24',
};
const HELD = { carry: '<rect x="6" y="-21" width="12" height="9" rx="1" fill="var(--block)"/>', lift: '<rect x="3" y="-37" width="14" height="10" rx="1" fill="var(--block)"/>', plan: '<rect x="6" y="-23" width="11" height="9" rx="1" fill="var(--plank)"/>' };

/** A figure standing at (0, 0), as SVG. */
const figure = (pose, { x = 0, y = 0, scale = 1, flip = false } = {}) =>
  `<g transform="translate(${x} ${y}) scale(${flip ? -scale : scale} ${scale})"><path class="b" stroke-width="3.2" d="M-.6-11-3.2-1.6M.6-11 3-1.6"/><path class="b" stroke-width="6" d="M0-12.5V-17.5"/><path class="b" stroke-width="2.7" d="${ARMS[pose]}"/><circle cx=".8" cy="-23.6" r="3" fill="var(--body)"/><path d="M-3.1-24.2a3.9 3.9 0 0 1 7.8 0h1.7v1.5h-9.8v-1.5z" fill="var(--warm)"/>${HELD[pose] ?? ''}</g>`;

const ICONS = {
  queue: '<rect x="3.5" y="4" width="17" height="4.5" rx="1.5"/><path d="M3.5 13h17M3.5 18.5h10"/>', goal: '<circle cx="12" cy="12" r="9"/><circle cx="12" cy="12" r="2.6" fill="currentColor"/>', plan: '<path d="M5 6h14M5 12h9M5 18h11"/>', merge: '<circle cx="6" cy="5.5" r="2.5"/><circle cx="6" cy="18.5" r="2.5"/><circle cx="18" cy="12" r="2.5"/><path d="M6 8v8M8.4 6.3c1 4 3.6 5.7 7.1 5.7"/>', panel: '<rect x="3.5" y="4.5" width="17" height="15" rx="2.5"/><path d="M3.5 9.5h17M9 9.5v10"/>',
  check: '<path d="m4 12.5 5 5L20 6.5"/>', cross: '<path d="M6 6l12 12M18 6 6 18"/>', right: '<path d="M4 12h15M13 5.5l6.5 6.5-6.5 6.5"/>', left: '<path d="M20 12H5M11 5.5 4.5 12l6.5 6.5"/>', down: '<path d="M12 4v15M5.5 13l6.5 6.5 6.5-6.5"/>', up: '<path d="M12 20V5M5.5 11 12 4.5l6.5 6.5"/>',
  both: '<path d="M3.5 12h17M8 7l-5 5 5 5M16 7l5 5-5 5"/>', updown: '<path d="M12 3.5v17M7 8l5-5 5 5M7 16l5 5 5-5"/>',
  lock: '<rect x="5" y="11" width="14" height="9.5" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/>', key: '<circle cx="8" cy="15.5" r="4.2"/><path d="m11.2 12.6 8.3-8.3M16 7.8l3 3"/>', eye: '<path d="M2.5 12S6 5.5 12 5.5 21.5 12 21.5 12 18 18.5 12 18.5 2.5 12 2.5 12z"/><circle cx="12" cy="12" r="3"/>', file: '<ellipse cx="12" cy="6" rx="7.5" ry="3"/><path d="M4.5 6v12c0 1.7 3.4 3 7.5 3s7.5-1.3 7.5-3V6M4.5 12c0 1.7 3.4 3 7.5 3s7.5-1.3 7.5-3"/>',
};
const icon = (name, width = 2.4) => `<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="${width}" stroke-linecap="round" stroke-linejoin="round">${ICONS[name]}</svg>`;

const canvas = document.querySelector('.canvas');
const put = (html) => canvas.insertAdjacentHTML('beforeend', html);
const at = (x, y, w, h) => `left:${x}px;top:${y}px;${w === undefined ? '' : `width:${w}px;`}${h === undefined ? '' : `height:${h}px;`}`;
const card = (x, y, w, h, no, title, body, more = '') => put(`<section class="card" style="${at(x, y, w, h)}${more}"><h2>${no ? `<span class="no">${no}</span>` : ''}<span>${title}</span></h2>${body}</section>`);
const go = (x, y, name, warm = false) => put(`<span class="go${warm ? ' warm' : ''}" style="${at(x, y)}">${icon(name, 2.8)}</span>`);
const say = (x, y, html, more = '') => put(`<p class="say" style="${at(x, y)}${more}">${html}</p>`);
const pole = (x, y0, y1) => put(`<i class="pole" style="${at(x - 3.5, y0, undefined, y1 - y0)}"></i><i class="foot" style="${at(x - 12.5, y1 - 1)}"></i>`);
const plank = (x, y, w) => put(`<i class="plank" style="${at(x, y, w)}"></i>`);
/** Free drawing over the canvas, in its own coordinates. */
const svg = (inner) => put(`<svg class="fig" style="left:0;top:0" width="1" height="1">${inner}</svg>`);
/** `n` finished blocks, one on the other. */
const heap = (x, y, n, w = 38) => Array.from({ length: n }, (_, i) => `<rect x="${x + (i % 2) * 5}" y="${y - 15.5 - i * 17}" width="${w}" height="14.5" rx="2" fill="var(--block)" opacity="${1 - i * 0.16}"/>`).join('');
const tick = (text, name = 'check', cls = '') => `<div class="tick ${cls}">${icon(name, 2.8)}<span>${text}</span></div>`;
