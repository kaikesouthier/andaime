// What pages load over HTTP, as the live socket does not bring it: the skills, and the
// administration's lists.

import { ApiError, UnauthorizedError } from '../api.ts';
import type { PageContext } from '../page.ts';
import type { Invitation, Member, ProjectMembersResponse } from '../types.ts';
import { message } from './shared.ts';
import type { Shared } from './shared.ts';

type Loads = Pick<
  PageContext,
  'loadSkills' | 'loadMembers' | 'loadProjectInvites' | 'loadUsers' | 'loadUserInvites' | 'loadAccess' | 'loadProjectAudit' | 'loadAudit'
>;

/** The loads of a page that was opened in the project `mounted`; `current`: it is still shown. */
export function pageLoads({ demo, store, api }: Shared, mounted: string | null, current: () => boolean): Loads {
  const selectedOf = (): string | null => store.get().selectedProject;

  // The skills, or the one of this name. An answer that comes after another project was chosen is
  // dropped.
  const loadSkills = (name: string | null): void => {
    if (!current()) return;
    const asked = store.get().projectGeneration;
    const late = (): boolean => store.get().projectGeneration !== asked;
    const failed = (e: unknown): void => {
      if (e instanceof UnauthorizedError || late()) return;
      if (name !== null && e instanceof ApiError && e.status === 404) store.set({ skill: { name, detail: null }, skillsError: null });
      else store.set({ skillsError: message(e) });
    };
    if (name === null) {
      void api.skills().then((skills) => {
        if (!late()) store.set({ skills, skillsError: null });
      }, failed);
    } else {
      void api.skill(name).then((detail) => {
        if (!late()) store.set({ skill: { name, detail }, skillsError: null });
      }, failed);
    }
  };

  const loadMembers = (): void => {
    const project = mounted ?? selectedOf();
    if (project === null || demo) return;
    store.set({ projectMembers: null, projectMembersError: null });
    void api.projectMembers(project).then(
      (res) => {
        if (selectedOf() !== project) return;
        store.set({ projectMembers: { project: res.project, members: res.members }, projectMembersError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        if (selectedOf() === project) store.set({ projectMembersError: message(e) });
      },
    );
  };

  const loadProjectInvites = (): void => {
    const project = mounted ?? selectedOf();
    if (project === null || demo) return;
    store.set({ projectInvites: null, projectInvitesError: null });
    void api.projectInvitations(project).then(
      (invitations) => {
        if (selectedOf() !== project) return;
        store.set({ projectInvites: { project, invitations }, projectInvitesError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        if (selectedOf() === project) store.set({ projectInvitesError: message(e) });
      },
    );
  };

  const loadUsers = (): void => {
    if (demo) return;
    void api.users().then(
      (users) => {
        store.set({ users, usersError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        store.set({ usersError: message(e) });
      },
    );
  };

  const loadUserInvites = (): void => {
    if (demo) return;
    void api.userInvitations().then(
      (userInvites) => {
        store.set({ userInvites, userInvitesError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        store.set({ userInvitesError: message(e) });
      },
    );
  };

  const loadAccess = (): void => {
    if (demo) return;
    const projects = store.get().projects ?? [];
    store.set({ accessMembers: null, accessMembersError: null, accessInvites: null, accessInvitesError: null });
    const jobs: { readonly kind: 'members' | 'invites'; readonly project: string; readonly promise: Promise<unknown> }[] = [];
    for (const p of projects) {
      jobs.push({ kind: 'members', project: p.id, promise: api.projectMembers(p.id) });
      jobs.push({ kind: 'invites', project: p.id, promise: api.projectInvitations(p.id) });
    }
    void Promise.allSettled(jobs.map((j) => j.promise)).then((results) => {
      const members: Record<string, readonly Member[]> = {};
      const invites: Invitation[] = [];
      let error: string | null = null;
      results.forEach((res, i) => {
        const job = jobs[i];
        if (job === undefined) return;
        if (res.status === 'fulfilled') {
          if (job.kind === 'members') members[job.project] = (res.value as ProjectMembersResponse).members;
          else invites.push(...(res.value as readonly Invitation[]));
        } else if (!(res.reason instanceof UnauthorizedError)) {
          error = message(res.reason);
        }
      });
      store.set({ accessMembers: members, accessInvites: invites, accessMembersError: error, accessInvitesError: error });
    });
  };

  const loadAudit = (): void => {
    if (demo) return;
    store.set({ audit: null, auditError: null });
    void api.audit().then(
      (audit) => {
        store.set({ audit, auditError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        store.set({ auditError: message(e) });
      },
    );
  };

  const loadProjectAudit = (): void => {
    const project = selectedOf();
    if (project === null || demo) return;
    store.set({ projectAudit: null, projectAuditError: null });
    void api.projectAudit(project).then(
      (projectAudit) => {
        if (selectedOf() !== project) return;
        store.set({ projectAudit, projectAuditError: null });
      },
      (e: unknown) => {
        if (e instanceof UnauthorizedError) return;
        if (selectedOf() === project) store.set({ projectAuditError: message(e) });
      },
    );
  };

  return { loadSkills, loadMembers, loadProjectInvites, loadUsers, loadUserInvites, loadAccess, loadProjectAudit, loadAudit };
}
