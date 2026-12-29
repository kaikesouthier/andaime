// What the bars at the top of the page offer at the width the tab has now, which of it lies over one
// another, and whether the page can be scrolled sideways. Read at the width of a view, and again at widths between it and a phone.
async (page) => {
  const { doc, root, everything, up, short, box, seen, drawn, still } = page;
  await drawn();
  await still(600);
  const [x, y] = [scrollX, scrollY];
  scrollTo({ left: 60, top: 0, behavior: "instant" });
  const past = scrollX > 1 ? Math.round(root.scrollWidth - root.clientWidth) : 0;
  scrollTo({ left: 0, top: 0, behavior: "instant" });
  const BARS = "header, [role=banner], nav, [role=navigation]";
  // What opens a menu may also stand beside the bar.
  const OPENS = "summary, button[aria-expanded], button[aria-controls], button[aria-haspopup], [role=button][aria-expanded]";
  const above = (el) => seen(el) && box(el).top < 160 && !up(el)?.closest("main, article, section, aside, footer");
  const bars = everything().filter((el) => el.matches(BARS) && above(el));
  const offers = everything().filter((el) => el.matches("a[href], button, summary, [role=button], [role=link]") && seen(el) &&
    (bars.some((bar) => bar.contains(el)) || (el.matches(OPENS) && above(el))));
  const called = (el) => short(el.innerText) || short(el.getAttribute("aria-label")) || short(el.title) || "a button without a name";
  const range = doc.createRange();
  const inner = offers.map((el) => {
    range.selectNodeContents(el);
    return range.getBoundingClientRect();
  });
  const crossed = [];
  offers.forEach((a, n) => offers.slice(n + 1).forEach((b, m) => {
    const [r, s] = [inner[n], inner[n + 1 + m]];
    const across = Math.min(r.right, s.right) - Math.max(r.left, s.left);
    const down = Math.min(r.bottom, s.bottom) - Math.max(r.top, s.top);
    if (across > 4 && down > 4 && !a.contains(b) && !b.contains(a) && bars.some((bar) => bar.contains(a) && bar.contains(b))) {
      crossed.push([called(a), called(b)]);
    }
  }));
  scrollTo({ left: x, top: y, behavior: "instant" });
  return { past, crossed, shown: [...new Set(offers.map(called))] };
}
