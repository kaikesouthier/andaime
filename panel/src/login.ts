// Entry point of the sign-in page (`/assets/login.js`): the saved theme, then the form.

import { startLogin } from './login-form.ts';
import { startTheme } from './theme.ts';

startTheme(window);

startLogin({
  doc: document,
  fetch: (input, init) => window.fetch(input, init),
  go: (url) => {
    window.location.assign(url);
  },
});
