// `npm run build`: writes dist/. Commit the result; the Rust build embeds it.

import { join } from 'node:path';
import { PANEL_DIR, buildPanel } from './panel-build.ts';

await buildPanel(join(PANEL_DIR, 'dist'));
console.log('Built dist/.');
