// The selected agent: its state and why it is paused, the actions, the last turn's status block,
// the five layers of its base context, its last tool call, its network and its bad turns today.
// Built once; a live update rewrites only what changed. While the detail loads, the same layout
// shows grey blocks.

import {
  STATE_LABEL,
  agentMeta,
  badTurnsText,
  confidenceText,
  layerBars,
  lastCallLines,
} from '../agent-model.ts';
import type { LayerBar } from '../agent-model.ts';
import { KeyedList, h, setAttr, setHidden, setText, setWidthPct } from '../dom.ts';
import { href } from '../routes.ts';
import type { AgentDetail } from '../types.ts';

export type AgentDetailState =
  | { readonly kind: 'loading'; readonly agent: AgentDetail }
  | { readonly kind: 'ok'; readonly agent: AgentDetail; readonly clock: (at: number) => string }
  | { readonly kind: 'empty'; readonly text: string }
  | { readonly kind: 'error'; readonly text: string };

export type AgentButton = 'toggle' | 'restart' | 'message' | 'stop';
export type AgentCap = 'agent.pause' | 'agent.resume' | 'agent.restart' | 'agent.stop' | 'agent.message';

/** Permission gate: agent controls stay focusable with a reason when the role cannot use them. */
export interface AgentGate {
  readonly can: (cap: AgentCap) => boolean;
  readonly reason: (cap: AgentCap) => string;
  readonly describedBy?: string;
}

export interface AgentDetailView {
  readonly el: HTMLElement;
  update(s: AgentDetailState, busy: ReadonlySet<AgentButton>): void;
}

const LAYER_COLORS = ['l-1', 'l-2', 'l-3', 'l-4', 'l-5'];

function section(title: string, note: string | null, ...body: Node[]): HTMLElement {
  return h(
    'div',
    { class: 'ad-sec' },
    h('h3', null, title, note === null ? null : h('span', { class: 'h3n' }, ` · ${note}`)),
    ...body,
  );
}

export function createAgentDetail(
  demo: boolean,
  onAction: (b: AgentButton) => void,
  onRetry: () => void,
  gate?: AgentGate,
): AgentDetailView {
  const id = h('h2', { class: 'mono' }, h('span', { class: 'skel' }, 'builder-00'));
  const idText = id.firstElementChild ?? id;
  const badge = h('span', { class: 'badge' }, h('span', { class: 'skel' }, 'state'));
  const badgeText = badge.firstElementChild ?? badge;
  const meta = h('p', { class: 'ad-meta' }, h('span', { class: 'skel' }, 'Role · Cluster · worker w-00 · task T-000'));
  const metaText = meta.firstElementChild ?? meta;
  const flag = h('p', { class: 'flag', role: 'status' });

  const button = (b: AgentButton, label: string, cls = 'btn'): HTMLButtonElement => {
    const el = h('button', { class: cls, type: 'button' }, label);
    el.addEventListener('click', () => {
      onAction(b);
    });
    return el;
  };
  const toggle = button('toggle', 'Pause', 'btn btn-ink');
  const restart = button('restart', 'Restart from checkpoint');
  const message = button('message', 'Message');
  const stop = button('stop', 'Stop', 'btn btn-bad');
  const buttons: Readonly<Record<AgentButton, HTMLButtonElement>> = { toggle, restart, message, stop };

  const dd = (): HTMLElement => h('dd', { class: 'skel' });
  const goal = dd();
  const done = dd();
  const next = dd();
  const blockers = dd();
  const confidence = dd();
  const testsDt = h('dt', null, 'Tests');
  const tests = h('dd');
  const status = h(
    'dl',
    { class: 'status' },
    h('dt', null, 'Goal'),
    goal,
    h('dt', null, 'Done'),
    done,
    h('dt', null, 'Next'),
    next,
    h('dt', null, 'Blockers'),
    blockers,
    h('dt', null, 'Confidence'),
    confidence,
    testsDt,
    tests,
  );
  const noStatus = h('p', { class: 'empty' }, 'No status block yet: it comes with the agent’s first finished turn.');

  const layerParts = new WeakMap<HTMLElement, { name: HTMLElement; note: HTMLElement; size: HTMLElement; fill: HTMLElement }>();
  const layersEl = h('div', { class: 'layers' });
  const layers = new KeyedList<LayerBar, HTMLElement>(layersEl, {
    key: (_l, i) => String(i),
    create: (_l, key) => {
      const name = h('strong', { class: 'skel' });
      const note = h('span', { class: 'h3n skel' });
      const size = h('span', { class: 'mono lsize skel' });
      const fill = h('span', { class: `lfill ${LAYER_COLORS[Number(key)] ?? 'l-5'}` });
      const row = h('div', { class: 'layer' }, h('span', null, name, ' ', note), size, h('span', { class: 'ltrack', 'aria-hidden': 'true' }, fill));
      layerParts.set(row, { name, note, size, fill });
      return row;
    },
    update: (row, l) => {
      const e = layerParts.get(row);
      if (!e) return;
      setText(e.name, l.name);
      setText(e.note, l.note);
      setText(e.size, l.size);
      setWidthPct(e.fill, l.pct);
    },
  });

  const callBody = document.createTextNode('');
  const callTail = h('span', { class: 'call-tail' });
  const call = h('pre', { class: 'callbox mono', tabindex: 0, 'aria-label': 'Last tool call' }, callBody, '\n', callTail);
  const noCall = h('p', { class: 'empty' }, 'No tool call yet.');
  const profile = h('a', { class: 'mono skel', href: href('/network', demo) });
  const networkSep = h('span', null, ' · ');
  const networkDetail = h('span', { class: 'skel' });
  const bad = h('p', { class: 'ad-text skel' });

  const body = h(
    'div',
    { class: 'ad-body' },
    h('div', { class: 'ad-head' }, h('div', { class: 'ad-title' }, id, badge), meta, flag),
    h('div', { class: 'ad-actions' }, toggle, restart, message, stop),
    section('Status block', 'last turn’s structured report', status, noStatus),
    section('Base context', 'most shared first, so the prompt cache hits', layersEl),
    section(
      'Last tool call',
      null,
      call,
      noCall,
      h(
        'p',
        { class: 'ad-note' },
        'Runs on the agent’s worker, in the agent’s own sandbox where sandboxes are on. The worker keeps the result until the controller acknowledges it, so a restart never runs a command twice.',
      ),
    ),
    section('Network', null, h('p', { class: 'ad-text' }, 'Profile ', profile, networkSep, networkDetail)),
    section('Bad turns', null, bad),
  );
  const messageText = h('p', { class: 'empty' });
  const retry = h('button', { class: 'btn', type: 'button' }, 'Retry');
  retry.addEventListener('click', onRetry);
  const messageEl = h('div', { class: 'ad-msg' }, messageText, retry);
  const el = h('section', { class: 'panel adetail', 'aria-label': 'Agent detail' }, body, messageEl);

  const fill = (a: AgentDetail, clock: (at: number) => string): void => {
    setText(idText, a.id);
    setText(badgeText, STATE_LABEL[a.state]);
    setAttr(badge, 'class', `badge b-${a.state}`);
    setText(metaText, agentMeta(a));
    setText(flag, a.paused_reason);
    setHidden(flag, a.paused_reason === '');
    const paused = a.state === 'paused' || a.state === 'stopped';
    setText(toggle, paused ? 'Resume' : 'Pause');

    const s = a.status;
    setHidden(status, s === null);
    setHidden(noStatus, s !== null);
    if (s) {
      setText(goal, s.summary);
      setText(done, s.done);
      setText(next, s.next);
      setText(blockers, s.blockers);
      setText(confidence, confidenceText(s.confidence));
      setText(tests, s.tests);
      setHidden(testsDt, s.tests === '');
      setHidden(tests, s.tests === '');
    }
    layers.update(layerBars(a));

    const c = a.last_call;
    setHidden(call, c === null);
    setHidden(noCall, c !== null);
    if (c) {
      const lines = lastCallLines(c, clock(c.at));
      setText(callBody, lines.body);
      setText(callTail, lines.tail);
      callTail.classList.toggle('err', c.is_error);
    }
    setText(profile, a.network);
    setText(networkDetail, a.network_detail);
    setHidden(networkSep, a.network_detail === '');
    setHidden(networkDetail, a.network_detail === '');
    setText(bad, badTurnsText(a.bad_turns));
  };

  return {
    el,
    update(s, busy) {
      const shown = s.kind === 'ok' || s.kind === 'loading';
      setHidden(body, !shown);
      setHidden(messageEl, shown);
      el.classList.toggle('busy', s.kind === 'loading');
      setAttr(el, 'aria-busy', s.kind === 'loading' ? 'true' : null);
      if (s.kind === 'empty' || s.kind === 'error') {
        setText(messageText, s.text);
        setHidden(retry, s.kind === 'empty');
        return;
      }
      fill(s.agent, s.kind === 'ok' ? s.clock : () => '00:00');
      const paused = s.agent.state === 'paused' || s.agent.state === 'stopped';
      const caps: Readonly<Record<AgentButton, AgentCap>> = {
        toggle: paused ? 'agent.resume' : 'agent.pause',
        restart: 'agent.restart',
        message: 'agent.message',
        stop: 'agent.stop',
      };
      for (const [b, el] of Object.entries(buttons) as [AgentButton, HTMLButtonElement][]) {
        const cap = caps[b];
        const deniedReason = gate !== undefined && !gate.can(cap) ? gate.reason(cap) : null;
        const off = s.kind === 'loading' || busy.has(b) || (b === 'stop' && s.agent.state === 'stopped') || deniedReason !== null;
        setAttr(el, 'aria-disabled', off ? 'true' : null);
        if (deniedReason !== null) {
          setAttr(el, 'title', deniedReason);
          setAttr(el, 'aria-describedby', gate?.describedBy ?? 'ro-note');
        } else {
          setAttr(el, 'aria-describedby', null);
          if (s.kind !== 'loading') setAttr(el, 'title', null);
        }
      }
    },
  };
}

