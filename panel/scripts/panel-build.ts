// How the panel is built: esbuild bundles the two entry points into minified ES2022 modules, the
// self-hosted fonts are copied next to them, and app.css is joined from its parts. The Rust build
// embeds the result (see EMBEDDED_FILES), so it is committed and needs no Node to build Andaime.

import { build } from 'esbuild';
import { copyFile, mkdir, readFile, rm } from 'node:fs/promises';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

/** The panel directory. */
export const PANEL_DIR = fileURLToPath(new URL('..', import.meta.url));

const FONTSOURCE = join(PANEL_DIR, 'node_modules', '@fontsource');

/** The font files app.css uses, as `[package, file]`. */
export const FONTS: readonly (readonly [string, string])[] = [
  ['schibsted-grotesk', 'schibsted-grotesk-latin-400-normal.woff2'],
  ['schibsted-grotesk', 'schibsted-grotesk-latin-500-normal.woff2'],
  ['schibsted-grotesk', 'schibsted-grotesk-latin-600-normal.woff2'],
  ['schibsted-grotesk', 'schibsted-grotesk-latin-700-normal.woff2'],
  ['jetbrains-mono', 'jetbrains-mono-latin-400-normal.woff2'],
  ['jetbrains-mono', 'jetbrains-mono-latin-500-normal.woff2'],
];

/** The fonts' licenses (SIL OFL 1.1), which must travel with the fonts. */
export const FONT_LICENSES: readonly (readonly [string, string])[] = [
  ['schibsted-grotesk', 'schibsted-grotesk-OFL.txt'],
  ['jetbrains-mono', 'jetbrains-mono-OFL.txt'],
];

/** The parts of app.css in `styles/`, by part of the page, in the order they are joined in: of two
 * rules that weigh the same, the later one wins. */
export const STYLES: readonly string[] = [
  'base.css',
  'shell.css',
  'page.css',
  'overview.css',
  'results.css',
  'mesh.css',
  'panels.css',
  'desk.css',
  'all.css',
  'outcomes.css',
  'lists.css',
  'agents.css',
  'tasks.css',
  'dialogs.css',
  'loading.css',
  'toasts.css',
  'login.css',
  'motion.css',
  'network.css',
  'playbooks.css',
  'skills.css',
  'markdown.css',
  'settings.css',
  'fleet.css',
  'providers.css',
  'windows.css',
  'projects.css',
];

/** Every file the controller embeds: path in panel/ → URL path. */
export const EMBEDDED_FILES: readonly (readonly [string, string])[] = [
  ['index.html', '/ (and every page path)'],
  ['login.html', '/login'],
  ['app.css', '/assets/app.css'],
  ['dist/app.js', '/assets/app.js'],
  ['dist/login.js', '/assets/login.js'],
  ['favicon.svg', '/favicon.svg'],
  ...FONTS.map(([, file]) => [`dist/fonts/${file}`, `/assets/fonts/${file}`] as const),
  ...FONT_LICENSES.map(([, file]) => [`dist/fonts/${file}`, `/assets/fonts/${file}`] as const),
];

/** The text of app.css. */
export async function joinStyles(): Promise<string> {
  const parts = await Promise.all(STYLES.map((file) => readFile(join(PANEL_DIR, 'styles', file), 'utf8')));
  return ['/* Joined from styles/ by `npm run build`: change it there. */\n', ...parts].join('\n');
}

/** Builds the bundles and copies the fonts into `outDir` (emptied first). */
export async function buildPanel(outDir: string): Promise<void> {
  await rm(outDir, { recursive: true, force: true });
  await mkdir(join(outDir, 'fonts'), { recursive: true });
  await build({
    absWorkingDir: PANEL_DIR,
    entryPoints: { app: 'src/app.ts', login: 'src/login.ts' },
    outdir: outDir,
    bundle: true,
    format: 'esm',
    platform: 'browser',
    target: 'es2022',
    minify: true,
    sourcemap: false,
    legalComments: 'none',
    charset: 'utf8',
    logLevel: 'warning',
  });
  await Promise.all([
    ...FONTS.map(([pkg, file]) => copyFile(join(FONTSOURCE, pkg, 'files', file), join(outDir, 'fonts', file))),
    ...FONT_LICENSES.map(([pkg, file]) => copyFile(join(FONTSOURCE, pkg, 'LICENSE'), join(outDir, 'fonts', file))),
  ]);
}
