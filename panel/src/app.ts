// Entry point of the panel (`/assets/app.js`). The theme comes first, before anything renders, so
// the first frame already has the right colors.

import { browserSocket } from './live.ts';
import { startPanel } from './panel.ts';
import { startTheme } from './theme.ts';

const theme = startTheme(window);

startPanel({
  win: window,
  theme,
  fetch: (input, init) => window.fetch(input, init),
  socket: browserSocket,
});
