// What looks as the browser draws it by itself, or as plain text: a style that is missing or was lost.
({ doc, style, short, box, seen, path, name }, { found, add, elements, words, controls, CONTROLS, TICKS, offNow, inside, at, OWN }) => {
  const sheets = doc.styleSheets.length + doc.adoptedStyleSheets.length - 1;
  if (!sheets && words.length && !doc.querySelector("[style]")) {
    found.push({ kind: "unstyled", text: "no style sheet applies to this page", count: 1 });
  }
  const untouched = controls.filter((el) => {
    const tag = el.matches("input[type=submit], input[type=button], input[type=reset]") ? "BUTTON" : el.tagName;
    const mine = OWN[tag];
    if (!mine || el.matches(TICKS)) return false;
    const s = style(el);
    return s.appearance !== "none" && s.backgroundColor === mine.back && s.borderTopStyle === mine.border &&
      s.borderTopWidth === mine.width && s.borderTopColor === mine.edge && s.borderTopLeftRadius === mine.round;
  });
  untouched.push(...elements.filter((el) => {
    if (el.tagName !== "FIELDSET" || !seen(el)) return false;
    const [s, mine] = [style(el), OWN.FIELDSET];
    return s.borderTopStyle === mine.border && s.borderTopWidth === mine.width && s.borderTopColor === mine.edge;
  }));
  add("unstyled", untouched, (el) => `${name(el)} has the browser's default look`);
  // A slider, a tick or a bar of progress is drawn in the browser's own blue until the page names a color for it.
  const drawnBlue = elements.filter((el) => {
    if (!el.matches("input:is([type=range], [type=checkbox]:checked, [type=radio]:checked), progress") || offNow(el) || !seen(el)) return false;
    if (style(el).appearance === "none" || style(el).accentColor !== "auto") return false;
    const r = box(el);
    return at(r.left + r.width / 2, r.top + r.height / 2, el)?.[0] === el;
  });
  add("unstyled", drawnBlue, (el) => `\`${path(el)}\` is drawn in the browser's own blue: give it a color of the page with \`accent-color\``);
  // The way to a page, "Home / Prices", as the list the browser makes of it.
  const PATHS = /breadcrumb|kruimel|trilha|migalha|brotkr|fil d.ariane|migas de pan/i;
  const listed = elements.filter((el) => el.matches("nav, ol, [role=navigation]") && !el.querySelector("nav") &&
    PATHS.test(`${el.getAttribute("aria-label") ?? ""} ${el.getAttribute("class") ?? ""}`) &&
    !(el.localName === "ol" && el.closest("nav") && PATHS.test(el.closest("nav").getAttribute("aria-label") ?? "")));
  const numbered = listed.filter((el) => {
    const parts = [...el.querySelectorAll("ol > li")].filter(seen);
    return parts.length > 1 && parts.every((li) => style(li).display === "list-item" && style(li).listStyleType === "decimal") &&
      parts.slice(1).every((li, i) => box(li).top >= box(parts[i]).bottom - 2);
  });
  add("unstyled", numbered, (el) => `\`${path(el)}\` shows the way to this page as a numbered list, one below the other: put it in one ` +
    "line, without the numbers");
  const indented = elements.filter((el) => /^(DD|FIGURE)$/.test(el.tagName) && style(el).marginInlineStart === "40px" && seen(el));
  add("unstyled", indented, (el) => `${name(el)} is still 40 px to the side, where the browser puts every ${el.tagName.toLowerCase()} by itself`);
  // A heading that lost its style: nothing tells it from the text around it.
  const drawnAs = (s) => `${s.fontSize}|${s.fontWeight}|${s.color}|${s.fontFamily.split(",")[0]}`;
  const weigh = new Map();
  for (const t of words) {
    if (!t.el.closest("p, li, dd") || t.el.closest(`${CONTROLS}, nav, footer, h1, h2, h3, h4`)) continue;
    const s = style(t.el);
    const key = drawnAs(s);
    weigh.set(key, (weigh.get(key) || 0) + t.words.length);
  }
  const kindsOfText = new Set([...weigh].filter(([, letters]) => letters >= 40).map(([key]) => key));
  const plainHeads = words.filter((t) => {
    const head = t.el.closest("h1, h2, h3");
    if (!head || head.closest(CONTROLS) || head.querySelector(CONTROLS)) return false;
    const s = style(t.el);
    if (s.textTransform !== "none" || s.fontStyle !== "normal") return false;
    return kindsOfText.has(drawnAs(s));
  });
  add("plain_heading", [...new Set(plainHeads.map((t) => t.el.closest("h1, h2, h3")))], (el) =>
    `${name(el)} is a heading in the size, weight and color of plain text`);
  // A font only some visitors have: the page names it, but brings no file for it.
  const EVERYWHERE = new RegExp("^(-apple-system|blinkmacsystemfont|system-ui|ui-.*|serif|sans-serif|monospace|cursive|fantasy|math|emoji|" +
    "segoe.*|roboto.*|helvetica.*|arial.*|sf .*|san francisco|menlo|monaco|consolas|courier.*|georgia|times.*|cambria.*|calibri|candara|" +
    "verdana|tahoma|trebuchet.*|palatino.*|book antiqua|ubuntu.*|cantarell|oxygen.*|noto.*|liberation.*|dejavu.*|cascadia.*|avenir.*|" +
    "charter|iowan.*|optima|futura|gill sans.*|lucida.*|droid.*|apple.*|impact|garamond|baskerville|didot|rockwell|seravek|inherit|initial)$", "i");
  const plainName = (family) => family.trim().replace(/^["']|["']$/g, "");
  const brought = new Map();
  for (const f of doc.fonts) brought.set(plainName(f.family).toLowerCase(), f.status === "error" ? "error" : brought.get(plainName(f.family).toLowerCase()) || "ok");
  const missing = new Map();
  for (const t of words) {
    const [first, ...rest] = style(t.el).fontFamily.split(",").map(plainName);
    const state = brought.get(first.toLowerCase());
    // A list of fonts that computers come with is a choice: whoever has the first one sees that.
    const chosen = EVERYWHERE.test(first) || rest.some((f) => EVERYWHERE.test(f) && !/^(system-ui|ui-.*|.*serif|monospace)$/i.test(f));
    if (state === "ok" || (!state && chosen)) continue;
    if (!missing.has(first)) missing.set(first, { first, state, els: new Set() });
    missing.get(first).els.add(t.el);
  }
  add("missing_font", [...missing.values()], ({ first, state, els }) => `the font "${short(first)}" ` +
    `${state ? "did not load" : "is named first, but the page brings no file for it"}: ${name([...els][0])}` +
    `${els.size > 1 ? ` and ${els.size - 1} more` : ""} show${els.size > 1 ? "" : "s"} in another one`);
  // Buttons and fields do not take over the page's font by themselves.
  const firstFont = (family) => plainName(family.split(",")[0]).toLowerCase();
  const spoken = new Map();
  for (const t of words) {
    if (t.el.closest(CONTROLS)) continue;
    const family = style(t.el).fontFamily;
    spoken.set(family, (spoken.get(family) || 0) + t.words.length);
  }
  const [pageFont] = [...spoken].sort((a, b) => b[1] - a[1])[0] || [];
  const ownFont = !pageFont ? [] : controls.filter((el) => {
    const mine = OWN[el.tagName];
    if (!mine || firstFont(mine.font) === firstFont(pageFont) || untouched.includes(el) || el.matches(TICKS)) return false;
    // A button that shows only an icon has no letters in any font.
    const shown = el.tagName === "BUTTON" ? words.filter((t) => inside(t.el, el)).map((t) => t.el) : (el.value || el.placeholder) ? [el] : [];
    return shown.some((s) => style(s).fontFamily === mine.font);
  });
  add("unstyled", ownFont.length ? [ownFont] : [], (els) => `${name(els[0])}${els.length > 1 ? ` and ${els.length - 1} more` : ""} ` +
    `${els.length > 1 ? "are" : "is"} in the browser's own font for controls, not in the page's (${short(plainName(pageFont.split(",")[0]))}): ` +
    "set `font: inherit` for buttons and fields");
  const blue = controls.filter((el) => el.tagName === "A" && el.innerText.trim() && style(el).color === OWN.link);
  add("default_link", blue, (el) => `${name(el)} is in the browser's default link color`);
}
