// `npm run build`: writes dist/ and app.css. Commit the result; the Rust build embeds it.

import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { PANEL_DIR, buildPanel, joinStyles } from './panel-build.ts';

await buildPanel(join(PANEL_DIR, 'dist'));
await writeFile(join(PANEL_DIR, 'app.css'), await joinStyles());
console.log('Built dist/ and app.css.');
