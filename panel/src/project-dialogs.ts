// The forms for a new project, empty or with a repository the owner has, for its brief and its team.

import type { Api } from './api.ts';
import { field, openDialog, select } from './dialog.ts';
import { h, setHidden, setText } from './dom.ts';
import { checkForm, formField, textArea, textInput } from './form.ts';
import type { FormField } from './form.ts';
import type { CreateProjectInput, ProjectSummary, ProjectTeam, TeamPatch } from './types.ts';

export interface ProjectDialogEnv {
  readonly api: Api;
  readonly toast: (message: string) => void;
  readonly existingIds: readonly string[];
  readonly refreshProjects: () => void;
  readonly openProject: (id: string) => void;
}

const SLUG = /^[a-z0-9-]{1,32}$/;

/** "Hostforge Site" → "hostforge-site" (what the Name field derives until the slug is edited). */
export function deriveSlug(name: string): string {
  return name
    .toLowerCase()
    .normalize('NFKD')
    .replace(/[^a-z0-9]+/g, '-')
    .replace(/^-+|-+$/g, '')
    .slice(0, 32)
    .replace(/-+$/g, '');
}

function slugError(slug: string, existing: readonly string[]): string | null {
  if (slug === '') return 'Give the project a short id, such as hostforge.';
  if (!SLUG.test(slug)) return 'Use lowercase letters, digits and hyphens, at most 32 characters.';
  if (existing.includes(slug)) return 'There is already a project with this id.';
  return null;
}

/** How many agents a new project gets when nobody says how many, and the most it may have. */
const AGENTS = 30;
const MAX_AGENTS = 256;

function agentsError(text: string): string | null {
  const n = Number(text);
  return text === '' || (/^\d+$/.test(text) && n >= 2 && n <= MAX_AGENTS) ? null : `A number from 2 to ${String(MAX_AGENTS)}.`;
}

/** The longest brief the controller takes, in bytes. */
const MAX_BRIEF = 200 * 1024;

function briefError(text: string): string | null {
  const kb = Math.ceil(new TextEncoder().encode(text.trim()).length / 1024);
  return kb * 1024 > MAX_BRIEF ? `At most 200 KB; this has ${String(kb)} KB.` : null;
}

/** The field for the brief: typed, pasted, or read from a text file that is dropped or chosen. */
function briefField(): FormField {
  const area = textArea('', 12);
  area.classList.add('brief');
  const f = formField('Brief', area, 'In your own words: what it is, who uses it, what they can do. Work starts from it at once.');
  const read = async (file: File | undefined): Promise<void> => {
    if (file === undefined) return;
    const text = file.size > MAX_BRIEF ? '' : await file.text();
    if (file.size > MAX_BRIEF || text.includes('\0')) {
      f.setError(text === '' ? `${file.name} is larger than 200 KB.` : `${file.name} is no text file.`);
      return;
    }
    area.value = text;
    area.dispatchEvent(new Event('input'));
  };
  const file = h('input', { type: 'file', accept: '.md,.txt,.markdown,text/*', 'aria-label': 'Brief from a file' });
  setHidden(file, true);
  file.addEventListener('change', () => {
    void read(file.files?.[0]);
    file.value = '';
  });
  const choose = h('button', { class: 'btn brief-file', type: 'button' }, 'Choose a file');
  choose.addEventListener('click', () => {
    file.click();
  });
  area.addEventListener('dragover', (ev) => {
    if (ev.dataTransfer?.types.includes('Files') !== true) return;
    ev.preventDefault();
    area.classList.add('drop');
  });
  area.addEventListener('dragleave', () => {
    area.classList.remove('drop');
  });
  area.addEventListener('drop', (ev) => {
    area.classList.remove('drop');
    const dropped = ev.dataTransfer?.files[0];
    if (dropped === undefined) return;
    ev.preventDefault();
    void read(dropped);
  });
  f.el.append(h('div', { class: 'brief-row' }, choose, h('span', { class: 'fld-hint' }, 'or drop a text file on the field'), file));
  return f;
}

type Reach = Pick<CreateProjectInput, 'network' | 'sites'>;

/** The profiles of the three choices; any other is a named one of andaime.toml, or several. */
const REACH: Readonly<Record<string, string>> = { direct: 'all', 'own-sites': 'sites', offline: 'none' };

/** What the project's agents may open: a choice, and the sites where it is a list of them. `now` is
 * what a project that is there has; what is not changed is not asked for. */
function reachFields(now?: Pick<ProjectTeam, 'network' | 'sites'>): { readonly els: readonly HTMLElement[]; readonly sites: FormField; error(): string | null; asked(): Reach } {
  const had = now === undefined ? 'all' : (REACH[now.network ?? ''] ?? 'other');
  const choice = select(
    [
      ['all', 'Everything, your local network too'],
      ['sites', 'Only the sites I name'],
      ['none', 'Nothing'],
      ...(had === 'other' ? [['other', `As in andaime.toml${now?.network ? ` (${now.network})` : ''}`] as const] : []),
    ],
    had,
  );
  const sites = formField('Sites', textArea((now?.sites ?? []).join('\n'), 3, true), 'One on each line, such as docs.python.org or *.example.org. Name also where packages come from, such as pypi.org.');
  const named = (): readonly string[] => (sites.control as HTMLTextAreaElement).value.split(/[\s,]+/).filter((s) => s !== '');
  const listed = (): boolean => choice.value === 'sites';
  const sync = (): void => {
    setHidden(sites.el, !listed());
  };
  choice.addEventListener('change', sync);
  sync();
  return {
    els: [field('Internet', choice, 'What the agents and their tests may open. The models are reached either way.'), sites.el],
    sites,
    error: () => (listed() && named().length === 0 ? 'Name at least one site.' : null),
    asked: () => {
      if (listed()) return named().join() === now?.sites.join() ? {} : { sites: named() };
      return choice.value === had ? {} : { network: choice.value === 'none' ? 'offline' : 'direct' };
    },
  };
}

/** The form for a new project; `withCode`: one that begins with a repository the owner has. */
export function openCreateProjectDialog(env: ProjectDialogEnv, withCode = false): void {
  const name = formField('Name', textInput('', { maxlength: 80, required: true, autocomplete: 'off' }), 'Shown in the switcher and page headers.');
  const slug = formField('Project id', textInput('', { maxlength: 32, required: true, spellcheck: 'false', autocapitalize: 'off' }), 'Used in URLs and the repository name.');
  const code = formField(
    'Your repository',
    textInput('', { class: 'inp mono', spellcheck: 'false', required: withCode, placeholder: '/var/lib/andaime/import/shop' }),
    'A git checkout on the controller’s machine, by its full path. The project gets a copy. The controller sees nothing below /home, /root and /tmp.',
  );
  const path = (): string => (withCode ? (code.control as HTMLInputElement).value.trim() : '');
  const brief = briefField();
  const area = brief.control as HTMLTextAreaElement;
  const many = (): string => (agents.control as HTMLInputElement).value.trim();
  const first = h('input', { type: 'checkbox', id: 'np-first' });
  const showFirst = h(
    'label',
    { class: 'chk-opt', for: 'np-first' },
    h('span', { class: 'chk-l' }, first, h('strong', null, 'Show me the list first')),
    h('span', { class: 'chk-d' }, 'Only the first goal is worked on until you say yes to all of them.'),
  );
  const agents = formField(
    'Agents',
    textInput('', { inputmode: 'numeric', maxlength: 3, placeholder: String(AGENTS), autocomplete: 'off' }),
    `For something small, 4 to 8: exactly so many work on it. From 20 on, 10 find things out and 10 plan before the others build, and it grows to 128 while there is work. Left empty: ${String(AGENTS)}, or what your workers and models can carry.`,
  );
  const reach = reachFields();
  let slugTouched = false;
  (name.control as HTMLInputElement).addEventListener('input', () => {
    if (!slugTouched) (slug.control as HTMLInputElement).value = deriveSlug((name.control as HTMLInputElement).value);
  });
  (slug.control as HTMLInputElement).addEventListener('input', () => {
    slugTouched = true;
  });
  const idleLabel = withCode ? 'Import project' : 'Create project';
  let created: ProjectSummary | null = null;
  const d = openDialog(document, {
    title: withCode ? 'Import project' : 'New project',
    fields: [name.el, slug.el, ...(withCode ? [code.el] : []), brief.el, showFirst, agents.el, ...reach.els],
    submit: {
      label: idleLabel,
      kind: 'ink',
      run: async () => {
        const slugValue = (slug.control as HTMLInputElement).value.trim();
        checkForm([
          [name, (name.control as HTMLInputElement).value.trim() === '' ? 'Give the project a name.' : null],
          [slug, slugError(slugValue, env.existingIds)],
          [code, withCode && path() === '' ? 'Give the repository’s full path on the controller.' : null],
          [brief, briefError(area.value)],
          [agents, agentsError(many())],
          [reach.sites, reach.error()],
        ]);
        const text = area.value.trim();
        const result = await env.api.createProject({
          id: slugValue,
          name: (name.control as HTMLInputElement).value.trim(),
          ...(text === '' ? {} : { brief: text, show_list_first: first.checked }),
          ...(many() === '' ? {} : { agents: Number(many()) }),
          ...reach.asked(),
          ...(path() === '' ? {} : { import_path: path() }),
        });
        created = result;
        if (text === '') {
          env.toast(`Created ${result.id}.`);
        } else {
          // It is there either way: what keeps it from starting is said where it can be started.
          await env.api.startProject(result.id).then(
            () => {
              env.toast(`Started ${result.id}: Andaime reads your brief.`);
            },
            (e: unknown) => {
              env.toast(`Created ${result.id}, but it did not start: ${e instanceof Error ? e.message : String(e)}`);
            },
          );
        }
        env.refreshProjects();
      },
    },
  });
  const submit = d.el.querySelector<HTMLButtonElement>('button[type="submit"]');
  area.addEventListener('input', () => {
    if (submit !== null) setText(submit, area.value.trim() === '' ? idleLabel : withCode ? 'Import and start' : 'Create and start');
  });
  d.el.addEventListener('close', () => {
    if (created !== null) env.openProject(created.id);
  });
}

/** The brief as it is, `''` for none, to be written or changed. */
export function openBriefDialog(env: Pick<ProjectDialogEnv, 'api' | 'toast'>, project: { readonly id: string; readonly name: string }, text: string, saved: () => void): void {
  const brief = briefField();
  const area = brief.control as HTMLTextAreaElement;
  area.value = text;
  openDialog(document, {
    title: `The brief of ${project.name}`,
    text: 'Andaime reads it again once you save it. What rests on the parts you change is looked at anew; the rest stays.',
    fields: [brief.el],
    submit: {
      label: 'Save brief',
      kind: 'ink',
      run: async () => {
        checkForm([[brief, area.value.trim() === '' ? 'Say what should exist.' : briefError(area.value)]]);
        await env.api.saveBrief(project.id, area.value.trim());
        env.toast(`Saved the brief of ${project.name}.`);
        saved();
      },
    },
  });
}

/** What the clusters of a new project are called in the form; others by their id. */
const CLUSTERS: Readonly<Record<string, string>> = { build: 'Build', research: 'Find things out', plan: 'Plan' };

/** The form for a project's agents and what they may open. */
export function openTeamDialog(env: Pick<ProjectDialogEnv, 'api' | 'toast'>, project: { readonly id: string; readonly name: string }, team: ProjectTeam, saved: () => void): void {
  const count = (label: string, n: number, hint?: string): FormField => formField(label, textInput(String(n), { inputmode: 'numeric', maxlength: 3 }), hint);
  const value = (f: FormField): number => {
    const text = (f.control as HTMLInputElement).value.trim();
    return /^\d+$/.test(text) ? Number(text) : Number.NaN;
  };
  const ids = [...new Set(['build', 'research', 'plan'].filter((id) => id !== 'build' || id in team.clusters).concat(Object.keys(team.clusters)))];
  const parts = ids.map((id) => [id, count(CLUSTERS[id] ?? id, team.clusters[id] ?? 0)] as const);
  const sum = (): number => parts.reduce((n, [, f]) => n + value(f), 0);
  const whole = sum();
  const most = count('At most', team.max_agents, `So many work at once while there is enough to do, ${String(MAX_AGENTS)} at most. The same as the sum above: the team does not grow.`);
  // A team that does not grow has its size as its limit: the one follows the other until it is typed in.
  let follows = team.max_agents === whole;
  most.control.addEventListener('input', () => {
    follows = false;
  });
  for (const [, f] of parts) {
    f.control.addEventListener('input', () => {
      if (follows && !Number.isNaN(sum())) (most.control as HTMLInputElement).value = String(sum());
    });
  }
  const reach = reachFields(team);
  openDialog(document, {
    title: `Team and internet of ${project.name}`,
    text: 'How many agents always have a place, and what they may open. A project at work stops for a moment and goes on with the new team.',
    fields: [h('div', { class: 'team-row' }, ...parts.map(([, f]) => f.el)), most.el, ...reach.els],
    submit: {
      label: 'Save team',
      kind: 'ink',
      run: async () => {
        checkForm([
          ...parts.map(([, f]) => [f, value(f) <= MAX_AGENTS ? null : `From 0 to ${String(MAX_AGENTS)}.`] as const),
          [most, Number.isNaN(sum()) || (value(most) >= sum() && value(most) <= MAX_AGENTS) ? null : `From ${String(sum())} to ${String(MAX_AGENTS)}.`],
          [reach.sites, reach.error()],
        ]);
        const changed = parts.filter(([id, f]) => value(f) !== (team.clusters[id] ?? 0));
        const patch: TeamPatch = {
          ...(changed.length === 0 ? {} : { team: Object.fromEntries(changed.map(([id, f]) => [id, value(f)])) }),
          ...(value(most) === team.max_agents ? {} : { max_agents: value(most) }),
          ...reach.asked(),
        };
        if (Object.keys(patch).length === 0) return;
        const when = await env.api.saveTeam(project.id, patch);
        env.toast(when === 'now' ? `${project.name} goes on with this team.` : `Saved: ${project.name} has this team when it starts.`);
        saved();
      },
    },
  });
}

export function projectStatusText(project: ProjectSummary): string {
  return project.status === 'error' ? (project.error ?? 'Configuration error') : project.status;
}

/** Exposed for tests of the derived id text. */
export function setSlugHint(el: HTMLElement, text: string): void {
  setText(el, text);
}
