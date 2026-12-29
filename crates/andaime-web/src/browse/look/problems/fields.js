// Fields that lost each other, and values that do not say what they are of.
({ style, box, seen, path, name }, { add, by, elements, FIELDS, CONTROLS, TICKS, inside, ends }, { solid, said }) => {
  // --- Fields far apart ------------------------------------------------------------------------------------
  const spread = [];
  for (const el of elements) {
    if (!el.matches("form, section, fieldset") || !seen(el) || el.querySelector("form, section, fieldset")) continue;
    const fields = [...el.querySelectorAll(FIELDS)].filter((f) => seen(f) && !f.matches(TICKS)).sort((a, b) => box(a).top - box(b).top);
    if (fields.length < 2) continue;
    const things = solid.filter((s) => inside(s.el, el)).map((s) => s.r)
      .concat(elements.filter((e) => e !== el && inside(e, el) &&
        (style(e).backgroundImage !== "none" || ["Top", "Bottom"].some((side) => ends(e, side)))).map(box));
    fields.slice(1).some((next, i) => {
      const [from, to] = [box(fields[i]).bottom, box(next).top];
      if (Math.abs(box(next).left - box(fields[i]).left) > 4) return false;
      let [at, empty] = [from, 0];
      for (const r of things.filter((r) => r.bottom > from && r.top < to).sort((a, b) => a.top - b.top)) {
        empty = Math.max(empty, r.top - at);
        at = Math.max(at, r.bottom);
      }
      empty = Math.round(Math.max(empty, to - at));
      return empty > 96 && spread.push(`${empty} px lie empty between ${name(fields[i])} and ${name(next)}, two fields of ` +
        `\`${path(el)}\`: they no longer look as if they belonged together`);
    });
  }
  add("far_apart", spread, (s) => s);

  // --- Values and names -------------------------------------------------------------------------------------
  // "2 vCPU", "4 GB", "40 GB", one below the other: which of the two is the memory?
  const SIZE = /^(\d[\d.,]*)\s?([KMGTP]i?B)$/;
  const riddles = [];
  for (const el of elements) {
    if (!el.matches("ul, div") || el.children.length < 3 || !seen(el) || el.closest(`table, dl, ${CONTROLS}`)) continue;
    const rows = [...el.children].filter(seen);
    if (!rows.every((r) => said(r).length === 1 && !r.querySelector("svg, img, i") && !r.matches(`[title], [aria-label], ${CONTROLS}`)) ||
      !rows.slice(1).every((r, i) => box(r).top >= box(rows[i]).bottom - 2)) continue;
    const drawnName = (r) => ["::before", "::after"].some((w) => /\p{L}{2}/u.test(getComputedStyle(r, w).content.replace(/^(none|normal|counter.*)$/, "")));
    const bare = rows.filter((r) => !drawnName(r)).map((r) => said(r)[0].words);
    const amounts = bare.map((w) => SIZE.exec(w)).filter(Boolean);
    const twins = amounts.filter((a) => amounts.some((b) => b !== a && b[2] === a[2] && b[1] !== a[1]));
    // A choice of sizes has only sizes in it.
    if (twins.length === 2 && bare.length > amounts.length) riddles.push({ el, twins: twins.map((a) => a[0]) });
  }
  add("nameless_cells", by(riddles, (r) => `${r.el.tagName} ${r.el.className}`), ([{ el, twins: [one, other] }, ...more]) =>
    `"${one}" and "${other}" stand below each other in \`${path(el)}\`${more.length ? ` and in ${more.length} more like it` : ""}, ` +
      "and nothing says what each of them is of");
}
