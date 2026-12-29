// What stands in place of a page: no such project, no projects yet, or a project that failed.

import { h } from '../dom.ts';
import { readLastProject } from '../project-memory.ts';
import { statusLabel } from '../project-switcher.ts';
import { pageId } from '../routes.ts';
import type { PageDef } from '../routes.ts';
import type { AppState } from '../store.ts';
import type { ProjectActions } from './project-actions.ts';
import type { Selection } from './selection.ts';
import { canNow, fallbackProject, message } from './shared.ts';
import type { Shared } from './shared.ts';

/** Whether `def` is shown, or one of these; `key` changes with what the special page says. */
export function specialFor(shared: Shared, state: AppState, def: PageDef): { readonly kind: 'normal' | 'notfound' | 'empty' | 'error'; readonly key: string } {
  const project = state.selectedProject;
  if (shared.demo) return { kind: 'normal', key: 'normal' };
  if (project !== null && state.notFoundProject === project) {
    return { kind: 'notfound', key: `notfound:${project}` };
  }
  if ((def.scope === 'project' || pageId(def) === 'all') && project === null && state.projects?.length === 0) {
    return { kind: 'empty', key: `empty:${state.me?.user?.id ?? ''}:${state.me?.global_role ?? ''}` };
  }
  if (def.scope === 'project' && project !== null) {
    const summary = state.projects?.find((p) => p.id === project);
    if (summary?.status === 'error') return { kind: 'error', key: `error:${project}:${String(canNow(shared, 'project.start'))}:${summary.error ?? ''}` };
  }
  return { kind: 'normal', key: 'normal' };
}

export function buildSpecialPage(
  shared: Shared,
  selection: Selection,
  projectActions: ProjectActions,
  loadProjects: () => void,
  state: AppState,
  kind: 'notfound' | 'empty' | 'error',
): { el: HTMLElement; heading: HTMLElement } {
  if (kind === 'notfound') {
    const heading = h('h1', { tabindex: -1 }, 'Project not found');
    const list = state.projects ?? [];
    const next = fallbackProject(list, readLastProject(shared.storage));
    const go = h('button', { class: 'btn btn-ink', type: 'button' }, next === null ? 'Go to Overview' : 'Go to project');
    go.addEventListener('click', () => {
      selection.openNext(next);
    });
    return {
      el: h('div', { class: 'page page-notfound' }, h('section', { class: 'panel proj-special' }, heading, h('p', { class: 'note' }, 'There is no project you can open at this address.'), go)),
      heading,
    };
  }
  if (kind === 'empty') {
    const heading = h('h1', { tabindex: -1 }, 'No projects yet.');
    const admin = state.me?.global_role === 'admin';
    const actions = h('div', { class: 'empty-acts' });
    if (admin) {
      const create = h('button', { class: 'btn btn-ink', type: 'button' }, 'New project');
      create.addEventListener('click', () => {
        projectActions.openProjectDialog('new');
      });
      const imp = h('button', { class: 'btn', type: 'button' }, 'Import project');
      imp.addEventListener('click', () => {
        projectActions.openProjectDialog('import');
      });
      actions.append(create, imp);
    }
    const text = admin ? 'Create a project or import a repository to get started.' : 'Ask an administrator to invite you to a project; the invitation link will take you straight in.';
    return {
      el: h('div', { class: 'page page-empty-projects' }, h('section', { class: 'panel proj-special' }, heading, h('p', { class: 'note' }, text), actions)),
      heading,
    };
  }
  const project = state.selectedProject ?? '';
  const summary = state.projects?.find((p) => p.id === project);
  const name = summary?.name ?? project;
  const heading = h('h1', { tabindex: -1 }, name);
  const starts = canNow(shared, 'project.start');
  const again = h('button', { class: 'btn', type: 'button' }, starts ? 'Start it again' : 'Look again');
  again.addEventListener('click', () => {
    again.disabled = true;
    void (starts ? shared.api.startProject(project) : Promise.resolve())
      .catch((e: unknown) => {
        shared.toast(`Could not start the project: ${message(e)}`);
      })
      .finally(() => {
        again.disabled = false;
        loadProjects();
        shared.live.refresh();
      });
  });
  return {
    el: h(
      'div',
      { class: 'page page-project-error' },
      h(
        'section',
        { class: 'panel proj-special' },
        h('div', { class: 'hdr-t' }, heading, h('span', { class: 'badge b-stopped' }, statusLabel('error'))),
        h('p', { class: 'note' }, summary?.error ?? 'The controller gave no reason.'),
        again,
      ),
    ),
    heading,
  };
}
