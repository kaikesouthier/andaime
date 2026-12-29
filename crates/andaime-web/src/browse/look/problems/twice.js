// The same things shown twice. Tells the later parts which pieces of text are in an element.
({ up, chain, style, short, box, seen, path }, { add, elements, words, FIELDS, CONTROLS, HEADS, moves, frame }) => {
  // Two neighbours that name the same things, such as a drawing of two cities and below it a list of the
  // two. What leads to the parts below it, a form and something that moves may repeat them.
  const held = new Map();
  for (const p of [...words.map((t) => ({ ...t, size: parseFloat(style(t.el).fontSize) })),
    ...elements.filter((el) => el.localName === "text" && el.ownerSVGElement && seen(el))
      .map((el) => ({ el, words: el.textContent.replace(/\s+/g, " ").trim(), size: box(el).height / 1.2 }))]) {
    for (const a of chain(p.el)) {
      if (held.has(a)) held.get(a).push(p);
      else held.set(a, [p]);
    }
  }
  const twice = [];
  for (const [el, mine] of held) {
    let next = el.nextElementSibling;
    while (next && !seen(next)) next = next.nextElementSibling;
    const its = held.get(next) || [];
    const [few, many] = mine.length <= its.length ? [mine, its] : [its, mine];
    const names = [...new Set(few.map((p) => p.words))];
    if (names.length < 2 || names.length > 12 || few.some((p) => p.size < 16 || (p.words.match(/\p{L}/gu) || []).length < 3)) continue;
    const others = new Set(many.filter((p) => !p.el.matches("strong, b, em, mark, code")).map((p) => p.words));
    if (names.some((n) => !others.has(n)) || few.some((p) => p.el.closest(CONTROLS)) || frame(el) || el.closest("table, form")) continue;
    if ([el, next, up(el)].some((e) => e && moves(e)) || [el, next].some((e) => e.querySelector(FIELDS))) continue;
    twice.push(`\`${path(el)}\` and \`${path(next)}\` right after it both show ${names.slice(0, 3).map((n) => `"${short(n)}"`).join(", ")}` +
      `${names.length > 3 ? " and more" : ""}: show each of them once`);
  }
  // A heading, and below it a text that begins by saying the same: "No backups yet", "No backups yet. They run ...".
  for (const head of elements.filter((el) => el.matches(HEADS) && seen(el))) {
    let next = head.nextElementSibling;
    while (next && !seen(next)) next = next.nextElementSibling;
    if (!next || next.matches(`${HEADS}, ${CONTROLS}`)) continue;
    // A drawing has no text of its own.
    const plain = (el) => (el.innerText ?? "").replace(/\s+/g, " ").trim();
    const title = plain(head).replace(/[.!?:…]+$/, "");
    const text = plain(next);
    if (!/\p{L}{2,}\s.*\p{L}{2,}/u.test(title) || text.slice(0, title.length).toLowerCase() !== title.toLowerCase()) continue;
    if (!/^(?:[.!?:…]|$)/.test(text.slice(title.length))) continue;
    twice.push(`\`${path(next)}\` begins with the words of the heading above it, "${short(title)}": leave them out there`);
  }
  // The bar at the top a second time: what was put into the frame of the page had a frame of its own already. Two bars
  // are the same when the same words lead to the same places in both.
  const bars = elements.filter((el) => el.matches("header, [role=banner]") && seen(el));
  const leads = new Map();
  for (const bar of bars.filter((el) => !bars.some((other) => other !== el && other.contains(el)))) {
    const links = new Set([...bar.querySelectorAll("a[href]")].filter(seen).map((a) => `${a.innerText.trim()} ${a.href}`));
    const all = [...links].join("\n");
    if (links.size > 1) leads.set(all, [...(leads.get(all) || []), bar]);
  }
  for (const [first, second] of [...leads.values()].filter((same) => same.length > 1)) {
    twice.push(`the bar \`${path(first)}\` stands on the page a second time, as \`${path(second)}\`: a page with a frame of its ` +
      "own was put into the frame. Put only its content there");
  }
  add("shown_twice", twice, (t) => t);

  /** The pieces of text in `el`, without those of a drawing. */
  const said = (el) => (held.get(el) || []).filter((p) => p.boxes);

  return { said };
}
