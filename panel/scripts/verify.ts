// `npm run verify`: checks what the Rust build will embed.
//   1. dist/ and app.css are exactly what a fresh build of the sources gives (so nobody forgets
//      `npm run build`), and app.css has every file of styles/.
//   2. Every embedded file exists, and app.css and the HTML only reference fonts the build ships.
//   3. The HTML loads the right assets and has no inline script or style (the CSP forbids both).
//   4. The bundles stay within their size budgets.

import { mkdtemp, readFile, readdir, rm, stat } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, sep } from 'node:path';
import { gzipSync } from 'node:zlib';
import { EMBEDDED_FILES, FONTS, PANEL_DIR, STYLES, buildPanel, joinStyles } from './panel-build.ts';

const KB = 1024;
/**
 * Minified bytes allowed per file. The Agents and Tasks pages took app.js from 41 to 85 KB
 * (32 KB gzipped) and app.css from 22 to 34 KB (8 KB gzipped): two pages of views, their texts, the
 * graph layout, the dialogs and the schemas of their messages. Splitting the pages into chunks
 * loaded on demand would still leave the first load near 48 KB, as the schemas and the live sync
 * of the new messages belong to the shell; worth doing when more pages come.
 *
 * Five more pages (Fleet, Providers, Network, Playbooks and Settings) then took
 * app.js from 85 to 185 KB (32 to 65 KB gzipped) and app.css from 33 to 52 KB (8 to 11 KB gzipped):
 * the worker list and detail, the install and token boxes, the rate chart, lanes and spend, the line
 * diff of playbook versions, the fields and validators of their dialogs, their texts, and the schemas
 * of their answers and live messages. Loading each page's code on demand needs the controller, which
 * embeds a fixed list of files (EMBEDDED_FILES), to serve more files; until then each budget sits
 * just above what the pages need.
 *
 * The Overview's mesh as a layered network of blinking neurons with spikes took app.js from 185 to
 * 201 KB (64 to 71 KB gzipped) and app.css from 52 to 55 KB (11 to 12 KB gzipped): its width-aware
 * layout with label fitting (4 KB), the agents' frames and the hand-offs derived from their changes
 * (4 KB), the sample run's simulator behind `?demo` (3 KB), and the view that patches neurons, links
 * and a fixed pool of spikes in place (10.5 KB); its CSS holds the state colours of both themes, the
 * four blink animations and the spike runs. It is on the first page, so it would load first anyway.
 *
 * The Overview's one grid, in which the mesh spans the cluster card and the attention list and draws
 * itself to the height they take, its tablet and phone variants and the reviews' scroll within the
 * chart's height, took app.css from 55 to 57 KB (12 KB gzipped).
 *
 * The floating windows that show an agent's transcript live and a worker's agents took app.js from
 * 202 to 215 KB (71 to 76 KB gzipped) and app.css from 57 to 62 KB (12 to 13 KB gzipped): the
 * window frame with its drag, resize, stacking and remembered place (3 KB), the poller and the
 * windows' registry (1.7 KB), the transcript's merge and rows (2 KB), the transcript and worker views
 * (4.7 KB), the schemas of their two answers and the mesh's clickable nodes; its CSS styles the
 * frame, each kind of entry (thinking, code, tool calls and their results) and the worker's list.
 * They open from the Overview, the Agents and the Workers pages, so they belong to the shell.
 *
 * The pops took app.js from 215 to 222 KB and app.css from 62 to 65 KB: the toasts in the corner of
 * every page for what just happened (a task merged, an agent paused, a worker gone), with their
 * hold, fold and live-region sentence (2.5 KB), their derivation from two overviews in a row and the
 * sample run's made-up ones (4 KB), and the mesh's bursts; its CSS styles the toasts in both themes,
 * the bursts and the theme's scrollbars.
 *
 * Watching an agent think then took app.js to 224 KB and app.css to 66 KB: the turn in flight at the
 * end of the transcript (its thinking, text and forming calls, grown in place), the schema of the
 * transcript's `live` field, drawing only the newest rows with "Show earlier", leaving unchanged rows
 * alone, and the faster poll while a turn streams; its CSS is the turn's styles, the "Show earlier"
 * button and the opacity-only typing indicator.
 *
 * The owner's desk then took app.js to 229 KB and app.css to 67 KB: decision cards with one button
 * per answer, their pending and failed states, the folded details, status cards, the machine's fold
 * and the schema of the desk's answer (4.7 KB of script); its CSS styles the cards and shares the
 * transcript's folds.
 *
 * Capping the Overview's right column at the mesh's tallest fill took app.css to 68 KB: the side
 * wrapper whose grid cell keeps a long attention list from stretching the mesh card, and its
 * display:contents fallback for the tablet and phone grids (0.7 KB of CSS).
 *
 * The Settings page's web browsing proxy card and read-only Web search card together took app.js
 * to 231 KB: the proxy's badge, masked address, session lifetime and environment variable name,
 * never credentials (0.9 KB of script), plus the SearXNG host and API key's variable name with
 * its set/not-set state, the Brave state, and the schema of the answer's `search` field (1.1 KB);
 * their CSS is the page's existing feed and panels.
 *
 * The panel audit fixes took app.js to 232 KB: the done run's clock stop and disabled controls,
 * the agent's network line without the duplicated profile name, and an unreadable live message
 * surfacing as an error and reconnect instead of leaving the page frozen.
 *
 * The task graph's canvas took app.js to 237 KB and app.css to 70 KB: pan and zoom by drag,
 * wheel, buttons and keys, the zoom toolbar and its Fit and Reset, cluster lanes with their
 * labels, and cross-cluster edges in the all-clusters view (4.5 KB of script); its CSS is the
 * viewport's dot grid, grab cursor, lane bands and toolbar (1.3 KB of CSS).
 *
 * Moving the panel's reads and floating windows onto the live socket kept app.js at 238 KB: the
 * watch pushes replace the HTTP loaders, and the windows subscribe to transcripts and worker
 * windows on the same socket instead of polling. app.css is unchanged.
 *
 * Multi-project and multiple users took app.js from 238 to 330 KB (gzip 112 KB), login.js from 8
 * to 8.7 KB and app.css from 70 to 81 KB (gzip 16.9 KB): canonical `/p/<project>/<page>` routing
 * and legacy aliases, project and account types/schemas and parsers, the project switcher and
 * create/import dialogs, the account menu and password/re-auth dialogs, login account and token
 * modes, the invite card, the permissions matrix, the Members and People/access pages with their
 * invite/role/remove dialogs and activity list, the project settings page, permission-aware
 * controls in the workflow pages, and the sidebar/switcher/members/access CSS with its responsive
 * card layout.
 *
 * Updating the workers took app.js to 341 KB: the Fleet page's updates box with its roll-out worker
 * by worker, the version line and the Update button of a worker, their two confirmations, and the
 * schema of the releases and the roll-out (5.8 KB of script). Its CSS is one grid.
 *
 * The pictures a tool returned, small under its call in the transcript and large in a dialog, took
 * app.js to 343 KB and app.css to 83 KB: the thumbnails, the dialog with its arrow keys, and their
 * looks (2.1 KB of script, 1.3 KB of CSS).
 *
 * What works, the project's outcomes at the top of the Overview, took app.js to 353 KB and app.css
 * to 89 KB: the wording of every state, the rows that open to their steps, detail and log, the fold
 * of a long list, the news when a step or an outcome starts to work, and the schema (10.4 KB of
 * script); its CSS is the rows, bars and marks, and the grid that puts the outcomes first and beside
 * a waiting decision (5.7 KB of CSS).
 *
 * The Overview with the mesh as its stage took app.js to 358 KB: the line on what goes on now, the
 * card with a segment for each outcome, the newest pages, and the field for the owner's answer to
 * an outcome that waits for it, less the numbers, hints and columns it no longer has. Its CSS is
 * smaller than what it replaces.
 *
 * The brief of a new project took app.js from 359 to 361 KB (123 KB gzipped): its field, which also
 * reads a file that is dropped or chosen, the start that follows, and the line that says it is read.
 *
 * The owner's look at pages took app.js to 365 KB (125 KB gzipped): the card with the pages wide and
 * on a phone and the field for what to change, the goals that wait for a look named wherever goals
 * are counted, the line on who works and why the others do not, and how many agents a new project gets.
 *
 * A hidden tab that stays live took app.js to 368 KB (126 KB gzipped): what it tells and asks the
 * controller, coming back without a wait, what a tab that the browser throws away keeps, and one pop
 * for all that happened meanwhile.
 *
 * What a project shows of its own work took app.js to 387 KB (133 KB gzipped), login.js to 10 KB and
 * app.css to 95 KB: the card with its numbers, their line from landing to landing and its bars, the
 * card with what it found and how that was confirmed, the page with all of it and its filters, and
 * the reading of both (19 KB of script). login.js has the page's address and its filters, to come
 * back to them after signing in.
 *
 * The Skills page took app.js to 403 KB (139 KB gzipped) and app.css to 101 KB: the list with its filter
 * and search (4 KB), an opened skill with its parts, versions and last tasks (4.5 KB), the drawing of its
 * Markdown as elements, never as HTML (3.5 KB), the wording, the loader and the schema (3.5 KB); its CSS is
 * the cards, the figures that become one card on a phone, and the text (5 KB of CSS).
 *
 * "All work" then took app.js to 429 KB (149 KB gzipped) and app.css to 105 KB: the page of every
 * project at once with its rows and their order, the layout of all projects in one mesh, the live
 * feed's schema and the merge of its changes, what pops from it, its sample run, and who a dot of the
 * mesh is, under the pointer, on the keyboard and after a tap (26 KB of script). The drawing itself
 * and the owner's cards are those of a project's own page.
 *
 * Taking out the buttons and dialogs for what the controller does not take from the panel (network
 * profiles, playbook proposals, the run, budgets, role models) brought app.js back from 430 to 411 KB
 * (143 KB gzipped) and app.css from 105 to 104 KB.
 *
 * The numbers over the mesh of "All work" took app.js from 416 to 418 KB.
 *
 * The Providers page's key slots and effective reasoning pass-back took app.js from 418 to 422 KB.
 */
const BUDGETS: readonly (readonly [string, number])[] = [
  ['dist/app.js', 422 * KB],
  ['dist/login.js', 10.5 * KB],
  ['app.css', 106 * KB],
];

const problems: string[] = [];
const read = (path: string): Promise<Buffer> => readFile(join(PANEL_DIR, path));

async function filesIn(dir: string): Promise<string[]> {
  const entries = await readdir(dir, { recursive: true, withFileTypes: true });
  return entries
    .filter((e) => e.isFile())
    .map((e) => join(e.parentPath, e.name).slice(dir.length + 1).split(sep).join('/'))
    .sort();
}

async function checkFreshBuild(): Promise<void> {
  const fresh = await mkdtemp(join(tmpdir(), 'andaime-panel-'));
  try {
    await buildPanel(fresh);
    const dist = join(PANEL_DIR, 'dist');
    const want = await filesIn(fresh);
    const have = await filesIn(dist).catch((): string[] => []);
    for (const f of want) {
      if (!have.includes(f)) problems.push(`dist/${f} is missing: run npm run build`);
      else if (!(await readFile(join(fresh, f))).equals(await readFile(join(dist, f)))) {
        problems.push(`dist/${f} is stale: run npm run build`);
      }
    }
    for (const f of have) if (!want.includes(f)) problems.push(`dist/${f} is not built any more: run npm run build`);
  } finally {
    await rm(fresh, { recursive: true, force: true });
  }
}

async function checkStyles(): Promise<void> {
  if ((await read('app.css')).toString('utf8') !== (await joinStyles())) problems.push('app.css is stale: run npm run build');
  for (const f of await filesIn(join(PANEL_DIR, 'styles'))) {
    if (!STYLES.includes(f)) problems.push(`styles/${f} is not in STYLES (scripts/panel-build.ts)`);
  }
}

async function checkEmbedded(): Promise<void> {
  for (const [path] of EMBEDDED_FILES) {
    const ok = await stat(join(PANEL_DIR, path)).then((s) => s.isFile(), () => false);
    if (!ok) problems.push(`${path} is missing`);
  }
}

function fontRefs(text: string, pattern: RegExp): Set<string> {
  return new Set(Array.from(text.matchAll(pattern), (m) => m[1] ?? ''));
}

async function checkHtmlAndFonts(): Promise<void> {
  const shipped = new Set(FONTS.map(([, file]) => file));
  const css = (await read('app.css')).toString('utf8');
  const used = fontRefs(css, /url\(\/assets\/fonts\/([\w.-]+)\)/g);
  for (const f of used) if (!shipped.has(f)) problems.push(`app.css uses ${f}, which the build does not ship`);
  for (const f of shipped) if (!used.has(f)) problems.push(`the build ships ${f}, which app.css does not use`);

  const pages: readonly (readonly [string, string])[] = [
    ['index.html', '/assets/app.js'],
    ['login.html', '/assets/login.js'],
  ];
  for (const [page, script] of pages) {
    const html = (await read(page)).toString('utf8');
    if (!html.includes('<link rel="stylesheet" href="/assets/app.css">')) problems.push(`${page} does not load /assets/app.css`);
    if (!html.includes(`<script type="module" src="${script}"></script>`)) problems.push(`${page} does not load ${script} as a module`);
    if (/<script(?![^>]*\ssrc=)[^>]*>/i.test(html)) problems.push(`${page} has an inline script, which the CSP blocks`);
    if (/<style[\s>]/i.test(html) || /\sstyle\s*=/i.test(html)) problems.push(`${page} has inline styles, which the CSP blocks`);
    for (const f of fontRefs(html, /href="\/assets\/fonts\/([\w.-]+)"/g)) {
      if (!used.has(f)) problems.push(`${page} preloads ${f}, which app.css does not use`);
    }
  }
}

async function checkBudgets(): Promise<string[]> {
  const lines: string[] = [];
  for (const [path, budget] of BUDGETS) {
    const bytes = await read(path).catch(() => null);
    if (!bytes) continue;
    const gz = gzipSync(bytes, { level: 9 }).length;
    const line = `${path.padEnd(14)} ${(bytes.length / KB).toFixed(1).padStart(5)} KB (gzip ${(gz / KB).toFixed(1).padStart(4)} KB), budget ${budget / KB} KB`;
    lines.push(line);
    if (bytes.length > budget) problems.push(`${path} is ${bytes.length} bytes, over its budget of ${budget}`);
  }
  return lines;
}

await checkFreshBuild();
await checkStyles();
await checkEmbedded();
await checkHtmlAndFonts();
const sizes = await checkBudgets();
console.log(sizes.join('\n'));
if (problems.length > 0) {
  console.error(`\nverify: ${problems.length} problem(s):\n${problems.map((p) => `  - ${p}`).join('\n')}`);
  process.exitCode = 1;
} else {
  console.log('\nverify: dist/ and app.css match a fresh build; files, fonts, HTML and budgets are fine.');
}
