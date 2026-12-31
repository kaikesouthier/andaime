// Measures what is wrong with a page, for `look`. Every finding must be true: a false alarm costs
// an agent more than a missed problem, so whatever cannot be known for sure is left out. Runs
// after the picture was taken: it scrolls, and lets every element be hit.
//
// Each part is a function in a file of its own. It gets the page (`page.js`), what all parts share (`core.js`,
// `colors.js`, `boxes.js`) and what earlier parts found, and adds its findings. The report keeps their order.
(parts) => async (page, { touch, asked }) => {
  const { doc, scrollTo } = page;
  scrollTo(0);
  // Decorations that let clicks through would be missing from what lies at a point.
  const hits = new CSSStyleSheet();
  hits.replaceSync("*, *::before, *::after { pointer-events: auto !important; }");
  doc.adoptedStyleSheets = [...doc.adoptedStyleSheets, hits];

  const core = { touch, asked, ...parts.core(page) };
  Object.assign(core, parts.colors(page, core));
  Object.assign(core, parts.boxes(page, core));

  const { past, cutsPage } = parts.screen(page, core);
  parts.price(page, core);
  parts.cut(page, core, { past, cutsPage });
  parts.tables(page, core);
  parts.broken_words(page, core);
  parts.overlap(page, core);
  parts.pictures(page, core);
  parts.words(page, core);
  parts.browser_look(page, core);
  parts.room(page, core);
  const { solid } = parts.cards(page, core);
  parts.card_rows(page, core);
  parts.sections(page, core, { solid });
  const { said } = parts.twice(page, core);
  parts.alignment(page, core, { said });
  parts.actions(page, core, { said });
  parts.fields(page, core, { solid, said });
  parts.navigation(page, core, { said });
  parts.contrast(page, core);
  parts.controls(page, core);
  const { links } = parts.links(page, core);
  parts.reading(page, core);
  const { boxed } = parts.neighbours(page, core, { solid, said });
  parts.lines(page, core, { said });
  parts.misplaced(page, core, { said, boxed });
  parts.errors(page, core, { said, boxed });

  doc.adoptedStyleSheets = doc.adoptedStyleSheets.filter((s) => s !== hits);
  scrollTo(0);
  return {
    title: doc.title,
    found: core.found,
    links: [...links].slice(0, 300).map(([to, from]) => ({ to, from })),
  };
}
