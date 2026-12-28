// The selected worker: its kind and state, what it reported about itself, its slots, its
// connection, and the owner's actions (drain or end the drain, revoke). Built once; an update
// rewrites only what changed. While the fleet loads, the same layout shows grey blocks.

import { h, setAttr, setHidden, setText } from '../dom.ts';
import {
  KIND_LABEL,
  STATE_LABEL,
  connectionText,
  doctorText,
  shortFingerprint,
  slotsText,
  versionText,
} from '../fleet-model.ts';
import type { FleetWorker } from '../fleet-model.ts';

export type WorkerDetailState =
  | { readonly kind: 'loading' }
  | {
      readonly kind: 'ok';
      readonly worker: FleetWorker;
      readonly now: number;
      /** "Dec 9 11:22" */
      readonly when: (at: number) => string;
      /** The label of the token it enrolled with, when the token is still listed. */
      readonly token: string | null;
      /** Why it cannot be updated now; `null` when a newer release is ready for it. */
      readonly noUpdate: string | null;
    }
  | { readonly kind: 'empty'; readonly text: string };

export type WorkerButton = 'update' | 'drain' | 'check' | 'revoke';

/** The keys of the worker's report, in the order doctorText writes them. */
const DOCTOR_KEYS = ['hostname', 'system', 'isolation', 'cpus', 'memory', 'disk', 'sandbox', 'tools', 'labels', 'slots'] as const;

export interface WorkerDetailView {
  readonly el: HTMLElement;
  update(s: WorkerDetailState, busy: ReadonlySet<string>): void;
}

export interface WorkerGate {
  readonly allowed: () => boolean;
  readonly reason: () => string;
  readonly describedBy?: string;
}

export function createWorkerDetail(onAction: (b: WorkerButton) => void, gate?: WorkerGate): WorkerDetailView {
  const skel = (text: string, cls = ''): HTMLSpanElement => h('span', { class: `skel ${cls}`.trim() }, text);
  const id = skel('w-00');
  const heading = h('h2', { class: 'mono' }, id);
  const kind = skel('Virtual machine', 'wd-kind');
  const badge = h('span', { class: 'badge' }, skel('Online'));
  const badgeText = badge.firstElementChild ?? badge;
  const meta = h('p', { class: 'ad-meta' }, skel('name · hostname · address of the worker'));
  const metaText = meta.firstElementChild ?? meta;
  const flag = h('p', { class: 'flag', role: 'status' });
  const doctor = h('pre', { class: 'callbox mono wd-doctor', tabindex: 0, 'aria-label': 'What the worker reported' });
  // One block per line, so a long value wraps under its value and not under the key.
  const doctorLines = DOCTOR_KEYS.map((k) => h('span', null, `${k.padEnd(12)}…`));
  doctor.append(...doctorLines);
  const slots = skel('Machine slots: 0 of 0 in use');
  const version = h('dd', null, skel('0.0.0 · built Dec 0 00:00 · 0000000'));
  const connected = h('dd', null, skel('for 0h 0m · heartbeat just now'));
  const address = h('dd', { class: 'mono' }, skel('10.0.0.0:00000'));
  const enrolled = h('dd', null, skel('Dec 0 00:00 with token label'));
  const cert = h('dd', { class: 'mono' }, skel('sha256:0000000…00000000'));
  const button = (b: WorkerButton, label: string, cls = 'btn'): HTMLButtonElement => {
    const el = h('button', { class: cls, type: 'button' }, label);
    el.addEventListener('click', () => {
      onAction(b);
    });
    return el;
  };
  const update = button('update', 'Update');
  const drain = button('drain', 'Drain');
  const check = button('check', 'Check workspace');
  const revoke = button('revoke', 'Revoke', 'btn btn-bad');
  const buttons: Readonly<Record<WorkerButton, HTMLButtonElement>> = { update, drain, check, revoke };

  const body = h(
    'div',
    { class: 'ad-body' },
    h('div', { class: 'ad-head' }, h('div', { class: 'ad-title wd-title' }, heading, kind, badge), meta, flag),
    doctor,
    h(
      'div',
      { class: 'wd-slots' },
      h('strong', null, slots),
      h(
        'span',
        { class: 'ad-note' },
        'A slot runs one tool call. The worker sets how many it runs at once; with sandboxes, each agent also gets its own CPU and memory caps.',
      ),
    ),
    h(
      'dl',
      { class: 'kv' },
      h('dt', null, 'Version'),
      version,
      h('dt', null, 'Connected'),
      connected,
      h('dt', null, 'Address'),
      address,
      h('dt', null, 'Enrolled'),
      enrolled,
      h('dt', null, 'Certificate'),
      cert,
    ),
    h('div', { class: 'ad-actions' }, update, drain, check, revoke),
    h(
      'p',
      { class: 'ad-note' },
      'Drain: the worker takes no new calls, even after it reconnects, and its agents go on elsewhere. Revoke: its connection is dropped and its certificate refused from then on. Check workspace: the worker looks at its folder and at the checkouts of its agents, and says what is wrong.',
    ),
  );
  const message = h('p', { class: 'empty' });
  const el = h('section', { class: 'panel wdetail', 'aria-label': 'Worker detail' }, body, message);

  const fill = (w: FleetWorker, now: number, when: (at: number) => string, token: string | null): void => {
    setText(id, w.id);
    setText(kind, KIND_LABEL[w.caps.isolation]);
    setText(badgeText, STATE_LABEL[w.state]);
    setAttr(badge, 'class', `badge wb-${w.state}`);
    setText(metaText, [w.name, w.caps.hostname, `${w.caps.os} ${w.caps.arch}`].filter((t) => t !== '').join(' · '));
    const why =
      w.state === 'revoked'
        ? 'Revoked: its certificate is refused, so it cannot connect again. Enroll the machine anew with a new token.'
        : w.caps.sandbox && !w.caps.sandbox.ready
          ? `No agent sandboxes: ${w.caps.sandbox.problem ?? 'Docker or the sandbox image is missing'}. Agents placed here share the worker’s own sandbox.`
          : '';
    setText(flag, why);
    setHidden(flag, why === '');
    const lines = doctorText(w).split('\n');
    doctorLines.forEach((el, i) => {
      setText(el, lines[i] ?? '');
    });
    setAttr(doctor, 'aria-label', `What ${w.id} reported`);
    setText(slots, `Machine slots: ${slotsText(w)}`);
    setText(version, versionText(w.caps, when));
    setText(connected, connectionText(w, now));
    setText(address, w.live?.address ?? w.row.address ?? '—');
    setText(enrolled, `${when(w.row.enrolled_at)}${token === null ? '' : ` with token ${token}`}`);
    setText(cert, shortFingerprint(w.row.cert_fingerprint));
    setAttr(cert, 'title', w.row.cert_fingerprint);
    setText(drain, w.row.draining ? 'End drain' : 'Drain');
  };

  return {
    el,
    update(s, busy) {
      const shown = s.kind !== 'empty';
      setHidden(body, !shown);
      setHidden(message, shown);
      el.classList.toggle('busy', s.kind === 'loading');
      setAttr(el, 'aria-busy', s.kind === 'loading' ? 'true' : null);
      if (s.kind === 'empty') {
        setText(message, s.text);
        return;
      }
      if (s.kind === 'ok') fill(s.worker, s.now, s.when, s.token);
      const revoked = s.kind === 'ok' && s.worker.state === 'revoked';
      const gateReason = gate !== undefined && !gate.allowed() ? gate.reason() : null;
      const describedBy = gate?.describedBy ?? 'ro-note';
      for (const [b, btn] of Object.entries(buttons) as [WorkerButton, HTMLButtonElement][]) {
        const writeOff = gateReason !== null;
        const noUpdate = b === 'update' && s.kind === 'ok' ? s.noUpdate : null;
        const off = s.kind === 'loading' || busy.has(b) || revoked || writeOff || noUpdate !== null;
        setAttr(btn, 'aria-disabled', off ? 'true' : null);
        if (writeOff) {
          setAttr(btn, 'title', gateReason);
          setAttr(btn, 'aria-describedby', describedBy);
        } else {
          setAttr(btn, 'aria-describedby', null);
          if (s.kind !== 'loading') setAttr(btn, 'title', noUpdate);
        }
      }
    },
  };
}
