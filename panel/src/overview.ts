// The Overview page: the mesh as the stage, under it what works, what needs the owner and the
// newest pages, and the rest folded under "Details". Its DOM is built once; every state change
// (live data every couple of seconds, a chip pressed, an error) patches only what differs.

import { UnauthorizedError } from './api.ts';
import { h, setAttr, setHidden, setText } from './dom.ts';
import { DEMO_NOW, fmtElapsed } from './format.ts';
import { CHEVRON_ICON, icon } from './icons.ts';
import { parseSimAgents } from './mesh-sim.ts';
import { copyWith } from './findings.ts';
import { asks, needsText, nowLine, seatsText } from './now-model.ts';
import type { Page, PageContext } from './page.ts';
import { memoryStorage } from './project-memory.ts';
import { follow, knownCommit, rememberVisit } from './results-model.ts';
import type { Findings, Progress } from './results-model.ts';
import { SKELETON } from './skeleton.ts';
import type { AppState } from './store.ts';
import type { Overview } from './types.ts';
import { createAttention } from './views/attention.ts';
import { createErrorBanner, createLimitBanner } from './views/banners.ts';
import { createChartView } from './views/chart-view.ts';
import { createClusterCard } from './views/cluster-card.ts';
import { createFound } from './views/found.ts';
import { createMeshView } from './views/mesh-view.ts';
import { createNumbers } from './views/numbers.ts';
import { createOutcomes } from './views/outcomes.ts';
import { createPhases } from './views/phases.ts';
import { createProgress } from './views/progress.ts';
import { createReviews } from './views/reviews.ts';
import { createShots } from './views/shots.ts';
import { createStats } from './views/stats.ts';

const TICK_MS = 10_000;
/** How long a pause or resume waits for the live data to confirm it. */
const CONFIRM_MS = 10_000;
/** Where the browser remembers that the details are open. */
const DETAILS_KEY = 'andaime-details';

/** The cluster to show under the mesh: the one picked, while it exists. */
export function pickCluster(o: Overview, picked: string | null): string | null {
  return o.clusters.some((c) => c.id === picked) ? picked : null;
}

/** The browser's storage, or null where it is switched off. */
function storage(): Storage | null {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

export function createOverview(ctx: PageContext): Page {
  let state: AppState | null = null;
  /** The cluster the owner picked; `null` until a chip is pressed, and once it is pressed again. */
  let picked: string | null = null;
  /** The paused state asked for, until the live data shows it. */
  let pausedWanted: { readonly paused: boolean; readonly at: number } | null = null;
  let pauseBusy = false;
  /** The last batch of pops the page burst; `null` until the first render, which bursts none. */
  let popSeq: number | null = null;

  const taskHref = (id: string): string => ctx.href('/tasks', { task: id });
  const scrollTo = (el: Element): void => {
    if (typeof el.scrollIntoView === 'function') el.scrollIntoView({ block: 'start', behavior: 'smooth' });
  };

  // ---- The top: what goes on now, in one line ----
  const sample = h('span', { class: 'sample', title: 'The design mockup’s sample run, not this controller’s data' }, 'Sample data');
  const heading = h('h1', { tabindex: -1 }, 'Overview');
  const nowHead = h('strong', { class: 'sk' });
  const nowText = h('span', { class: 'sk' });
  const now = h('p', { class: 'ov-now' }, h('span', { class: 'dot8', 'aria-hidden': 'true' }), nowHead, nowText);
  const needs = h('button', { class: 'ov-pill', type: 'button', hidden: true });
  const slowed = h('button', { class: 'ov-pill', type: 'button', hidden: true });
  const pause = h('button', { class: 'btn', type: 'button', 'aria-disabled': 'true' }, 'Pause run');
  // Who works, and why the others do not: said where there is somebody free, too.
  const seats = h('p', { class: 'note ov-seats', hidden: true });
  const header = h(
    'header',
    { class: 'hdr' },
    h('div', { class: 'hdr-l' }, h('div', { class: 'hdr-t' }, heading, sample), now, seats),
    h('div', { class: 'hdr-r' }, needs, slowed, pause),
  );
  const errorBanner = createErrorBanner('Could not load the overview.', ctx.retry);

  // ---- The stage ----
  const mesh = createMeshView({
    onSelect: (id) => {
      picked = picked === id ? null : id;
      render();
    },
    onAgent: (id) => {
      ctx.openWindow('agent', id);
    },
    onWorker: (id) => {
      ctx.openWindow('worker', id);
    },
    demo: ctx.demo,
    demoAgents: parseSimAgents(ctx.params.get('agents')),
  });
  const card = createClusterCard(ctx.demo);

  // ---- The three cards ----
  const progress = createProgress({
    taskHref,
    onAll: () => {
      more.open = true;
      scrollTo(outcomes.el);
    },
  });
  const query = ctx.project === null ? '' : `?project=${encodeURIComponent(ctx.project)}`;
  const pictureUrl = (file: string): string => `/api/pictures/${encodeURIComponent(file)}${query}`;
  /** Sends the owner's answer; the sample run only says what it would do. */
  const send = (what: string, call: () => Promise<void>): Promise<boolean> => {
    if (ctx.demo) {
      ctx.toast(`Sample data: ${what}`);
      return Promise.resolve(false);
    }
    return call().then(
      () => true,
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return false;
        throw e;
      },
    );
  };
  const attention = createAttention(
    ctx.demo,
    pictureUrl,
    (card, option, text) => send(`"${option.label}" would answer "${card.title}".`, () => ctx.api.decide(card.id, option.key, ...(text === undefined ? [] : [text]))),
    {
      allowed: () => ctx.can('desk.answer'),
      reason: () => ctx.deny('desk.answer'),
      deny: (why) => {
        ctx.toast(why);
      },
      describedBy: 'ro-note',
    },
    (outcome, text) =>
      send('your answer would go to the machine.', () => ctx.api.answerOutcome(outcome.id, text)).then((sent) => {
        if (sent) ctx.toast('Got it. The machine works with your answer when it gets there.');
        return sent;
      }),
  );
  const shots = createShots(pictureUrl);
  attention.el.classList.add('ov-att');

  // ---- What the project says of its own work ----
  const why = (e: unknown): string => (e instanceof Error ? e.message : String(e));
  const clock = (): Date => new Date(ctx.demo ? DEMO_NOW : ctx.now());
  const numbers = createNumbers({ utc: ctx.demo, taskHref });
  const numbersLive = follow<Progress>({
    load: () => ctx.api.progress(),
    show: (p) => {
      numbers.update(p, clock());
    },
    failed: (e) => {
      if (!(e instanceof UnauthorizedError)) numbers.failed(why(e));
    },
    now: ctx.now,
  });
  const found = createFound({ utc: ctx.demo, href: (params) => ctx.href('/findings', params), copy: copyWith(ctx) });
  const known = ctx.demo ? null : knownCommit(memoryStorage(window), ctx.project ?? '', ctx.now());
  const foundLive = follow<Findings>({
    load: () => ctx.api.findings({ limit: 10, since: known ?? '' }),
    show: (f) => {
      found.update(f, clock());
      if (f && !ctx.demo) rememberVisit(memoryStorage(window), ctx.project ?? '', known, f.commit, ctx.now());
    },
    failed: (e) => {
      if (!(e instanceof UnauthorizedError)) found.failed(why(e));
    },
    now: ctx.now,
  });

  // ---- The rest ----
  const limit = createLimitBanner(ctx.demo);
  const phases = createPhases();
  const timerValue = h('span', { class: 'sk' }, '0h 0m');
  const timer = h('span', { class: 'mono timer' }, h('span', { class: 'sr-only' }, 'Run time: '), timerValue);
  const outcomes = createOutcomes({ taskHref });
  const stats = createStats();
  const chart = createChartView();
  const reviews = createReviews();
  chart.el.classList.add('ov-chart');
  reviews.el.classList.add('ov-rv');
  const more = h(
    'details',
    { class: 'ov-more' },
    h('summary', null, h('span', { class: 'oc-chev', 'aria-hidden': 'true' }, icon(CHEVRON_ICON, 16)), h('h2', null, 'Details'), h('span', { class: 'note' }, 'tests, speed, reviews')),
    h(
      'div',
      { class: 'ov-in' },
      limit.el,
      outcomes.el,
      h('div', { class: 'ov-run' }, phases.el, timer),
      stats.el,
      h('div', { class: 'ov-two' }, chart.el, reviews.el),
      attention.machine,
    ),
  );
  more.open = storage()?.getItem(DETAILS_KEY) === '1';
  more.addEventListener('toggle', () => {
    storage()?.setItem(DETAILS_KEY, more.open ? '1' : '0');
  });
  needs.addEventListener('click', () => {
    scrollTo(attention.el);
    (attention.el.querySelector<HTMLElement>('button') ?? attention.el.querySelector<HTMLElement>('h2'))?.focus({ preventScroll: true });
  });
  slowed.addEventListener('click', () => {
    more.open = true;
    scrollTo(more);
  });

  const el = h(
    'div',
    { class: 'page' },
    header,
    errorBanner.el,
    mesh.el,
    card.el,
    h('div', { class: 'ov-row' }, progress.el, attention.el, shots.el),
    numbers.el,
    found.el,
    more,
  );

  const paused = (o: Overview): boolean => {
    if (pausedWanted && (pausedWanted.paused === o.project.paused || ctx.now() - pausedWanted.at > CONFIRM_MS)) {
      pausedWanted = null;
    }
    return pausedWanted?.paused ?? o.project.paused;
  };

  const done = (o: Overview): boolean => !o.demo && o.project.done_at !== undefined;
  /** Made, and not started yet: there is no run to pause. */
  const idle = (): boolean => ctx.project !== null && state?.projects?.find((p) => p.id === ctx.project)?.status === 'created';

  /** What says how long ago something was, and the run's clock. */
  const tick = (): void => {
    const o = state?.overview;
    if (!o || !state) return;
    const at = o.demo ? DEMO_NOW : ctx.now();
    outcomes.update(o.outcomes, at);
    shots.update(o.shots, at);
    const running = !o.demo && !done(o) && !paused(o);
    setText(timerValue, fmtElapsed(o.elapsed_ms + (running ? Math.max(0, ctx.now() - state.receivedAt) : 0)));
  };

  function render(): void {
    if (!state) return;
    const loading = state.overview === null;
    const o = state.overview ?? SKELETON;
    const at = new Date(ctx.now());
    setAttr(el, 'aria-busy', loading ? 'true' : null);
    errorBanner.update(state.error);
    setHidden(sample, !(ctx.demo || o.demo));
    const isPaused = paused(o);
    const isDone = done(o);
    const isIdle = idle();
    const line = nowLine(o, isPaused, isIdle);
    setAttr(now, 'class', `ov-now is-${line.tone}`);
    setText(nowHead, line.head);
    setText(nowText, line.text);
    const who = loading ? '' : seatsText(o.seats);
    setText(seats, who);
    setHidden(seats, who === '');
    seats.classList.toggle('is-fault', o.seats?.fault === true);
    const need = loading ? '' : needsText(o);
    setText(needs, need);
    setHidden(needs, need === '');
    setText(slowed, o.limit?.title.replace(/\.$/, '') ?? '');
    setHidden(slowed, !o.limit);

    setText(pause, isIdle ? 'Start project' : isPaused ? 'Resume run' : 'Pause run');
    pause.classList.toggle('btn-ink', isIdle);
    const pauseCap = isIdle ? 'project.start' : isPaused ? 'run.resume' : 'run.pause';
    const pauseDenied = !ctx.can(pauseCap);
    setAttr(pause, 'aria-disabled', loading || pauseBusy || isDone || pauseDenied ? 'true' : null);
    if (pauseDenied) {
      setAttr(pause, 'title', ctx.deny(pauseCap));
      setAttr(pause, 'aria-describedby', 'ro-note');
    } else if (!loading && !pauseBusy && !isDone) {
      setAttr(pause, 'title', null);
      setAttr(pause, 'aria-describedby', null);
    }

    const sel = pickCluster(o, picked);
    const review = o.reviews[0];
    mesh.update({
      clusters: loading ? [] : o.clusters,
      mesh: loading ? undefined : o.mesh,
      review: review ? `${String(review.at)} ${review.text}` : null,
      selected: sel,
      loading,
    });
    const cluster = o.clusters.find((c) => c.id === sel);
    setHidden(card.el, !cluster);
    if (cluster) card.update(cluster);

    progress.update(o.outcomes);
    attention.update(o.attention, at, o.desk, asks(o));
    limit.update(o.limit);
    phases.update(o.phases);
    stats.update(o);
    chart.update(o.chart, loading);
    reviews.update(o.reviews, at);
    if (!loading) {
      numbersLive.update(o.results?.progress);
      foundLive.update(o.results?.findings);
    }
    tick();
    const pops = state.pops;
    if (pops && popSeq !== null && pops.seq !== popSeq) {
      mesh.pulse(pops.list);
      progress.pulse(pops.list);
      if (more.open) outcomes.pulse(pops.list);
    }
    popSeq = pops?.seq ?? 0;
  }

  pause.addEventListener('click', () => {
    const o = state?.overview;
    if (!o || pauseBusy) return;
    const start = idle() ? ctx.project : null;
    const cap = start !== null ? 'project.start' : paused(o) ? 'run.resume' : 'run.pause';
    if (!ctx.can(cap)) {
      ctx.toast(ctx.deny(cap));
      return;
    }
    if (o.demo) {
      ctx.toast('Sample data: there is no run to pause.');
      return;
    }
    if (done(o)) {
      ctx.toast('The run is done.');
      return;
    }
    const want = !paused(o);
    pauseBusy = true;
    render();
    const asked =
      start !== null
        ? ctx.api.startProject(start).then(() => {
            ctx.toast(`Started ${ctx.projectName ?? start}.`);
            ctx.retry();
          })
        : ctx.api.pause(want).then(() => {
            pausedWanted = { paused: want, at: ctx.now() };
            ctx.toast(want ? 'Run paused.' : 'Run resumed.');
          });
    asked
      .catch((e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        const why = e instanceof Error ? e.message : String(e);
        ctx.toast(`Could not ${start !== null ? 'start the project' : want ? 'pause the run' : 'resume the run'}: ${why}`);
      })
      .finally(() => {
        pauseBusy = false;
        render();
      });
  });

  const timerId = setInterval(tick, TICK_MS);

  return {
    el,
    heading,
    update(next) {
      state = next;
      render();
    },
    destroy() {
      clearInterval(timerId);
      phases.destroy();
      chart.destroy();
      mesh.destroy();
    },
  };
}
