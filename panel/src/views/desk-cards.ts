// The cards only the owner can answer: a decision (a short question, one button per answer, the
// recommended one primary; one that asks how pages look shows them, and takes the owner's words) and
// an outcome that waits for the owner's words. The Overview has its project's (`attention.ts`), and
// "All work" those of every project, each with the project's name.

import { KeyedList, h, setAttr, setHidden, setText } from '../dom.ts';
import { fmtSpan, fmtWhen } from '../format.ts';
import { href } from '../routes.ts';
import type { Ask, Attention, DeskCard, DeskOption, Level, Link, Matter } from '../types.ts';
import type { PictureUrl } from './pictures.ts';
import { createShotList } from './shots.ts';
import type { ShotList } from './shots.ts';

const LEVEL_NAME: Readonly<Record<Level, string>> = { bad: 'Problem', warn: 'Warning', info: 'Info', note: 'Note' };
const MATTER_NAME: Readonly<Record<Matter, string>> = {
  spend: 'Spend',
  scope: 'Scope',
  approval: 'Approval',
  security: 'Security',
  infrastructure: 'Infrastructure',
};

/** Answers a decision card, with the owner's words where the answer takes some: true once sent, false
 * when nothing was sent (the sample run); rejects with the reason it failed. */
export type Decide = (card: DeskCard, option: DeskOption, text?: string) => Promise<boolean>;

/** Sends the owner's words to an outcome that waits for them; answers as `Decide` does. */
export type Reply = (outcome: Ask, text: string) => Promise<boolean>;

/** The longest answer the controller takes. */
const MAX_REPLY = 2000;

/** What the desk view needs to disable answers calmly for a role that cannot answer. */
export interface DeskGate {
  readonly allowed: () => boolean;
  readonly reason: () => string;
  readonly deny: (reason: string) => void;
  readonly describedBy?: string;
}

/** Whose cards they are, and where that project's own page is. */
export interface CardsOf {
  readonly name: string;
  readonly href: string;
}

export interface DeskCardsOptions {
  readonly demo: boolean;
  readonly url: PictureUrl;
  readonly decide?: Decide | undefined;
  readonly gate?: DeskGate | undefined;
  readonly reply?: Reply | undefined;
  /** Before the cards' element ids, where several projects' cards share a page. */
  readonly prefix?: string;
  /** The answers end the card: where cards stand side by side, they are all on one line. */
  readonly answersLast?: boolean;
}

export interface DeskCards {
  readonly decisions: HTMLElement;
  readonly asks: HTMLElement;
  /** `from`: names the project on each card. */
  update(cards: readonly DeskCard[], asks: readonly Ask[], now: Date, from?: CardsOf): void;
}

interface ItemEls {
  readonly fold: HTMLDetailsElement;
  readonly dot: HTMLSpanElement;
  readonly level: HTMLSpanElement;
  readonly title: HTMLElement;
  readonly count: HTMLSpanElement;
  readonly detail: HTMLSpanElement;
  readonly links: KeyedList<Link, HTMLAnchorElement>;
  readonly linksEl: HTMLSpanElement;
}

/** A list of items, a line each with a count for repeats; what one says more unfolds under it. */
export function itemList(demo: boolean, getNow: () => Date, cls: string): KeyedList<Attention, HTMLLIElement> {
  const parts = new WeakMap<HTMLLIElement, ItemEls>();
  return new KeyedList<Attention, HTMLLIElement>(h('ul', { class: cls }), {
    key: (a) => `${a.at ?? ''}|${a.level}|${a.title}`,
    create: () => {
      const dot = h('span', { class: 'dot8', 'aria-hidden': 'true' });
      const level = h('span', { class: 'sr-only' });
      const title = h('strong', { class: 'sk' });
      const count = h('span', { class: 'att-n' });
      const detail = h('span', { class: 'd sk' });
      const linksEl = h('span', { class: 'att-l' });
      const links = new KeyedList<Link, HTMLAnchorElement>(linksEl, {
        key: (l) => `${l.label}|${l.href}`,
        create: () => h('a'),
        update: (a, l) => {
          setText(a, l.label);
          setAttr(a, 'href', href(l.href, demo));
        },
      });
      const fold = h('details', { class: 'fold' }, h('summary', null, dot, h('span', null, level, title, count)), h('div', { class: 'att-b' }, detail, linksEl));
      const li = h('li', { class: 'att' }, fold);
      parts.set(li, { fold, dot, level, title, count, detail, links, linksEl });
      return li;
    },
    update: (li, a) => {
      const e = parts.get(li);
      if (!e) return;
      setAttr(e.dot, 'class', `dot8 lv-${a.level}`);
      setText(e.level, `${LEVEL_NAME[a.level]}: `);
      setText(e.title, a.title);
      setAttr(e.title, 'title', a.at === undefined ? null : fmtWhen(a.at, getNow()));
      const n = a.count ?? 1;
      setText(e.count, n > 1 ? ` ×${String(n)}` : '');
      setAttr(e.count, 'aria-label', n > 1 ? `, ${String(n)} times` : null);
      setHidden(e.count, n <= 1);
      setText(e.detail, a.detail);
      setHidden(e.detail, a.detail === '');
      e.links.update(a.links);
      setHidden(e.linksEl, a.links.length === 0);
      e.fold.classList.toggle('flat', a.detail === '' && a.links.length === 0);
    },
  });
}

/** What the owner did with a card on this page, until the live data takes the card away. */
interface Answer {
  readonly busy: boolean;
  readonly error: string | null;
  readonly chosen: DeskOption | null;
}

/** A field for the owner's words, with its buttons. */
interface WordsForm {
  readonly el: HTMLFormElement;
  readonly text: HTMLTextAreaElement;
  readonly send: HTMLButtonElement;
  readonly cancel: HTMLButtonElement;
}

interface DecisionEls {
  readonly from: HTMLAnchorElement;
  readonly title: HTMLHeadingElement;
  readonly line: HTMLParagraphElement;
  readonly steps: HTMLParagraphElement;
  readonly shots: ShotList;
  readonly pages: HTMLAnchorElement;
  /** The field of the answer that comes with words, once it was opened. */
  form: WordsForm | null;
  readonly options: KeyedList<DeskOption, HTMLButtonElement>;
  readonly optionsEl: HTMLElement;
  readonly done: HTMLParagraphElement;
  readonly error: HTMLParagraphElement;
  readonly tag: HTMLParagraphElement;
  readonly waiting: HTMLParagraphElement;
  readonly details: HTMLParagraphElement;
  readonly does: KeyedList<DeskOption, HTMLLIElement>;
  readonly covered: KeyedList<Attention, HTMLLIElement>;
}

interface AskEls {
  readonly from: HTMLAnchorElement;
  readonly title: HTMLHeadingElement;
  readonly why: HTMLParagraphElement;
  readonly open: HTMLButtonElement;
}

function wordsForm(ids: string, label: string, describedBy: string): WordsForm {
  const text = h('textarea', { id: `${ids}-a`, rows: 3, maxlength: MAX_REPLY, required: true, placeholder: 'In your own words', 'aria-describedby': describedBy });
  const send = h('button', { class: 'btn btn-ink', type: 'submit' }, 'Send');
  const cancel = h('button', { class: 'btn', type: 'button' }, 'Cancel');
  const el = h('form', { class: 'dq-form', hidden: true }, h('label', { class: 'sr-only', for: `${ids}-a` }, label), text, h('div', { class: 'dq-o' }, send, cancel));
  return { el, text, send, cancel };
}

/** What it is about and, once it has waited a while, for how long. */
function matterTag(card: DeskCard, now: Date): string {
  const age = typeof card.at === 'number' ? now.getTime() - card.at : 0;
  return [MATTER_NAME[card.matter], ...(card.from === 'overseer' ? ['asked by the overseer'] : []), ...(age >= 3_600_000 ? [`open ${fmtSpan(age)}`] : [])].join(' · ');
}

const reason = (e: unknown): string => `Could not send the answer: ${e instanceof Error ? e.message : String(e)}`;

export function createDeskCards(opts: DeskCardsOptions): DeskCards {
  const { demo, url, decide, gate, reply, prefix = '' } = opts;
  let now = new Date();
  let from: CardsOf | null = null;
  const getNow = (): Date => now;
  const answers = new Map<number, Answer>();
  let decisionsNow: readonly DeskCard[] = [];
  let asksNow: readonly Ask[] = [];
  const decisionParts = new WeakMap<HTMLElement, DecisionEls>();
  const askParts = new WeakMap<HTMLElement, AskEls>();
  /** Whose card it is, where cards of several projects stand together. */
  const nameOf = (): HTMLAnchorElement => h('a', { class: 'dq-from' });
  const showName = (el: HTMLAnchorElement): void => {
    setText(el, from?.name ?? '');
    setAttr(el, 'href', from?.href ?? null);
    setHidden(el, !from);
  };
  const denied = (): string | null => (gate !== undefined && !gate.allowed() ? gate.reason() : null);

  const repaint = (): void => {
    decisions.update(decisionsNow);
  };

  /** Says why the owner's answer is not taken from this role; false when it is. */
  const refuse = (): boolean => {
    const why = denied();
    if (why !== null) gate?.deny(why);
    return why !== null;
  };

  const choose = (card: DeskCard, option: DeskOption, text?: string): void => {
    const was = answers.get(card.id);
    if (was?.busy || was?.chosen || refuse() || !decide) return;
    answers.set(card.id, { busy: true, error: null, chosen: null });
    repaint();
    (text === undefined ? decide(card, option) : decide(card, option, text)).then(
      (sent) => {
        if (sent) answers.set(card.id, { busy: false, error: null, chosen: option });
        else answers.delete(card.id);
        repaint();
      },
      (e: unknown) => {
        answers.set(card.id, { busy: false, error: reason(e), chosen: null });
        repaint();
      },
    );
  };

  const decisions = new KeyedList<DeskCard, HTMLElement>(h('div', { class: 'dq-list' }), {
    key: (c) => `d${String(c.id)}`,
    create: (c) => {
      const ids = `${prefix}dq-${String(c.id)}`;
      const owner = nameOf();
      const title = h('h3', { class: 'dq-t', id: `${ids}-q` });
      const line = h('p', { class: 'dq-w' });
      const steps = h('p', { class: 'dq-w dq-steps' });
      const shots = createShotList(url, true);
      const pages = h('a', { class: 'dq-pages' }, 'See the pages');
      // The answer that comes with words: its button opens the field for them.
      const ask = (): void => {
        const e = decisionParts.get(el);
        if (!e) return;
        const form = (e.form ??= wordsOf());
        setHidden(form.el, false);
        setHidden(optionsEl, true);
        form.text.focus();
      };
      const wordsOf = (): WordsForm => {
        const form = wordsForm(ids, 'What to change', `${ids}-q`);
        form.cancel.addEventListener('click', () => {
          setHidden(form.el, true);
          setHidden(optionsEl, false);
          (optionsEl.lastElementChild as HTMLElement | null)?.focus();
        });
        form.el.addEventListener('submit', (ev) => {
          ev.preventDefault();
          const card = decisionsNow.find((d) => d.id === c.id);
          const option = card?.options?.find((x) => x.words === true);
          const words = form.text.value.trim();
          if (words !== '' && card && option) choose(card, option, words);
        });
        optionsEl.after(form.el);
        return form;
      };
      const optionsEl = h('div', { class: 'dq-o', role: 'group', 'aria-label': 'Answers' });
      const options = new KeyedList<DeskOption, HTMLButtonElement>(optionsEl, {
        key: (o) => o.key,
        create: (o) => {
          // What it leads to is heard with the button, and read under it once unfolded.
          const b = h('button', { type: 'button', 'aria-describedby': `${ids}-${o.key}` }, h('span'), h('span', { class: 'sr-only' }, ', recommended'));
          b.addEventListener('click', () => {
            const card = decisionsNow.find((d) => d.id === c.id);
            const option = card?.options?.find((x) => x.key === o.key);
            if (!card || !option) return;
            if (option.words !== true) choose(card, option);
            else if (answers.get(card.id)?.busy !== true && !refuse()) ask();
          });
          return b;
        },
        update: (b, o) => {
          setText(b.firstElementChild ?? b, o.label);
          setAttr(b, 'class', o.recommended ? 'btn btn-ink' : 'btn');
          setHidden(b.lastElementChild as HTMLElement, !o.recommended);
        },
      });
      const done = h('p', { class: 'dq-done', role: 'status' });
      const error = h('p', { class: 'dq-err', role: 'alert' });
      const tag = h('p', { class: 'note dq-m' });
      const waiting = h('p', { class: 'dq-d' });
      const details = h('p', { class: 'dq-d' });
      const does = new KeyedList<DeskOption, HTMLLIElement>(h('ul', { class: 'dq-does' }), {
        key: (o) => o.key,
        create: (o) => h('li', null, h('strong'), h('span', { id: `${ids}-${o.key}` })),
        update: (li, o) => {
          setText(li.firstElementChild ?? li, `${o.label}: `);
          setText(li.lastElementChild ?? li, [o.consequence, o.does].filter((t) => t !== '').join(' '));
        },
      });
      const covered = itemList(demo, getNow, 'att-list');
      const fold = h('details', { class: 'fold' }, h('summary', null, 'What each answer does'), does.parent, waiting, details, covered.parent, tag);
      const el = h('article', { class: 'dq', 'aria-labelledby': `${ids}-q` }, owner, title, line, shots.el, steps, pages, ...(opts.answersLast ? [fold, optionsEl, done, error] : [optionsEl, done, error, fold]));
      decisionParts.set(el, { from: owner, title, line, steps, shots, pages, form: null, options, optionsEl, done, error, tag, waiting, details, does, covered });
      return el;
    },
    update: (el, c) => {
      const e = decisionParts.get(el);
      if (!e) return;
      const answer = answers.get(c.id);
      const options = c.options ?? [];
      showName(e.from);
      setText(e.title, c.title);
      e.options.update(options);
      e.does.update(options);
      setText(e.tag, matterTag(c, now));
      setAttr(e.tag, 'title', fmtWhen(c.at, now));
      setText(e.waiting, c.waiting ? `Waiting on this: ${c.waiting}` : '');
      setHidden(e.waiting, !c.waiting);
      // One that asks for a look says at once what to look at: the pictures, or the words alone.
      const look = options.some((o) => o.words === true);
      const shots = c.shots ?? [];
      setText(e.line, look ? (c.line ?? '') : '');
      setHidden(e.line, !look || !c.line);
      e.shots.update(shots, now.getTime());
      setHidden(e.shots.el, shots.length === 0);
      const bare = look && shots.length === 0;
      setAttr(e.pages, 'href', from?.href ?? null);
      setHidden(e.pages, !bare || !from);
      setText(e.steps, bare ? (c.details ?? '') : '');
      setHidden(e.steps, !bare || !c.details);
      setText(e.details, bare ? '' : (c.details ?? ''));
      setHidden(e.details, bare || !c.details);
      const covered = c.covered ?? [];
      e.covered.update(covered);
      setHidden(e.covered.parent as HTMLElement, covered.length === 0);
      setAttr(el, 'aria-busy', answer?.busy ? 'true' : null);
      const why = denied();
      for (const b of e.optionsEl.children) {
        setAttr(b, 'aria-disabled', why !== null || answer?.busy || answer?.chosen ? 'true' : null);
        setAttr(b, 'title', why);
        const own = (b.getAttribute('aria-describedby') ?? '').split(' ').at(-1) ?? '';
        setAttr(b, 'aria-describedby', why === null ? own : `${gate?.describedBy ?? 'ro-note'} ${own}`);
      }
      const chosen = answer?.chosen ?? null;
      const asking = e.form !== null && !e.form.el.hidden && chosen === null;
      if (e.form) {
        setHidden(e.form.el, !asking);
        setAttr(e.form.send, 'aria-disabled', answer?.busy ? 'true' : null);
      }
      setHidden(e.optionsEl, chosen !== null || asking);
      setText(e.done, chosen ? `Answered: ${chosen.label}.` : '');
      setHidden(e.done, chosen === null);
      setText(e.error, answer?.error ?? '');
      setHidden(e.error, !answer?.error);
    },
  });

  // An outcome that waits for the owner's words: a button opens the field for them.
  const asks = new KeyedList<Ask, HTMLElement>(h('div', { class: 'dq-list' }), {
    key: (o) => o.id,
    create: (o) => {
      const ids = `${prefix}ask-${o.id}`;
      const owner = nameOf();
      const title = h('h3', { class: 'dq-t', id: `${ids}-q` });
      const why = h('p', { class: 'dq-w', id: `${ids}-w` });
      const open = h('button', { class: 'btn btn-ink self-start', type: 'button', 'aria-describedby': `${ids}-q` }, 'Answer');
      const { el: form, text, send, cancel } = wordsForm(ids, 'Your answer', `${ids}-w`);
      const error = h('p', { class: 'dq-err', role: 'alert', hidden: true });
      form.append(error);
      const el = h('article', { class: 'dq', 'aria-labelledby': `${ids}-q` }, owner, title, why, open, form);
      const show = (on: boolean): void => {
        setHidden(form, !on);
        setHidden(open, on);
        (on ? text : open).focus();
      };
      const say = (what: string): void => {
        setText(error, what);
        setHidden(error, what === '');
      };
      open.addEventListener('click', () => {
        if (!refuse()) show(true);
      });
      cancel.addEventListener('click', () => {
        say('');
        show(false);
      });
      form.addEventListener('submit', (ev) => {
        ev.preventDefault();
        const words = text.value.trim();
        const outcome = asksNow.find((x) => x.id === o.id);
        if (words === '' || !outcome || !reply || send.getAttribute('aria-disabled') === 'true' || refuse()) return;
        setAttr(send, 'aria-disabled', 'true');
        say('');
        reply(outcome, words)
          .then(
            (sent) => {
              // The live data takes the card away: until then the words stay, as sent.
              if (sent) setHidden(el, true);
            },
            (e: unknown) => {
              say(reason(e));
            },
          )
          .finally(() => {
            setAttr(send, 'aria-disabled', null);
          });
      });
      askParts.set(el, { from: owner, title, why, open });
      return el;
    },
    update: (el, o) => {
      const e = askParts.get(el);
      if (!e) return;
      showName(e.from);
      setText(e.title, o.says);
      setText(e.why, o.why);
      const why = denied();
      setAttr(e.open, 'aria-disabled', why === null ? null : 'true');
      setAttr(e.open, 'title', why);
    },
  });

  const decisionsEl = decisions.parent as HTMLElement;
  const asksEl = asks.parent as HTMLElement;
  return {
    decisions: decisionsEl,
    asks: asksEl,
    update(cards, waiting, at, project) {
      now = at;
      from = project ?? null;
      decisionsNow = cards;
      asksNow = waiting;
      for (const id of answers.keys()) if (!cards.some((d) => d.id === id)) answers.delete(id);
      decisions.update(cards);
      setHidden(decisionsEl, cards.length === 0);
      asks.update(waiting);
      setHidden(asksEl, waiting.length === 0);
    },
  };
}
