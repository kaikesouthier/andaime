// The session: who is signed in, the projects they see, and what happens when it ends.

import { ApiError, UnauthorizedError } from '../api.ts';
import type { FetchFn } from '../api.ts';
import { openPasswordDialog, openReauthDialog } from '../auth.ts';
import { forgetKept } from '../kept.ts';
import { LiveRpcError } from '../live.ts';
import { roleOn } from '../permissions-model.ts';
import { clearProjectMemory } from '../project-memory.ts';
import { loginUrl } from '../routes.ts';
import { ProtocolError, parseMe, parseProjectSummaries } from '../schema.ts';
import type { AppState } from '../store.ts';
import type { ProjectSummary } from '../types.ts';
import { message } from './shared.ts';
import type { Shared } from './shared.ts';

export interface SessionOptions {
  readonly fetch: FetchFn;
  /** Leaves the panel. */
  readonly navigate: (url: string) => void;
  /** Where a hidden tab keeps what it showed. */
  readonly kept: Storage | null;
  readonly closeWindows: () => void;
  readonly applyProjects: (list: readonly ProjectSummary[]) => void;
}

export interface Session {
  readonly applyMe: (me: AppState['me']) => void;
  /** Reads who is signed in and their projects over HTTP, or over the open socket. */
  readonly loadIdentityHttp: () => Promise<void>;
  readonly loadIdentityOverSocket: () => Promise<void>;
  readonly loadProjects: () => void;
  readonly refreshMe: () => void;
  /** The controller takes this session no more: asks to sign in again, over the page. */
  readonly handleUnauthorized: () => void;
  readonly signOut: () => void;
  readonly changePassword: () => void;
}

export function createSession(shared: Shared, { fetch, navigate, kept, closeWindows, applyProjects }: SessionOptions): Session {
  const { win, demo, storage, store, api, live, toast, announce } = shared;
  let signingOut = false;
  let reauthOpen = false;

  function handleUnauthorized(): void {
    if (demo || reauthOpen || signingOut) return;
    reauthOpen = true;
    forgetKept(kept);
    const s = store.get();
    const projectName = s.projects?.find((p) => p.id === s.selectedProject)?.name ?? s.selectedProject;
    store.set({ sessionExpired: true, switching: false });
    toast('Your session had expired. Nothing was changed; try again.');
    live.stop();
    openReauthDialog({
      fetch,
      projectName,
      toast,
      onSuccess: () => {
        reauthOpen = false;
        store.set({ sessionExpired: false });
        live.start();
        if (live.open) void loadIdentityOverSocket();
        else void loadIdentityHttp();
      },
      onSignOut: () => {
        reauthOpen = false;
        store.set({ sessionExpired: false });
        void rawLogout();
        clearProjectMemory(storage);
        closeWindows();
        navigate(loginUrl(win.location));
      },
    });
  }

  async function rawLogout(): Promise<void> {
    try {
      await fetch('/api/logout', {
        method: 'POST',
        headers: { 'X-Andaime-Request': '1', Accept: 'application/json' },
        credentials: 'same-origin',
      });
    } catch {
      // The session is being left anyway.
    }
  }

  const applyMe = (me: AppState['me']): void => {
    const before = store.get().me;
    const s = store.get();
    const prevRole = before !== null ? roleOn(before, s.selectedProject) : null;
    const newRole = me !== null ? roleOn(me, s.selectedProject) : null;
    store.set({ me, meError: null });
    if (me !== null && prevRole !== newRole && newRole !== null) {
      const name = s.projects?.find((p) => p.id === s.selectedProject)?.name ?? s.selectedProject ?? 'this project';
      announce(`Your role on ${name} is now ${newRole}.`);
    }
  };

  const refreshProjectsHttp = async (): Promise<void> => {
    try {
      const list = await api.projects();
      applyProjects(list);
    } catch (e) {
      if (e instanceof UnauthorizedError) return;
      if (e instanceof ProtocolError || (e instanceof ApiError && (e.status === 404 || e.status === 401))) return; // legacy controller
      store.set({ projectsError: message(e) });
    }
  };

  const refreshMeHttp = async (): Promise<void> => {
    try {
      const me = await api.me();
      applyMe(me);
    } catch (e) {
      if (e instanceof UnauthorizedError) return;
      if (e instanceof ProtocolError || (e instanceof ApiError && (e.status === 404 || e.status === 401))) return;
      store.set({ meError: message(e) });
    }
  };

  async function loadIdentityHttp(): Promise<void> {
    if (demo) return;
    await Promise.all([refreshMeHttp(), refreshProjectsHttp()]);
  }

  async function loadIdentityOverSocket(): Promise<void> {
    if (demo || !live.open) return;
    try {
      const raw = await live.request('projects');
      applyProjects(parseProjectSummaries(raw));
    } catch (e) {
      if (e instanceof LiveRpcError && e.status === 401) {
        handleUnauthorized();
        return;
      }
      if (!(e instanceof ProtocolError) && !(e instanceof LiveRpcError && (e.status === 404 || e.status === 0))) {
        store.set({ projectsError: message(e) });
      }
    }
    try {
      const raw = await live.request('me');
      applyMe(parseMe(raw));
    } catch (e) {
      if (e instanceof LiveRpcError && e.status === 401) {
        handleUnauthorized();
        return;
      }
      if (!(e instanceof ProtocolError) && !(e instanceof LiveRpcError && (e.status === 404 || e.status === 0))) {
        store.set({ meError: message(e) });
      }
    }
  }

  const loadProjects = (): void => {
    if (demo) return;
    store.set({ projectsError: null });
    if (live.open) {
      void (async () => {
        try {
          applyProjects(parseProjectSummaries(await live.request('projects')));
        } catch {
          await refreshProjectsHttp();
        }
      })();
    } else {
      void refreshProjectsHttp();
    }
  };

  const refreshMe = (): void => {
    if (demo) return;
    if (live.open) {
      void (async () => {
        try {
          applyMe(parseMe(await live.request('me')));
        } catch {
          await refreshMeHttp();
        }
      })();
    } else {
      void refreshMeHttp();
    }
  };

  const signOut = (): void => {
    signingOut = true;
    api.logout().then(
      () => {
        clearProjectMemory(storage);
        closeWindows();
        live.stop();
        navigate('/login');
      },
      (e: unknown) => {
        signingOut = false;
        if (!(e instanceof UnauthorizedError)) toast(`Could not sign out: ${message(e)}`);
        else {
          clearProjectMemory(storage);
          closeWindows();
          live.stop();
          navigate('/login');
        }
      },
    );
  };

  const changePassword = (): void => {
    openPasswordDialog(api, toast);
  };

  return { applyMe, loadIdentityHttp, loadIdentityOverSocket, loadProjects, refreshMe, handleUnauthorized, signOut, changePassword };
}
