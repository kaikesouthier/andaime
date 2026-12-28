import { afterEach, beforeEach, describe, expect, expectTypeOf, it, vi } from 'vitest';
import { parseTranscript } from './schema.ts';
import type { Infer, TRANSCRIPT_SCHEMA, WORKER_WINDOW_SCHEMA } from './schema.ts';
import { TRANSCRIPT, WORKER_WINDOWS } from './test/demo.ts';
import { $, $$, isHidden, must, visibleText } from './test/page.ts';
import { openDialogEl, polyfillDialog } from './test/dialog.ts';
import { SHOW_ROWS } from './transcript-model.ts';
import type { LiveMessage, LiveTurn, Subscribe, Transcript, TranscriptEntry, WorkerWindow } from './types.ts';
import { createAgentWindow, growText } from './views/agent-window.ts';
import { WORKER_TICK_MS, createWindows } from './windows.ts';
import type { WindowLive } from './windows.ts';

beforeEach(() => {
  vi.useFakeTimers();
});
afterEach(() => {
  vi.useRealTimers();
  document.body.replaceChildren();
  sessionStorage.clear();
  hide(false);
});

function hide(hidden: boolean): void {
  Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden });
  document.dispatchEvent(new Event('visibilitychange'));
}

function setup(over: { readonly demo?: boolean } = {}) {
  const sent: (Subscribe | { readonly type: 'unsubscribe'; readonly id: string })[] = [];
  const subscriptions = new Map<string, Subscribe>();
  const subscribe = vi.fn((sub: Subscribe) => {
    sent.push(sub);
    subscriptions.set(sub.id, sub);
  });
  const unsubscribe = vi.fn((id: string) => {
    sent.push({ type: 'unsubscribe', id });
    subscriptions.delete(id);
  });
  const live: WindowLive = { subscribe, unsubscribe };
  const windows = createWindows({ doc: document, demo: over.demo ?? true, live });
  const win = (name: string): HTMLElement => must($$(document.body, '.fw').find((w) => $(w, '.fw-name').textContent === name), `the window of ${name}`);
  const push = (msg: LiveMessage): boolean => windows.apply(msg);
  return { windows, win, live, subscribe, unsubscribe, sent, subscriptions, push };
}

const entry = (patch: Partial<TranscriptEntry>): TranscriptEntry => ({
  seq: 0,
  at: null,
  role: 'assistant',
  title: '',
  folded: false,
  text: '',
  reasoning: null,
  calls: [],
  call_id: null,
  tool: null,
  ...patch,
});

const transcriptOf = (agent: string): Transcript => ({ ...TRANSCRIPT, agent });

describe('the windows the pages open', () => {
  it('read their shapes', () => {
    expectTypeOf<Infer<typeof TRANSCRIPT_SCHEMA>>().toEqualTypeOf<Transcript>();
    expectTypeOf<Infer<typeof WORKER_WINDOW_SCHEMA>>().toEqualTypeOf<WorkerWindow>();
    expect(TRANSCRIPT.entries).toHaveLength(17);
    expect(Object.keys(WORKER_WINDOWS)).toHaveLength(8);
    expect(() => parseTranscript({ ...TRANSCRIPT, state: 'dancing' })).toThrow();
  });

  it("subscribe to an agent's transcript over the live socket and stop when closed", () => {
    const t = setup();
    t.windows.open('agent', 'builder-23');
    expect(t.sent).toEqual([{ type: 'subscribe', id: 'agent:builder-23', what: 'agent', agent: 'builder-23' }]);
    expect(t.subscriptions.has('agent:builder-23')).toBe(true);
    const w = t.win('builder-23');
    expect(visibleText($(w, '.fw-empty'))).toBe('Loading…');

    expect(t.push({ type: 'transcript', id: 'agent:builder-23', data: transcriptOf('builder-23') })).toBe(true);
    expect(w.getAttribute('role')).toBe('dialog');
    expect(w.classList.contains('fw-agent')).toBe(true);
    expect(visibleText($(w, '.fw-role'))).toBe('Builder');
    expect($(w, '.fw-head .dot8').className).toBe('dot8 fd-tool');
    expect(visibleText($(w, '.fw-sub'))).toBe('Session 4 · task T-203 · cargo test -p panel-api (2m 10s)');
    const log = $(w, '[role="log"]');
    expect(log.getAttribute('aria-live')).toBe('polite');
    expect(log.getAttribute('aria-label')).toBe('What builder-23 is doing');
    expect(visibleText($(w, '.tx-live'))).toBe('running cargo test -p panel-api (2m 10s)');

    // A push for another window is not this one's.
    expect(t.push({ type: 'transcript', id: 'agent:other', data: transcriptOf('other') })).toBe(false);
    expect(t.push({ type: 'overview', data: { error: 'x' } })).toBe(false);

    // Opened again, the one window comes to the front and is not subscribed twice.
    t.windows.open('agent', 'builder-23');
    expect($$(document.body, '.fw')).toHaveLength(1);
    expect(t.subscribe).toHaveBeenCalledTimes(1);

    $(w, '.fw-x').click();
    expect($$(document.body, '.fw')).toHaveLength(0);
    expect(t.subscriptions.has('agent:builder-23')).toBe(false);
    expect(t.sent.at(-1)).toEqual({ type: 'unsubscribe', id: 'agent:builder-23' });
    // Closed: later pushes change nothing and throw nothing.
    t.push({ type: 'transcript', id: 'agent:builder-23', data: transcriptOf('builder-23') });
  });

  it('show why a subscription failed: not-found unsubscribes, a flaky error clears on the next push', () => {
    const t = setup();
    t.windows.open('agent', 'builder-1');
    expect(t.push({ type: 'subscription_error', id: 'agent:builder-1', error: 'Bad gateway', status: 502 })).toBe(true);
    const w = t.win('builder-1');
    expect(visibleText($(w, '.fw-err'))).toBe('Could not read agent builder-1: Bad gateway. Trying again.');
    expect(visibleText($(w, '.fw-empty'))).toBe('Could not read agent builder-1: Bad gateway. Trying again.');
    expect(t.subscriptions.has('agent:builder-1')).toBe(true);
    expect(t.push({ type: 'transcript', id: 'agent:builder-1', data: transcriptOf('builder-1') })).toBe(true);
    expect(isHidden($(w, '.fw-err'))).toBe(true);

    const gone = setup();
    gone.windows.open('agent', 'master-build');
    expect(gone.push({ type: 'subscription_error', id: 'agent:master-build', error: 'Not found', status: 404 })).toBe(true);
    expect(visibleText($(gone.win('master-build'), '.fw-err'))).toBe('There is no agent master-build in this run.');
    expect(gone.subscriptions.has('agent:master-build')).toBe(false);
    expect(gone.sent.at(-1)).toEqual({ type: 'unsubscribe', id: 'agent:master-build' });
  });

  it('show every kind of entry', () => {
    const t = setup();
    t.windows.open('agent', 'builder-23');
    t.push({ type: 'transcript', id: 'agent:builder-23', data: transcriptOf('builder-23') });
    const w = t.win('builder-23');

    // The system prompt and the packet are folded; a message from the owner is open.
    const notes = $$(w, '.tx-note');
    expect(notes.map((n) => visibleText(n.querySelector('summary')))).toEqual(['System prompt', 'Task packet', 'Message']);
    expect(notes.map((n) => n.hasAttribute('open'))).toEqual([false, false, true]);

    // What the model said, its thinking folded above it, hidden when there was none.
    const says = $$(w, '.tx-say');
    expect(says).toHaveLength(5);
    const think = $(must(says[0]), '.tx-think');
    expect(think.hasAttribute('open')).toBe(false);
    expect(isHidden(think)).toBe(false);
    expect($(think, '.tx-tt').textContent).toMatch(/^The packet names crates\/panel-api\/src\/dns\. Before/);
    expect(isHidden($(must(says[2]), '.tx-think'))).toBe(true);
    // A code block stays a code block.
    expect($(must(says[2]), '.tx-code').textContent).toMatch(/^pub enum Kind/);
    expect($(must(says[2]), '.tx-text p').textContent).toBe('Tests are in. Now the module:');

    // Each call is one line that opens to its arguments and result; the last one still runs.
    const calls = $$(w, '.tx-call');
    expect(calls.map((c) => visibleText(c.querySelector('.tx-tool')))).toEqual(['glob', 'grep', 'write', 'write', 'edit', 'shell', 'edit', 'look', 'shell']);
    const glob = must(calls[0]);
    expect(visibleText($(glob, '.tx-arg'))).toBe('crates/panel-api/src/**/*.rs');
    expect(glob.hasAttribute('open')).toBe(false);
    const [args, result] = $$(glob, '.tx-pre');
    expect(must(args).textContent).toBe('pattern: crates/panel-api/src/**/*.rs');
    expect(must(result).textContent).toMatch(/^crates\/panel-api\/src\/lib\.rs\n/);
    const last = must(calls[8]);
    expect(last.classList.contains('tx-wait')).toBe(true);
    expect(must($$(last, '.tx-pre')[1]).textContent).toBe('Waiting for the result…');
    t.windows.closeAll();
  });

  it('show the pictures a tool returned under its call, and open them large', () => {
    polyfillDialog();
    const t = setup();
    t.windows.open('agent', 'builder-23');
    t.push({ type: 'transcript', id: 'agent:builder-23', data: transcriptOf('builder-23') });
    const w = t.win('builder-23');
    const strips = $$(w, '.tx-pics').filter((s) => !isHidden(s));
    expect(strips).toHaveLength(1);
    const strip = must(strips[0]);
    // They show while the call itself is folded.
    expect(visibleText($(must(strip.parentElement), '.tx-tool'))).toBe('look');
    expect(visibleText($(must(strip.parentElement), '.tx-arg'))).toBe('/zones/example.com');
    expect(strip.closest('details')).toBeNull();
    const [phone, desk] = $$(strip, '.tx-pic');
    expect(must(phone).textContent).toBe('1. /zones/example.com at 375 px, light');
    expect(must(phone).getAttribute('aria-label')).toBe('Open the picture 1. /zones/example.com at 375 px, light');
    expect($(must(phone), 'img').getAttribute('src')).toMatch(/^\/api\/pictures\/[0-9a-f]{64}\.jpg$/);

    must(desk).focus();
    must(desk).click();
    const large = openDialogEl();
    const img = $(large, 'img');
    expect(img.getAttribute('alt')).toBe('2. /zones/example.com at 1440 px, light');
    expect(img.getAttribute('src')).toBe($(must(desk), 'img').getAttribute('src'));
    expect($(large, 'a').getAttribute('href')).toBe(img.getAttribute('src'));
    expect(visibleText($(large, '.pv-t'))).toBe('2. /zones/example.com at 1440 px, light (2 of 2)');
    // The arrow keys and the buttons go round.
    large.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true }));
    expect(img.getAttribute('alt')).toBe('1. /zones/example.com at 375 px, light');
    $(large, '[aria-label="Previous picture"]').click();
    expect(img.getAttribute('alt')).toBe('2. /zones/example.com at 1440 px, light');
    // A click on the picture keeps it; one beside it closes it, and the focus is back where it was.
    img.click();
    expect(large.isConnected).toBe(true);
    large.click();
    expect(large.isConnected).toBe(false);
    expect(document.activeElement).toBe(desk);

    // A push that changes nothing leaves them alone; one that is gone says so.
    t.push({ type: 'transcript', id: 'agent:builder-23', data: { ...transcriptOf('builder-23'), entries: [] } });
    expect($$(strip, '.tx-pic')[0]).toBe(phone);
    $(must(phone), 'img').dispatchEvent(new Event('error'));
    expect(must(phone).textContent).toBe('No longer kept1. /zones/example.com at 375 px, light');
    expect(must(phone).hasAttribute('disabled')).toBe(true);
    t.windows.closeAll();
  });

  it("read a project's pictures from that project", () => {
    const { live } = setup();
    const windows = createWindows({ doc: document, demo: false, live, project: () => 'hostforge' });
    windows.open('agent', 'builder-23');
    windows.apply({ type: 'transcript', id: 'agent:hostforge:builder-23', project: 'hostforge', data: transcriptOf('builder-23') });
    expect($(document.body, '.tx-pic img').getAttribute('src')).toMatch(/\.jpg\?project=hostforge$/);
    windows.closeAll();
  });

  it('show a result whose call is not in the window on its own line', () => {
    const body = document.body.appendChild(document.createElement('div'));
    const head = document.body.appendChild(document.createElement('div'));
    const view = createAgentWindow(head, body, () => '14:00');
    view.update({ ...TRANSCRIPT, skipped: 40, entries: [entry({ seq: 41, at: 1, role: 'tool', text: 'exit 0\nall good', call_id: 'call_x', tool: 'shell' })] });
    const row = $(body, '.tx-call');
    expect(visibleText($(row, '.tx-tool'))).toBe('shell');
    expect(visibleText($(row, '.tx-arg'))).toBe('exit 0 all good');
    expect(row.getAttribute('title')).toBe('14:00');
    expect(visibleText($(body, '.tx-skip'))).toBe('40 earlier entries not shown.');
    expect(view.cursor()).toEqual({ session: 4, after: 41 });
  });

  it('follow new entries at the end, and offer a jump to them when scrolled up', () => {
    const body = document.body.appendChild(document.createElement('div'));
    const view = createAgentWindow(document.createElement('div'), body, () => '');
    const log = $(body, '[role="log"]');
    const jump = $(body, '.tx-jump');
    let height = 1000;
    let top = 0;
    Object.defineProperty(log, 'scrollHeight', { configurable: true, get: () => height });
    Object.defineProperty(log, 'clientHeight', { configurable: true, value: 400 });
    Object.defineProperty(log, 'scrollTop', { configurable: true, get: () => top, set: (v: number) => (top = Math.min(v, height - 400)) });
    const said = (seq: number): Transcript => ({ ...TRANSCRIPT, entries: [entry({ seq, text: `turn ${String(seq)}` })] });

    view.update(said(1));
    expect(top).toBe(600);
    height = 1200;
    view.update(said(2));
    expect(top).toBe(800);
    expect(isHidden(jump)).toBe(true);

    // Scrolled up, it stays put; something new shows the pill.
    top = 100;
    log.dispatchEvent(new Event('scroll'));
    height = 1400;
    view.update(said(3));
    expect(top).toBe(100);
    expect(isHidden(jump)).toBe(false);
    jump.click();
    expect(top).toBe(1000);
    expect(isHidden(jump)).toBe(true);
    expect(document.activeElement).toBe(log);
    height = 1600;
    view.update(said(4));
    expect(top).toBe(1200);

    // Scrolling back to the end follows again and drops the pill.
    top = 0;
    log.dispatchEvent(new Event('scroll'));
    view.update(said(5));
    expect(isHidden(jump)).toBe(false);
    top = 1190;
    log.dispatchEvent(new Event('scroll'));
    expect(isHidden(jump)).toBe(true);
    // A push that brings nothing new does not show the pill.
    top = 0;
    log.dispatchEvent(new Event('scroll'));
    view.update(said(5));
    expect(isHidden(jump)).toBe(true);
  });

  it('stream the turn in flight at the bottom, its thinking open, and fold it once stored', () => {
    const body = document.body.appendChild(document.createElement('div'));
    const view = createAgentWindow(document.createElement('div'), body, () => '');
    const base: Transcript = { ...TRANSCRIPT, state: 'thinking', entries: [entry({ seq: 4, text: 'Earlier.' })] };
    const turn = (patch: Partial<LiveTurn>): LiveTurn => ({ started_at: 100, reasoning: '', text: '', calls: [], trimmed: 0, ...patch });
    view.update({ ...base, live: null });
    const live = $(body, '.tx-turn');
    expect(isHidden(live)).toBe(true);
    expect(view.streaming()).toBe(false);

    view.update({ ...base, entries: [], live: turn({ reasoning: 'The test ' }) });
    expect(isHidden(live)).toBe(false);
    expect(view.streaming()).toBe(true);
    const think = $(live, '.tx-think');
    expect(think.hasAttribute('open')).toBe(true);
    expect(live.lastElementChild).toBe(think);
    const thinkPre = must($(think, '.tx-tt'));
    const thought = must(thinkPre.firstChild);
    let thinkScroll = 0;
    Object.defineProperty(thinkPre, 'scrollHeight', { get: () => 420, configurable: true });
    Object.defineProperty(thinkPre, 'scrollTop', { get: () => thinkScroll, set: (v: number) => { thinkScroll = v; }, configurable: true });
    expect(thought.textContent).toBe('The test ');
    expect(isHidden($(live, '.tx-stream'))).toBe(true);
    view.update({ ...base, entries: [], live: turn({ reasoning: 'The test names it and keeps thinking.' }) });
    expect(thinkPre.scrollTop).toBe(420);

    // It grows in place: the same text node, and the calls as they form.
    const call = { id: 'c1', name: 'shell', arguments: '{"command":"cargo te' };
    view.update({ ...base, entries: [], live: turn({ reasoning: 'The test names it.', text: 'Running', calls: [call] }) });
    expect($(think, '.tx-tt').firstChild).toBe(thought);
    expect(thought.textContent).toBe('The test names it.');
    expect(visibleText($(live, '.tx-stream'))).toBe('Running');
    expect(visibleText($(live, '.tx-fc .tx-tool'))).toBe('shell');
    expect(visibleText($(live, '.tx-fc .tx-arg'))).toBe('{"command":"cargo te');
    expect(live.lastElementChild).toBe(think);
    expect(visibleText($(body, '.tx-live'))).toBe('thinking');

    // Folded by the owner, it stays folded while that turn streams; the next turn opens again.
    think.removeAttribute('open');
    view.update({ ...base, entries: [], live: turn({ reasoning: 'The test names it. So' }) });
    expect(think.hasAttribute('open')).toBe(false);
    view.update({ ...base, entries: [], live: turn({ started_at: 200, reasoning: 'Next' }) });
    expect(think.hasAttribute('open')).toBe(true);
    expect(thought.textContent).toBe('Next');

    // Stored, it is an entry like the others, its thinking folded.
    const stored = entry({ seq: 5, text: 'Running the tests.', reasoning: 'Next, then run.', calls: [{ ...call, arguments: '{"command":"cargo test"}' }] });
    view.update({ ...base, state: 'tool', entries: [stored], live: null });
    expect(isHidden(live)).toBe(true);
    expect(view.streaming()).toBe(false);
    const says = $$(body, '.tx-rows .tx-say');
    expect(says).toHaveLength(2);
    expect($(must(says[1]), '.tx-think').hasAttribute('open')).toBe(false);
    expect(visibleText($(must(says[1]), '.tx-text'))).toBe('Running the tests.');
  });

  it('append to a growing text, and replace one whose start was cut', () => {
    const node = document.createTextNode('');
    growText(node, 'abc');
    growText(node, 'abcdef');
    expect(node.data).toBe('abcdef');
    growText(node, 'cdefgh');
    expect(node.data).toBe('cdefgh');
  });

  it('draw only the newest rows, and earlier ones on asking', () => {
    const body = document.body.appendChild(document.createElement('div'));
    const view = createAgentWindow(document.createElement('div'), body, () => '');
    const many = Array.from({ length: 300 }, (_, i) => entry({ seq: i + 1, text: `turn ${String(i + 1)}` }));
    view.update({ ...TRANSCRIPT, entries: many });
    const list = $(body, '.tx-rows');
    const more = $(body, '.tx-more');
    expect(list.children).toHaveLength(SHOW_ROWS);
    expect(visibleText(list.lastElementChild)).toBe('turn 300');
    expect(visibleText(more)).toBe('Show 120 earlier rows (180 in all)');
    more.click();
    expect(list.children).toHaveLength(SHOW_ROWS * 2);
    expect(visibleText(more)).toBe('Show 60 earlier rows (60 in all)');
    // New rows keep the count drawn: the oldest drawn go.
    view.update({ ...TRANSCRIPT, entries: [entry({ seq: 301, text: 'turn 301' })] });
    expect(list.children).toHaveLength(SHOW_ROWS * 2);
    more.click();
    expect(list.children).toHaveLength(301);
    expect(isHidden(more)).toBe(true);
  });

  it('leave the rows a push did not change untouched', () => {
    const body = document.body.appendChild(document.createElement('div'));
    const clock = vi.fn(() => '14:00');
    const view = createAgentWindow(document.createElement('div'), body, clock);
    const call = { id: 'c1', name: 'read', arguments: '{"path":"a.rs"}' };
    view.update({ ...TRANSCRIPT, entries: [entry({ seq: 1, at: 1, text: 'one' }), entry({ seq: 2, at: 2, calls: [call] })] });
    expect(clock).toHaveBeenCalledTimes(2);
    view.update({ ...TRANSCRIPT, entries: [] });
    expect(clock).toHaveBeenCalledTimes(2);
    // The result lands in its call's row: that row, and the new one, are drawn again.
    const result = entry({ seq: 3, at: 3, role: 'tool', text: 'fn a()', call_id: 'c1', tool: 'read' });
    view.update({ ...TRANSCRIPT, entries: [result, entry({ seq: 4, at: 4, text: 'two' })] });
    expect(clock).toHaveBeenCalledTimes(4);
    expect($$(body, '.tx-call').map((c) => c.classList.contains('tx-wait'))).toEqual([false]);
  });

  it("subscribe to a worker's window, render pushes and open an agent's window from the list", () => {
    const t = setup();
    t.windows.open('worker', 'w-06');
    expect(t.sent).toEqual([{ type: 'subscribe', id: 'worker:w-06', what: 'worker', worker: 'w-06' }]);
    const w = t.win('w-06');
    expect(visibleText($(w, '.fw-empty'))).toBe('Loading…');

    const worker = must(WORKER_WINDOWS['w-06']);
    expect(t.push({ type: 'worker_window', id: 'worker:w-06', data: worker })).toBe(true);
    expect(visibleText($(w, '.fw-name'))).toBe('sysbox-06');
    expect(w.classList.contains('fw-worker')).toBe(true);
    expect(visibleText($(w, '.fw-role'))).toBe('w-06 · online');
    expect($(w, '.fw-head .dot8').className).toBe('dot8 fd-thinking');
    expect(visibleText($(w, '.fw-sub'))).toBe('linux x86_64 · 8 CPUs · 16 GB · 7 slots · container · sandboxes · 5 of 7 slots busy');
    const agent = $(w, '.ww-a');
    expect(visibleText(agent)).toBe('builder-23 Builder · on a tool for 22 min T-203 · DNS zone editor API cargo test -p panel-api (2m 10s)');
    expect(agent.getAttribute('aria-label')).toBe('builder-23, Builder, on a tool: T-203 · DNS zone editor API, for 22 min. Open its window.');

    agent.click();
    expect($$(document.body, '.fw')).toHaveLength(2);
    expect(t.subscriptions.has('agent:builder-23')).toBe(true);
    expect(t.push({ type: 'transcript', id: 'agent:builder-23', data: transcriptOf('builder-23') })).toBe(true);
    expect(t.win('builder-23').querySelector('.tx-rows .tx-say')).not.toBeNull();

    // An empty worker says so.
    t.push({ type: 'worker_window', id: 'worker:w-06', data: { ...worker, agents: [] } });
    expect(visibleText($(w, '.fw-empty'))).toBe('No agents on this worker now.');

    // Closing everything unsubscribes both and leaves no subscriptions behind.
    t.windows.closeAll();
    expect($$(document.body, '.fw')).toHaveLength(0);
    expect(t.subscriptions.size).toBe(0);
    expect(t.sent.filter((m) => m.type === 'unsubscribe').map((m) => m.id).sort()).toEqual(['agent:builder-23', 'worker:w-06']);
  });

  it("refresh a worker's relative times locally, with no network", async () => {
    const t = setup({ demo: false });
    t.windows.open('worker', 'w-06');
    const worker = must(WORKER_WINDOWS['w-06']);
    const agent = must(worker.agents[0]);
    const since = Date.now() - (22 * 60 + 45) * 1000;
    t.push({ type: 'worker_window', id: 'worker:w-06', data: { ...worker, agents: [{ ...agent, since }] } });
    const w = t.win('sysbox-06');
    expect(visibleText($(w, '.ww-a'))).toContain('for 22 min');
    await vi.advanceTimersByTimeAsync(WORKER_TICK_MS);
    expect(visibleText($(w, '.ww-a'))).toContain('for 23 min');
    // Still just the one subscription; nothing else was sent or polled.
    expect(t.sent).toEqual([{ type: 'subscribe', id: 'worker:w-06', what: 'worker', worker: 'w-06' }]);
    t.windows.closeAll();
  });

  it('stop their timer however a worker window closes', () => {
    const t = setup();
    const how: Readonly<Record<string, (w: HTMLElement) => void>> = {
      button: (w) => {
        $(w, '.fw-x').click();
      },
      escape: (w) => {
        w.dispatchEvent(new KeyboardEvent('keydown', { key: 'Escape', bubbles: true }));
      },
      panel: () => {
        t.windows.closeAll();
      },
    };
    const started = vi.spyOn(globalThis, 'setInterval');
    const cleared = vi.spyOn(globalThis, 'clearInterval');
    for (const [name, close] of Object.entries(how)) {
      started.mockClear();
      cleared.mockClear();
      t.windows.open('worker', 'w-06');
      expect(started, name).toHaveBeenCalledTimes(1);
      const timer: unknown = started.mock.results[0]?.value;
      close(t.win('w-06'));
      expect($$(document.body, '.fw'), name).toHaveLength(0);
      expect(cleared.mock.calls.map(([id]) => id), name).toContain(timer);
    }
    started.mockRestore();
    cleared.mockRestore();
  });

  it('say why a worker subscription failed', () => {
    const t = setup();
    t.windows.open('worker', 'w-99');
    expect(t.push({ type: 'subscription_error', id: 'worker:w-99', error: 'Not found', status: 404 })).toBe(true);
    expect(visibleText($(t.win('w-99'), '.fw-err'))).toBe('There is no worker w-99 in this run.');
    expect(t.subscriptions.has('worker:w-99')).toBe(false);
  });
});
