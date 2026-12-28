// The sidebar account button and its in-flow menu: who is signed in, their global role, their role
// on the selected project, Account & password, Members, People & access, Activity and Sign out.

import { h, setAttr, setHidden, setText } from './dom.ts';
import { CHEVRON_ICON, icon } from './icons.ts';
import { can, effectiveRoleLabel, globalRoleLabel, isSystemOwner, monogram, permissionContext, roleOn, projectRoleLabel } from './permissions-model.ts';
import type { AppState } from './store.ts';

export interface UserMenuOptions {
  readonly demo: boolean;
  /** Project-aware hrefs for the menu's links; null hides the item. */
  readonly membersHref: () => string | null;
  readonly accessHref: () => string | null;
  readonly activityHref: () => string | null;
  readonly onChangePassword: () => void;
  readonly onSignOut: () => void;
}

export interface UserMenu {
  readonly el: HTMLElement;
  readonly trigger: HTMLButtonElement;
  readonly panel: HTMLElement;
  update(state: AppState): void;
  open(): void;
  close(restoreFocus?: boolean): void;
  dispose(): void;
}

export function createUserMenu(opts: UserMenuOptions): UserMenu {
  const monogramEl = h('span', { class: 'av av-side', 'aria-hidden': 'true' });
  const nameEl = h('span', { class: 'acct-name' });
  const roleEl = h('span', { class: 'acct-role' });
  const chev = h('span', { class: 'acct-chev', 'aria-hidden': 'true' }, icon(CHEVRON_ICON, 14));
  const trigger = h(
    'button',
    { class: 'acct', type: 'button', 'aria-expanded': 'false', 'aria-controls': 'account-menu' },
    monogramEl,
    h('span', { class: 'acct-txt' }, nameEl, roleEl),
    chev,
  );
  const panel = h('div', { class: 'acct-menu', id: 'account-menu', role: 'region', 'aria-label': 'Account' });
  setHidden(panel, true);
  const el = h('div', { class: 'acct-wrap' }, trigger, panel);

  let state: AppState | null = null;
  let open = false;

  const setOpen = (next: boolean, restoreFocus = true): void => {
    if (open === next) return;
    open = next;
    setAttr(trigger, 'aria-expanded', open ? 'true' : 'false');
    setHidden(panel, !open);
    trigger.classList.toggle('is-open', open);
    if (open) render();
    else if (restoreFocus) trigger.focus();
  };

  trigger.addEventListener('click', () => {
    setOpen(!open);
  });
  panel.addEventListener('keydown', (ev) => {
    if (ev.key === 'Escape') {
      ev.preventDefault();
      ev.stopPropagation();
      setOpen(false);
    }
  });

  const render = (): void => {
    const s = state;
    if (s === null) return;
    const me = s.me;
    if (me === null) {
      setHidden(panel, true);
      return;
    }
    panel.replaceChildren();
    const user = me.user;
    const name = user?.display_name ?? user?.username ?? 'Signed in';
    const globalLabel = globalRoleLabel(me.global_role, isSystemOwner(me));
    const close = (): void => {
      setOpen(false, false);
    };
    panel.append(
      h('p', { class: 'acct-id' }, name),
      ...(user?.email ? [h('p', { class: 'acct-email' }, user.email)] : []),
      h('p', { class: 'acct-line' }, `Global role: ${globalLabel}`),
      h('p', { class: 'acct-line' }, onProjectLine(s)),
      h('hr', { class: 'acct-sep' }),
    );
    const item = (label: string, onClick: () => void, cls = 'acct-item'): HTMLButtonElement => {
      const b = h('button', { class: cls, type: 'button' }, label);
      b.addEventListener('click', () => {
        close();
        onClick();
      });
      return b;
    };
    const link = (label: string, href: string): HTMLAnchorElement => {
      const a = h('a', { class: 'acct-item', href }, label);
      a.addEventListener('click', (ev) => {
        if (ev.metaKey || ev.ctrlKey || ev.shiftKey || ev.altKey || ev.button !== 0) return;
        close();
      });
      return a;
    };
    panel.append(item('Account & password', opts.onChangePassword));
    const members = opts.membersHref();
    if (members !== null) panel.append(link('Members', members));
    const access = opts.accessHref();
    if (access !== null) panel.append(link('People & access', access));
    const activity = opts.activityHref();
    if (activity !== null) panel.append(link('Activity', activity));
    panel.append(
      h('hr', { class: 'acct-sep' }),
      item('Sign out', opts.onSignOut, 'linkbtn acct-signout'),
    );
  };

  const onProjectLine = (s: AppState): string => {
    const me = s.me;
    if (me === null) return '';
    const project = s.selectedProject;
    if (project === null) return '';
    const name = s.projects?.find((p) => p.id === project)?.name ?? project;
    const role = roleOn(me, project);
    if (role !== null) return `On ${name}: ${projectRoleLabel(role)}`;
    const effective = effectiveRoleLabel(me, project);
    return effective === null ? '' : `On ${name}: ${effective}`;
  };

  return {
    el,
    trigger,
    panel,
    update(next) {
      state = next;
      const me = next.me;
      setHidden(el, opts.demo || me === null);
      if (me === null) {
        if (open) setOpen(false, false);
        return;
      }
      const user = me.user;
      const name = user?.display_name ?? user?.username ?? 'Signed in';
      setText(nameEl, name);
      setText(roleEl, globalRoleLabel(me.global_role, isSystemOwner(me)));
      setText(monogramEl, monogram(name));
      setAttr(trigger, 'aria-label', `${name}, ${globalRoleLabel(me.global_role, isSystemOwner(me))}. Account menu`);
      if (open) render();
    },
    open() {
      setOpen(true);
    },
    close(restoreFocus = true) {
      setOpen(false, restoreFocus);
    },
    dispose() {
      // Listeners live on elements removed with the shell.
    },
  };
}

/** Whether the menu shows the Members link (kept here so the shell and menu agree). */
export function canSeeMembers(state: AppState, demo: boolean): boolean {
  return can('members.view', permissionContext({ demo, me: state.me, project: state.selectedProject, projects: state.projects }));
}
