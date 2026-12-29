// The ways through a site: the groups of its menu, two links to one place, and the bars at its top.
(
  { up, chain, style, short, box, seen, pinned, path, name },
  { touch, found, add, by, elements, wide, controls, offNow, paints, control, card },
  { said },
) => {
  // --- Groups of a menu that look like entries ---------------------------------------------------------
  // The groups of a menu at the side, in letters a little larger than what is in them, no bolder, and as near to the
  // entries above as to their own. Much larger ones, or some room above them, make a heading.
  const loud = [];
  for (const el of elements) {
    if (!el.matches("nav, [role=navigation]") || !seen(el) || box(el).width > 400 || (wide < 700 && !pinned(el))) continue;
    const mine = said(el);
    const entries = mine.filter((p) => control(p.el));
    const [usual] = by(entries, (p) => `${p.size} ${style(p.el).fontWeight}`).sort((a, b) => b.length - a.length);
    if (!usual || usual.length < 3 || entries.some((p, i) => i && p.boxes[0].top < entries[i - 1].boxes[0].bottom - 2)) continue;
    const [size, weight] = [usual[0].size, Number(style(usual[0].el).fontWeight)];
    const heads = mine.filter((p, i) => {
      const [before, after] = [mine[i - 1], mine[i + 1]];
      if (!before || !after || control(p.el) || !control(before.el) || !control(after.el)) return false;
      const [above, under] = [p.boxes[0].top - before.boxes.at(-1).bottom, after.boxes[0].top - p.boxes.at(-1).bottom];
      return under > -4 && above <= under + 4 && p.size >= size + 1.5 && p.size < size * 1.25 && Number(style(p.el).fontWeight) <= weight;
    });
    if (heads.length > 1) loud.push({ el, heads, size });
  }
  add("plain_heading", loud, ({ el, heads, size }) => `the names of the groups in the menu \`${path(el)}\` ` +
    `(${heads.slice(0, 3).map((p) => `"${short(p.words, 24)}"`).join(", ")}) are a little larger than its entries, ${heads[0].size} px over ` +
    `${size} px, no bolder, and as near to the entries above as to their own: they look like entries out of place, not like headings`);

  // --- One action, two controls -----------------------------------------------------------------------
  // Two links next to each other that lead to the same address: a visitor wonders what the difference
  // is. A row or a card of a list may well have its name and a button lead to the same place.
  const REPEATS = "nav, [role=navigation], [role=menu], table, [role=table], [role=grid], [role=row], li, article, p, h1, h2, h3, h4, h5, h6";
  const repeated = (el) => [el, el.parentElement].some((e) => e && e.className && e.parentElement &&
    [...e.parentElement.children].some((o) => o !== e && o.tagName === e.tagName && o.className === e.className));
  const acts = controls.filter((el) => el.matches("a[href]") && /^https?:/.test(el.href) && !/^#/.test(el.getAttribute("href")) &&
    el.innerText.trim() && !el.closest(REPEATS) && !offNow(el));
  const twins = [];
  // The parent of what stands at the top of a shadow tree is no element.
  for (const group of by(acts, (el) => el.parentElement ?? up(el))) {
    if (group.length < 2 || repeated(group[0].parentElement ?? up(group[0]))) continue;
    group.forEach((a, i) => {
      const b = group.slice(i + 1).find((o) => o.href === a.href && [a, o].some((e) => paints(e) || card(e)));
      if (!b) return;
      const [x, y] = [box(a), box(b)];
      const apart = Math.max(x.left - y.right, y.left - x.right, x.top - y.bottom, y.top - x.bottom);
      if (apart <= 48) twins.push({ a, b, to: a.href.replace(location.origin, "") });
    });
  }
  add("twin_actions", twins, ({ a, b, to }) =>
    `${name(a)} and ${name(b)} stand next to each other and both lead to ${short(to, 60)}: keep one of them`);

  // --- Bars that fill a phone --------------------------------------------------------------------------
  if (touch) {
    // The bars at the top, one under the other: the header, and a navigation that stands below it.
    const bars = elements.filter((el) => el.matches("header, [role=banner], nav, [role=navigation]") && seen(el) &&
      !up(el)?.closest("main, article, section, aside, footer, header, [role=banner]") &&
      // The way back to the pages above is one short line, not a bar.
      !/breadcrumb/i.test(`${el.className} ${el.id} ${el.getAttribute("aria-label")}`) && !el.querySelector(":scope > ol") &&
      ![...chain(el)].some((a) => /fixed|absolute/.test(style(a).position) && box(a).height > innerHeight / 2))
      .map((el) => ({ el, b: box(el) })).sort((m, n) => m.b.top - n.b.top);
    let end = 0;
    const top = [];
    for (const bar of bars) {
      if (bar.b.top > end + 8) break;
      end = Math.max(end, bar.b.bottom);
      top.push(bar.el);
    }
    // What says the page's own title there is more than a header.
    const goes = top.reduce((sum, el) => sum + el.querySelectorAll("a[href]").length, 0);
    if (end > innerHeight / 4 && goes > 1 && !top.some((el) => el.querySelector("h1"))) {
      const who = top.length > 1 ? `the bars \`${top.map(path).join("` and `")}\` take` : `the header \`${path(top[0])}\` takes`;
      const text = `${who} ${Math.round(end)} of the first ${innerHeight} px on a phone: keep one row, and put the rest into its menu`;
      found.push({ kind: "tall_header", text, count: 1 });
    }
  }
}
