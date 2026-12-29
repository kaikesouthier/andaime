// What waits for the owner on the Overview: outcomes to answer, and the desk's cards.

import { afterEach, describe, expect, it, vi } from 'vitest';
import type { Api } from './api.ts';
import { fakeApi } from './test/api.ts';
import { openDialogEl, polyfillDialog } from './test/dialog.ts';
import { DEMO, NOW, OUTCOMES, withChanges } from './test/fixtures.ts';
import { endPages, setup, state, text } from './test/overview.ts';
import type { DeskCard, Overview, Shot } from './types.ts';

afterEach(endPages);

describe('An outcome that waits for the owner', () => {
  const asking = withChanges(DEMO, {
    demo: false,
    attention: [],
    desk: { decisions: [], statuses: [], machine: 0, machine_items: [] },
    outcomes: {
      ...OUTCOMES,
      list: OUTCOMES.list.map((o) => (o.id === 'A3' ? { ...o, says: 'Prices are yours', state: 'waits', why: 'It needs your prices in euro', asks: true } : o)),
    },
  });
  const press = (el: Element, label: string): void => {
    const b = Array.from(el.querySelectorAll('button')).find((x) => x.textContent === label);
    if (!b) throw new Error(`no ${label}`);
    b.click();
  };
  const submit = (el: Element): boolean => el.dispatchEvent(new Event('submit', { bubbles: true, cancelable: true }));

  it('takes the answer in the owner’s own words', async () => {
    let fail = true;
    const answerOutcome = vi.fn<Api['answerOutcome']>(() => (fail ? Promise.reject(new Error('it no longer waits')) : Promise.resolve()));
    const { page, ctx, $ } = setup({ api: fakeApi({ answerOutcome }) });
    page.update(state(asking));
    expect(text($('.ov-pill'))).toBe('1 thing needs you');
    expect(text($('.dq'))).toBe('Prices are yoursIt needs your prices in euroAnswer');
    press($('.dq'), 'Answer');
    const field = $('.dq textarea') as HTMLTextAreaElement;
    expect(document.activeElement).toBe(field);
    // Nothing said is nothing sent; what was typed stays while live data comes in.
    submit($('.dq form'));
    expect(answerOutcome).not.toHaveBeenCalled();
    field.value = ' 3 euro a month ';
    page.update(state(withChanges(asking, { elapsed_ms: 1 })));
    expect(field.value).toBe(' 3 euro a month ');
    submit($('.dq form'));
    expect(answerOutcome).toHaveBeenCalledWith('A3', '3 euro a month');
    submit($('.dq form'));
    expect(answerOutcome).toHaveBeenCalledTimes(1);
    await vi.waitFor(() => {
      expect(text($('.dq-err'))).toBe('Could not send the answer: it no longer waits');
    });
    fail = false;
    await vi.waitFor(() => {
      submit($('.dq form'));
      expect(answerOutcome).toHaveBeenCalledTimes(2);
    });
    await vi.waitFor(() => {
      expect($('.dq').hasAttribute('hidden')).toBe(true);
    });
    expect(ctx.toast).toHaveBeenCalledWith('Got it. The machine works with your answer when it gets there.');
  });

  it('closes again without an answer, and tells a viewer why it cannot take one', () => {
    const { page, ctx, $ } = setup();
    page.update(state(asking));
    press($('.dq'), 'Answer');
    press($('.dq'), 'Cancel');
    expect($('.dq form').hasAttribute('hidden')).toBe(true);
    expect(document.activeElement).toBe($('.dq > button'));
    const viewer = setup({ can: () => false, deny: () => 'Answering needs the Operator role.' });
    viewer.page.update(state(asking));
    const button = viewer.$('.dq > button');
    expect(button.getAttribute('aria-disabled')).toBe('true');
    expect(button.getAttribute('title')).toBe('Answering needs the Operator role.');
    press(viewer.$('.dq'), 'Answer');
    expect(viewer.ctx.toast).toHaveBeenCalledWith('Answering needs the Operator role.');
    expect(viewer.$('.dq form').hasAttribute('hidden')).toBe(true);
    expect(ctx.toast).not.toHaveBeenCalled();
  });
});

describe("The owner's desk", () => {
  const desk = DEMO.desk;
  if (!desk) throw new Error('the sample run has a desk');
  const live = withChanges(DEMO, { demo: false });
  const buttons = (all: Element[]): HTMLButtonElement[] => all.filter((b) => b instanceof HTMLButtonElement);

  it('puts the question first, the recommended answer primary, each with its consequence', () => {
    const { page, $, $$ } = setup();
    page.update(state(live));
    expect($('.dq').getAttribute('aria-labelledby')).toBe('dq-7-q');
    expect(text($('#dq-7-q'))).toBe('M0 is done. Go on into M1?');
    const answers = buttons($$('.dq-o button'));
    expect(answers.map((b) => b.getAttribute('class'))).toEqual(['btn btn-ink', 'btn', 'btn']);
    expect(answers.map(text)).toEqual(['Go on into M1, recommended', 'Stop at M0', 'Pause the run']);
    // Heard with each button, and read once unfolded: what it leads to and what it does.
    const said = answers.map((b) => text($(`#${b.getAttribute('aria-describedby') ?? ''}`)));
    expect(said).toEqual([
      "Planning starts on M1's 40 tasks; spend stays under the cap. Tells the overseer: Go on into M1.",
      "The run winds down once M0's last checks pass. Tells the overseer: Stop at M0.",
      'Nothing new starts until you resume. Pauses the run',
    ]);
    const fold = $('.dq details');
    expect(fold.hasAttribute('open')).toBe(false);
    expect(text(fold.querySelector('summary') ?? undefined)).toBe('What each answer does');
    expect(text(fold)).toContain("Waiting on this: Planning M1 waits; M0's hardening goes on.");
    expect(text($('.dq-m'))).toBe('Scope');
    // What is only good to know is a line, with the rest under it.
    const status = $$('.ov-att > .att-list > .att').at(-1);
    expect(text(status?.querySelector('summary') ?? undefined)).toBe("Note: Spend is past today's target");
    expect(text(status?.querySelector('.d') ?? undefined)).toBe('$2.40 of the $5.00 cap; on pace to stay under it.');
  });

  it('marks an aged decision card as open for that long', () => {
    const { page, $ } = setup();
    const aged = withChanges(DEMO, {
      demo: false,
      desk: { ...desk, decisions: desk.decisions.map((c) => ({ ...c, at: NOW - 3 * 3_600_000 })) },
    });
    page.update(state(aged));
    expect(text($('.dq-m'))).toBe('Scope · open 3 h');
    expect($('.dq-m').getAttribute('title')).toBe('12:00');
  });

  it('answers with one click, holding the answers while it sends', async () => {
    let sent: () => void = () => undefined;
    const decide = vi.fn<Api['decide']>(
      () =>
        new Promise<void>((resolve) => {
          sent = resolve;
        }),
    );
    const { page, $, $$ } = setup({ api: fakeApi({ decide }) });
    page.update(state(live));
    const answers = buttons($$('.dq-o button'));
    answers[1]?.click();
    expect(decide).toHaveBeenCalledWith(7, 'b');
    expect(answers.map((b) => b.getAttribute('aria-disabled'))).toEqual(['true', 'true', 'true']);
    expect($('.dq').getAttribute('aria-busy')).toBe('true');
    answers[0]?.click();
    expect(decide).toHaveBeenCalledTimes(1);
    sent();
    await vi.waitFor(() => {
      expect(text($('.dq-done'))).toBe('Answered: Stop at M0.');
    });
    expect($('.dq-o').hasAttribute('hidden')).toBe(true);
    expect($('.dq').hasAttribute('aria-busy')).toBe(false);
    // The next live data no longer has the card.
    page.update(state(withChanges(live, { desk: { ...desk, decisions: [] } })));
    expect($$('.dq')).toHaveLength(0);
  });

  it('says inline why an answer failed, and lets the owner answer again', async () => {
    const decide = vi.fn<Api['decide']>(() => Promise.reject(new Error('this decision is already answered')));
    const { page, $, $$ } = setup({ api: fakeApi({ decide }) });
    page.update(state(live));
    buttons($$('.dq-o button'))[0]?.click();
    await vi.waitFor(() => {
      expect(text($('.dq-err'))).toBe('Could not send the answer: this decision is already answered');
    });
    expect($('.dq-err').getAttribute('role')).toBe('alert');
    expect(buttons($$('.dq-o button')).map((b) => b.getAttribute('aria-disabled'))).toEqual([null, null, null]);
    buttons($$('.dq-o button'))[2]?.click();
    expect(decide).toHaveBeenLastCalledWith(7, 'c');
  });

  describe('that asks how pages look', () => {
    const pricing: Shot = {
      page: '/pricing',
      at: NOW - 60_000,
      agent: 'builder-02',
      task: 'T-171',
      pictures: [
        { file: 'wide.jpg', label: '/pricing at 1440 px, light' },
        { file: 'phone.jpg', label: '/pricing at 390 px, light, in 2 columns to read from left to right' },
      ],
    };
    const card: DeskCard = {
      id: 9,
      kind: 'decision',
      matter: 'scope',
      from: 'desk',
      at: NOW,
      title: 'Have a look: home and pricing look finished',
      line: 'It is built. Nothing waits for your answer.',
      details: '1. Open the home page\n2. Open the pricing page',
      options: [
        { key: 'a', label: 'Looks good', consequence: 'It counts as done.', recommended: true, does: 'Marks it as working' },
        { key: 'b', label: 'Change this', consequence: 'It is changed and shown again.', recommended: false, does: 'Makes it work to do', words: true },
      ],
      shots: [pricing],
    };
    const looking = (c: DeskCard): Overview => withChanges(live, { attention: [], desk: { ...desk, decisions: [c], statuses: [] } });
    const button = (el: Element, label: string): HTMLButtonElement => {
      const b = buttons(Array.from(el.querySelectorAll('button'))).find((x) => text(x).startsWith(label));
      if (!b) throw new Error(`no ${label}`);
      return b;
    };

    it('shows them wide and on a phone, and opens them large', () => {
      const { page, $, $$ } = setup({ project: 'shop' });
      page.update(state(looking(card)));
      expect(text($('.dq > .dq-w'))).toBe('It is built. Nothing waits for your answer.');
      const imgs = $$('.dq .shot img') as HTMLImageElement[];
      expect(imgs.map((i) => i.getAttribute('src'))).toEqual(['/api/pictures/wide.jpg?project=shop', '/api/pictures/phone.jpg?project=shop']);
      expect(imgs.map((i) => i.style.width)).toEqual(['100%', '200%']);
      expect($('.dq .shot-p').hasAttribute('hidden')).toBe(false);
      expect($('.dq-steps').hasAttribute('hidden')).toBe(true);
      expect(text($('.dq details'))).toContain('Open the home page');
      polyfillDialog();
      button($('.dq'), 'Pricing').click();
      expect(openDialogEl().querySelector('.pv-t')?.textContent).toBe('/pricing at 1440 px, light (1 of 2)');
      openDialogEl().close();
      // Seen only wide, there is no empty frame for a phone.
      page.update(state(looking({ ...card, shots: [{ ...pricing, pictures: pricing.pictures.slice(0, 1) }] })));
      expect($('.dq .shot-p').hasAttribute('hidden')).toBe(true);
    });

    it('says what to look at where there are no pictures', () => {
      const { page, $ } = setup();
      page.update(state(looking({ ...card, shots: [] })));
      expect($('.dq .shots').hasAttribute('hidden')).toBe(true);
      expect($('.dq-steps').hasAttribute('hidden')).toBe(false);
      expect($('.dq-steps').textContent).toBe('1. Open the home page\n2. Open the pricing page');
    });

    it('takes a yes with one click, and a change with the words for it', async () => {
      const decide = vi.fn<Api['decide']>(() => Promise.reject(new Error('no connection')));
      const { page, $ } = setup({ api: fakeApi({ decide }) });
      page.update(state(looking(card)));
      button($('.dq'), 'Change this').click();
      expect(decide).not.toHaveBeenCalled();
      const area = $('.dq form textarea') as HTMLTextAreaElement;
      expect(document.activeElement).toBe(area);
      expect($('.dq > .dq-o').hasAttribute('hidden')).toBe(true);
      // Nothing is sent without words, and live data neither closes the field nor empties it.
      button($('.dq form'), 'Send').click();
      expect(decide).not.toHaveBeenCalled();
      area.value = '  A larger headline  ';
      page.update(state(looking(card)));
      expect($('.dq form').hasAttribute('hidden')).toBe(false);
      button($('.dq form'), 'Send').click();
      expect(decide).toHaveBeenCalledWith(9, 'b', 'A larger headline');
      await vi.waitFor(() => {
        expect(text($('.dq-err'))).toBe('Could not send the answer: no connection');
      });
      expect(area.value).toBe('  A larger headline  ');
      button($('.dq form'), 'Cancel').click();
      expect($('.dq form').hasAttribute('hidden')).toBe(true);
      button($('.dq'), 'Looks good').click();
      expect(decide).toHaveBeenLastCalledWith(9, 'a');
    });
  });

  it('sends nothing from the sample run', () => {
    const decide = vi.fn<Api['decide']>(() => Promise.resolve());
    const { page, ctx, $$ } = setup({ demo: true, api: fakeApi({ decide }) });
    page.update(state(DEMO));
    buttons($$('.dq-o button'))[0]?.click();
    expect(decide).not.toHaveBeenCalled();
    expect(ctx.toast).toHaveBeenCalledWith('Sample data: "Go on into M1" would answer "M0 is done. Go on into M1?".');
  });

  it('folds what the machine handles, and shows no card for it', () => {
    const { page, $, $$ } = setup();
    page.update(state(live));
    const machine = $('.machine');
    expect(machine.tagName).toBe('DETAILS');
    expect(machine.hasAttribute('open')).toBe(false);
    expect($$('.machine .att').map((li) => text(li.querySelector('strong')?.parentElement ?? undefined))).toEqual([
      'Warning: builder-17 paused by the watchdogs ×2',
      'Note: The merge gate sent back T-212',
    ]);
    page.update(state(withChanges(live, { desk: { ...desk, machine: 0, machine_items: [] } })));
    expect($('.machine').hasAttribute('hidden')).toBe(true);
    const nothing = { decisions: [], statuses: [], machine: 0, machine_items: [] };
    page.update(state(withChanges(live, { attention: [], desk: nothing })));
    expect(text($('.ov-att .empty'))).toBe('Nothing needs you right now.');
  });
});
