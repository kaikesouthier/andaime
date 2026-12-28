// Moving between panel pages without reloading: clicks on links to panel pages are taken over
// (unless the owner asked for a new tab or window), and Back and Forward work through popstate.

import { parseRoute } from './routes.ts';

/** Whether a path is a panel page (including canonical `/p/<project>/...` routes). */
export function isPanelPath(pathname: string): boolean {
  if (pathname === '/invite' || pathname.startsWith('/invite/')) return false;
  return parseRoute(pathname).page !== null;
}

/** Calls `go` for plain clicks on links to panel pages; returns a function that stops it. */
export function interceptLinks(doc: Document, go: (url: URL) => void): () => void {
  const onClick = (ev: MouseEvent): void => {
    if (ev.defaultPrevented || ev.button !== 0 || ev.metaKey || ev.ctrlKey || ev.shiftKey || ev.altKey) return;
    const a = ev.target instanceof Element ? ev.target.closest('a') : null;
    if (!a?.hasAttribute('href') || (a.target !== '' && a.target !== '_self') || a.hasAttribute('download')) return;
    const here = new URL(doc.location.href);
    const url = new URL(a.href, here);
    if (url.origin !== here.origin || !isPanelPath(url.pathname)) return;
    // A link to a spot on this page (the skip link) is the browser's job.
    if (url.hash !== '' && url.pathname === here.pathname && url.search === here.search) return;
    ev.preventDefault();
    go(url);
  };
  doc.addEventListener('click', onClick);
  return () => {
    doc.removeEventListener('click', onClick);
  };
}
