// The line above a page that says what of it is off: the project is archived, or the role does not
// allow it.

import { h } from '../dom.ts';
import { ARCHIVE_ICON, LOCK_ICON, icon } from '../icons.ts';
import { roleOn } from '../permissions-model.ts';
import type { AppState } from '../store.ts';
import type { ProjectActions } from './project-actions.ts';
import { canNow } from './shared.ts';
import type { Shared } from './shared.ts';

function buildNotice(shared: Shared, actions: ProjectActions, state: AppState, project: string): HTMLElement | null {
  if (shared.demo || state.me === null) return null;
  const summary = state.projects?.find((p) => p.id === project);
  const name = summary?.name ?? project;
  const me = state.me;
  const role = roleOn(me, project);
  const isAdmin = me.global_role === 'admin';
  if (summary?.archived === true || summary?.status === 'archived') {
    const unarchive = h('button', { class: 'btn', type: 'button' }, 'Unarchive');
    unarchive.hidden = !canNow(shared, 'project.unarchive');
    unarchive.addEventListener('click', actions.unarchiveCurrentProject);
    const remove = h('button', { class: 'btn', type: 'button' }, 'Delete');
    remove.hidden = !canNow(shared, 'project.delete');
    remove.addEventListener('click', actions.deleteCurrentProject);
    return h(
      'div',
      { class: 'proj-state archive-banner', id: 'ro-note' },
      icon(ARCHIVE_ICON, 16),
      h('strong', null, 'Archived'),
      h('span', null, 'This project is read-only.'),
      unarchive,
      remove,
    );
  }
  if (isAdmin || role === 'owner') return null;
  let roleName: string;
  let text: string;
  if (role === 'viewer') {
    roleName = 'Viewer';
    text = `You’re a Viewer on ${name}. Actions are off; ask an Operator or an Admin if you need to make changes.`;
  } else if (role === 'auditor') {
    roleName = 'Auditor';
    text = `You’re an Auditor on ${name}. Actions are off; you can read the project’s activity.`;
  } else if (role === 'developer') {
    roleName = 'Developer';
    text = `You’re a Developer on ${name}. Run controls, settings and member management are off for your role.`;
  } else if (role === 'operator') {
    roleName = 'Operator';
    text = `You’re an Operator on ${name}. Settings editing, member management and archiving need the Owner role.`;
  } else {
    roleName = 'View only';
    text = `You’re viewing ${name} read-only. Actions are off for your role.`;
  }
  const badge = h('span', { class: `badge ro-badge role-${roleName.toLowerCase().replace(/\s+/g, '-')}` }, roleName);
  return h('p', { class: 'ro', id: 'ro-note' }, icon(LOCK_ICON, 14), badge, h('span', null, text));
}

/** The line for the page that is shown; null when there is nothing to say. */
export function noticeFor(shared: Shared, actions: ProjectActions, state: AppState): HTMLElement | null {
  const project = shared.store.get().selectedProject;
  let next: HTMLElement | null = null;
  if (project !== null && shared.def.scope === 'project') next = buildNotice(shared, actions, state, project);
  else if (shared.def.scope === 'controller' && state.me?.global_role === 'auditor') {
    next = h(
      'p',
      { class: 'ro', id: 'ro-note' },
      icon(LOCK_ICON, 14),
      h('span', { class: 'badge ro-badge role-auditor' }, 'Auditor'),
      h('span', null, 'You’re an Auditor. Controller pages are read-only for your role.'),
    );
  }
  return next;
}
