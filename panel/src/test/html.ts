// Puts one of the panel's HTML pages into jsdom's document (scripts do not run).

import indexHtml from '../../index.html?raw';
import loginHtml from '../../login.html?raw';

export function loadPage(which: 'index' | 'login'): void {
  const doc = new DOMParser().parseFromString(which === 'index' ? indexHtml : loginHtml, 'text/html');
  document.documentElement.lang = doc.documentElement.lang;
  document.documentElement.className = '';
  document.title = doc.title;
  document.body.innerHTML = doc.body.innerHTML;
}
