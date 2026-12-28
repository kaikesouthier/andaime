// Gets a loaded page ready to be looked at, the way a visitor does: fonts arrive, placeholders give
// way to what they stand for (for `patience` milliseconds at most), the page is scrolled once from
// top to bottom (which loads its lazy pictures and plays what appears on the way), and its
// animations end. Says how much the layout jumped while it loaded, how much more there is to see
// inside a part that scrolls by itself, and what still says that the page is loading.
async (page, { patience }) => {
  const { doc, root, chain, style, box, name, sleep, drawn, still, loading, scrollTo } = page;
  await Promise.race([doc.fonts.ready, sleep(3000)]);
  const patient = performance.now() + patience;
  // What is further down may wait to be scrolled to.
  while (performance.now() < patient && loading(innerHeight)) await sleep(100);

  // Before anything here scrolls: what moves from now on is not the page's doing.
  let moved = 0;
  let most = null;
  const jumps = new PerformanceObserver((list) => {
    for (const jump of list.getEntries()) {
      if (jump.hadRecentInput) continue;
      moved += jump.value;
      if (!most || jump.value > most.value) most = jump;
    }
  });
  jumps.observe({ type: "layout-shift", buffered: true });
  await drawn();
  await sleep(30);
  jumps.disconnect();
  const pushed = (most?.sources || []).filter((s) => s.node instanceof Element && s.node.isConnected)
    .map((s) => ({ el: s.node, by: Math.round(Math.abs(s.currentRect.top - s.previousRect.top)) }))
    .sort((a, b) => b.by - a.by)[0];

  const until = performance.now() + 5000;
  const bottom = Math.min((doc.scrollingElement || root).scrollHeight, 20000);
  for (let top = 0; top < bottom && performance.now() < until; top += Math.max(200, innerHeight * 0.8)) {
    scrollTo(top);
    await drawn();
    await sleep(40);
  }
  const eager = () => [...doc.images].some((i) => !i.complete && i.loading !== "lazy");
  const lazy = () => [...doc.images].some((i) => !i.complete && box(i).top < bottom);
  for (const end = performance.now() + 3000; performance.now() < end && (eager() || lazy()); ) await sleep(50);
  scrollTo(0);
  while (performance.now() < patient && loading()) await sleep(100);
  const waiting = loading();
  await drawn();
  await still(1500);

  // An app whose page stands still while its main part scrolls: how far that part goes on.
  let inside = 0;
  if ((doc.scrollingElement || root).scrollHeight <= innerHeight + 1) {
    const middle = doc.elementFromPoint(innerWidth / 2, innerHeight / 2);
    for (const el of middle ? chain(middle) : []) {
      if (el === doc.body || el === root) break;
      const more = el.scrollHeight - el.clientHeight;
      const wide = el.clientWidth > innerWidth * 0.5 && el.clientHeight > innerHeight * 0.5;
      if (wide && more > 40 && /auto|scroll/.test(style(el).overflowY)) inside = Math.max(inside, more);
    }
  }
  return {
    moved: Math.round(moved * 100) / 100,
    pushed: pushed && pushed.by > 0 ? `${name(pushed.el)} moved by ${pushed.by} px` : "",
    inside: Math.round(inside),
    waiting: waiting ? name(waiting) : "",
  };
}
