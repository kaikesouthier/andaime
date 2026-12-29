// The made-up run behind the pictures of the panel: "Skerry", tickets and timetables for small
// ferries, built by 64 agents on four workers. Nothing in it is of a real project, and its numbers
// are sample numbers. The shapes are the controller's (panel/src/types.ts); stage.mjs serves them.
import { readFileSync } from 'node:fs';

/** The version that stands in the pictures: the one that is being made. */
const VERSION = /^version = "([^"]+)"/m.exec(readFileSync(new URL('../../../../Cargo.toml', import.meta.url), 'utf8'))[1];
const MIN = 60_000;
/** The agent the pictures look at, in the middle of its task. */
export const LEAD = 'builder-03';
/** The start of the run. */
const RUN_FOR = (9 * 60 + 40) * MIN;

/** The product's pages as its agents last saw them; stage.mjs draws them from skerry.html. */
const seen = (page, name, digits, agent, task, ago, width = 1280, height = 800) => ({ page, name, file: `${digits.repeat(32)}.jpg`, width, height, agent, task, ago });
export const PAGES = [
  seen('/', 'home', '5c', 'builder-19', 'T-131', 2),
  seen('/office/cancel', 'office', 'd2', LEAD, 'T-118', 6),
  seen('/sailings', 'sailings', 'a7', 'builder-13', 'T-127', 11),
  seen('/crew/boarding', 'crew', '3e', 'builder-41', 'T-119', 23),
  seen('/islands', 'islands', '68', 'builder-20', 'T-115', 26),
  seen('/ticket', 'ticket', '91', 'builder-26', 'T-124', 31, 390, 780),
];

// id, name, master, agents, role, tasks
const TEAMS = [
  ['booking', 'Booking', 2, 12, 'builder', ['Refund of a cancelled sailing', 'Seats and a car space together', 'Find a sailing from the home page']],
  ['sailings', 'Timetable', 2, 9, 'builder', ['Sailings that move with the tide', 'The summer timetable in one go', 'A sailing is full at 39 people']],
  ['boarding', 'Boarding app', 2, 9, 'builder', ['A ticket opens with no signal', 'Scan a ticket at the gate', 'The code turns green once']],
  ['payments', 'Payments', 2, 7, 'builder', ['Money back to the card that paid', 'Receipts by e-mail', 'Season passes']],
  ['crew', 'Crew desk', 2, 7, 'builder', ['Who is on board, live', 'Cast off closes the list', 'A note from the captain']],
  ['weather', 'Weather and tides', 2, 5, 'builder', ['Wind warnings for a day', 'Tide heights, hour by hour']],
  ['research', 'Research', 1, 6, 'research', ['Tide tables of the five harbours', 'What ferry offices ask on the phone', 'Rules for refunds in passenger transport']],
  ['audit', 'Audit', 3, 6, 'auditor', ['Read the refund change', 'Look at the crew pages on a phone', 'Sign-in and sessions']],
  ['ops', 'Operations', 4, 3, 'ops', ['Backups that restore', 'The staging harbour']],
];
const MASTERS = ['Plan', 'Research', 'Build', 'Audit', 'Dispatch'];
export const WORKERS = ['w-01', 'w-02', 'w-03', 'w-04'];

const DOING = {
  research: ['reading: tide tables of Port Ellery', 'searching: refund rules for passengers', 'reading: how offices answer the phone'],
  sailings: ['npm test -- sailings', 'editing src/sailings/tide.ts', 'looking at /sailings on a phone'],
  booking: ['npm test -- refunds', 'editing src/booking/cancel.ts', 'looking at / at 1440 px'],
  boarding: ['editing app/ticket/offline.ts', 'npm test -- boarding', 'opening a ticket with the network off'],
  payments: ['editing src/pay/refund.ts', 'npm test -- payments', 'reading the contract of T-118'],
  crew: ['looking at /crew/boarding on a tablet', 'npm test -- crew', 'editing src/crew/list.ts'],
  weather: ['editing src/weather/wind.ts', 'npm test -- tides'],
  audit: ['reading the change of T-118', 'looking at 6 pages of the crew desk', 'trying an old session cookie'],
  ops: ['restoring last night into a fresh database', 'starting the staging harbour'],
};

/** A small generator with a seed, so every picture comes out the same. */
export function random(seed) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = Math.imul(a ^ (a >>> 15), a | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

/** The agents, and how they move on: a while of thinking, then a tool, now and then the queue. */
export function createCrew(seed = 23) {
  const rnd = random(seed);
  const spread = (state) => (state === 'thinking' ? 4 + rnd() * 12 : state === 'tool' ? 3 + rnd() * 14 : 1 + rnd() * 4);
  const agents = [];
  const numbers = {};
  let task = 139;
  for (const [cluster, , , n, role] of TEAMS) {
    for (let i = 0; i < n; i++) {
      numbers[role] = (numbers[role] ?? 0) + 1;
      const r = rnd(), state = r < 0.46 ? 'thinking' : r < 0.88 ? 'tool' : 'queued';
      agents.push({ id: `${role}-${String(numbers[role]).padStart(2, '0')}`, cluster_id: cluster, role, state, worker: WORKERS[agents.length % 4], task: `T-${++task}`, left: spread(state), nth: i, turns: 20 + Math.floor(rnd() * 180) });
    }
  }
  for (const [id, task] of [['builder-13', 'T-127'], ['builder-46', 'T-129'], ['research-02', 'T-133']]) agents.find((a) => a.id === id).task = task;
  Object.assign(agents.find((a) => a.id === LEAD), { state: 'thinking', task: 'T-118', held: true });
  return {
    agents,
    step() {
      for (const a of agents) {
        if (a.held || --a.left > 0) continue;
        a.state = a.state === 'thinking' ? 'tool' : a.state === 'tool' && rnd() < 0.18 ? 'queued' : 'thinking';
        a.left = spread(a.state);
        if (a.state === 'thinking') a.turns++;
      }
    },
  };
}

const ok = (says) => ({ says, ok: true });
const no = (says) => ({ says, ok: false });
const open = (says) => ({ says, ok: null });
const goal = (now, id, says, steps, more = {}) => ({
  id, says, state: 'works', why: '', steps, result: 'green', detail: '', log: '', at: now - 14 * MIN, commit: '7c1e0b4', current: true, stand_ins: [], slice: null, tries: 0, faults: 5, ...more,
});

/** The goals, in a customer's words. `step`: how far "A cancelled sailing pays everyone back" got. */
export function goals(now, refundSteps = 3) {
  const refund = ['The office cancels the 18:15 to North Skerry', 'Everybody with a ticket hears of it at once', 'They choose: another sailing, or their money', 'The money goes back to the card that paid', 'The ticket no longer boards'];
  const done = refundSteps >= refund.length;
  const list = [
    goal(now, 'A1', 'A passenger finds the next sailing from where they stand', [ok('The home page knows the nearest pier'), ok('It shows the next three sailings'), ok('A full sailing says so')]),
    goal(now, 'A2', 'A passenger buys a ticket and boards with it on their phone', [ok('Picking a sailing opens the checkout'), ok('Paying with a test card gives a ticket'), ok('The gate takes the ticket once'), ok('A second try is turned away')]),
    goal(now, 'A3', 'A family books seats and a car space together', [ok('Four people and a car fit one booking'), ok('The deck plan counts the car'), ok('One ticket boards them all')]),
    goal(now, 'A4', 'A cancelled sailing pays everyone back without a phone call', refund.map((says, i) => ({ says, ok: i < refundSteps ? true : i === refundSteps ? false : null })), done ? {} : {
      state: 'to_do', result: 'wrong', at: now - 6 * MIN, tries: 1,
      detail: 'The page said "Your money is on its way", but the test bank saw no refund: it was still waiting after two minutes.',
      log: ['18:02:11 booking   sailing 18:15 cancelled, 26 tickets', '18:02:11 mail      26 e-mails queued', '18:02:40 booking   ticket 7F2K: wants the money', '18:02:40 pay       refund 7F2K: no card on this order', '18:04:41 pay       refund 7F2K: given up'].join('\n'),
      stand_ins: ['the bank'],
      slice: { id: 'T-118', title: 'Money back to the card that paid', state: 'running', agent: LEAD },
    }),
    goal(now, 'A5', 'The captain sees who is on board before casting off', [ok('The list fills as people board'), ok('Who is missing stands on top'), ok('Casting off closes the list')]),
    goal(now, 'A6', 'A ticket opens with no signal at the pier', [ok('It was opened once at home'), ok('With the network off it still shows'), ok('The gate reads it')]),
    goal(now, 'A7', 'A wind warning reaches everyone who booked that day', [ok('The office marks a day as windy'), no('Everyone who booked that day gets an e-mail'), open('The home page says it too')], {
      state: 'to_do', result: 'wrong', at: now - 9 * MIN, detail: 'Two of the five who booked got the e-mail. The three with a season pass did not.',
      slice: { id: 'T-129', title: 'Season passes hear of the wind too', state: 'running', agent: 'builder-46' },
    }),
    goal(now, 'A8', 'An islander\u2019s season pass counts the trips that are left', [open('A pass is bought for ten trips'), open('Each boarding takes one'), open('The last one says so')], {
      state: 'untested', result: null, at: null, commit: '', writing: { id: 'T-133', title: 'Write the test of A8', state: 'running', agent: 'research-02' },
    }),
    goal(now, 'A9', 'The office changes the summer timetable in one go', [open('It uploads the new table'), open('It sees what changes before it saves'), open('Those already booked are told')], { state: 'untested', result: null, at: null, commit: '' }),
  ];
  return { works: list.filter((g) => g.state === 'works').length, total: list.length, resting: false, running: null, list };
}

const option = (key, label, consequence, recommended = false) => ({ key, label, consequence, recommended, does: `Tells the overseer: ${label}.` });

/** The decisions that are the owner's. */
export const decisions = (now) => [
  {
    id: 41, kind: 'decision', matter: 'scope', title: 'A sailing is cancelled. What happens to the tickets?',
    options: [
      option('choose', 'Let people choose', 'They get an e-mail with two buttons: another sailing, or their money.', true),
      option('refund', 'Pay everyone back', 'The money goes back at once. Who still wants to travel books again.'),
      option('move', 'Move them to the next one', 'Nobody has to do anything. The next sailing may be too full for all.'),
    ],
    details: 'Three of five ferry offices we read about let people choose; the other two pay back. The refund works either way.',
    waiting: 'Only the e-mail waits for this. The rest of the refund goes on.', from: 'overseer', at: now - 12 * MIN,
  },
  {
    id: 42, kind: 'decision', matter: 'spend', title: 'Send wind warnings by text message, too?',
    options: [option('mail', 'E-mail is enough', 'Warnings go out by e-mail and stand on the home page.', true), option('sms', 'Text messages, too', 'Each message costs you money. You add an account of a text service.')],
    waiting: 'Nothing waits: the e-mails are being built.', from: 'overseer', at: now - 38 * MIN,
  },
];

const PROJECT = 'skerry';

/** The overview, as the controller pushes it. */
export function overview(now, crew, { refundSteps = 3, cards = decisions(now), recent = [], merged = 86, tests = 604 } = {}) {
  const count = (c, s) => crew.agents.filter((a) => (c === null || a.cluster_id === c) && a.state === s).length;
  const thinking = count(null, 'thinking'), tools = count(null, 'tool'), queued = count(null, 'queued');
  return {
    demo: false,
    project: { name: PROJECT, subtitle: `${PROJECT} · run 1`, chip: `${PROJECT} · run 1`, run: 1, paused: false, started_at: now - RUN_FOR },
    phases: [['discover', 'Discover', 'done'], ['build', 'Build', 'current'], ['harden', 'Harden', 'next'], ['run', 'Run and improve', 'next']].map(([id, label, state]) => ({ id, label, state })),
    elapsed_ms: RUN_FOR,
    slots: { in_use: thinking, total: 40, bulk_in_use: thinking, bulk_total: 36, control_in_use: 0, control_total: 4, providers: 2 },
    agents: { total: crew.agents.length, thinking, tools, queued, paused: 0 },
    tests: { passing: tests, defined: tests + 41, last_hour: 57 },
    gate: { waiting: 3, merged, sent_back: 9 },
    throughput: { turns_per_min: 118, tokens_per_min: 910_000, cache_hit_pct: 84 },
    workers: { online: 4, enrolled: 4, draining: 0, slots_free: 24 },
    limit: null,
    clusters: TEAMS.map(([id, name, master, n, , tasks]) => ({
      id, name, master, master_label: MASTERS[master], n, t: count(id, 'thinking'), w: count(id, 'tool'), q: count(id, 'queued'), p: 0,
      profile: id === 'research' ? 'research' : 'builders', workers: WORKERS.join(', '), playbook: id === 'research' ? 'research v3' : 'build-web v6', tasks,
    })),
    attention: [],
    desk: { decisions: cards, statuses: [], machine: 0, machine_items: [] },
    chart: { defined: tests + 41, hours: 10, points: [0, 0, 31, 88, 164, 239, 322, 401, 486, 552, tests].map((v, i) => [i, v]), bands: [{ label: 'Discover', from: 0, to: 1 }] },
    reviews: [
      { at: now - 10 * MIN, text: 'Two builders more for the refund: three goals lean on it.' },
      { at: now - 25 * MIN, text: 'No change. The boarding app is ahead of its plan.' },
      { at: now - 40 * MIN, text: 'The crew list and the gate disagreed on a late ticket. The gate is right; a note went to both.' },
    ],
    controller: { healthy: true, cores: 4, mem_gb: 8, db: 'SQLite', version: VERSION, signed_in: 'owner' },
    mesh: { agents: crew.agents.map(({ id, cluster_id, state, worker, task }) => ({ id, cluster_id, state, worker, task })), workers: WORKERS },
    recent,
    outcomes: goals(now, refundSteps),
    shots: PAGES.map((p) => ({ page: p.page, at: now - p.ago * MIN, agent: p.agent, task: p.task, pictures: [{ file: p.file, label: `${p.page} at ${p.width} px, light` }] })),
  };
}

export const projects = [
  { id: PROJECT, name: 'Skerry', status: 'running', phase: 'Build', run: 1, archived: false, error: null, role: 'owner', agents_working: 58, outcomes_proven: 5, outcomes_total: 9, outcomes_looks: 0, waits_for_owner: 2 },
];

/**
 * "All work": the panel's own sample of it (panel/demo/all.json), with this project in the place of its third one.
 * Each piece of news keeps its distance from the newest one.
 */
export function allWork(now, { projects, ...rest }) {
  const newest = Math.max(...projects.map((p) => p.head.news.at));
  const moved = projects.map((p) => {
    const head = { ...p.head, news: { ...p.head.news, at: now - 3 * MIN - (newest - p.head.news.at) } };
    if (p.id !== 'hostforge') return { ...p, head };
    return { ...p, id: PROJECT, head: { ...head, name: 'Skerry', goals: { works: 5, looks: 0, total: 9 }, news: { ...head.news, title: 'Money back to the card that paid' }, why: '4 goals are being built, nothing else is left to do' } };
  });
  return { ...rest, projects: moved };
}

/** The list of projects with those of `all` in it. */
export const beside = (all) => all.projects.map(({ id, head }) => ({ ...projects[0], id, name: head.name, status: head.status, agents_working: head.working, outcomes_proven: head.goals.works, outcomes_total: head.goals.total }));

export const me = (now) => ({
  user: { id: 'u-1', username: 'owner', display_name: 'You', email: null, global_role: 'admin', status: 'active', is_system: false, created_at: now - 40 * 24 * 60 * MIN, updated_at: now, last_login_at: now - 3 * 60 * MIN },
  global_role: 'admin', memberships: [{ project: PROJECT, role: 'owner' }], auth_level: 'admin', via: 'session',
});

const NAMES = Object.fromEntries(TEAMS.map(([id, name]) => [id, name]));
const TASKS = Object.fromEntries(TEAMS.map(([id, , , , , tasks]) => [id, tasks]));
const ORDER = ['thinking', 'tool', 'queued'];
const ROLES = { builder: 'Builder', research: 'Researcher', auditor: 'Auditor', ops: 'Ops' };

export function agentsPage(crew) {
  const count = (s) => crew.agents.filter((a) => a.state === s).length;
  const row = (a) => {
    const doing = DOING[a.cluster_id];
    return { id: a.id, role: ROLES[a.role], cluster: NAMES[a.cluster_id], cluster_id: a.cluster_id, state: a.state, doing: a.id === LEAD ? 'Trying the whole goal on its own branch' : a.state === 'tool' ? doing[a.nth % doing.length] : TASKS[a.cluster_id][a.nth % TASKS[a.cluster_id].length], worker: a.worker, network: a.cluster_id === 'research' ? 'research' : 'builders', turns: a.turns, task: a.task };
  };
  return { counts: { all: crew.agents.length, thinking: count('thinking'), tool: count('tool'), queued: count('queued'), paused: 0, idle: 0 }, streams: { in_use: count('thinking'), total: 40 }, workers: 4, agents: [...crew.agents].sort((a, b) => ORDER.indexOf(a.state) - ORDER.indexOf(b.state)).map(row) };
}

export function agentDetail(crew, id) {
  const row = agentsPage(crew).agents.find((a) => a.id === id);
  if (!row) return null;
  return {
    ...row, model: 'coder-large', paused_reason: '',
    status: { summary: 'Money back to the card that paid', done: 'The refund asks the order for its card; 11 tests', next: 'Try the whole goal on my own branch, then hand it in', blockers: 'None', confidence: 'high', tests: '38 of 38 pass' },
    layers: [['Machine charter', 'same for all · cached', 1900], ['Role card: Builder', 'cached', 1200], ['Playbook build-web v6', 'versioned · cached', 3100], ['Task packet T-118', 'contract, done-test, files', 2600], ['Live turns', 'compacted when long', 14200]].map(([name, note, tokens]) => ({ name, note, tokens })),
    context_window: 65536,
    last_call: { tool: 'shell', command: 'npm test -- refunds', output: ' Test Files  4 passed (4)\n      Tests  38 passed (38)', exit_code: 0, is_error: false, running: false, worker: row.worker, at: Date.now() - 20_000 },
    network_detail: 'the package registry and the project\u2019s own services',
    bad_turns: { today: 0, kinds: [], fixed: 0, parked: 0 },
  };
}

const THOUGHT =
  'All 38 pass, and the refund reaches the test bank in the same second. The goal has one more step after this one: the ticket no longer boards. Before I hand this in I should try the whole goal on my own branch, the way a passenger meets it: cancel the 18:15, choose the money, then hold the old ticket to the gate.';

/** What the agent said, thought and ran so far; `typed` letters of the turn in flight. */
export function transcript(now, id, typed = THOUGHT.length) {
  const at = (s) => now - s * 1000;
  let seq = -1;
  const say = (s, text, reasoning, calls = []) => ({ seq: seq++, at: at(s), role: 'assistant', title: '', folded: false, text, reasoning, calls: calls.map(([cid, name, args]) => ({ id: cid, name, arguments: JSON.stringify(args) })), call_id: null, tool: null });
  const got = (s, call, tool, text, pictures) => ({ seq: seq++, at: at(s), role: 'tool', title: '', folded: false, text, reasoning: null, calls: [], call_id: call, tool, ...(pictures ? { pictures } : {}) });
  const told = (s, role, title, text) => ({ seq: seq++, at: s === null ? null : at(s), role, title, folded: true, text, reasoning: null, calls: [], call_id: null, tool: null });
  const [office, ticket] = ['office', 'ticket'].map((n) => PAGES.find((p) => p.name === n));
  const entries = [
    told(null, 'system', 'System prompt', 'You are one of many agents that build one product together. Work only in your own workspace. Every turn ends in at least one tool call.'),
    told(420, 'user', 'Task packet', 'T-118: Money back to the card that paid\n\nGoal A4, step 4: "The money goes back to the card that paid". It fails today: the page says that the money is on its way, but the bank sees no refund.\n\nDone-test: npm test -- refunds\nBranch: task/T-118'),
    say(400, 'The page promises the money before anyone asked the bank. I look at where a refund is made first.', 'The log says "no card on this order". So the refund is asked for, but the order does not know its card.', [['c1', 'grep', { pattern: 'no card on this order', path: 'src' }], ['c2', 'read', { path: 'src/pay/refund.ts' }]]),
    got(399, 'c1', 'grep', 'src/pay/refund.ts:31:    throw new Error(`refund ${ticket}: no card on this order`);'),
    got(399, 'c2', 'read', 'export async function refund(ticket: Ticket) {\n  const order = await orders.of(ticket);\n  if (!order.card) throw new Error(`refund ${ticket.id}: no card on this order`);'),
    say(330, 'Found it. The card is kept with the **payment**, not with the order:\n\n```ts\nconst payment = await payments.of(order);\nawait bank.refund(payment.card, ticket.price, { once: ticket.id });\n```\n\nThe last part keeps a second click from paying twice.', null, [['c3', 'edit', { path: 'src/pay/refund.ts', old: 'order.card', new: 'payment.card' }], ['c4', 'shell', { command: 'npm test -- refunds' }]]),
    got(329, 'c3', 'edit', '3 replacements in src/pay/refund.ts'),
    got(290, 'c4', 'shell', ' Test Files  4 passed (4)\n      Tests  38 passed (38)\nexit code 0'),
    say(270, 'Green. Now with my own eyes, on a phone.', null, [['c5', 'look', { pages: ['/ticket', '/office/cancel'], widths: [390, 1280] }]]),
    got(240, 'c5', 'look', '1. /ticket at 390 px, light: no problem measured.\n2. /office/cancel at 1280 px, light: no problem measured.', [{ file: ticket.file, label: '/ticket at 390 px, light' }, { file: office.file, label: '/office/cancel at 1280 px, light' }]),
  ];
  return {
    agent: id, role: 'Builder', session: 2, kind: 'task', task: 'T-118', state: 'thinking', doing: '', mid_turn: true, ended: '', started_at: at(430), skipped: 0, entries,
    live: { started_at: at(9), reasoning: THOUGHT.slice(0, typed), text: '', calls: [], trimmed: 0 },
  };
}
export const THOUGHT_LENGTH = THOUGHT.length;
