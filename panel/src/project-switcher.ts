// The sidebar project card and its in-flow switcher panel: a disclosure under the card listing
// Recent / All / Archived projects with their status, run and role, plus the permitted create and
// import actions. Rows are real links to `/p/<project>/<page>`, so copy-link and new-tab work.

import { h, setAttr, setHidden, setText } from './dom.ts';
import { ARCHIVE_ICON, CHECK_ICON, CHEVRON_ICON, PLUS_ICON, SEARCH_ICON, UPLOAD_ICON, icon } from './icons.ts';
import { fmtCount, plural } from './format.ts';
import { looksText } from './now-model.ts';
import { effectiveRoleLabel, sideRoleBadge } from './permissions-model.ts';
import { readRecent } from './project-memory.ts';
import type { AppState } from './store.ts';
import type { ProjectStatus, ProjectSummary } from './types.ts';

export interface ProjectSwitcherOptions {
  readonly doc: Document;
  readonly demo: boolean;
  /** The href for a project row: the current page when project-scoped, else the project overview. */
  readonly hrefFor: (id: string) => string;
  readonly storage: Storage | null;
  readonly canCreate: () => boolean;
  readonly canArchive: () => boolean;
  readonly canUnarchive: () => boolean;
  readonly onCreate: () => void;
  readonly onImport: () => void;
  readonly onArchive: () => void;
  readonly onUnarchive: () => void;
  readonly onRetry: () => void;
  /** Called when the panel opens: what it says of the other projects is asked for anew. */
  readonly onOpen: () => void;
  /** Called when the panel closes (a row was chosen, Esc, or the trigger toggled). */
  readonly onClose?: () => void;
}

export interface ProjectSwitcher {
  /** The `.proj` trigger button. */
  readonly trigger: HTMLButtonElement;
  /** The in-flow panel (`#project-switcher`). */
  readonly panel: HTMLElement;
  update(state: AppState): void;
  open(): void;
  close(restoreFocus?: boolean): void;
  isOpen(): boolean;
  /** Moves focus to the current project row (phone top-bar behaviour). */
  focusCurrent(): void;
  dispose(): void;
}

const STATUS_TEXT: Readonly<Record<ProjectStatus, string>> = {
  running: 'Running',
  starting: 'Starting',
  paused: 'Paused',
  stopping: 'Stopping',
  created: 'Not started',
  done: 'Done',
  archived: 'Archived',
  error: 'Could not start',
};

export function statusLabel(status: ProjectStatus): string {
  return STATUS_TEXT[status];
}

function statusLine(p: ProjectSummary): string {
  if (p.status === 'error') return p.error ?? 'no reason was given';
  if (p.status === 'created') return 'no run yet';
  const run = p.run > 0 ? `run ${String(p.run)}` : 'no run yet';
  if (p.status === 'done') return `${run} · finished`;
  if (p.status === 'archived') return `${run} · archived`;
  if (p.status === 'starting') return 'starting the run';
  if (p.status === 'stopping') return 'stopping the run';
  return p.phase === '' ? run : `${run} · ${p.phase}`;
}

/** What is being done in a project and how far it got; empty for one that has nothing to tell. */
export function workLine(p: ProjectSummary): string {
  if (p.archived || p.status === 'archived') return '';
  const parts: string[] = [];
  if (p.status === 'running' && p.agents_working !== undefined) parts.push(`${plural(p.agents_working, 'agent')} at work`);
  const total = p.outcomes_total ?? 0;
  const looks = looksText({ looks: p.outcomes_looks ?? 0 });
  if (total > 0) parts.push(`${fmtCount(p.outcomes_proven ?? 0)} of ${plural(total, 'goal')} reached${looks === '' ? '' : `, ${looks}`}`);
  return parts.join(' · ');
}

function needLine(p: ProjectSummary): string {
  const n = p.archived || p.status === 'archived' ? 0 : (p.waits_for_owner ?? 0);
  return n === 0 ? '' : `${plural(n, 'thing')} ${n === 1 ? 'waits' : 'wait'} for you`;
}

function rowLabel(p: ProjectSummary, role: string | null, current: boolean): string {
  const parts = [p.name, STATUS_TEXT[p.status]];
  if (p.status !== 'created' && p.status !== 'error') parts.push(`run ${String(p.run)}`);
  if (p.status !== 'error' && p.phase !== '') parts.push(p.phase);
  parts.push(...[workLine(p), needLine(p)].filter((text) => text !== ''));
  if (role !== null) parts.push(role);
  if (current) parts.push('current project');
  return parts.join(', ');
}

export function createProjectSwitcher(opts: ProjectSwitcherOptions): ProjectSwitcher {
  const { doc, demo } = opts;

  // Trigger: keeps the mockup's look (`.proj`), with the chevron rotating on open.
  const chip = h('span', { class: 'proj-v sk' }, 'project · loading the run · run 0');
  const meta = h('span', { class: 'proj-meta' });
  const chev = h('span', { class: 'proj-chev', 'aria-hidden': 'true' }, icon(CHEVRON_ICON, 14));
  const trigger = h(
    'button',
    { class: 'proj', type: 'button', 'aria-expanded': 'false', 'aria-controls': 'project-switcher' },
    h('span', { class: 'proj-row' }, h('span', { class: 'proj-k' }, 'Project'), chev),
    chip,
    meta,
  );

  const panel = h('div', { class: 'ps', id: 'project-switcher', role: 'region', 'aria-label': 'Projects' });
  setHidden(panel, true);

  // Search is built once and hidden unless there are more than five visible projects.
  const searchInput = h('input', { class: 'inp ps-search-inp', type: 'search', 'aria-label': 'Filter projects', placeholder: 'Filter projects', autocomplete: 'off' });
  const clearBtn = h('button', { class: 'btn ps-clear', type: 'button' }, 'Clear filter');
  const searchWrap = h('div', { class: 'ps-search' }, icon(SEARCH_ICON, 14), searchInput, clearBtn);
  setHidden(searchWrap, true);
  const live = h('p', { class: 'sr-only', role: 'status', 'aria-live': 'polite' });
  const body = h('div', { class: 'ps-body' });
  const newBtn = h('button', { class: 'sbtn sbtn-ink', type: 'button' }, icon(PLUS_ICON, 14), 'New project');
  const importBtn = h('button', { class: 'sbtn', type: 'button' }, icon(UPLOAD_ICON, 14), 'Import project');
  const archiveBtn = h('button', { class: 'sbtn', type: 'button' }, icon(ARCHIVE_ICON, 14), 'Archive project');
  const unarchiveBtn = h('button', { class: 'sbtn', type: 'button' }, icon(ARCHIVE_ICON, 14), 'Unarchive project');
  const footer = h('div', { class: 'ps-foot' }, newBtn, importBtn, archiveBtn, unarchiveBtn);
  panel.append(h('div', { class: 'ps-top' }, searchWrap, live), body, footer);

  let state: AppState | null = null;
  let open = false;
  let query = '';

  const projects = (): readonly ProjectSummary[] => state?.projects ?? [];
  const currentId = (): string | null => state?.selectedProject ?? null;
  const visible = (): ProjectSummary[] => {
    const q = query.trim().toLowerCase();
    const all = projects().filter(
      (p) => q === '' || p.name.toLowerCase().includes(q) || p.id.toLowerCase().includes(q) || STATUS_TEXT[p.status].toLowerCase().includes(q),
    );
    return all;
  };

  const renderBody = (): void => {
    const s = state;
    if (s === null) return;
    // News of the projects draws the rows anew: the one that had the focus keeps it, the list stays
    // where it was scrolled to, and an open archive stays open.
    const at = doc.activeElement;
    const held = at !== null && body.contains(at) ? at.getAttribute('href') : null;
    const top = body.scrollTop;
    const unfolded = body.querySelector('details')?.open === true;
    fillBody(s);
    const fold = body.querySelector('details');
    if (fold !== null) fold.open = unfolded;
    if (held !== null) rows().find((a) => a.getAttribute('href') === held)?.focus({ preventScroll: true });
    body.scrollTop = top;
  };

  const fillBody = (s: AppState): void => {
    body.replaceChildren();
    if (s.projectsError !== null) {
      const retry = h('button', { class: 'sbtn', type: 'button' }, 'Retry');
      retry.addEventListener('click', () => {
        opts.onRetry();
      });
      body.append(h('p', { class: 'ps-note ps-err' }, `Could not load projects: ${s.projectsError}`), h('div', { class: 'ps-foot' }, retry));
      setText(live, 'Could not load projects');
      return;
    }
    if (s.projects === null) {
      body.append(h('div', { class: 'ps-sk', 'aria-hidden': 'true' }, [1, 2, 3].map(() => h('span', { class: 'ps-row sk' }, 'project · loading'))));
      setText(live, 'Loading projects');
      return;
    }
    const all = projects();
    if (all.length === 0) {
      body.append(h('p', { class: 'ps-note' }, 'No projects yet.'));
      setText(live, 'No projects');
      return;
    }
    const cur = currentId();
    const filtered = visible();
    const noMatch = query.trim() !== '' && filtered.length === 0;
    // The current project stays visible even when it does not match the filter.
    const curRow = all.find((p) => p.id === cur) ?? null;
    const list = [...filtered];
    if (curRow !== null && !list.some((p) => p.id === cur) && !curRow.archived) {
      // Kept through the archived fold below when archived.
      list.unshift(curRow);
    }
    const recentIds = readRecent(opts.storage);
    const nonArchived = list.filter((p) => !p.archived && p.status !== 'archived');
    const archived = list.filter((p) => p.archived || p.status === 'archived');
    const recentSet = new Map<string, ProjectSummary>();
    if (curRow !== null && !curRow.archived && curRow.status !== 'archived') recentSet.set(curRow.id, curRow);
    for (const id of recentIds) {
      const p = nonArchived.find((x) => x.id === id);
      if (p !== undefined && !recentSet.has(id)) recentSet.set(id, p);
      if (recentSet.size >= 3) break;
    }
    const recent = [...recentSet.values()];
    const allSorted = [...nonArchived].sort((a, b) => a.name.localeCompare(b.name));
    const collapse = nonArchived.length <= 3 && recent.length >= nonArchived.length;

    const row = (p: ProjectSummary): HTMLElement => {
      const current = p.id === cur;
      const role = effectiveRoleLabel(s.me, p.id);
      const label = rowLabel(p, role, current);
      const [work, need] = [workLine(p), needLine(p)];
      const a = h(
        'a',
        {
          class: `ps-row${current ? ' is-current' : ''}${p.archived || p.status === 'archived' ? ' is-archived' : ''}`,
          href: opts.hrefFor(p.id),
          'aria-label': label,
          'aria-current': current ? 'true' : null,
        },
        h('span', { class: 'ps-ic', 'aria-hidden': 'true' }, current ? icon(CHECK_ICON, 14) : h('span', { class: `dot8 st-${p.status}` })),
        h(
          'span',
          { class: 'ps-txt' },
          h('span', { class: 'ps-l1' }, h('span', { class: 'ps-name' }, p.name), role === null ? null : sideRoleBadge(role)),
          h('span', { class: 'ps-l2' }, `${STATUS_TEXT[p.status]} · ${statusLine(p)}`),
          work === '' ? null : h('span', { class: 'ps-l2' }, work),
          need === '' ? null : h('span', { class: 'ps-l2 ps-need' }, need),
        ),
      );
      a.addEventListener('click', (ev) => {
        if (ev.metaKey || ev.ctrlKey || ev.shiftKey || ev.altKey || ev.button !== 0) return;
        setOpen(false, false);
      });
      return a;
    };

    const section = (title: string | null, items: readonly ProjectSummary[]): HTMLElement | null => {
      if (items.length === 0) return null;
      const ul = h('ul', { class: 'ps-list' }, items.map((p) => h('li', null, row(p))));
      if (title === null) return ul;
      return h('div', { class: 'ps-sec' }, h('p', { class: 'ps-k' }, title), ul);
    };

    if (collapse) {
      const sec = section(null, [...recent, ...allSorted.filter((p) => !recentSet.has(p.id))]);
      if (sec) body.append(sec);
    } else {
      const r = section('Recent', recent);
      if (r) body.append(r);
      const rest = allSorted.filter((p) => !recentSet.has(p.id));
      const allSec = section(recent.length === 0 || rest.length > 0 ? 'All projects' : null, rest);
      if (allSec) body.append(allSec);
    }
    if (archived.length > 0) {
      const details = h(
        'details',
        { class: 'ps-arch' },
        h('summary', null, icon(ARCHIVE_ICON, 13), `Archived (${String(archived.length)})`),
        h('ul', { class: 'ps-list' }, archived.map((p) => h('li', null, row(p)))),
      );
      body.append(details);
    }
    if (noMatch) {
      body.append(h('p', { class: 'ps-note' }, 'No projects match.'));
      setHidden(clearBtn, false);
      setText(live, 'No projects match');
      return;
    }
    if (nonArchived.length === 0 && archived.length === 0) {
      body.append(h('p', { class: 'ps-note' }, 'No projects match.'));
      setHidden(clearBtn, false);
      setText(live, 'No projects match');
      return;
    }
    setHidden(clearBtn, query.trim() === '');
    setText(live, `${String(nonArchived.length + archived.length)} project${nonArchived.length + archived.length === 1 ? '' : 's'}`);
  };

  const setOpen = (next: boolean, restoreFocus = true): void => {
    if (demo) return;
    if (open === next) return;
    open = next;
    setAttr(trigger, 'aria-expanded', open ? 'true' : 'false');
    setHidden(panel, !open);
    trigger.classList.toggle('is-open', open);
    if (open) {
      renderBody();
      focusRow(0, true);
      opts.onOpen();
    } else {
      if (restoreFocus) trigger.focus();
      opts.onClose?.();
    }
  };

  const rows = (): HTMLAnchorElement[] => Array.from(panel.querySelectorAll<HTMLAnchorElement>('.ps-row[href]')).filter((a) => !a.closest('[hidden]'));

  const focusRow = (index: number, preferCurrent = false): void => {
    const list = rows();
    if (list.length === 0) return;
    const curIdx = list.findIndex((a) => a.getAttribute('aria-current') === 'true');
    const target = preferCurrent && curIdx >= 0 ? list[curIdx] : list[Math.max(0, Math.min(list.length - 1, index))];
    target?.focus();
  };

  trigger.addEventListener('click', () => {
    if (trigger.hasAttribute('disabled')) return;
    setOpen(!open);
  });

  panel.addEventListener('keydown', (ev) => {
    if (ev.key === 'Escape') {
      ev.preventDefault();
      ev.stopPropagation();
      setOpen(false);
      return;
    }
    const list = rows();
    if (list.length === 0) return;
    const active = doc.activeElement;
    const idx = active instanceof HTMLAnchorElement ? list.indexOf(active) : -1;
    if (ev.key === 'ArrowDown') {
      ev.preventDefault();
      focusRow(idx < 0 ? 0 : (idx + 1) % list.length);
    } else if (ev.key === 'ArrowUp') {
      ev.preventDefault();
      focusRow(idx <= 0 ? list.length - 1 : idx - 1);
    } else if (ev.key === 'Home') {
      ev.preventDefault();
      focusRow(0);
    } else if (ev.key === 'End') {
      ev.preventDefault();
      focusRow(list.length - 1);
    } else if (ev.key.length === 1 && /[a-zA-Z0-9]/.test(ev.key) && active !== searchInput && !searchWrap.hidden) {
      ev.preventDefault();
      searchInput.focus();
      searchInput.value = ev.key;
      query = ev.key;
      renderBody();
    }
  });

  searchInput.addEventListener('input', () => {
    query = searchInput.value;
    renderBody();
  });
  clearBtn.addEventListener('click', () => {
    query = '';
    searchInput.value = '';
    renderBody();
    searchInput.focus();
  });
  newBtn.addEventListener('click', () => {
    setOpen(false, false);
    opts.onCreate();
  });
  importBtn.addEventListener('click', () => {
    setOpen(false, false);
    opts.onImport();
  });
  archiveBtn.addEventListener('click', () => {
    setOpen(false, false);
    opts.onArchive();
  });
  unarchiveBtn.addEventListener('click', () => {
    setOpen(false, false);
    opts.onUnarchive();
  });

  return {
    trigger,
    panel,
    update(next) {
      state = next;
      const s = next;
      const loaded = s.projects !== null;
      const expandable = !demo && ((loaded && projects().length > 0) || s.projectsError !== null);
      if (demo) {
        setAttr(trigger, 'disabled', '');
        setAttr(trigger, 'title', 'Sample data');
        setAttr(trigger, 'aria-expanded', null);
        setAttr(trigger, 'aria-controls', null);
        const o = s.overview;
        setText(chip, o?.project.chip ?? 'hostforge · run 3');
        chip.classList.toggle('sk', o === null);
        meta.replaceChildren();
        setHidden(meta, true);
        setHidden(panel, true);
        open = false;
        return;
      }
      if (!expandable) {
        if (open) setOpen(false, false);
        setAttr(trigger, 'aria-expanded', null);
        setAttr(trigger, 'aria-controls', null);
        setAttr(trigger, 'aria-disabled', 'true');
        setAttr(trigger, 'title', s.projectsError !== null ? 'Projects unavailable' : s.projects === null ? 'Loading projects…' : 'No projects yet');
      } else {
        setAttr(trigger, 'aria-disabled', null);
        setAttr(trigger, 'title', 'Switch project');
        setAttr(trigger, 'aria-expanded', open ? 'true' : 'false');
        setAttr(trigger, 'aria-controls', 'project-switcher');
      }
      const sel = s.selectedProject;
      const proj = sel === null ? null : (s.projects?.find((p) => p.id === sel) ?? null);
      const legacy = s.me === null && s.projects === null;
      if (legacy && s.overview) {
        setText(chip, s.overview.project.chip);
        chip.classList.remove('sk');
        meta.replaceChildren();
        setHidden(meta, true);
        return;
      }
      if (proj !== null) {
        setText(chip, proj.run > 0 ? `${proj.name} · run ${String(proj.run)}` : proj.name);
        chip.classList.toggle('sk', false);
        setAttr(trigger, 'class', `proj status-${proj.status}${open ? ' is-open' : ''}`);
        const role = effectiveRoleLabel(s.me, proj.id);
        const metaNodes: (HTMLElement | null)[] = [
          h('span', { class: 'proj-status' }, h('span', { class: `dot8 st-${proj.status}`, 'aria-hidden': 'true' }), STATUS_TEXT[proj.status]),
          proj.phase === '' ? null : h('span', { class: 'proj-phase' }, proj.phase),
          role === null ? null : sideRoleBadge(role),
        ];
        meta.replaceChildren(...metaNodes.filter((n): n is HTMLElement => n !== null));
        setHidden(meta, false);
      } else if (s.projectsError !== null) {
        setText(chip, 'Projects unavailable');
        chip.classList.remove('sk');
        meta.replaceChildren();
        setHidden(meta, true);
      } else if (s.projects !== null) {
        setText(chip, 'No projects yet');
        chip.classList.remove('sk');
        meta.replaceChildren();
        setHidden(meta, true);
      } else {
        setText(chip, 'project · loading the run · run 0');
        chip.classList.add('sk');
        meta.replaceChildren();
        setHidden(meta, true);
      }
      // Search appears only with more than five visible projects.
      const count = projects().length;
      setHidden(searchWrap, count <= 5 || !loaded);
      const curId = s.selectedProject;
      const curProject = curId === null ? null : (s.projects?.find((p) => p.id === curId) ?? null);
      const curArchived = curProject?.archived === true || curProject?.status === 'archived';
      const showArchive = curProject !== null && !curArchived && opts.canArchive();
      const showUnarchive = curProject !== null && curArchived && opts.canUnarchive();
      setHidden(archiveBtn, !showArchive);
      setHidden(unarchiveBtn, !showUnarchive);
      setHidden(newBtn, !opts.canCreate());
      setHidden(importBtn, !opts.canCreate());
      setHidden(footer, !(opts.canCreate() || showArchive || showUnarchive));
      if (open) renderBody();
    },
    open() {
      setOpen(true);
    },
    close(restoreFocus = true) {
      setOpen(false, restoreFocus);
    },
    isOpen() {
      return open;
    },
    focusCurrent() {
      focusRow(0, true);
    },
    dispose() {
      // Listeners live on elements that are removed with the shell.
    },
  };
}
