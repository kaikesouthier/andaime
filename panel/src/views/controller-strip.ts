// The strip above the workers: the controller itself, then what the connected workers add up to
// (workers online, tool calls running of their slots, memory in use), each with a bar. Each item
// is a grey block until its data comes: the controller's from the overview, the rest from the fleet.

import { h, setAttr, setText, setWidthPct } from '../dom.ts';
import type { FleetTotals } from '../fleet-model.ts';
import { fmtCount, fmtGb, pct } from '../format.ts';
import type { ControllerInfo } from '../types.ts';

export interface ControllerStrip {
  readonly el: HTMLElement;
  /** `controller: null` until the overview loads; `totals: null` while the fleet loads. */
  update(controller: ControllerInfo | null, totals: FleetTotals | null): void;
}

interface Meter {
  readonly el: HTMLElement;
  set(value: string, share: number, warn: boolean): void;
}

function meter(label: string, placeholder: string): Meter {
  const value = h('strong', { class: 'skel' }, placeholder);
  const fill = h('span', { class: 'fill' });
  const el = h('div', { class: 'cs-item busy' }, h('span', { class: 'cs-k' }, label), value, h('span', { class: 'bar', 'aria-hidden': 'true' }, fill));
  return {
    el,
    set(text, share, warn) {
      el.classList.remove('busy');
      setText(value, text);
      fill.classList.toggle('is-warn', warn);
      setWidthPct(fill, Math.round(Math.max(0, Math.min(100, share))));
    },
  };
}

export function createControllerStrip(): ControllerStrip {
  const ctlName = h('strong', { class: 'skel' }, 'andaime 0.0.0');
  const ctlNote = h('span', { class: 'cs-note skel' }, '0 cores · 0 GB · healthy');
  const ctl = h('div', { class: 'cs-item busy' }, h('span', { class: 'cs-k' }, 'Controller'), ctlName, ctlNote);
  const db = h('strong', { class: 'skel' }, 'SQLite');
  const dbItem = h('div', { class: 'cs-item busy' }, h('span', { class: 'cs-k' }, 'Database'), db, h('span', { class: 'cs-note' }, 'tasks, results and keys'));
  const online = meter('Workers online', '0 of 0');
  const calls = meter('Tool calls running', '0 of 0 slots');
  const memory = meter('Worker memory in use', '0 / 0 GB');
  const el = h('section', { class: 'panel cstrip', 'aria-label': 'Controller and fleet' }, ctl, online.el, calls.el, memory.el, dbItem);
  return {
    el,
    update(c, t) {
      setAttr(el, 'aria-busy', c === null || t === null ? 'true' : null);
      if (c) {
        ctl.classList.remove('busy');
        dbItem.classList.remove('busy');
        setText(ctlName, `andaime ${c.version}`);
        const mem = c.mem_gb === null ? '' : ` · ${fmtCount(c.mem_gb)} GB`;
        setText(ctlNote, `${fmtCount(c.cores)} cores${mem} · ${c.healthy ? 'healthy' : 'not healthy'}`);
        setText(db, c.db);
      }
      if (!t) return;
      online.set(`${fmtCount(t.online)} of ${fmtCount(t.enrolled)}`, t.enrolled === 0 ? 0 : pct(t.online, t.enrolled), t.online < t.enrolled);
      calls.set(`${fmtCount(t.running)} of ${fmtCount(t.slots)} slots`, t.slots === 0 ? 0 : pct(t.running, t.slots), false);
      const mem = t.memMb === 0 ? 0 : pct(t.memUsedMb, t.memMb);
      memory.set(`${fmtGb(t.memUsedMb)} / ${fmtGb(t.memMb)} GB`, mem, mem >= 90);
    },
  };
}
