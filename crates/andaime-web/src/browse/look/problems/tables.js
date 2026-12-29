// Tables on a screen that is too narrow for them.
({ doc, root, chain, style, short, box, seen, path }, { add, elements, words, inside }) => {
  // Columns that only come into sight when somebody finds out that the table scrolls sideways.
  const partly = [];
  for (const table of elements) {
    if (!table.matches("table, [role=table], [role=grid]") || !seen(table)) continue;
    const port = [...chain(table)].find((a) => /auto|scroll/.test(style(a).overflowX));
    if (!port || port === doc.body || port === root || port.scrollWidth - port.clientWidth < 8) continue;
    const row = [...table.querySelectorAll("tr, [role=row]")].find(seen);
    const cells = row ? [...row.querySelectorAll("th, td, [role=columnheader], [role=cell], [role=gridcell]")] : [];
    const b = box(port);
    const lost = cells.filter((c) => box(c).right > b.right + 3 && c.innerText.trim());
    if (cells.length > 1 && lost.length) partly.push({ port, lost, of: cells.length });
  }
  add("hidden_columns", partly, ({ port, lost, of }) => {
    const which = lost.slice(0, 3).map((c) => `"${short(c.innerText, 24)}"`).join(", ") + (lost.length > 3 ? ", …" : "");
    return `${lost.length} of the ${of} columns of the table in \`${path(port)}\` are cut off or out of sight (${which}) until ` +
      "someone scrolls it sideways: show fewer here, or every row as a card";
  });

  // A table whose cells stand one below the other on a narrow screen, where nothing says any more
  // which column a value is from.
  const nameless = [];
  for (const table of elements) {
    if (!table.matches("table, [role=table], [role=grid]") || !seen(table)) continue;
    const rows = [...table.querySelectorAll("tr, [role=row]")].map((r) => [...r.querySelectorAll("th, td, [role=columnheader], [role=rowheader], [role=cell], [role=gridcell]")]);
    const names = (rows[0] || []).filter((c) => c.matches("th, [role=columnheader]") || c.closest("thead")).map((c) => c.textContent.trim());
    if (names.filter(Boolean).length < 2 || words.some((t) => rows[0].some((c) => inside(t.el, c)))) continue;
    const row = rows.slice(1).find((cells) => cells.length === names.length && cells.length > 2 && cells.every(seen));
    if (!row || !row.every((c, i) => !i || box(c).top >= box(row[i - 1]).bottom - 2)) continue;
    const told = (c, i) => c.textContent.includes(names[i]) || c.hasAttribute("aria-label") ||
      ["::before", "::after"].some((which) => /[^"'\s]/.test(getComputedStyle(c, which).content.replace(/^(none|normal)$/, "")));
    const mute = row.findIndex((c, i) => i > 0 && names[i] && !told(c, i));
    if (mute > 0) nameless.push({ table, cell: row[mute], names: names.slice(1).filter(Boolean) });
  }
  add("nameless_cells", nameless, ({ table, cell, names }) =>
    `in the table \`${path(table)}\` a cell says "${short(cell.innerText, 24)}" and nothing says for which of ` +
      `${names.slice(0, 4).map((n) => `"${short(n, 24)}"`).join(", ")}: its row of column names is hidden at this width. ` +
      "Write the name into every cell (`td::before` with a `data-label`), or keep that row");
}
