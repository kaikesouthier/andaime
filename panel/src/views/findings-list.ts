// Findings as rows: what was found, how sure the project is of it, and, once a row is opened, how it
// was confirmed, the proof, how far it reaches and the links. For the card on the Overview and for
// the page with all of them. All of it is text from the project's repository.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { CHECK_ICON, CHEVRON_ICON, COPY_ICON, icon } from '../icons.ts';
import { faultText, fmtAt, howLabel, linkText, safeLink, seenShort, seenText, stateLabel } from '../results-model.ts';
import type { Finding, FindingState, Findings } from '../results-model.ts';
import type { IconPart } from '../routes.ts';

export interface FindingsListOptions {
  readonly utc: boolean;
  /** The heading of a finding, one below that of the list. */
  readonly heading: 'h2' | 'h3';
  /** Where all findings of a question are; the row's button goes there. */
  readonly questionHref: (query: string) => string;
  /** Takes the question over in place, on the page that has them all. */
  readonly onQuestion?: (query: string) => void;
  /** The question whose findings are shown already. */
  readonly question?: () => string;
  readonly copy: (text: string) => void;
}

export interface FindingsList {
  readonly el: HTMLElement;
  update(list: readonly Finding[], now: Date): void;
}

/** The marks differ in shape, not only in color. */
const MARKS: Readonly<Record<FindingState, readonly IconPart[]>> = {
  confirmed: CHECK_ICON,
  found: [{ circle: { cx: 12, cy: 12, r: 4 } }],
  disputed: [{ path: 'M12 5v9M12 18.5v.5' }],
  withdrawn: [{ path: 'M6 12h12' }],
};

export function stateMark(state: FindingState): HTMLElement {
  return h('span', { class: `fi-mk is-${state}`, 'aria-hidden': 'true' }, icon(MARKS[state], 14));
}

interface RowEls {
  readonly button: HTMLButtonElement;
  readonly mark: HTMLElement;
  readonly title: HTMLElement;
  readonly state: HTMLElement;
  readonly about: HTMLElement;
  readonly news: HTMLElement;
  readonly body: HTMLElement;
  /** What the row shows now, so that a page loaded again only touches what is different. */
  shown: string;
}

let rows = 0;

export function createFindingsList(o: FindingsListOptions): FindingsList {
  const below = o.heading === 'h2' ? 'h3' : 'h4';
  const parts = new WeakMap<HTMLLIElement, RowEls>();
  const open = new Set<string>();
  let now = new Date(0);

  const detail = (f: Finding): readonly HTMLElement[] => {
    const out: HTMLElement[] = [];
    const part = (label: string, ...body: readonly HTMLElement[]): void => {
      out.push(h('div', { class: 'fi-part' }, h(below, null, label), body));
    };
    if (f.claimed === true) out.push(h('p', { class: 'fi-p' }, 'It was written down as confirmed, but not how. So it counts as found.'));
    if (f.how.length > 0) part(howLabel(f.state), h('ul', { class: 'fi-how' }, f.how.map((how) => h('li', null, how))));
    if (f.proof !== undefined) part('Proof', h('p', { class: 'fi-p fi-proof' }, f.proof));
    if (f.seen) {
      const { query, link } = f.seen;
      const copy = h('button', { class: 'btn fi-copy', type: 'button', 'aria-label': 'Copy the question', title: 'Copy the question' }, icon(COPY_ICON, 16));
      copy.addEventListener('click', () => {
        o.copy(query);
      });
      const href = link === undefined ? null : safeLink(link);
      const same = f.asked ?? 1;
      const all = same < 2 || query === o.question?.() ? null : h('a', { href: o.questionHref(query) }, `All ${String(same)} findings of this question`);
      if (all && o.onQuestion) {
        const take = o.onQuestion;
        all.addEventListener('click', (e) => {
          if (e.ctrlKey || e.metaKey || e.shiftKey || e.button !== 0) return;
          e.preventDefault();
          e.stopPropagation();
          take(query);
        });
      }
      part(
        'How many there are to see',
        h('p', { class: 'fi-p' }, seenText(f.seen, now)),
        h('div', { class: 'fi-q' }, h('code', { class: 'mono' }, query), copy),
        ...(all || href !== null ? [h('p', { class: 'fi-p fi-links' }, all, href === null ? null : outside(href, 'Open the search'))] : []),
      );
    }
    const links = f.links.flatMap((url) => {
      const href = safeLink(url);
      return href === null ? [] : [h('li', null, outside(href, linkText(href)))];
    });
    if (links.length > 0) part('Links', h('ul', { class: 'fi-out' }, links));
    out.push(h('p', { class: 'note fi-id' }, h('span', { class: 'mono' }, f.id), ` · ${f.file}, line ${String(f.line)}`));
    return out;
  };

  const show = (e: RowEls, f: Finding): void => {
    const on = open.has(f.id);
    setAttr(e.button, 'aria-expanded', on ? 'true' : 'false');
    setHidden(e.body, !on);
    if (on && !e.body.hasChildNodes()) e.body.append(...detail(f));
  };

  const list = new KeyedList<Finding, HTMLLIElement>(h('ul', { class: 'fi-list' }), {
    key: (f) => f.id,
    create: (f) => {
      const id = `fi-${String(++rows)}`;
      const mark = h('span', { class: 'fi-m' });
      const title = h('span', { class: 'fi-t' });
      const state = h('span', { class: 'fi-st' });
      const about = h('span');
      const news = h('span', { class: 'fi-new', hidden: true });
      const button = h('button', { class: 'fi-b', type: 'button', 'aria-controls': id }, mark, h('span', { class: 'fi-w' }, title, h('span', { class: 'fi-a' }, news, state, about)), h('span', { class: 'oc-chev', 'aria-hidden': 'true' }, icon(CHEVRON_ICON, 16)));
      const body = h('div', { class: 'fi-d', id, hidden: true });
      const e: RowEls = { button, mark, title, state, about, news, body, shown: '' };
      const li = h('li', { class: 'fi' }, h(o.heading, { class: 'fi-h' }, button), body);
      button.addEventListener('click', () => {
        if (open.has(f.id)) open.delete(f.id);
        else open.add(f.id);
        const now = current.get(f.id);
        if (now) show(e, now);
      });
      parts.set(li, e);
      return li;
    },
    update: (li, f) => {
      const e = parts.get(li);
      if (!e) return;
      const text = JSON.stringify([f, f.seen?.query === o.question?.()]);
      if (e.shown !== text) {
        e.shown = text;
        setAttr(li, 'class', `fi is-${f.state}`);
        e.mark.replaceChildren(stateMark(f.state));
        setText(e.title, f.title);
        setText(e.state, stateLabel(f.state));
        // A count and a date stay in one piece, and no line begins with a dot.
        const whole = (t: string): string => t.replace(/ /g, '\u00a0');
        const about = [f.result, f.group, f.seen ? whole(seenShort(f.seen)) : undefined, whole(fmtAt(f.at, now, o.utc))];
        setText(e.about, about.filter((t) => t !== undefined).map((t) => `\u00a0· ${t}`).join(''));
        setText(e.news, f.news === 'changed' ? 'Changed' : 'New');
        setHidden(e.news, f.news === undefined);
        e.body.replaceChildren();
      }
      show(e, f);
    },
  });

  let current = new Map<string, Finding>();
  return {
    el: list.parent as HTMLElement,
    update(all, at) {
      now = at;
      current = new Map(all.map((f) => [f.id, f]));
      list.update(all);
    },
  };
}

/** A link out of the panel: in a new tab, which hears nothing of where it came from. */
function outside(href: string, text: string): HTMLAnchorElement {
  return h('a', { href, target: '_blank', rel: 'noopener noreferrer' }, text, h('span', { class: 'sr-only' }, ' (opens in a new tab)'));
}

export interface FaultsView {
  readonly el: HTMLElement;
  update(f: Findings): void;
}

/** What of the files could not be read, folded; hidden when all of it could. */
export function createFaults(): FaultsView {
  const says = h('summary');
  const list = h('ul', { class: 'fi-faults' });
  const el = h('details', { class: 'fold rs-faults', hidden: true }, says, list);
  return {
    el,
    update(f) {
      setHidden(el, f.faults === 0);
      setText(says, faultText(f));
      const rows = f.told.map((t) => `${t.file}${t.line === undefined ? '' : `, line ${String(t.line)}`}: ${t.why}`);
      const more = f.faults - f.told.length;
      if (more > 0) rows.push(`and ${String(more)} more`);
      list.replaceChildren(...rows.map((t) => h('li', null, t)));
    },
  };
}
