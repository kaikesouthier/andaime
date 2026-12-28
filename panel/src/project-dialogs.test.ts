// The form for a new project: its name, the owner's brief typed or read from a file, and what is
// sent and started.

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { ApiError } from './api.ts';
import { openBriefDialog, openCreateProjectDialog, openTeamDialog } from './project-dialogs.ts';
import { fakeApi } from './test/api.ts';
import type { FakeApi } from './test/api.ts';
import { polyfillDialog } from './test/dialog.ts';
import type { ProjectTeam } from './types.ts';

const BRIEF = '# Leaf & Pot\n\nI make tea pots and want to sell them.\n';

interface Form {
  readonly api: FakeApi;
  readonly toast: ReturnType<typeof vi.fn>;
  readonly opened: string[];
  readonly dialog: HTMLDialogElement;
  readonly name: HTMLInputElement;
  readonly brief: HTMLTextAreaElement;
  readonly file: HTMLInputElement;
  readonly first: HTMLInputElement;
  readonly agents: HTMLInputElement;
  type(el: HTMLInputElement | HTMLTextAreaElement, text: string): void;
  submit(): void;
  submitText(): string | undefined;
  error(): string | null | undefined;
}

function open(over: Partial<FakeApi> = {}): Form {
  const api = fakeApi(over);
  const toast = vi.fn();
  const opened: string[] = [];
  openCreateProjectDialog({ api, toast, existingIds: ['taken'], refreshProjects: () => undefined, openProject: (id) => opened.push(id) });
  const dialog = document.querySelector<HTMLDialogElement>('dialog[open]');
  const name = dialog?.querySelector<HTMLInputElement>('input[type="text"]');
  const brief = dialog?.querySelector<HTMLTextAreaElement>('textarea.brief');
  const file = dialog?.querySelector<HTMLInputElement>('input[type="file"]');
  const first = dialog?.querySelector<HTMLInputElement>('input[type="checkbox"]');
  const agents = dialog?.querySelector<HTMLInputElement>('input[inputmode="numeric"]');
  if (!dialog || !name || !brief || !file || !first || !agents) throw new Error('a field is missing');
  return {
    api,
    toast,
    opened,
    dialog,
    name,
    brief,
    file,
    first,
    agents,
    type:(el, text) => {
      el.value = text;
      el.dispatchEvent(new Event('input'));
    },
    submit: () => dialog.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true })),
    submitText: () => dialog.querySelector('button[type="submit"]')?.textContent,
    error: () => document.getElementById(`${brief.id}-err`)?.textContent,
  };
}

/** Gives the page a file the way a person does who drops it on `el`. */
function drop(el: Element, file: File): Event {
  const ev = new Event('drop', { bubbles: true, cancelable: true });
  Object.defineProperty(ev, 'dataTransfer', { value: { files: [file], types: ['Files'] } });
  el.dispatchEvent(ev);
  return ev;
}

beforeEach(() => {
  polyfillDialog();
});
afterEach(() => {
  document.body.replaceChildren();
});

describe('a new project', () => {
  it('sends the brief, starts at once and opens the project', async () => {
    const f = open();
    f.type(f.name, 'Leaf & Pot');
    expect(f.submitText()).toBe('Create project');
    f.type(f.brief, BRIEF);
    expect(f.submitText()).toBe('Create and start');
    f.submit();
    await vi.waitFor(() => {
      expect(f.opened).toEqual(['leaf-pot']);
    });
    expect(f.api.createProject).toHaveBeenCalledWith({ id: 'leaf-pot', name: 'Leaf & Pot', brief: BRIEF.trim(), show_list_first: false });
    expect(f.api.startProject).toHaveBeenCalledWith('leaf-pot');
    expect(f.toast).toHaveBeenCalledWith('Started leaf-pot: Andaime reads your brief.');
  });

  it('asks to see the list first when that is ticked', async () => {
    const f = open();
    f.type(f.name, 'Leaf');
    f.type(f.brief, BRIEF);
    f.first.checked = true;
    f.submit();
    await vi.waitFor(() => {
      expect(f.api.createProject).toHaveBeenCalledWith(expect.objectContaining({ show_list_first: true }));
    });
  });

  it('takes how many agents work on it, and says nothing of it when that is left empty', async () => {
    const f = open();
    f.type(f.name, 'Leaf');
    f.type(f.agents, '1');
    f.submit();
    expect(document.getElementById(`${f.agents.id}-err`)?.textContent).toBe('A number from 2 to 256.');
    expect(f.api.createProject).not.toHaveBeenCalled();
    await vi.waitFor(() => {
      expect(f.dialog.querySelector('button[type="submit"]')?.getAttribute('aria-disabled')).toBeNull();
    });
    f.type(f.agents, '12');
    f.submit();
    await vi.waitFor(() => {
      expect(f.api.createProject).toHaveBeenCalledWith({ id: 'leaf', name: 'Leaf', agents: 12 });
    });
  });

  it('lets the agents open everything, some sites or nothing', async () => {
    const f = open();
    const choice = f.dialog.querySelector('select');
    const sites = f.dialog.querySelector<HTMLTextAreaElement>('textarea.mono');
    if (!choice || !sites) throw new Error('a field is missing');
    const choose = (value: string): void => {
      choice.value = value;
      choice.dispatchEvent(new Event('change'));
    };
    const box = sites.closest('.fld');
    expect(box).toHaveProperty('hidden', true);
    f.type(f.name, 'Tea');
    choose('sites');
    expect(box).toHaveProperty('hidden', false);
    f.submit();
    expect(document.getElementById(`${sites.id}-err`)?.textContent).toBe('Name at least one site.');
    expect(f.api.createProject).not.toHaveBeenCalled();
    await vi.waitFor(() => {
      expect(f.dialog.querySelector('button[type="submit"]')?.hasAttribute('aria-disabled')).toBe(false);
    });
    f.type(sites, ' pypi.org\n\n*.example.org, docs.python.org ');
    f.submit();
    await vi.waitFor(() => {
      expect(f.api.createProject).toHaveBeenCalledWith({ id: 'tea', name: 'Tea', sites: ['pypi.org', '*.example.org', 'docs.python.org'] });
    });

    document.body.replaceChildren();
    const g = open();
    g.type(g.name, 'Tea');
    const none = g.dialog.querySelector('select');
    if (none) none.value = 'none';
    g.submit();
    await vi.waitFor(() => {
      expect(g.api.createProject).toHaveBeenCalledWith({ id: 'tea', name: 'Tea', network: 'offline' });
    });
  });

  it('is created but not started without a brief', async () => {
    const f = open();
    f.type(f.name, 'Leaf');
    f.submit();
    await vi.waitFor(() => {
      expect(f.opened).toEqual(['leaf']);
    });
    expect(f.api.createProject).toHaveBeenCalledWith({ id: 'leaf', name: 'Leaf' });
    expect(f.api.startProject).not.toHaveBeenCalled();
  });

  it('takes the brief from a file that is dropped or chosen, and says what is wrong with one', async () => {
    const f = open();
    const ev = drop(f.brief, new File([BRIEF], 'brief.md'));
    expect(ev.defaultPrevented).toBe(true);
    await vi.waitFor(() => {
      expect(f.brief.value).toBe(BRIEF);
    });
    expect(f.submitText()).toBe('Create and start');

    Object.defineProperty(f.file, 'files', { value: [new File(['Another.'], 'b.txt')] });
    f.file.dispatchEvent(new Event('change'));
    await vi.waitFor(() => {
      expect(f.brief.value).toBe('Another.');
    });

    drop(f.brief, new File(['PK\0\0'], 'brief.docx'));
    await vi.waitFor(() => {
      expect(f.error()).toBe('brief.docx is no text file.');
    });
    drop(f.brief, new File(['x'.repeat(200 * 1024 + 1)], 'all.md'));
    await vi.waitFor(() => {
      expect(f.error()).toBe('all.md is larger than 200 KB.');
    });
    expect(f.brief.value).toBe('Another.');
    // Text that is dropped goes where it always goes.
    const text = new Event('drop', { cancelable: true });
    Object.defineProperty(text, 'dataTransfer', { value: { files: [], types: ['text/plain'] } });
    f.brief.dispatchEvent(text);
    expect(text.defaultPrevented).toBe(false);
  });

  it('sends nothing while a field needs a change', async () => {
    const f = open();
    f.type(f.name, 'Taken');
    f.type(f.brief, 'é'.repeat(103 * 1024));
    f.submit();
    await vi.waitFor(() => {
      expect(f.error()).toBe('At most 200 KB; this has 206 KB.');
    });
    expect(f.dialog.textContent).toContain('There is already a project with this id.');
    expect(f.api.createProject).not.toHaveBeenCalled();
  });

  it('opens a project that was made but could not start, and says why', async () => {
    const f = open({ startProject: vi.fn<(id: string) => Promise<void>>(() => Promise.reject(new ApiError('no worker is online', 409))) });
    f.type(f.name, 'Leaf');
    f.type(f.brief, BRIEF);
    f.submit();
    await vi.waitFor(() => {
      expect(f.opened).toEqual(['leaf']);
    });
    expect(f.toast).toHaveBeenCalledWith('Created leaf, but it did not start: no worker is online');
  });
});

describe('a project with a repository the owner has', () => {
  it('brings the code and the brief in one call, and starts', async () => {
    const api = fakeApi();
    const opened: string[] = [];
    openCreateProjectDialog({ api, toast: vi.fn(), existingIds: [], refreshProjects: () => undefined, openProject: (id: string) => opened.push(id) }, true);
    const dialog = document.querySelector<HTMLDialogElement>('dialog[open]');
    const [name, , path] = Array.from(dialog?.querySelectorAll<HTMLInputElement>('input[type="text"]') ?? []);
    const brief = dialog?.querySelector<HTMLTextAreaElement>('textarea.brief');
    if (!dialog || !name || !path || !brief) throw new Error('a field is missing');
    const button = dialog.querySelector('button[type="submit"]');
    const submit = (): void => {
      dialog.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    };
    expect(dialog.querySelector('h2')?.textContent).toBe('Import project');
    expect(button?.textContent).toBe('Import project');
    name.value = 'Tea';
    name.dispatchEvent(new Event('input'));
    submit();
    expect(document.getElementById(`${path.id}-err`)?.textContent).toBe('Give the repository’s full path on the controller.');
    await vi.waitFor(() => {
      expect(button?.hasAttribute('aria-disabled')).toBe(false);
    });
    path.value = '/var/lib/andaime/import/tea';
    brief.value = BRIEF;
    brief.dispatchEvent(new Event('input'));
    expect(button?.textContent).toBe('Import and start');
    submit();
    await vi.waitFor(() => {
      expect(opened).toEqual(['tea']);
    });
    expect(api.createProject).toHaveBeenCalledWith({ id: 'tea', name: 'Tea', brief: BRIEF.trim(), show_list_first: false, import_path: '/var/lib/andaime/import/tea' });
    expect(api.startProject).toHaveBeenCalledWith('tea');
  });
});

describe('the brief of a project', () => {
  it('opens as it is, and is sent when it was changed', async () => {
    const api = fakeApi();
    const saved = vi.fn();
    openBriefDialog({ api, toast: vi.fn() }, { id: 'tea', name: 'Tea' }, BRIEF, saved);
    const dialog = document.querySelector<HTMLDialogElement>('dialog[open]');
    const area = dialog?.querySelector<HTMLTextAreaElement>('textarea.brief');
    if (!dialog || !area) throw new Error('a field is missing');
    expect([dialog.querySelector('h2')?.textContent, area.value]).toEqual(['The brief of Tea', BRIEF]);
    const submit = (): void => {
      dialog.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
    };
    area.value = ' \n';
    submit();
    expect(document.getElementById(`${area.id}-err`)?.textContent).toBe('Say what should exist.');
    await vi.waitFor(() => {
      expect(dialog.querySelector('button[type="submit"]')?.hasAttribute('aria-disabled')).toBe(false);
    });
    expect(api.saveBrief).not.toHaveBeenCalled();
    area.value = 'I sell cups too.\n';
    submit();
    await vi.waitFor(() => {
      expect(saved).toHaveBeenCalledOnce();
    });
    expect(api.saveBrief).toHaveBeenCalledWith('tea', 'I sell cups too.');
  });
});

describe('the team of a project', () => {
  const TEAM: ProjectTeam = { clusters: { build: 6, research: 1, plan: 1 }, max_agents: 8, network: 'direct', sites: [] };

  function open(team: ProjectTeam): {
    readonly api: ReturnType<typeof fakeApi>;
    readonly toast: ReturnType<typeof vi.fn>;
    readonly saved: ReturnType<typeof vi.fn>;
    readonly set: (label: string, value: string) => void;
    readonly value: (label: string) => string;
    readonly error: (label: string) => string | null | undefined;
    readonly options: () => readonly (string | null)[];
    readonly submit: () => Promise<void>;
    readonly gone: () => boolean;
  } {
    const api = fakeApi();
    const [toast, saved] = [vi.fn(), vi.fn()];
    openTeamDialog({ api, toast }, { id: 'tea', name: 'Tea' }, team, saved);
    const dialog = document.querySelector<HTMLDialogElement>('dialog[open]');
    if (!dialog) throw new Error('no form');
    const control = (label: string): HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement => {
      const l = [...dialog.querySelectorAll('label')].find((el) => el.textContent === label);
      const c = document.getElementById(l?.htmlFor ?? '');
      if (!(c instanceof HTMLInputElement || c instanceof HTMLSelectElement || c instanceof HTMLTextAreaElement)) throw new Error(`no field ${label}`);
      return c;
    };
    return {
      api,
      toast,
      saved,
      set: (label, value) => {
        control(label).value = value;
        control(label).dispatchEvent(new Event(label === 'Internet' ? 'change' : 'input'));
      },
      value: (label) => control(label).value,
      error: (label) => document.getElementById(`${control(label).id}-err`)?.textContent,
      options: () => [...(control('Internet') as HTMLSelectElement).options].map((o) => o.textContent),
      submit: async () => {
        dialog.querySelector('form')?.dispatchEvent(new Event('submit', { cancelable: true }));
        await vi.waitFor(() => {
          expect(!dialog.isConnected || dialog.querySelector('button[type="submit"]')?.hasAttribute('aria-disabled') === false).toBe(true);
        });
      },
      gone: () => !dialog.isConnected,
    };
  }

  it('asks only for what was changed, and its limit follows a team that does not grow', async () => {
    const f = open(TEAM);
    f.set('Build', '9');
    expect(f.value('At most')).toBe('11');
    f.set('Internet', 'sites');
    await f.submit();
    expect(f.error('Sites')).toBe('Name at least one site.');
    f.set('Sites', 'pypi.org\n*.example.org');
    await f.submit();
    expect(f.api.saveTeam).toHaveBeenCalledWith('tea', { team: { build: 9 }, max_agents: 11, sites: ['pypi.org', '*.example.org'] });
    expect(f.toast).toHaveBeenCalledWith('Tea goes on with this team.');
    expect(f.saved).toHaveBeenCalledOnce();
  });

  it('refuses a limit below the team and what is no number', async () => {
    const f = open({ ...TEAM, max_agents: 128 });
    f.set('Plan', 'two');
    f.set('At most', '7');
    await f.submit();
    expect([f.error('Plan'), f.error('At most')]).toEqual(['From 0 to 256.', '']);
    f.set('Plan', '2');
    await f.submit();
    expect([f.error('Plan'), f.error('At most')]).toEqual(['', 'From 9 to 256.']);
    expect(f.api.saveTeam).not.toHaveBeenCalled();
  });

  it('leaves what is there: a named list, sites as they were, clusters of another project', async () => {
    const named = open({ ...TEAM, clusters: { arch: 24, research: 8 }, max_agents: 32, network: 'vendors' });
    expect(named.options().at(-1)).toBe('As in andaime.toml (vendors)');
    expect([named.value('arch'), named.value('Find things out'), named.value('Plan')]).toEqual(['24', '8', '0']);
    await named.submit();
    expect([named.gone(), named.api.saveTeam.mock.calls.length]).toEqual([true, 0]);

    const sites = open({ ...TEAM, network: 'own-sites', sites: ['pypi.org'] });
    expect([sites.value('Internet'), sites.value('Sites'), sites.options().length]).toEqual(['sites', 'pypi.org', 3]);
    sites.api.saveTeam.mockResolvedValue('at_the_next_start');
    sites.set('Internet', 'none');
    await sites.submit();
    expect(sites.api.saveTeam).toHaveBeenCalledWith('tea', { network: 'offline' });
    expect(sites.toast).toHaveBeenCalledWith('Saved: Tea has this team when it starts.');
  });
});
