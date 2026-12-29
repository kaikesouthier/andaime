// What can be done with a project as a whole: create or import one, archive it, delete it.

import { UnauthorizedError } from '../api.ts';
import { field, openDialog } from '../dialog.ts';
import { h } from '../dom.ts';
import { denyReason } from '../permissions-model.ts';
import { openCreateProjectDialog } from '../project-dialogs.ts';
import type { ProjectSummary } from '../types.ts';
import { OVERVIEW_PAGE } from './pages.ts';
import type { Selection } from './selection.ts';
import { canNow, fallbackProject, here, message, permsNow, removeProjectFromList } from './shared.ts';
import type { Shared } from './shared.ts';

export interface ProjectActions {
  readonly openProjectDialog: (kind: 'new' | 'import') => void;
  readonly archiveCurrentProject: () => void;
  readonly deleteCurrentProject: () => void;
  readonly unarchiveCurrentProject: () => void;
}

export function createProjectActions(shared: Shared, selection: Selection, loadProjects: () => void): ProjectActions {
  const { win, demo, store, api, toast } = shared;

  const openProjectDialog = (kind: 'new' | 'import'): void => {
    if (demo) {
      toast('Sample data: projects are off in the demo.');
      return;
    }
    const dlgEnv = {
      api,
      toast,
      existingIds: (store.get().projects ?? []).map((p) => p.id),
      refreshProjects: () => {
        loadProjects();
      },
      openProject: (id: string) => {
        const list = store.get().projects ?? [];
        if (!list.some((p) => p.id === id)) {
          const optimistic: ProjectSummary = { id, name: id, status: 'created', phase: '', run: 0, archived: false, error: null, role: null };
          store.set({ projects: [...list, optimistic] });
        }
        const target = `/p/${encodeURIComponent(id)}/`;
        if (target !== here(win)) win.history.pushState(null, '', target);
        selection.selectProject(id, { page: OVERVIEW_PAGE, focus: true });
      },
    };
    openCreateProjectDialog(dlgEnv, kind !== 'new');
  };

  const archiveCurrentProject = (): void => {
    const project = store.get().selectedProject;
    if (project === null) return;
    if (!canNow(shared, 'project.archive')) {
      toast(denyReason('project.archive', permsNow(shared)));
      return;
    }
    const name = store.get().projects?.find((p) => p.id === project)?.name ?? project;
    openDialog(document, {
      title: `Archive ${name}?`,
      text: 'Its pages become read-only for everyone, and new runs cannot start until it is unarchived. History stays readable.',
      submit: {
        label: 'Archive project',
        kind: 'bad',
        run: async () => {
          await api.archiveProject(project);
          toast(`${name} is archived.`);
          loadProjects();
        },
      },
    });
  };

  const deleteCurrentProject = (): void => {
    const project = store.get().selectedProject;
    if (project === null) return;
    if (!canNow(shared, 'project.delete')) {
      toast(denyReason('project.delete', permsNow(shared)));
      return;
    }
    const name = store.get().projects?.find((p) => p.id === project)?.name ?? project;
    const typed = h('input', { class: 'inp', type: 'text', required: '', pattern: project, title: project, autocomplete: 'off', spellcheck: 'false' });
    openDialog(document, {
      title: `Delete ${name}?`,
      text: 'Its code, its runs and everything its agents did are removed for good. This cannot be undone.',
      fields: [field(`Type ${project} to confirm`, typed)],
      submit: {
        label: 'Delete for good',
        kind: 'bad',
        run: async () => {
          selection.deleting = project;
          try {
            await api.deleteProject(project, typed.value.trim());
          } finally {
            selection.deleting = null;
          }
          toast(`${name} is deleted.`);
          const left = removeProjectFromList(store.get().projects ?? [], project);
          store.set({ projects: left });
          selection.openNext(fallbackProject(left, null));
          loadProjects();
        },
      },
    });
  };

  const unarchiveCurrentProject = (): void => {
    const project = store.get().selectedProject;
    if (project === null) return;
    if (!canNow(shared, 'project.unarchive')) {
      toast(denyReason('project.unarchive', permsNow(shared)));
      return;
    }
    const name = store.get().projects?.find((p) => p.id === project)?.name ?? project;
    void api.unarchiveProject(project).then(
      () => {
        toast(`${name} is active again.`);
        loadProjects();
      },
      (e: unknown) => {
        if (!(e instanceof UnauthorizedError)) toast(`Could not unarchive ${name}: ${message(e)}`);
      },
    );
  };

  return { openProjectDialog, archiveCurrentProject, deleteCurrentProject, unarchiveCurrentProject };
}
