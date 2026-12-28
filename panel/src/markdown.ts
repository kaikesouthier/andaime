// Draws a skill's Markdown as elements. Everything in it becomes text nodes and elements made here:
// HTML in the text stays text, a link leads to https or nowhere, and pictures are not fetched, as a
// project's own skills are written by whoever writes to its repository.
//
// It reads what skills use: headings, paragraphs, lists in lists, code, tables, quotes, rules, and
// bold, italic, code and links within a line. Anything else is shown as it was written.

import { h } from './dom.ts';
import type { Child } from './dom.ts';

export interface MarkdownOptions {
  /** How many levels the headings go down: with 2, `#` is an `<h3>`. */
  readonly down: number;
  /** What stands for a file named in the text, such as `references/locks.md`; null for nothing. */
  readonly file: (path: string) => HTMLElement | null;
}

type Tag = 'h1' | 'h2' | 'h3' | 'h4' | 'h5' | 'h6';
const HEADINGS: readonly Tag[] = ['h1', 'h2', 'h3', 'h4', 'h5', 'h6'];

const FENCE = /^(`{3,}|~{3,})/;
const HEADING = /^(#{1,6})\s+(.*?)\s*#*$/;
const RULE = /^(?:-{3,}|\*{3,}|_{3,})$/;
const ITEM = /^(?:([-*+])|(\d{1,9})[.)])\s+/;
const TABLE_LINE = /^\|?\s*:?-+:?\s*(?:\|\s*:?-+:?\s*)*\|?$/;
/** Quotes and lists in one another deeper than this are shown as they were written. */
const DEEPEST = 8;

const indent = (line: string): number => line.length - line.trimStart().length;

/** The elements of a Markdown text. */
export function markdown(text: string, o: MarkdownOptions): DocumentFragment {
  const out = document.createDocumentFragment();
  out.append(...blocks(text.replace(/\r\n?/g, '\n').replace(/\t/g, '    ').split('\n'), o, 0));
  return out;
}

/** The first heading of a text when it begins with one, and the text without it. */
export function titled(text: string): { readonly title: string | null; readonly rest: string } {
  const m = /^\s*#\s+(.+?)\s*#*\s*(?:\n|$)/.exec(text);
  return m ? { title: m[1] ?? null, rest: text.slice(m[0].length) } : { title: null, rest: text };
}

function blocks(lines: readonly string[], o: MarkdownOptions, depth: number): HTMLElement[] {
  const out: HTMLElement[] = [];
  let i = 0;
  /** Takes lines as long as `more` holds for them. */
  const take = (more: (line: string) => boolean): string[] => {
    const from = i;
    while (i < lines.length && more(lines[i] ?? '')) i++;
    return lines.slice(from, i);
  };
  while (i < lines.length) {
    const line = lines[i] ?? '';
    const bare = line.trim();
    if (bare === '') {
      i++;
      continue;
    }
    const fence = FENCE.exec(bare)?.[1];
    if (fence !== undefined) {
      i++;
      const code = take((l) => !(l.trim().startsWith(fence) && l.trim().replace(/^[`~]+/, '') === ''));
      i++;
      const cut = indent(line);
      out.push(h('pre', { class: 'mono' }, h('code', null, code.map((l) => l.slice(Math.min(cut, indent(l)))).join('\n'))));
      continue;
    }
    const heading = HEADING.exec(bare);
    if (heading) {
      i++;
      const level = Math.min(HEADINGS.length, (heading[1] ?? '').length + o.down);
      out.push(h(HEADINGS[level - 1] ?? 'h6', null, inline(heading[2] ?? '', o)));
      continue;
    }
    if (RULE.test(bare)) {
      i++;
      out.push(h('hr'));
      continue;
    }
    if (bare.startsWith('|') && TABLE_LINE.test((lines[i + 1] ?? '').trim())) {
      out.push(table(take((l) => l.trim().startsWith('|')), o));
      continue;
    }
    if (depth < DEEPEST && bare.startsWith('>')) {
      const quoted = take((l) => l.trim().startsWith('>')).map((l) => l.trim().replace(/^> ?/, ''));
      out.push(h('blockquote', null, blocks(quoted, o, depth + 1)));
      continue;
    }
    if (depth < DEEPEST && ITEM.test(bare)) {
      const ordered = ITEM.exec(bare)?.[2] !== undefined;
      const at = indent(line);
      const items: HTMLElement[] = [];
      while (i < lines.length) {
        const m = ITEM.exec((lines[i] ?? '').trim());
        if (!m || (m[2] !== undefined) !== ordered || indent(lines[i] ?? '') !== at) break;
        const first = (lines[i++] ?? '').trim().slice(m[0].length);
        // What belongs to the item: its further lines, and after an empty one what is set in.
        let gap = false;
        const rest = take((l) => {
          const empty = l.trim() === '';
          gap ||= empty;
          return empty || indent(l) > at || (!gap && !starts(l));
        });
        const cut = Math.min(...rest.filter((l) => l.trim() !== '').map(indent), Infinity);
        const inner = blocks([first, ...rest.map((l) => l.slice(Math.min(cut, indent(l))))], o, depth + 1);
        // One paragraph is the item itself.
        const [only] = inner;
        items.push(h('li', null, only?.tagName === 'P' ? [...Array.from(only.childNodes), ...inner.slice(1)] : inner));
      }
      out.push(ordered ? h('ol', { start: startOf(bare) }, items) : h('ul', null, items));
      continue;
    }
    i++;
    const more = take((l) => l.trim() !== '' && !starts(l));
    out.push(h('p', null, inline([bare, ...more.map((l) => l.trim())].join(' '), o)));
  }
  return out;
}

/** The number an ordered list begins with, unless it is 1. */
function startOf(item: string): number | null {
  const n = Number(ITEM.exec(item)?.[2] ?? 1);
  return n === 1 ? null : n;
}

/** Whether a line begins something other than more of a paragraph. */
function starts(line: string): boolean {
  const l = line.trim();
  return FENCE.test(l) || HEADING.test(l) || RULE.test(l) || ITEM.test(l) || l.startsWith('>') || l.startsWith('|');
}

/** The cells of a table's line; `\|` is a bar within one. */
function cells(line: string): string[] {
  const l = line.trim().replace(/^\|/, '').replace(/(?<!\\)\|$/, '');
  return l.split(/(?<!\\)\|/).map((c) => c.trim().replace(/\\\|/g, '|'));
}

function table(lines: readonly string[], o: MarkdownOptions): HTMLElement {
  const [head = '', , ...rows] = lines;
  const names = cells(head);
  // Each cell carries its column's name, for the narrow layout that has no head.
  const row = (line: string): HTMLElement => {
    const got = cells(line);
    return h('tr', null, names.map((name, n) => h('td', { 'data-k': plain(name) }, inline(got[n] ?? '', o))));
  };
  return h(
    'table',
    { class: 't' },
    h('thead', null, h('tr', null, names.map((name) => h('th', { scope: 'col' }, inline(name, o))))),
    h('tbody', null, rows.map(row)),
  );
}

/** A line without its marks. */
export function plain(text: string): string {
  return text.replace(/\[([^\]]*)\]\([^)]*\)/g, '$1').replace(/[`*]/g, '').trim();
}

// Code first, as nothing within it is marked up; then links, bold, italic and an escaped sign.
const INLINE =
  /(`+)(.+?)\1(?!`)|\[([^\]]+)\]\(([^()\s]+(?:\([^()\s]*\)[^()\s]*)*)\)|\*\*(?=\S)(.+?)(?<=\S)\*\*|(?<![\w*])\*(?=[^\s*])(.+?)(?<=[^\s*])\*(?![\w*])|(?<!\w)_(?=\S)(.+?)(?<=\S)_(?!\w)|\\([\\`*_{}[\]()#+\-.!|<>])/g;

function inline(text: string, o: MarkdownOptions, within = 0): Child[] {
  if (within > 3) return [text];
  const out: Child[] = [];
  let at = 0;
  for (const m of text.matchAll(INLINE)) {
    out.push(text.slice(at, m.index));
    at = m.index + m[0].length;
    const [, , code, label, to, bold, star, under, sign] = m;
    if (code !== undefined) out.push(o.file(code.trim()) ?? h('code', { class: 'mono' }, code));
    else if (label !== undefined && to !== undefined) out.push(link(label, to, o, within));
    else if (bold !== undefined) out.push(h('strong', null, inline(bold, o, within + 1)));
    else if (sign !== undefined) out.push(sign);
    else out.push(h('em', null, inline(star ?? under ?? '', o, within + 1)));
  }
  out.push(text.slice(at));
  return out;
}

function link(label: string, to: string, o: MarkdownOptions, within: number): Child {
  const file = o.file(to);
  if (file) return file;
  const text = inline(label, o, within + 1);
  let url: URL;
  try {
    url = new URL(to);
  } catch {
    return text;
  }
  if (url.protocol !== 'https:') return text;
  return h('a', { href: url.href, target: '_blank', rel: 'noopener noreferrer' }, text);
}
