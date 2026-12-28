// Measures what is wrong with a page, for `look`. Every finding must be true: a false alarm costs
// an agent more than a missed problem, so whatever cannot be known for sure is left out. Runs
// after the picture was taken: it scrolls, and lets every element be hit.
async (page, { touch, asked }) => {
  const { doc, root, everything, up, chain, style, short, box, seen, pin, pinned, texts, path, name, scrollTo } = page;
  scrollTo(0);
  const found = [];
  /** One line per kind: `say` about the first few of `items`, and how many more there are. */
  const add = (kind, items, say) => {
    if (!items.length) return;
    const shown = items.slice(0, 3).map(say).join("; ");
    const more = items.length > 3 ? `; and ${items.length - 3} more like this` : "";
    found.push({ kind, text: shown + more, count: items.length });
  };
  const by = (items, key) => {
    const groups = new Map();
    for (const item of items) {
      const k = key(item);
      if (groups.has(k)) groups.get(k).push(item);
      else groups.set(k, [item]);
    }
    return [...groups.values()];
  };

  // Decorations that let clicks through would be missing from what lies at a point.
  const hits = new CSSStyleSheet();
  hits.replaceSync("*, *::before, *::after { pointer-events: auto !important; }");
  doc.adoptedStyleSheets = [...doc.adoptedStyleSheets, hits];

  const elements = everything();
  const words = texts();
  const wide = root.clientWidth;
  const FIELDS = "input:not([type=hidden]), select, textarea";
  const ROLES = ["button", "link", "tab", "menuitem", "checkbox", "radio", "switch", "option"];
  const CONTROLS = `a[href], button, ${FIELDS}, summary, ${ROLES.map((r) => `[role=${r}]`).join(", ")}`;
  const controls = elements.filter((el) => el.matches(CONTROLS) && seen(el));
  const CODE = "pre, code, samp, kbd, [contenteditable]";
  const offNow = (el) => el.closest(":disabled, [aria-disabled=true]") !== null;

  /** What lies at a point of the page, topmost first; `null` when the page cannot be scrolled there. */
  const at = (x, y, el) => {
    if (pinned(el)) {
      if (scrollY > 0) scrollTo(0); // its place on the page is known for the top only
    } else if (y - scrollY < innerHeight * 0.2 || y - scrollY > innerHeight * 0.8) {
      scrollTo(Math.max(0, y - innerHeight / 2));
    }
    const [vx, vy] = [x - scrollX, y - scrollY];
    if (vx < 0 || vy < 0 || vx >= innerWidth || vy >= innerHeight) return null;
    const tree = el.getRootNode();
    return (tree instanceof ShadowRoot ? tree : doc).elementsFromPoint(vx, vy);
  };

  // --- Colors -----------------------------------------------------------------------------------
  const pixel = new OffscreenCanvas(1, 1).getContext("2d", { willReadFrequently: true });
  const colors = new Map();
  /** Any CSS color as red, green, blue (0 to 255) and opacity (0 to 1). */
  const rgba = (css) => {
    let c = colors.get(css);
    if (!c) {
      pixel.clearRect(0, 0, 1, 1);
      pixel.fillStyle = "#000";
      pixel.fillStyle = css;
      pixel.fillRect(0, 0, 1, 1);
      const [r, g, b, a] = pixel.getImageData(0, 0, 1, 1).data;
      const exact = /^rgba?\(([\d.]+), ([\d.]+), ([\d.]+)(?:, ([\d.]+))?\)$/.exec(css);
      c = exact ? [+exact[1], +exact[2], +exact[3], exact[4] === undefined ? 1 : +exact[4]] : [r, g, b, a / 255];
      colors.set(css, c);
    }
    return c;
  };
  const over = (top, below) => {
    const a = top[3] + below[3] * (1 - top[3]);
    if (a === 0) return [0, 0, 0, 0];
    const mix = (i) => (top[i] * top[3] + below[i] * below[3] * (1 - top[3])) / a;
    return [mix(0), mix(1), mix(2), a];
  };
  const light = ([r, g, b]) => {
    const part = (v) => (v / 255 <= 0.04045 ? v / 255 / 12.92 : ((v / 255 + 0.055) / 1.055) ** 2.4);
    return 0.2126 * part(r) + 0.7152 * part(g) + 0.0722 * part(b);
  };
  const ratio = (a, b) => {
    const [x, y] = [light(a), light(b)].sort((m, n) => n - m);
    return (x + 0.05) / (y + 0.05);
  };
  const hex = (c) => `#${c.slice(0, 3).map((v) => Math.round(v).toString(16).padStart(2, "0")).join("")}`;

  // The browser's own look of each control in this page's color scheme, from a shadow tree the
  // page's styles do not reach.
  const plain = doc.createElement("div");
  plain.style.cssText = "all: initial; color-scheme: inherit; position: fixed; left: -9999px; top: 0;";
  plain.attachShadow({ mode: "open" }).innerHTML =
    '<div style="background: Canvas"></div><button>x</button><select><option>x</option></select>' +
    '<input><textarea></textarea><a href="x:y">x</a><fieldset></fieldset>';
  root.append(plain);
  const own = (tag) => {
    const s = getComputedStyle(plain.shadowRoot.querySelector(tag));
    return { color: s.color, back: s.backgroundColor, border: s.borderTopStyle, width: s.borderTopWidth,
      edge: s.borderTopColor, round: s.borderTopLeftRadius, font: s.fontFamily };
  };
  const OWN = { canvas: rgba(own("div").back), BUTTON: own("button"), SELECT: own("select"), INPUT: own("input"),
    TEXTAREA: own("textarea"), FIELDSET: own("fieldset"), link: own("a").color };
  plain.remove();

  const PICTURES = new Set(["IMG", "VIDEO", "CANVAS", "IFRAME", "OBJECT", "EMBED", "svg", "PICTURE"]);
  const drawsBehind = (el) => ["::before", "::after"].some((which) => {
    const s = getComputedStyle(el, which);
    return s.content !== "none" && s.content !== "normal" && /absolute|fixed/.test(s.position) &&
      (s.backgroundImage !== "none" || rgba(s.backgroundColor)[3] > 0);
  });
  const paints = (el) => {
    if (PICTURES.has(el.tagName) || el.ownerSVGElement) return true;
    const s = style(el);
    return s.backgroundImage !== "none" || rgba(s.backgroundColor)[3] > 0;
  };
  const inside = (el, around) => {
    for (const e of chain(el)) if (e === around) return true;
    return false;
  };

  /** The colors a piece of text is really shown in, or `null` when that cannot be known. */
  const shownIn = (el, r) => {
    const s = style(el);
    if (/text/.test(s.backgroundClip) || s.mixBlendMode !== "normal") return null;
    let stack = at(r.left + r.width / 2, r.top + r.height / 2, el);
    let from = stack ? stack.indexOf(el) : -1;
    if (from < 0) return null;
    // Something drawn over the text: what it does to it is not known.
    if (stack.slice(0, from).some((e) => !inside(e, el) && paints(e))) return null;
    stack = stack.slice(from);
    if (el.getRootNode() instanceof ShadowRoot) stack = [...chain(el)];
    let back = [0, 0, 0, 0];
    let faded = 1;
    for (const e of stack) {
      const b = style(e);
      if (PICTURES.has(e.tagName) || e.ownerSVGElement || b.backgroundImage !== "none") return null;
      if (b.filter !== "none" || b.backdropFilter !== "none" || b.mixBlendMode !== "normal") return null;
      if (drawsBehind(e)) return null;
      const c = rgba(b.backgroundColor);
      if (c[3] > 0) {
        // Its own opacity fades this background and the text together: leave that out.
        for (const g of chain(e)) if (style(g).opacity !== "1") return null;
        back = over(back, c);
      }
      if (inside(el, e)) faded *= Number(b.opacity);
      if (back[3] >= 0.999) break;
    }
    if (back[3] < 0.999) back = over(back, OWN.canvas);
    const ink = [...rgba(s.webkitTextFillColor || s.color)];
    ink[3] *= faded;
    if (ink[3] < 0.05) return null;
    return { ink: over(ink, back), back };
  };

  // --- Nothing to see, or not made for this screen -------------------------------------------------
  const media = elements.some((el) => /^(IMG|SVG|CANVAS|VIDEO|IFRAME)$/i.test(el.tagName) && seen(el));
  if (!words.length && !media && !controls.length) {
    found.push({ kind: "blank", text: "the page shows nothing: no text, no picture, no control", count: 1 });
  }
  if (touch && !doc.querySelector('meta[name="viewport" i][content*="width" i]')) {
    const text = 'no <meta name="viewport" content="width=device-width, initial-scale=1">: phones show the page ' +
      `shrunken, laid out ${wide} px wide`;
    found.push({ kind: "no_viewport", text, count: 1 });
  }

  // --- Sideways scrolling ------------------------------------------------------------------------
  const scroller = doc.scrollingElement || root;
  const cutsPage = [root, doc.body].some((el) => el && /hidden|clip/.test(style(el).overflowX));
  const tooFar = scroller.scrollWidth - wide;
  const contained = (el) => {
    for (const a of chain(up(el))) {
      if (a === doc.body || a === root) return false;
      if (style(a).overflowX !== "visible" || style(a).position === "fixed") return true;
    }
    return false;
  };
  const past = [];
  if (tooFar > 1 || cutsPage) {
    const beyond = (el) => box(el).right > wide + 1;
    for (const el of elements) {
      if (el === doc.body || el === root || !beyond(el) || !seen(el)) continue;
      const around = up(el);
      if (around && around !== doc.body && around !== root && beyond(around)) continue;
      if (style(el).position === "fixed" || contained(el)) continue;
      past.push({ el, right: box(el).right });
    }
    for (const t of words) {
      const right = Math.max(...t.boxes.map((r) => r.right));
      if (right > wide + 1 && !beyond(t.el) && style(t.el).overflowX === "visible" && !contained(t.el) && !pinned(t.el)) {
        past.push({ el: t.el, right, words: true });
      }
    }
    past.sort((a, b) => b.right - a.right);
  }
  if (tooFar > 1 && !cutsPage) {
    const who = past.slice(0, 3).map((p) => `${name(p.el)}${p.words ? " (its text)" : ""} ends at ${Math.round(p.right)} px`);
    const more = who.length ? `: ${who.join("; ")}` : "";
    found.push({ kind: "sideways_scroll", text: `the page scrolls sideways, ${tooFar} px past its ${wide} px${more}`, count: 1 });
  }

  // --- A price that was rounded away ------------------------------------------------------------------
  // An hour of something that costs money by the month is not free: the page shows too few decimals.
  const MONEY = "(?:(?:R?\\$|[€£]|EUR|USD|GBP|BRL)\\s?(\\d[\\d.,]*)|(\\d[\\d.,]*)\\s?(?:[€£$]|EUR|USD|GBP|BRL))";
  const EACH = "\\s*(?:/|\\b(?:per|a|an|pro|por|par|al|la)\\b)\\s*";
  const SHORT = "(?:h|hrs?|hours?|u|uur|horas?|heures?|stunden?|std|or[ae]|min|minut\\p{L}*|s|sec|second\\p{L}*)";
  const LONG = "(?:mo|mon|months?|mnd|maand|m[êe]s|mois|monat|mes[ei]?|yr|years?|jaar|ano|an|jahr|anno|año)";
  const priced = (unit) => new RegExp(`${MONEY}${EACH}${unit}(?!\\p{L})`, "iu");
  const [byHour, byMonth] = [priced(SHORT), priced(LONG)];
  const amount = (said) => said && Number((said[1] ?? said[2]).replace(/[.,](?=\d{3}(?!\d))/g, "").replace(",", ".").replace(/\.$/, ""));
  const zeros = [];
  for (const el of elements.filter((e) => e.matches("tr, li, article, dl, [class*=card i]") && seen(e))) {
    if (el.querySelector("tr, li, article, dl, [class*=card i]")) continue;
    const text = words.filter((w) => el.contains(w.el)).map((w) => w.words).join(" ");
    const hour = byHour.exec(text);
    const month = byMonth.exec(text);
    if (amount(hour) === 0 && amount(month) > 0) zeros.push({ el, hour: hour[0], month: month[0] });
  }
  add("zero_price", zeros, (z) => `"${short(z.hour.trim())}" stands beside "${short(z.month.trim())}" in \`${path(z.el)}\`: it is not free, ` +
    "only rounded away. Show as many decimals as it takes, or the smallest amount that is charged");

  // --- A scroll bar for next to nothing ------------------------------------------------------------
  // Told to scroll one way, a box scrolls the other way too, by whatever stands out of it. Where the
  // scroll bar floats, as on a phone, nobody sees that.
  const stray = [];
  for (const el of touch ? [] : elements) {
    if (el === root || el === doc.body || !seen(el) || el.matches("textarea, select, input") || style(el).scrollbarWidth === "none") continue;
    for (const [way, over, room, at] of [["up and down", "overflowY", el.scrollHeight - el.clientHeight, "scrollTop"],
      ["sideways", "overflowX", el.scrollWidth - el.clientWidth, "scrollLeft"]]) {
      if (!/auto|scroll/.test(style(el)[over]) || room < 1 || room > 4) continue;
      const before = el[at];
      el.scrollTo({ [at === "scrollTop" ? "top" : "left"]: 99, behavior: "instant" });
      const moved = Math.abs(el[at] - before) >= 0.5 || before > 0;
      el.scrollTo({ [at === "scrollTop" ? "top" : "left"]: before, behavior: "instant" });
      if (moved) stray.push({ el, way, room });
    }
  }
  add("stray_scroll", stray, ({ el, way, room }) => `\`${path(el)}\` scrolls ${way} by ${room} px, and shows a scroll bar for it: ` +
    `make room for what stands out of it, or set \`${way === "sideways" ? "overflow-x" : "overflow-y"}: hidden\` (one direction set to ` +
    "`auto` makes the other scroll too)");

  // --- Text cut off --------------------------------------------------------------------------------
  const cut = [];
  if (cutsPage) {
    for (const p of past) if (p.words || p.el.innerText?.trim()) cut.push({ el: p.el, why: "runs off the right edge of the screen" });
  }
  const fades = (el) => style(el).maskImage !== "none" || ["::before", "::after"].some((w) => {
    const s = getComputedStyle(el, w);
    return s.content !== "none" && s.backgroundImage !== "none";
  });
  // A carousel or a ticker brings the rest into sight by itself.
  const moves = (el) => ["transform", "translate", "animationName"].some((what) => style(el)[what] !== "none");
  for (const t of words) {
    if (t.el.closest("[aria-hidden=true]")) continue;
    let steps = 0;
    for (const a of chain(t.el)) {
      if (a === doc.body || a === root || moves(a) || steps++ > 3) break;
      const s = style(a);
      if (/auto|scroll/.test(s.overflowY + s.overflowX)) break;
      if (!/hidden|clip/.test(s.overflowY + s.overflowX)) continue;
      if (s.webkitLineClamp !== "none" || s.textOverflow === "ellipsis" || fades(a)) break;
      const b = box(a);
      const size = parseFloat(style(t.el).fontSize);
      // The letters themselves, without the room above and below them.
      const half = t.boxes.find((r) => {
        const middle = r.top + r.height / 2;
        const [top, bottom] = [middle - size * 0.36, middle + size * 0.36];
        const lost = Math.max(0, b.top - top) + Math.max(0, bottom - b.bottom);
        return lost > size * 0.2 && lost < size * 0.72;
      });
      if (half) cut.push({ el: t.el, why: `is cut through by the edge of \`${path(a)}\`` });
      else if (steps <= 2 && s.whiteSpace === "nowrap" && t.boxes.some((r) => r.left < b.right - 2 && r.right > b.right + 3)) {
        cut.push({ el: t.el, why: `is wider than \`${path(a)}\`, which cuts it off` });
      }
      break;
    }
  }
  // Words that begin on the screen and end behind an edge that hides them: a page made to fit by
  // cutting it. What begins near that edge is meant to go on there (the next card of a carousel), but
  // not in a bar of links and buttons, where the last one is just cut.
  const BARS = "header, nav, footer, form, [role=banner], [role=navigation], [role=toolbar]";
  for (const t of words) {
    if (t.el.closest("[aria-hidden=true]")) continue;
    for (const a of chain(t.el)) {
      const s = style(a);
      if (a === doc.body || a === root || moves(a) || /auto|scroll/.test(s.overflowX)) break;
      if (!/hidden|clip/.test(s.overflowX)) continue;
      if (s.webkitLineClamp !== "none" || s.textOverflow === "ellipsis" || fades(a)) break;
      const b = box(a);
      const until = t.el.closest(BARS) ? b.right - 2 : b.left + b.width / 2;
      if (t.boxes.some((r) => r.left > b.left - 2 && r.left < until && r.right > b.right + 3)) {
        cut.push({ el: t.el, why: `is cut off by the right edge of \`${path(a)}\`: its overflow is hidden, so nobody can read the rest` });
        break;
      }
    }
  }
  // Words that go on where the box they stand in has ended.
  const line = (s, side) => s[`border${side}Style`] !== "none" && parseFloat(s[`border${side}Width`]) > 0 &&
    rgba(s[`border${side}Color`])[3] > 0;
  const behind = (el) => {
    for (const a of chain(up(el))) if (rgba(style(a).backgroundColor)[3] > 0) return rgba(style(a).backgroundColor);
    return OWN.canvas;
  };
  const ends = (el, side) => {
    const s = style(el);
    const back = rgba(s.backgroundColor);
    return line(s, side) || (back[3] > 0 && `${back}` !== `${behind(el)}`);
  };
  /** Whether `el` was moved out of its place on purpose. */
  const placed = (el) => {
    const s = style(el);
    return /absolute|fixed|sticky/.test(s.position) || s.float !== "none" || moves(el) ||
      (s.position === "relative" && [s.top, s.right, s.bottom, s.left].some((v) => v !== "auto" && v !== "0px")) ||
      [s.marginTop, s.marginRight, s.marginBottom, s.marginLeft].some((v) => v.startsWith("-"));
  };
  for (const t of words) {
    if (t.el.closest("[aria-hidden=true]")) continue;
    const size = parseFloat(style(t.el).fontSize);
    for (const a of chain(t.el)) {
      const s = style(a);
      if (a === doc.body || a === root || s.overflowX !== "visible" || s.overflowY !== "visible") break;
      if (!/^(inline|contents)$/.test(s.display) && (ends(a, "Right") || ends(a, "Bottom"))) {
        const b = box(a);
        const right = ends(a, "Right") && t.boxes.some((r) => r.left > b.left - 2 && r.left < b.right && r.right > b.right + 3);
        const below = ends(a, "Bottom") && t.boxes.some((r) => r.top + r.height / 2 + size * 0.36 > b.bottom + 3);
        if (right || below) {
          cut.push({ el: t.el, why: `runs out of its box \`${path(a)}\` ${right ? "on the right" : "at the bottom"}` });
        }
        break;
      }
      if (placed(a)) break;
    }
  }
  // Letters in a drawing do not wrap: what is longer than the drawing, or than the box drawn around
  // it, goes on past its edge.
  const level = (el) => {
    const m = el.getScreenCTM();
    return m && Math.abs(m.b) < 0.001 && Math.abs(m.c) < 0.001;
  };
  const outlined = new Map();
  for (const el of elements) {
    if (el.tagName !== "text" || !el.ownerSVGElement || !el.textContent.trim() || !seen(el) || !level(el)) continue;
    if ([...chain(el)].some((a) => a.ownerSVGElement && moves(a))) continue;
    let svg = el.ownerSVGElement;
    while (svg.ownerSVGElement) svg = svg.ownerSVGElement;
    if (/slice/.test(svg.getAttribute("preserveAspectRatio") || "")) continue;
    const r = box(el);
    const b = box(svg);
    if (/hidden|clip/.test(style(svg).overflowX) && ((r.left > b.left - 2 && r.right > b.right + 3) ||
      (r.right < b.right + 2 && r.left < b.left - 3))) {
      cut.push({ el, why: `is cut off by the edge of the drawing \`${path(svg)}\`` });
      continue;
    }
    if (!outlined.has(svg)) {
      outlined.set(svg, [...svg.querySelectorAll("rect")].filter((o) => {
        const s = style(o);
        return s.stroke !== "none" && parseFloat(s.strokeWidth) > 0 && seen(o);
      }).map(box));
    }
    const middle = r.top + r.height / 2;
    const around = outlined.get(svg)
      .filter((o) => o.height >= r.height && o.left - 1 <= r.left && r.left < o.right && o.top < middle && middle < o.bottom)
      .sort((m, n) => m.width * m.height - n.width * n.height)[0];
    if (around && r.right > around.right + 3) {
      cut.push({ el, why: `is ${Math.round(r.right - around.right)} px longer than the box drawn around it` });
    }
  }
  add("cut_text", cut.filter((c, i) => cut.findIndex((d) => d.el === c.el) === i), (c) => `${name(c.el)} ${c.why}`);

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

  // A word, a name or an address that is torn apart because its box is too narrow for it.
  const torn = [];
  const piece = doc.createRange();
  const levels = (rects, size) => {
    const tops = [];
    for (const r of rects) if (r.width > 0.5 && !tops.some((t) => Math.abs(t - r.top) < size / 2)) tops.push(r.top);
    return tops.length;
  };
  for (const t of words) {
    if (t.el.closest("pre, code, samp, kbd, [aria-hidden=true]") || style(t.el).hyphens === "auto") continue;
    const size = parseFloat(style(t.el).fontSize);
    if (levels(t.boxes, size) < 2) continue;
    // What may break in itself is left out: a hyphen, a path, a script without spaces.
    for (const m of t.node.data.matchAll(/[^\s]+/g)) {
      if (!/^[\x21-\x7e\u00c0-\u024f]{4,30}$/.test(m[0]) || /[-/\\?&=|]/.test(m[0])) continue;
      piece.setStart(t.node, m.index);
      piece.setEnd(t.node, m.index + m[0].length);
      const rows = levels([...piece.getClientRects()], size);
      if (rows > 1) torn.push({ el: t.el, word: m[0], rows });
    }
  }
  // An entry of a menu bar that wraps while its neighbours stand on one line: the bar is too full.
  const entries = words.filter((t) => t.el.closest("header, nav, [role=banner], [role=navigation]") && t.el.closest("a, button"))
    .map((t) => ({ ...t, entry: t.el.closest("a, button"), rows: levels(t.boxes, parseFloat(style(t.el).fontSize)) }));
  for (const t of entries) {
    const said = t.entry.innerText.trim();
    if (t.rows < 2 || said.length > 24 || said.split(/\s+/).length > 3 || t.entry.querySelector("br")) continue;
    const bar = t.entry.closest("header, [role=banner]") || t.entry.closest("nav, [role=navigation]");
    const b = box(t.entry);
    const middle = b.top + b.height / 2;
    const beside = entries.filter((o) => o.entry !== t.entry && o.rows === 1 && inside(o.entry, bar) && !inside(o.entry, t.entry) &&
      box(o.entry).top < middle && middle < box(o.entry).bottom);
    if (new Set(beside.map((o) => o.entry)).size > 1) torn.push({ el: t.entry, word: said.replace(/\s+/g, " "), rows: t.rows, bar });
  }
  add("broken_word", torn, (w) => `"${w.word}" in \`${path(w.el)}\` is broken over ${w.rows} lines: ` + (w.bar
    ? `\`${path(w.bar)}\` has more in one row than fits. Keep its entries on one line (\`white-space: nowrap\`) and make room: fewer entries, or the short menu up to a wider screen`
    : "its box is too narrow for it"));

  // --- Text over text ------------------------------------------------------------------------------
  // The page goes on under a bar that stays in place. What stands in one bar is compared like the rest.
  const lines = [];
  words.forEach((t, i) => {
    if (t.el.closest("[aria-hidden=true]") || rgba(style(t.el).color)[3] === 0) return;
    const size = parseFloat(style(t.el).fontSize);
    const held = pin(t.el);
    for (const r of t.boxes) {
      const middle = r.top + r.height / 2;
      lines.push({ i, el: t.el, held, left: r.left, right: r.right, top: middle - size * 0.35, bottom: middle + size * 0.35 });
    }
  });
  lines.sort((a, b) => a.top - b.top);
  const pairs = new Map();
  lines.forEach((a, n) => {
    for (let m = n + 1; m < lines.length && lines[m].top < a.bottom && pairs.size < 40; m++) {
      const b = lines[m];
      const pair = `${Math.min(a.i, b.i)} ${Math.max(a.i, b.i)}`;
      if (a.i === b.i || a.held !== b.held || pairs.has(pair)) continue;
      const across = Math.min(a.right, b.right) - Math.max(a.left, b.left);
      const down = Math.min(a.bottom, b.bottom) - b.top;
      if (across > 4 && down > 0.3 * Math.min(a.bottom - a.top, b.bottom - b.top)) {
        pairs.set(pair, { a, b, x: Math.max(a.left, b.left) + across / 2, y: b.top + down / 2 });
      }
    }
  });
  const mixed = [...pairs.values()].filter(({ a, b, x, y }) => {
    const stack = at(x, y, a.el) || [];
    const [i, j] = [stack.indexOf(a.el), stack.indexOf(b.el)];
    // Both are there, and nothing drawn above the lower one hides it.
    return i >= 0 && j >= 0 && !stack.slice(0, Math.max(i, j)).some(paints);
  });
  add("overlap", mixed, ({ a, b }) => `the text of ${name(a.el)} lies over the text of ${name(b.el)}`);

  // Words of two neighbours with no room between them: "ServersSites" for a list of Servers and Sites.
  const block = (el) => [...chain(el)].find((a) => !/^(inline|contents)$/.test(style(a).display)) || root;
  const control = (el) => el.closest(CONTROLS);
  const glued = [];
  // In one line of one box, such as a name and what it is, a word may have a part of its own look ("OpenStreet Map"):
  // there a capital in the middle of a word tells that a space is missing, when both parts look alike or when
  // they are all there is and each has a box of its own.
  const LOOK = ["color", "fontWeight", "fontStyle", "fontSize", "fontFamily"];
  const alike = (a, b) => LOOK.every((what) => style(a)[what] === style(b)[what]);
  const runsOn = (a, b) => {
    const [from, to] = [words[a.i], words[b.i]];
    if (!/\p{Ll}{3}$/u.test(from.words) || !/^\p{Lu}\p{Ll}/u.test(to.words) || !/\s/.test(from.words + to.words) ||
      /\s$/.test(from.node.data) || /^\s/.test(to.node.data) || a.el.closest(`h1, ${CODE}`) ||
      from.boxes.at(-1).right !== a.right || to.boxes[0].left !== b.left || (control(a.el) && control(a.el) === control(b.el))) return false;
    let next = from.node.nextSibling;
    while (next?.nodeType === Node.COMMENT_NODE) next = next.nextSibling;
    if (a.el === b.el) return next === to.node;
    const around = block(a.el);
    const apart = a.el !== around && b.el !== around && !inside(a.el, b.el) && !inside(b.el, a.el);
    return alike(a.el, b.el) || (apart && words.find((t) => inside(t.el, around)) === from);
  };
  const turned = (el) => [...chain(el)].some((e) => moves(e) || style(e).rotate !== "none");
  // "Current balance€5.01": a name and its amount, each with a look of its own, or in a box of its own.
  const amounts = (a, b) => {
    const [from, to] = [words[a.i], words[b.i]];
    return /\p{L}{3}:?$/u.test(from.words) && /^(?:[\p{Sc}]|R\$|US\$)\s?\d|^\d+(?:[.,]\d+)?\s?(?:%|[KMGT]i?B\b|ms\b|EUR\b|USD\b)/u.test(to.words) && from.el !== to.el &&
      !/\s$/.test(from.node.data) && !/^\s/.test(to.node.data) && !a.el.closest(CODE);
  };
  lines.forEach((a, n) => {
    for (let m = 0; m < lines.length; m++) {
      const b = lines[m];
      if (m === n || a.i === b.i || a.held !== b.held || Math.abs(a.top - b.top) > 3 || Math.abs(a.bottom - b.bottom) > 3) continue;
      const gap = b.left - a.right;
      if (gap < -2 || gap > 1.5 || glued.length >= 40) continue;
      const [from, to] = [words[a.i].words, words[b.i].words];
      if (from.length < 2 || to.length < 2) continue;
      if (amounts(a, b) && !turned(a.el) && !turned(b.el)) glued.push({ a, b, from, to });
      if (amounts(a, b) || !/[\p{L}\p{N}]$/u.test(from) || !/^[\p{L}\p{N}]/u.test(to)) continue;
      // A number and its unit, and the two halves of a name in one link, belong together.
      if ((/\d$/.test(from) && to.length <= 4) || (control(a.el) && control(a.el) === control(b.el))) continue;
      const [one, two] = [block(a.el), block(b.el)];
      if ((one === two || inside(one, two) || inside(two, one)) && !runsOn(a, b)) continue;
      if (turned(a.el) || turned(b.el)) continue;
      const split = (el, other, side) => [...chain(el)].slice(0, 6).some((e) => !inside(other, e) && ends(e, side));
      if (split(a.el, b.el, "Right") || split(b.el, a.el, "Left")) continue;
      glued.push({ a, b, from, to });
    }
  });
  add("glued_text", glued, (g) => `"${short(g.from, 24)}" and "${short(g.to, 24)}" (\`${path(g.a.el)}\`, \`${path(g.b.el)}\`) stand ` +
    "side by side with no room between them, and read as one word");

  // --- Controls over controls -----------------------------------------------------------------------
  const layer = (el) => {
    for (const a of chain(up(el))) {
      if (/absolute|fixed|sticky/.test(style(a).position) || a.matches("dialog, [popover]")) return a;
    }
    return root;
  };
  const rects = controls.flatMap((el) => [...el.getClientRects()].map((r) => ({
    el, held: pin(el), left: r.left + scrollX, right: r.right + scrollX, top: r.top + scrollY, bottom: r.bottom + scrollY,
  })));
  rects.sort((a, b) => a.top - b.top);
  const crossed = [];
  rects.forEach((a, n) => {
    for (let m = n + 1; m < rects.length && rects[m].top < a.bottom; m++) {
      const b = rects[m];
      if (a.held !== b.held || a.el === b.el || inside(a.el, b.el) || inside(b.el, a.el) || layer(a.el) !== layer(b.el)) continue;
      const across = Math.min(a.right, b.right) - Math.max(a.left, b.left);
      const down = Math.min(a.bottom, b.bottom) - b.top;
      if (across < 4 || down < 4) continue;
      const size = (r) => (r.right - r.left) * (r.bottom - r.top);
      const share = (across * down) / Math.min(size(a), size(b));
      // One wholly inside the other is meant: a button in a search field, a link over a card.
      if (share < 0.15 || share > 0.95 || crossed.some((c) => c.a.el === a.el && c.b.el === b.el)) continue;
      crossed.push({ a, b, share });
    }
  });
  add("overlap", crossed, ({ a, b }) => `${name(a.el)} and ${name(b.el)} overlap`);

  // --- Pictures -----------------------------------------------------------------------------------
  const images = elements.filter((el) => el.tagName === "IMG" && el.checkVisibility());
  const source = (el) => short((el.currentSrc || el.src || "").replace(location.origin, ""), 80);
  // Another host may well answer where the page will live, if not here: the report names it instead.
  const elsewhere = (el) => /^https?:/.test(el.currentSrc || el.src) && !(el.currentSrc || el.src).startsWith(`${location.origin}/`);
  const broken = images.filter((el) => (el.complete && el.naturalWidth === 0 && !elsewhere(el)) || !(el.currentSrc || el.src));
  add("broken_image", broken, (el) => `\`${path(el)}\` ${source(el) ? `did not load: ${source(el)}` : "has no source"}`);
  const mute = images.filter((el) => !el.hasAttribute("alt") && !el.closest("[aria-hidden=true]") && box(el).width > 2 &&
    !el.matches("[role=presentation], [role=none], [aria-label], [aria-labelledby], [title]"));
  add("missing_alt", mute, (el) => `\`${path(el)}\` (${source(el)}) has no alt text`);

  // --- Words nobody should see -----------------------------------------------------------------------
  // "TODO" alone is a word in Spanish and Portuguese.
  const PLACEHOLDER = [
    /lorem ipsum/i, /\bTODO[:(]|\[TODO\]|^TODO$|\bFIXME\b/, /\[(CONFIRM|TBD|PLACEHOLDER|INSERT)\b[^\]]*\]/i, /\bexample\.invalid\b/i,
    /\b(?:in|for|until|by|after) (?:this|the next|a later) (?:milestone|sprint)\b/i, /\b(?:deze|volgende|latere) (?:mijlpaal|sprint)\b/i, /\b(?:nest[ea]|dest[ea]|pr[óo]xim[oa]) (?:marco|sprint)\b/i,
    /\b(?:not (?:yet )?implemented(?: yet)?|nog niet ge[ïi]mplementeerd|ainda n[ãa]o (?:foi )?implementad[oa])\b/i,
    /^inline svg (showing|of|with|depicting|representing|illustrating)\b/i, /\[object \w+\]/, /\{\{[^{}]+\}\}|\{%[^%]+%\}|\$\{[^{}]+\}/,
  ];
  const BROKEN = /(^|[\s$€£:(])(undefined|NaN)($|[\s.,;:%)])/;
  const odd = (text) => PLACEHOLDER.map((p) => p.exec(text)?.[0]).find(Boolean) ||
    (text.length <= 60 ? BROKEN.exec(text)?.[2] : undefined);
  // What a program answered, and an address of the site itself, written out for people. Both are at home
  // in letters of one width.
  const ANSWER = /\{\s*"[\w-]+"\s*:.{0,40}/;
  const ADDRESS = /(?:^|[\s(])(\/[a-z][a-z\d-]*(?:\/[a-z\d-]+)+)(?=[.,;:)]*(?:\s|$))/i;
  const led = [...new Set(elements.filter((el) => el.matches("a[href]") && el.origin === location.origin).map((el) => el.pathname))];
  const leftover = [];
  for (const t of words) {
    if (t.el.closest(CODE)) continue;
    const typed = /mono|courier|consol|menlo|code/i.test(style(t.el).fontFamily);
    const address = !typed && !t.el.closest("a") && ADDRESS.exec(t.words)?.[1];
    const what = odd(t.words) || (!typed && ANSWER.exec(t.words)?.[0]) || (address && led.some((p) => p.endsWith(address)) && address);
    if (what) leftover.push({ what, where: name(t.el) });
  }
  if (odd(doc.title)) leftover.push({ what: odd(doc.title), where: "the page's title" });
  for (const el of elements) {
    const what = odd(el.getAttribute("alt") || "") || (seen(el) && odd(el.getAttribute("placeholder") || ""));
    if (what) leftover.push({ what, where: `an attribute of \`${path(el)}\`` });
  }
  add("placeholder_text", leftover, (l) => `"${short(l.what)}" in ${l.where}`);

  // --- Words in another language than the page's ---------------------------------------------------------
  // The small words of a language tell it. What two languages share tells nothing between them.
  const SMALL = {
    en: "the and of to in is it as at an so on or by be we me he do no you your our are this that with for from not can all any will has have was what how when " +
      "which without more every also over die come if may must its",
    de: "der die das den dem des und ist sind nicht mit für von ein eine einen auf sie wir ihr ihre ihren auch oder wie was so also in an im am zu zum zur bei aus nach wenn kann werden wird",
    nl: "de het een en van je jouw uw met voor is zijn dat die dit deze niet aan ook bij als wij we hoe wat was of in op over om er door naar meer elke zonder kan kunt wordt worden",
    pt: "os as do da dos das de em no na nos nas um uma para com que se me seu sua seus suas por não mais como você são ao aos ou sem cada quando pelo pela foi está",
    es: "el la los las de del en no un una unos para con que se me he su sus tu tus por más como es son al sin cada cuando usted esta este está pero",
    fr: "le la les de des du et un une en on me pour avec que qui votre vos vous nous est sont dans sur par pas plus sans au aux ou ce cette ces son",
    it: "il lo la gli le di del della dei delle da in no me un una per con che si non più come come sono nel nella ogni senza tuo tua suo sua alla anche",
  };
  const NAMES = { en: "English", de: "German", nl: "Dutch", pt: "Portuguese", es: "Spanish", fr: "French", it: "Italian" };
  // One of these is enough: no other of these languages has them.
  const SURE = new Set(["the", "your", "with", "this", "from"]);
  const small = new Map(Object.entries(SMALL).map(([lang, list]) => [lang, new Set(list.split(" "))]));
  const foreign = [];
  let letters = 0;
  for (const t of words) {
    const lang = (t.el.closest("[lang]")?.getAttribute("lang") || "").toLowerCase().split("-")[0];
    const mine = small.get(lang);
    if (!mine || t.el.closest(`${CODE}, [translate=no], .notranslate, a[hreflang]`)) continue;
    letters += t.words.length;
    const all = t.words.match(/[A-Za-z\u00c0-\u024f']+/g) || [];
    if (all.length < 4) continue;
    const lower = [...new Set(all.map((w) => w.toLowerCase()))];
    for (const [other, theirs] of small) {
      if (other === lang) continue;
      const hits = lower.filter((w) => theirs.has(w) && !mine.has(w));
      const own = lower.filter((w) => mine.has(w) && !theirs.has(w)).length;
      if (own * 4 >= hits.length || !(hits.length > 1 || hits.some((w) => SURE.has(w)))) continue;
      // The title of a book or a film stays as it is.
      if (!all.slice(1).some((w) => w.length > 2 && !theirs.has(w) && /^[a-z\u00df-\u00ff]/.test(w))) continue;
      foreign.push({ ...t, lang, other, hits: hits.length });
      break;
    }
  }
  // The short words of a screen that nobody translated: "Sign out" beside "Opslaan". None of them is a word of the other
  // languages too, as "Download" and "Status" are.
  const SCREEN = new Set(("sign in|sign out|sign up|signed in as|log out|loading|save|save changes|cancel|delete|edit|close|search|settings|overview|billing|invoices|running|stopped|" +
    "pending|failed|enabled|disabled|read more|learn more|back|next|previous|submit|create|create account|remove|yes|view all|see all|show more|show less|updated|unknown|never|today|yesterday|" +
    "try again|retry|not found|page not found|request failed|recent events|recent activity|change password|username|your account|add|apply|confirm|copied|location|price|pricing|monthly|hourly|" +
    "features|documentation|about|about us|contact us|get started|order now|privacy policy|terms of service|skip to content|skip to main content|current balance|need help").split("|"));
  const plainWords = (text) => text.toLowerCase().replace(/[\s.…:!?→›»]+$/u, "").replace(/\s*\(\d+\)$/, "");
  const screened = words.filter((t) => {
    const lang = (t.el.closest("[lang]")?.getAttribute("lang") || "").toLowerCase().split("-")[0];
    return small.has(lang) && lang !== "en" && !t.el.closest(`${CODE}, [translate=no], .notranslate, a[hreflang], [aria-hidden=true]`) && SCREEN.has(plainWords(t.words));
  });
  // One word alone may be a name.
  if (new Set(screened.map((t) => plainWords(t.words))).size > 1 || screened.some((t) => t.words.includes(" "))) {
    add("wrong_language", [screened], (all) => `${[...new Set(all.map((t) => `"${short(t.words, 30)}"`))].slice(0, 6).join(", ")} ${all.length > 1 ? "stand" : "stands"} in English on a page in ` +
      `${NAMES[all[0].el.closest("[lang]").getAttribute("lang").toLowerCase().split("-")[0]]}: translate every word of the screen, those a service sends too`);
  }
  // "€5.01" where people write "€ 5,01".
  const own2 = (root.getAttribute("lang") || "").toLowerCase().split("-")[0];
  const points = !["nl", "de", "pt", "fr", "it"].includes(own2) ? [] : words.filter((t) => /(?:R\$|[€£$])\s?\d{1,3}\.\d{2}(?![\d.,])|\b\d{1,3}\.\d{2}\s?(?:€|EUR|BRL|USD)(?!\p{L})/u.test(t.words) &&
    !t.el.closest(`${CODE}, [translate=no], .notranslate`));
  add("wrong_language", points.length ? [points] : [], (all) => `${[...new Set(all.map((t) => `"${short(t.words, 24)}"`))].slice(0, 3).join(", ")} ${all.length > 1 ? "are" : "is"} written the English way on a page in ` +
    `${NAMES[own2]}, where the cents come after a comma: format amounts, numbers and dates by the page's language (\`Intl.NumberFormat\`)`);
  // A page whose text is marked as another language's: true, and of no use to who chose this one.
  const other = !small.has(own2) || !elements.some((el) => el.matches("a[hreflang], a[lang], link[hreflang], select [lang], button[lang]")) ? [] : words.filter((t) => {
    const lang = (t.el.closest("[lang]")?.getAttribute("lang") || "").toLowerCase().split("-")[0];
    return lang !== own2 && small.has(lang) && !t.el.closest(`${CODE}, nav, header, footer, a[lang], blockquote, q`);
  });
  if (other.reduce((n, t) => n + t.words.length, 0) > words.reduce((n, t) => n + t.words.length, 0) / 2) {
    add("wrong_language", [other], (all) => `more than half of this page is in another language than ${NAMES[own2]}, and marked as such, from "${short(all[0].words, 50)}" on: ` +
      `who chose ${NAMES[own2]} cannot read it. Translate it, or say at its top in ${NAMES[own2]} why it is not`);
  }
  add("wrong_language", by(foreign, (t) => `${t.lang} ${t.other}`), (group) => {
    const { lang, other } = group[0];
    const most = group.reduce((sum, t) => sum + t.words.length, 0) > letters / 2;
    const which = group.slice(0, 3).map((t) => `"${short(t.words, 60)}"`).join(", ") + (group.length > 3 ? `, and ${group.length - 3} more` : "");
    return `${most ? "most of this page" : `${group.length} text${group.length > 1 ? "s" : ""}`} in ${NAMES[other]}, though the page says it is in ` +
      `${NAMES[lang]}: ${which}. Translate it. Only a name or a quote stays as it is, marked with \`lang="${other}"\``;
  });

  // --- The browser's own look -------------------------------------------------------------------------
  const sheets = doc.styleSheets.length + doc.adoptedStyleSheets.length - 1;
  if (!sheets && words.length && !doc.querySelector("[style]")) {
    found.push({ kind: "unstyled", text: "no style sheet applies to this page", count: 1 });
  }
  const TICKS = "input:is([type=checkbox], [type=radio], [type=range], [type=color], [type=file], [type=image])";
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

  // --- Room -----------------------------------------------------------------------------------------
  const start = (t) => {
    const s = style(t.el);
    if (s.direction === "rtl") return wide - Math.max(...t.boxes.map((r) => r.right));
    return Math.min(...t.boxes.map((r) => r.left));
  };
  const flush = words.filter((t) => {
    if (t.words.length < 2 || t.el.closest("[aria-hidden=true]")) return false;
    const from = start(t);
    if (from > 3 || from < -3) return false;
    for (const a of chain(t.el)) if (moves(a) || (a !== doc.body && a !== root && /auto|scroll/.test(style(a).overflowX))) return false;
    return true;
  });
  add("no_margin", [...new Set(flush.map((t) => t.el))], (el) =>
    `${name(el)} begins at the very edge of the screen: nothing keeps the page's text away from its sides`);

  // Words that stand on the line drawn around them, or at the edge of its color.
  const tight = new Map();
  for (const t of words) {
    if (t.el.closest("pre, code, samp, legend, [aria-hidden=true]")) continue;
    const rtl = style(t.el).direction === "rtl";
    const side = rtl ? "Right" : "Left";
    for (const a of chain(t.el)) {
      if (a === doc.body || a === root || moves(a)) break;
      if (!/^(inline|contents)$/.test(style(a).display) && ends(a, side)) {
        const b = box(a);
        const edge = parseFloat(style(a)[`border${side}Width`]) || 0;
        const near = rtl ? b.right - edge - Math.max(...t.boxes.map((r) => r.right)) : Math.min(...t.boxes.map((r) => r.left)) - b.left - edge;
        // At the edge of the screen it is told below, and a small tag may be small.
        const wholeScreen = b.left < 4 && b.right > wide - 4;
        if (near < 2.5 && near > -2 && b.width >= 100 && b.height >= 28 && !wholeScreen) {
          const around = a.closest("table") || a;
          if (!tight.has(around)) tight.set(around, []);
          tight.get(around).push(t.el);
        }
        break;
      }
      if (placed(a)) break;
    }
  }
  add("no_padding", [...tight], ([around, els]) =>
    `${name(els[0])}${els.length > 1 ? ` and ${els.length - 1} more` : ""} touch${els.length > 1 ? "" : "es"} the edge of the box \`${path(around)}\`: it has no padding`);
  const squeezed = controls.filter((el) => {
    if (!el.matches("button, a, [role=button]") || !ends(el, "Left") || style(el).display === "inline") return false;
    const mine = words.filter((t) => inside(t.el, el));
    return mine.length > 0 && box(el).width >= 60 && box(el).height < 1.35 * Math.max(...mine.map((t) => parseFloat(style(t.el).fontSize)));
  });
  add("no_padding", squeezed, (el) => `${name(el)} is only ${Math.round(box(el).height)} px high, no more than its letters`);

  // One line of a paragraph further down than the others, pushed there by something taller.
  const uneven = [];
  for (const el of elements) {
    if (!el.matches("p, li, dd") || !seen(el) || el.querySelector("br, img, svg, video, canvas, input, select, sup, sub, ul, ol, p, div")) continue;
    const mine = words.filter((t) => inside(t.el, el));
    const sizes = new Set(mine.map((t) => style(t.el).fontSize));
    if (!mine.length || sizes.size !== 1 || el.closest("pre")) continue;
    const middles = [];
    for (const r of mine.flatMap((t) => t.boxes)) {
      const y = r.top + r.height / 2;
      if (!middles.some((m) => Math.abs(m - y) < 4)) middles.push(y);
    }
    if (middles.length < 3) continue;
    middles.sort((a, b) => a - b);
    const steps = middles.slice(1).map((m, i) => m - middles[i]);
    const [least, most] = [Math.min(...steps), Math.max(...steps)];
    // Much further apart, something stands between them.
    if (most > least * 1.25 && most - least > 3 && most < least * 2.2) {
      const tall = [...el.querySelectorAll("*")].find((c) => box(c).height > least * 1.2 && !/^(inline|contents)$/.test(style(c).display));
      uneven.push({ el, least, most, tall });
    }
  }
  add("uneven_lines", uneven, (u) => `the lines of ${name(u.el)} are ${Math.round(u.least)} px apart, and one is ${Math.round(u.most)}` +
    `${u.tall ? `: ${name(u.tall)} in it is taller than a line` : ""}`);

  // --- Cards ----------------------------------------------------------------------------------------
  // A group of cards: next to each other in one box, equally wide, and each drawn as a box of its own.
  const HEADS = "h1, h2, h3, h4, h5, h6";
  const card = (el) => ["Top", "Left"].every((side) => ends(el, side)) || style(el).boxShadow !== "none";
  const across = (a, b) => Math.min(box(a).bottom, box(b).bottom) - Math.max(box(a).top, box(b).top) > 1;
  // A box with nothing but a card in it.
  const holds = (el) => [...el.children].some((c) => card(c) && box(c).width > box(el).width - 4 && box(c).height > box(el).height * 0.8);
  /** The card that `el` is, or the only thing in it when that is one as wide. */
  const face = (el) => {
    if (card(el)) return el;
    const own = [...el.children].filter(seen);
    return own.length === 1 && card(own[0]) && box(own[0]).width > box(el).width - 4 ? own[0] : null;
  };
  // What is drawn on the page: words, pictures and controls.
  const solid = [...words.flatMap((t) => t.boxes.map((r) => ({ el: t.el, r }))), ...elements
    .filter((el) => (PICTURES.has(el.tagName) || el.matches(CONTROLS)) && !el.ownerSVGElement && seen(el)).map((el) => ({ el, r: box(el) }))]
    .filter((s) => s.r.width > 2 && s.r.height > 2);
  /** How far below the heading of a card the rest of it begins: `null` where that is meant, as for one thing in its middle. */
  const firstLine = (k) => {
    const head = k.querySelector(HEADS);
    const under = Math.max(...words.filter((t) => inside(t.el, head)).flatMap((t) => t.boxes.map((r) => r.bottom)));
    const rest = solid.filter((s) => inside(s.el, k) && !inside(s.el, head) && s.r.top > under - 4);
    const next = rest.sort((a, b) => a.r.top - b.r.top)[0];
    if (!next || !Number.isFinite(under) || k.querySelector("[aria-busy=true]") || rest.every((s) => s.el.closest(CONTROLS))) return null;
    const middle = Math.abs((next.r.left + next.r.right) / 2 - (box(k).left + box(k).right) / 2) < 4;
    return middle ? null : { head, gap: Math.round(next.r.top - under) };
  };
  const crooked = [];
  for (const el of elements) {
    if (!/grid|flex/.test(style(el).display)) continue;
    const kids = [...el.children].filter((k) => seen(k) && box(k).height > 1 && !/absolute|fixed/.test(style(k).position));
    // Cards of one row that end at different heights, though the next row begins on one line. Where each column
    // is filled by itself, the next card begins right below, an open answer is longer than a closed one, and what
    // people said, in cards without a heading, is as long as it is.
    const titled = (k) => k && box(k).height > 60 && k.querySelector(HEADS) && !k.querySelector("blockquote, q");
    const faces = by(kids.map(face).filter(titled), (k) => `${k.tagName} ${Math.round(box(k).width / 2)}`)
      .sort((a, b) => b.length - a.length)[0] || [];
    const rows = by(faces, (k) => Math.round(box(k).top)).sort((a, b) => box(a[0]).top - box(b[0]).top);
    // The same card with less in it, spread over its height: its first line hangs far below the heading.
    const slack = rows.map((row) => row.map(firstLine).filter(Boolean).sort((a, b) => a.gap - b.gap))
      .find((gaps) => gaps.length > 1 && gaps[0].gap < 40 && gaps.at(-1).gap - gaps[0].gap > 32);
    if (slack) {
      crooked.push(`in the cards of \`${path(el)}\` that stand side by side, the first line begins ${slack[0].gap} px below ` +
        `${name(slack[0].head)} and ${slack.at(-1).gap} px below ${name(slack.at(-1).head)}: let all begin at the same height, and leave ` +
        "the empty room at the end of the card");
    }
    const byHeight = (row) => [...row].sort((a, b) => box(b).height - box(a).height);
    if (rows.length > 1 && rows.slice(1).every((row, i) => box(row[0]).top >= box(byHeight(rows[i])[0]).bottom - 1) &&
      !el.querySelector("details[open], [aria-expanded=true]")) {
      const [high, ...others] = rows.map(byHeight).find((row) => box(row[0]).height - box(row.at(-1)).height > 12) || [];
      const told = (k) => `"${short(words.find((t) => inside(t.el, k))?.words, 24)}"`;
      if (high) {
        crooked.push(`the cards ${told(high)} and ${told(others.at(-1))} stand in one row of \`${path(el)}\`, but one is ` +
          `${Math.round(box(high).height)} px high and the other ${Math.round(box(others.at(-1)).height)} px`);
      }
    }
    const cards = by(kids.filter((k) => box(k).height > 60 && card(k)), (k) => `${k.tagName} ${Math.round(box(k).width / 2)}`)
      .sort((a, b) => b.length - a.length)[0] || [];
    if (cards.length < 2) continue;
    // A heading in the cards' own grid pushes the last of them into a row by itself.
    const columns = new Set(kids.map((k) => Math.round(box(k).left / 2))).size;
    const head = kids.find((k) => !cards.includes(k) && !card(k) && !holds(k) && (k.matches(HEADS) || k.querySelector(HEADS)) &&
      Math.abs(box(k).width - box(cards[0]).width) < 3 && cards.some((c) => across(c, k)));
    if (head && cards.length <= columns && !cards.every((c) => across(c, cards[0]))) {
      crooked.push(`${name(head)} takes the place of a card in \`${path(el)}\`, so its ${cards.length} cards, which fit in one row, ` +
        "stand in two: put it above them");
    }
    // A text with room to spare is put in the middle, a longer one fills its box and begins at the left.
    const lines = by(cards.flatMap((c) => [...new Set(words.filter((t) => inside(t.el, c)).map((t) => block(t.el)))].filter((b) => b !== c)
      .map((b) => {
        const rects = words.filter((t) => block(t.el) === b).flatMap((t) => t.boxes);
        const [left, right] = [Math.min(...rects.map((r) => r.left)), Math.max(...rects.map((r) => r.right))];
        const rows = new Set(rects.map((r) => Math.round((r.top + r.height / 2) / 4))).size;
        const middle = Math.abs((left + right) / 2 - (box(c).left + box(c).right) / 2) < 3;
        return { b, rows, from: left - box(c).left, middle, as: `${b.tagName} ${b.className}` };
      })).filter((l) => /^(start|left)$/.test(style(l.b).textAlign) && style(l.b).direction !== "rtl"), (l) => l.as);
    for (const same of lines) {
      const [one, more] = [same.find((l) => l.rows === 1 && l.middle), same.find((l) => l.rows > 1)];
      if (one && more && one.from - more.from > 8) {
        crooked.push(`in the cards of \`${path(el)}\`, ${name(one.b)} stands in the middle and ${name(more.b)} begins at the left: ` +
          "give both the same alignment");
        break;
      }
    }
  }
  // Boxes one below the other whose lines begin at the left of a block that stands in the middle: in
  // each box somewhere else, by the length of its longest line.
  for (const el of elements) {
    if (el.children.length < 2) continue;
    const boxes = by([...el.children].filter((k) => box(k).height > 24 && seen(k) && card(k)), (k) => `${k.tagName} ${k.classList[0]}`)
      .sort((a, b) => b.length - a.length)[0] || [];
    if (boxes.length < 2 || boxes.some((c, i) => i && (box(c).top < box(boxes[i - 1]).bottom - 2 || Math.abs(box(c).left - box(boxes[0]).left) > 2 ||
      Math.abs(box(c).width - box(boxes[0]).width) > 2))) continue;
    const starts = boxes.map((c) => {
      const mine = words.filter((t) => inside(t.el, c));
      const rects = mine.flatMap((t) => t.boxes);
      const rows = new Set(rects.map((r) => Math.round((r.top + r.height / 2) / 4))).size;
      if (rows < 2 || !mine.every((t) => /^(start|left)$/.test(style(block(t.el)).textAlign))) return undefined;
      const [left, right] = [Math.min(...rects.map((r) => r.left)), Math.max(...rects.map((r) => r.right))];
      const even = rects.every((r) => r.left - left < 2);
      return even && Math.abs((left + right) / 2 - (box(c).left + box(c).right) / 2) < 4 ? Math.round(left - box(c).left) : undefined;
    });
    if (starts.includes(undefined) || Math.max(...starts) - Math.min(...starts) < 4) continue;
    crooked.push(`the ${boxes.length} boxes one below the other in \`${path(el)}\` have their words ${starts.slice(0, 4).join(", ")} px from their ` +
      "left edge: each block of lines stands in the middle by itself. Let all begin on one line, or centre the lines too");
  }
  // Cards one below the other in a narrow column, and beside them nothing where more of them fit.
  // A column in the middle, as of a feed, is meant to be one.
  const reach = Math.max(0, ...solid.filter((s) => !s.el.closest("header, footer, nav, [role=banner], [role=contentinfo]") && !pinned(s.el))
    .map((s) => Math.min(wide, s.r.right)));
  for (const el of wide < 900 ? [] : elements) {
    if (el.children.length < 2 || !seen(el) || pinned(el) || el.closest("nav, aside, dialog, [role=dialog], [role=listbox], [role=menu]")) continue;
    const cards = by([...el.children].filter((k) => box(k).height > 100 && seen(k) && card(k)), (k) => `${k.tagName} ${Math.round(box(k).width / 2)}`)
      .sort((a, b) => b.length - a.length)[0] || [];
    if (cards.length < 2 || cards.some((c, i) => i && box(c).top < box(cards[i - 1]).bottom - 1)) continue;
    const [first, last] = [box(cards[0]), box(cards[cards.length - 1])];
    const room = Math.round(reach - first.right);
    if (room < first.width + 16 || Math.abs(first.left + first.width / 2 - wide / 2) < wide / 10) continue;
    if (solid.some((s) => s.r.left >= first.right && s.r.bottom > first.top && s.r.top < last.bottom && !inside(s.el, el))) continue;
    const grid = [...chain(el)].find((a) => /grid/.test(style(a).display) && style(a).gridTemplateColumns.trim().split(/\s+/).length > 1 &&
      [...a.children].filter((k) => seen(k) && !/absolute|fixed/.test(style(k).position)).length === 1);
    crooked.push(`the ${cards.length} cards in \`${path(el)}\` stand one below the other, ${Math.round(first.width)} px wide, with ${room} px empty ` +
      "beside them: put them side by side" + (grid ? `. The columns are on \`${path(grid)}\`, whose only child is one box around the cards: ` +
      "they belong on that box" : ""));
  }
  // A bare heading that got half of the row, or a third of it, and its whole group of cards the other:
  // the columns were meant for the cards. One with columns of its own size, or that stays in sight, is meant.
  for (const el of elements) {
    if (!/grid/.test(style(el).display)) continue;
    const [head, group, ...more] = [...el.children].filter((k) => seen(k) && !/absolute|fixed/.test(style(k).position));
    if (!group || more.length || !head.matches(HEADS) || style(head).position === "sticky" || !across(head, group) ||
      Math.abs(box(head).width - box(group).width) > 3) continue;
    const cards = by([...group.children].filter((k) => box(k).height > 60 && seen(k) && card(k)), (k) => `${k.tagName} ${Math.round(box(k).width / 2)}`)
      .sort((a, b) => b.length - a.length)[0] || [];
    const rows = new Set(cards.map((c) => Math.round(box(c).top / 4))).size;
    const under = Math.round(box(group).bottom - Math.max(...words.filter((t) => inside(t.el, head)).flatMap((t) => t.boxes.map((r) => r.bottom))));
    if (cards.length < 3 || rows < 2 || !(under > 200)) continue;
    crooked.push(`${name(head)} stands beside its ${cards.length} cards in \`${path(el)}\`, with ${under} px empty below it, and takes room from ` +
      `them: they stand in ${rows} rows, ${Math.round(box(group).width)} px wide. Put it above them, and let them have the whole width`);
  }
  add("uneven_cards", crooked, (c) => c);

  // --- Sections -------------------------------------------------------------------------------------
  // The headings of the page's own sections: not those of its frame, nor of a box in it.
  const FRAME = "nav, aside, dialog, [role=dialog], [role=banner], [role=contentinfo], [role=navigation], [role=complementary]";
  const framed = (el) => [...chain(el)].some((a) => a.matches(FRAME) ||
    (a.matches("header, footer") && !a.closest("main, article, section")) ||
    (a !== el && a !== root && a !== doc.body && card(a) && box(a).width < wide - 8));
  const extent = (pieces) => {
    const rects = pieces.flatMap((t) => t.boxes);
    return { left: Math.min(...rects.map((r) => r.left)), right: Math.max(...rects.map((r) => r.right)),
      top: Math.min(...rects.map((r) => r.top)), bottom: Math.max(...rects.map((r) => r.bottom)) };
  };
  const headings = elements.filter((el) => el.tagName === "H2" && !el.closest("[aria-hidden=true]") && !framed(el))
    .map((el) => ({ el, mine: words.filter((t) => inside(t.el, el)) })).filter((h) => h.mine.length)
    .map(({ el, mine }) => ({ el, size: Math.max(...mine.map((t) => parseFloat(style(t.el).fontSize))), ...extent(mine) }));
  const odds = [];
  // Two sizes may be meant, such as a larger one for the call at the end. Three are an accident.
  const sizes = [];
  for (const h of [...headings].sort((a, b) => b.size - a.size)) {
    if (!sizes.length || sizes.at(-1).size - h.size > 2) sizes.push(h);
  }
  if (sizes.length > 2 && sizes[0].size >= 1.3 * sizes.at(-1).size) {
    odds.push(`the section headings (h2) of the page come in ${sizes.length} sizes: ` +
      `${sizes.slice(0, 4).map((h) => `${name(h.el)} ${Math.round(h.size)} px`).join(", ")}. Give one rank one size`);
  }
  // A heading that begins neither where the others do nor in the middle, over a column of its own
  // that is less than half as wide as the page's: its box has shrunk to its words.
  const edge = by(headings, (h) => Math.round(h.left / 4)).sort((a, b) => b.length - a.length)[0] || [];
  if (wide >= 700 && edge.length > 1 && edge[0].left < wide / 3) {
    const from = edge[0].left;
    const things = [...words.map((t) => ({ el: t.el, rects: t.boxes })),
      ...elements.filter((el) => PICTURES.has(el.tagName) && seen(el)).map((el) => ({ el, rects: [box(el)] }))];
    for (const h of headings) {
      const s = style(h.el);
      if (h.left - from < 24 || !/^(start|left)$/.test(s.textAlign) || s.direction === "rtl") continue;
      if (Math.abs((h.left + h.right) / 2 - wide / 2) < 12) continue;
      const beside = things.some((o) => o.rects.some((r) => r.left < h.left - 4 && r.bottom > h.top && r.top < h.bottom + 120));
      const around = h.el.parentElement ? extent(words.filter((t) => inside(t.el, h.el.parentElement))) : h;
      if (beside || around.right - around.left >= (wide - 2 * from) / 2) continue;
      odds.push(`${name(h.el)} begins ${Math.round(h.left - from)} px to the right of ${edge.length} other section headings, with nothing ` +
        "beside it, and does not stand in the middle either: its box has shrunk to its words. Let it begin where they do");
    }
  }
  // A heading beside the middle whose own text stands in the middle below it: where the words are
  // counts, for a heading centred in a box of its own at the left looks just as crooked.
  for (const el of elements) {
    if (!el.matches("h1, h2") || !seen(el) || el.closest("[aria-hidden=true]") || framed(el)) continue;
    const next = el.nextElementSibling;
    if (!next || !next.matches("p, div") || !seen(next)) continue;
    // "Nothing here yet", with a title, a picture or a button of its own, stands in the middle of its place.
    if (next.querySelector(`${HEADS}, ${CONTROLS}, svg, img`) || card(next) || holds(next)) continue;
    const [mine, its] = [el, next].map((e) => words.filter((t) => inside(t.el, e)));
    if (!mine.length || !its.length || !its.every((t) => style(t.el).textAlign === "center")) continue;
    const [h, p] = [extent(mine), extent(its)];
    const [middle, away] = [(p.left + p.right) / 2, Math.round((p.left + p.right - h.left - h.right) / 2)];
    const around = box(el.parentElement);
    if (p.top < h.bottom - 2 || Math.abs(middle - (around.left + around.right) / 2) > 12 || Math.abs(away) < 24) continue;
    odds.push(`${name(el)} stands ${Math.abs(away)} px further ${away > 0 ? "left" : "right"} than the text that belongs to it, ` +
      "which is in the middle below it: align both the same way");
  }
  // A heading at the left edge over a list or a grid that is narrower and stands in the middle.
  for (const el of elements) {
    if (!el.matches("h1, h2, h3") || !seen(el) || el.closest("[aria-hidden=true]") || framed(el) || !el.parentElement) continue;
    const next = el.nextElementSibling;
    if (!next || !next.matches("ul, ol, dl, div") || !seen(next) || card(next) || holds(next)) continue;
    const [s, p, h, b] = [style(el), style(el.parentElement), extent(words.filter((t) => inside(t.el, el))), box(next)];
    const around = box(el.parentElement);
    const [from, to] = [around.left + parseFloat(p.paddingLeft), around.right - parseFloat(p.paddingRight)];
    const parts = [...next.children].filter((k) => words.some((t) => inside(t.el, k)));
    if (parts.length < 2 || !/^(start|left)$/.test(s.textAlign) || s.direction === "rtl" || Math.abs(h.left - from) > 8) continue;
    const its = words.filter((t) => inside(t.el, next));
    if (b.left - from < 24 || Math.abs(b.left - from - (to - b.right)) > 8 || its.every((t) => style(t.el).textAlign === "center")) continue;
    odds.push(`${name(el)} begins ${Math.round(b.left - from)} px to the left of what stands below it, \`${path(next)}\`, which is narrower and in ` +
      "the middle: let both begin on one line, or centre the heading too");
  }
  // Headings over the whole width that begin at the left in some sections and stand in the middle in others. The
  // last one may be the call at the end, and one with something beside it has half the width by intention.
  const alone = headings.filter((h) => !solid.some((s) => !inside(s.el, h.el) && s.r.top < h.bottom && s.r.bottom > h.top &&
    (s.r.left >= h.right || s.r.right <= h.left)));
  const centred = alone.filter((h) => style(h.el).textAlign === "center" && h !== headings.at(-1));
  const atLeft = alone.filter((h) => edge.includes(h) && style(h.el).textAlign !== "center");
  if (wide >= 700 && centred.length > 1 && atLeft.length > 1) {
    const some = (list) => list.slice(0, 2).map((h) => `"${short(h.el.innerText)}"`).join(", ");
    odds.push(`${atLeft.length} section headings begin at the left, such as ${some(atLeft)}, and ${centred.length} stand in the ` +
      `middle, such as ${some(centred)}: align all of them the same way`);
  }
  // A long stretch at the left with nothing beside it, on a page that otherwise uses its whole width.
  const frame = (el) => [...chain(el)].some((a) => a.matches(FRAME) || (a.matches("header, footer") && !a.closest("main, article, section")));
  const opening = elements.find((el) => el.tagName === "H1");
  const top = opening && (opening.closest("section, header") || opening.parentElement);
  const bare = [];
  if (wide >= 1000 && style(root).direction !== "rtl" && style(doc.body).direction !== "rtl") {
    const drawn = elements.filter((el) => el !== root && el !== doc.body && seen(el) && (box(el).width < wide - 8
      ? paints(el) || style(el).boxShadow !== "none" || ["Top", "Right", "Bottom", "Left"].some((side) => line(style(el), side))
      : /url/.test(style(el).backgroundImage) || drawsBehind(el)));
    const all = [...words.flatMap((t) => t.boxes.map((r) => ({ el: t.el, r, words: t.words }))), ...drawn.map((el) => ({ el, r: box(el) }))]
      .filter((s) => s.r.height > 2 && s.r.right > 0 && s.r.left < wide && !frame(s.el) && !pinned(s.el));
    const from = Math.max(0, Math.min(...all.map((s) => s.r.left)));
    const to = Math.min(wide, Math.max(...all.map((s) => s.r.right)));
    const [span, middle] = [to - from, (from + to) / 2];
    const across = (s) => s.r.right > from + span * 0.62 ||
      (s.r.left > from + span * 0.2 && Math.abs((s.r.left + s.r.right) / 2 - middle) < span * 0.04);
    const taken = [];
    for (const { r } of all.filter(across).sort((a, b) => a.r.top - b.r.top)) {
      if (taken.length && r.top <= taken.at(-1)[1]) taken.at(-1)[1] = Math.max(taken.at(-1)[1], r.bottom);
      else taken.push([r.top, r.bottom]);
    }
    const free = (a, b) => !taken.some(([t, u]) => t < b - 1 && u > a + 1);
    const runs = [];
    let run = null;
    for (const s of all.filter((s) => !across(s)).sort((a, b) => a.r.top - b.r.top)) {
      if ((top && inside(s.el, top)) || !free(s.r.top, s.r.bottom)) {
        run = null;
      } else if (run && s.r.top - run.bottom <= 260 && free(run.top, s.r.bottom)) {
        run.items.push(s);
        run.bottom = Math.max(run.bottom, s.r.bottom);
        run.right = Math.max(run.right, s.r.right);
      } else {
        run = { items: [s], top: s.r.top, bottom: s.r.bottom, right: s.r.right };
        runs.push(run);
      }
    }
    const sum = (list) => list.reduce((n, h) => n + h, 0);
    const used = sum(taken.map(([a, b]) => b - a));
    // A page of narrow text, such as a guide, is meant to be one, and so is a form.
    for (const r of span >= 700 && used >= sum(runs.map((r) => r.bottom - r.top)) ? runs : []) {
      // The heading at its end belongs to the wide part that follows.
      while (r.items.length && r.items.at(-1).el.closest(HEADS)) r.items.pop();
      r.bottom = Math.max(...r.items.map((s) => s.r.bottom));
      const said = r.items.filter((s) => s.words);
      const room = Math.round(to - r.right);
      if (r.bottom - r.top < 400 || room < span * 0.35 || said.length < 2 || r.items.some((s) => s.el.matches(FIELDS))) continue;
      bare.push(`from "${short(said[0].words)}" down to "${short(said.at(-1).words)}", over ${Math.round(r.bottom - r.top)} px, ` +
        `everything stands at the left and the ${room} px beside it are empty, while the rest of the page uses its whole width: ` +
        "put what belongs to it beside it, or let it use the width");
    }
  }
  odds.push(...bare);
  add("uneven_sections", odds, (o) => o);

  // --- The same things shown twice --------------------------------------------------------------------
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
  add("shown_twice", twice, (t) => t);

  // --- Out of line -------------------------------------------------------------------------------------
  const middle = (r) => r.top + r.height / 2;
  /** The pieces of text in `el`, without those of a drawing. */
  const said = (el) => (held.get(el) || []).filter((p) => p.boxes);
  const leftOf = (pieces) => Math.min(...pieces.flatMap((p) => p.boxes.map((r) => r.left)));
  const rightOf = (pieces) => Math.max(...pieces.flatMap((p) => p.boxes.map((r) => r.right)));
  /** `el` and what is around it, up to `around`. */
  const upTo = (el, around) => {
    const way = [];
    for (const a of chain(el)) {
      way.push(a);
      if (a === around) break;
    }
    return way;
  };
  // A sign and its word, such as a logo: in one row, but the one hangs lower than the other.
  const hung = [];
  for (const el of elements) {
    if (!/^(svg|IMG)$/.test(el.tagName) || el.ownerSVGElement || !seen(el) || placed(el)) continue;
    const sign = box(el);
    if (sign.height < 16 || sign.height > 64 || sign.width > sign.height * 1.5 || sign.width < 8) continue;
    let around = up(el);
    for (let n = 0; n < 2 && around && !said(around).length; n++) around = up(around);
    const mine = said(around);
    const rects = mine.flatMap((p) => p.boxes);
    if (!rects.length || mine.reduce((n, p) => n + p.words.length, 0) > 40) continue;
    if (rects.some((r) => Math.abs(middle(r) - middle(rects[0])) > 2)) continue;
    const gap = Math.max(leftOf(mine) - sign.right, sign.left - rightOf(mine));
    const size = Math.max(...mine.map((p) => p.size));
    if (gap < -1 || gap > 20 || sign.height < size || mine.some((p) => placed(p.el))) continue;
    // What is drawn may stand elsewhere in its box than in the middle.
    const strokes = [...el.querySelectorAll("path, rect, circle, ellipse, line, polygon, polyline, use, image")]
      .filter((d) => !d.closest("defs, clipPath, mask, symbol, pattern") && (style(d).fill !== "none" || style(d).stroke !== "none")).map(box);
    const ink = strokes.length ? (Math.min(...strokes.map((r) => r.top)) + Math.max(...strokes.map((r) => r.bottom))) / 2 : middle(sign);
    const off = [middle(sign), ink].map((m) => middle(rects[0]) - m);
    const least = Math.min(...off.map(Math.abs));
    if (off[0] * off[1] <= 0 || least <= Math.max(4, sign.height * 0.18) || least > sign.height / 2 + size / 2) continue;
    hung.push(`the sign and the word of ${name(around)} are not in line: the word hangs ${Math.round(least)} px ${off[0] > 0 ? "lower" : "higher"}`);
  }
  add("out_of_line", [...new Set(hung)], (h) => h);
  // The entries of one row, such as "Home / Prices", of which one hangs lower. Under a picture each has a place
  // of its own.
  const uneasy = [];
  for (const el of elements) {
    if (!el.matches("ul, ol") || !el.closest("nav, header, [role=navigation], [role=banner]") || !seen(el)) continue;
    const parts = [...el.children].map((k) => ({ k, mine: said(k) }))
      .filter(({ k, mine }) => mine.length && mine.every((p) => p.boxes.length === 1) && !k.querySelector("svg, img, picture, canvas"));
    parts.slice(1).some((b, i) => {
      const a = parts[i];
      const [x, y] = [a.mine.at(-1), b.mine[0]];
      const off = middle(y.boxes[0]) - middle(x.boxes[0]);
      const gap = y.boxes[0].left - x.boxes[0].right;
      if (x.size !== y.size || gap < 0 || gap > 60 || Math.abs(off) < 3 || Math.abs(off) > x.size * 1.2) return false;
      return uneasy.push(`"${short(x.words, 24)}" and "${short(y.words, 24)}" stand side by side in \`${path(el)}\`, and one hangs ` +
        `${Math.round(Math.abs(off))} px lower`);
    });
  }
  add("out_of_line", uneasy, (u) => u);
  // A header with more in its column than fits: what is too much goes on past the column's end.
  for (const bar of wide < 1000 ? [] : elements) {
    if (!bar.matches("header, [role=banner]") || !seen(bar) || box(bar).top > 200 || bar.closest("main, article, section")) continue;
    const ofContent = (el) => [box(el).left + parseFloat(style(el).paddingLeft), box(el).right - parseFloat(style(el).paddingRight)];
    const column = [bar, ...bar.querySelectorAll("div, nav")].find((el) => {
      const [from, to] = ofContent(el);
      return seen(el) && from >= 20 && to - from >= wide / 2 && Math.abs(from - (wide - to)) < 2;
    });
    if (!column) continue;
    const to = ofContent(column)[1];
    // What scrolls by itself may go on there, and what was moved is meant to stand where it does.
    const free = (el) => upTo(el, column).every((a) => a === column || (!placed(a) && style(a).overflowX === "visible"));
    const beyond = controls.filter((el) => inside(el, column) && said(el).length && free(el))
      .map((el) => ({ el, by: Math.round((ends(el, "Right") ? box(el).right : rightOf(said(el))) - to) })).filter((c) => c.by > 8)
      .sort((a, b) => b.by - a.by)[0];
    add("out_of_line", beyond ? [beyond] : [], (c) => `${name(c.el)} stands ${c.by} px past the end of \`${path(column)}\`, the column of the header, which ` +
      "has more in one row than fits");
  }
  // A bullet that stands in its text: the next line begins below it.
  const below = [];
  for (const el of elements) {
    if (!el.matches("ul, ol") || !seen(el)) continue;
    const under = [...el.children].filter((li) => {
      const s = style(li);
      if (s.display !== "list-item" || s.listStyleType === "none" || s.listStylePosition !== "inside") return false;
      if (!/^(start|left)$/.test(s.textAlign) || s.direction === "rtl") return false;
      const rects = said(li).flatMap((p) => p.boxes);
      const first = rects.filter((r) => Math.abs(middle(r) - middle(rects[0])) < 4);
      const next = rects.filter((r) => !first.includes(r));
      return next.length && Math.min(...next.map((r) => r.left)) < Math.min(...first.map((r) => r.left)) - 8;
    });
    if (under.length) {
      below.push(`in the list \`${path(el)}\` the second line of "${short(under[0].innerText)}" begins below the bullet, not below ` +
        "the first word");
    }
  }
  add("out_of_line", below, (b) => b);
  // A list a few pixels further in than its name: neither in line with it nor below it.
  const nearly = [];
  for (const el of elements) {
    if (!el.matches("ul, ol") || !el.closest("footer, [role=contentinfo]") || !seen(el) || el.children.length < 2) continue;
    const head = el.previousElementSibling;
    const parts = [...el.children].map(said).filter((p) => p.length).map(leftOf);
    if (!head || !said(head).length || parts.length < 2 || Math.max(...parts) - Math.min(...parts) > 1) continue;
    const off = parts[0] - leftOf(said(head));
    if (Math.abs(off) >= 2.5 && Math.abs(off) <= 7) {
      nearly.push(`the entries of \`${path(el)}\` begin ${Math.round(Math.abs(off))} px ${off > 0 ? "right" : "left"} of their heading ` +
        `"${short(head.innerText, 24)}": nearly in line with it, but not quite`);
    }
  }
  add("out_of_line", nearly, (n) => n);
  // A note over the whole width of the screen, whose line at its left is made for a box in the page.
  const washed = elements.filter((el) => {
    const s = style(el);
    const b = box(el);
    return wide >= 1000 && line(s, "Left") && parseFloat(s.borderLeftWidth) >= 2 && !line(s, "Right") && !line(s, "Bottom") && seen(el) &&
      b.left <= 0 && b.right >= wide - 1 && b.height < 300 && said(el).length && leftOf(said(el)) > 40;
  });
  add("no_margin", washed, (el) => `${name(el)} goes from one side of the screen to the other, so the line at its left stands at the very edge`);

  // --- What does not look as if it could be pressed ------------------------------------------------------
  const SETS = "nav, header, footer, menu, [role=menu], [role=toolbar], [role=tablist], [role=listbox], [role=group], table, [role=table], [role=grid], " +
    "ul, ol, label, summary, h1, h2, h3, h4, h5, h6";
  const boxless = (el) => !["Top", "Right", "Bottom", "Left"].some((side) => ends(el, side)) && style(el).boxShadow === "none" &&
    style(el).backgroundImage === "none" && !/underline/.test(style(el).textDecorationLine) &&
    ["::before", "::after"].every((w) => /^(none|normal|"")$/.test(getComputedStyle(el, w).content));
  const silent = [];
  for (const el of controls) {
    const mine = said(el);
    if (!el.matches("a[href], button, [role=button]") || offNow(el) || mine.length !== 1 || el.querySelector("svg, img, i, canvas")) continue;
    const [t] = mine;
    if (!upTo(t.el, el).every(boxless)) continue;
    const ink = style(t.el);
    // In a sentence: nothing at all tells the link from the words around it.
    const sentence = el.parentElement?.closest("p, dd, li");
    if (el.matches("a") && style(el).display === "inline" && sentence && !el.closest("nav, header, footer, h1, h2, h3, h4, h5, h6")) {
      const beside = said(el.parentElement).filter((p) => p.el === el.parentElement);
      if (beside.length && alike(t.el, beside[0].el) && beside.reduce((n, p) => n + p.words.length, 0) >= 40) {
        silent.push(`${name(el)} is a link in a sentence, and nothing tells it from the words around it`);
      }
      continue;
    }
    // Alone below a text: a button whose box nobody sees, so its words are pushed out of line as well.
    const b = box(el);
    const pad = Math.round(t.boxes[0].left - b.left);
    if (t.boxes.length !== 1 || t.words.length > 30 || Number(ink.fontWeight) > 500 || ink.direction === "rtl" || pad < 8 || pad > 40 ||
      Math.abs(pad - parseFloat(style(el).paddingLeft)) > 2 || el.closest(SETS) ||
      ["aria-expanded", "aria-haspopup", "aria-pressed", "aria-selected", "aria-controls"].some((a) => el.hasAttribute(a))) continue;
    let around = up(el);
    const others = () => said(around).filter((p) => !inside(p.el, el));
    for (let n = 0; n < 3 && around && !others().length; n++) around = up(around);
    if (!around || others().some((p) => p.boxes.some((r) => r.top < b.bottom && r.bottom > b.top))) continue;
    const above = others().filter((p) => p.boxes.at(-1).bottom <= b.top + 2).sort((p, q) => q.boxes.at(-1).bottom - p.boxes.at(-1).bottom)[0];
    if (!above || control(above.el) || b.top - above.boxes.at(-1).bottom > 60 || Math.abs(leftOf([above]) - b.left) > 2) continue;
    if (!others().some((p) => !control(p.el) && !p.el.closest(HEADS) && style(p.el).color === ink.color)) continue;
    silent.push(`${name(el)} can be pressed but looks like plain text: it has no box, no line and no color of its own, and begins ${pad} px ` +
      `to the right of "${short(above.words, 24)}" above it`);
  }
  add("plain_action", silent, (s) => s);

  // --- Nothing here, and no way on -----------------------------------------------------------------------
  // "No servers. Create your first server to get started.", and no button that does it.
  const NONE = new RegExp("^(no|none|nothing|you have no|you don.t have any|geen|nog geen|(je|u) hebt (nog )?geen|nenhuma?|sem|você não tem|" +
    "noch keine?|keine?|aucune?|vous n.avez|ningún|ninguna?|sin|no hay|no tienes|nessuna?|non hai)\\s", "i");
  const FIRST = new RegExp("(?:^|\\s)(?:your|je|jouw|uw|seus?|suas?|deine?n?|ihre?n?|votre|ton|ta|tus?|sus?|il tuo|la tua)\\s+" +
    "(?:first|eerste|primeir[oa]|erste[nrs]?|premi[eè]re?|primer[oa]?|prim[oa])\\s+(\\p{L}{3,})", "iu");
  const stuck = [];
  for (const t of words) {
    if (t.words.length > 60 || !NONE.test(`${t.words} `) || control(t.el) || t.el.closest(FRAME)) continue;
    let around = up(t.el);
    while (around && around !== doc.body && said(around).length < 2) around = up(around);
    const asks = said(around).find((p) => p.el !== t.el && p.words.length <= 120 && FIRST.test(p.words));
    if (!asks || around === doc.body) continue;
    // Any control in its part of the page may be the way on, and elsewhere one that names the thing.
    const what = FIRST.exec(asks.words)[1].toLowerCase().slice(0, 6);
    const place = [...chain(around)].find((a) => card(a) || a.matches("section, article, main, body"));
    const goes = controls.some((el) => !el.closest(FRAME) &&
      (inside(el, place) || `${el.innerText || el.getAttribute("aria-label") || el.value || ""}`.toLowerCase().includes(what)));
    if (!goes) stuck.push(`"${short(t.words)}" stands over "${short(asks.words, 60)}" in \`${path(around)}\`, and nothing on the page does that`);
  }
  add("dead_end", stuck, (s) => s);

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

  // --- Contrast ------------------------------------------------------------------------------------
  const pale = [];
  for (const t of [...words].sort((a, b) => a.boxes[0].top - b.boxes[0].top)) {
    if (offNow(t.el) || !/[\p{L}\p{N}]/u.test(t.words)) continue;
    const s = style(t.el);
    const size = parseFloat(s.fontSize);
    const needs = size >= 24 || (size >= 18.66 && Number(s.fontWeight) >= 700) ? 3 : 4.5;
    const both = shownIn(t.el, t.boxes.reduce((a, b) => (b.width > a.width ? b : a)));
    if (!both) continue;
    const is = ratio(both.ink, both.back);
    if (is < needs - 0.01) pale.push({ el: t.el, is, needs, colors: `${hex(both.ink)} on ${hex(both.back)}` });
  }
  const pairsOf = by(pale, (p) => `${p.colors} ${p.needs}`).sort((a, b) => a[0].is - b[0].is);
  for (const group of pairsOf) {
    const [p] = group;
    const who = [...new Set(group.map((g) => name(g.el)))];
    const more = who.length > 3 ? ` and ${who.length - 3} more` : "";
    const text = `text in ${p.colors} has a contrast of ${(Math.floor(p.is * 100) / 100).toFixed(2)}:1 and needs ${p.needs}:1: ` +
      who.slice(0, 3).join(", ") + more;
    found.push({ kind: "low_contrast", text, count: who.length });
  }

  // --- Controls: names and sizes ------------------------------------------------------------------------
  const readable = (el) => {
    let text = "";
    for (const node of el.childNodes) {
      if (node.nodeType === Node.TEXT_NODE) text += node.data;
      else if (node instanceof Element && node.getAttribute("aria-hidden") !== "true" && style(node).display !== "none") {
        text += ` ${node.getAttribute("aria-label") || node.getAttribute("alt") || readable(node.shadowRoot || node)} `;
        if (node.tagName === "SLOT") for (const given of node.assignedNodes()) text += ` ${given.textContent} `;
      }
    }
    return text.trim();
  };
  const named = (el) => {
    const refs = (el.getAttribute("aria-labelledby") || "").split(/\s+/).filter(Boolean);
    if (refs.some((id) => el.getRootNode().getElementById(id)?.textContent.trim())) return true;
    if (["aria-label", "title", "placeholder", "alt"].some((a) => el.getAttribute(a)?.trim())) return true;
    if (el.labels && [...el.labels].some((l) => l.textContent.trim())) return true;
    if (el.matches("input[type=submit], input[type=reset]") && !el.hasAttribute("value")) return true;
    if (el.matches("input[type=submit], input[type=reset], input[type=button]")) return el.value.trim() !== "";
    if (el.matches(FIELDS)) return false;
    return readable(el) !== "";
  };
  const unnamed = controls.filter((el) => !el.closest("[aria-hidden=true]") && !named(el));
  add("no_name", unnamed, (el) => {
    if (el.matches(FIELDS)) return `\`${path(el)}\` has no label`;
    const icon = el.querySelector("svg, img, i, span") ? "shows only an icon, with" : "is empty, with";
    return `\`${path(el)}\` ${icon} no text and no aria-label`;
  });

  if (touch) {
    const target = (el) => el.matches("input[type=checkbox], input[type=radio]") && el.labels?.length ? [el, ...el.labels] : [el];
    const inSentence = (el) => el.tagName === "A" && style(el).display.startsWith("inline") &&
      [...(up(el)?.childNodes || [])].some((n) => n.nodeType === Node.TEXT_NODE && /[\p{L}\p{N}]/u.test(n.data));
    const small = [];
    for (const el of controls) {
      if (offNow(el) || inSentence(el)) continue;
      const parts = target(el);
      if (parts.some((p) => box(p).width >= 24 && box(p).height >= 24)) continue;
      const r = box(el);
      const [x, y] = [r.left + r.width / 2, r.top + r.height / 2];
      const mine = (dx, dy) => at(x + dx, y + dy, el)?.slice(0, 1).some((e) => parts.some((p) => inside(e, p)));
      if (mine(0, 0) === undefined || !mine(0, 0)) continue;
      // Room around it may take the finger too: padding of a parent does not, a bigger ::after does.
      const across = r.width >= 24 || (mine(-11.5, 0) && mine(11.5, 0));
      const down = r.height >= 24 || (mine(0, -11.5) && mine(0, 11.5));
      if (across && down) continue;
      // A small target with nothing else near it is still easy to hit.
      const near = controls.some((o) => {
        if (o === el || inside(o, el) || inside(el, o)) return false;
        const b = box(o);
        const [dx, dy] = [Math.max(b.left - x, 0, x - b.right), Math.max(b.top - y, 0, y - b.bottom)];
        return Math.hypot(dx, dy) < 12 + (b.width < 24 || b.height < 24 ? 6 : 0);
      });
      if (near || (!across && !down)) small.push({ el, size: `${Math.round(r.width)}×${Math.round(r.height)}` });
    }
    add("small_target", small, (s) => `${name(s.el)} is ${s.size} px, a finger needs 24×24`);
  }

  // --- Where links lead ----------------------------------------------------------------------------------
  const nowhere = [];
  const links = new Map();
  for (const el of elements) {
    if (el.tagName !== "A" || !el.hasAttribute("href")) continue;
    const href = el.getAttribute("href").trim();
    if (href === "" || /^javascript:\s*(void\b.*|;*)$/i.test(href)) nowhere.push({ el, why: `href="${short(href)}"` });
    else if (href === "#") {
      if (!/\b(top|topo|arriba|haut|oben)\b/i.test(el.innerText + el.getAttribute("aria-label"))) nowhere.push({ el, why: 'href="#"' });
    } else if (/^#[^/!]/.test(href) && href !== "#top") {
      let id = href.slice(1);
      try {
        id = decodeURIComponent(id);
      } catch {
        // Kept as it is written.
      }
      if (!doc.getElementById(id) && !doc.getElementsByName(id).length) nowhere.push({ el, why: `nothing here has the id "${short(id)}"` });
    } else if (/^https?:$/.test(el.protocol) && el.origin === location.origin && !links.has(el.pathname + el.search)) {
      links.set(el.pathname + el.search, name(el));
    }
  }
  add("dead_link", nowhere, (n) => `${name(n.el)} leads nowhere (${n.why})`);

  // --- Structure and reading --------------------------------------------------------------------------------
  if (!doc.title.trim()) found.push({ kind: "headings", text: "the page has no <title>", count: 1 });
  const heads = elements.filter((el) => el.matches("h1, h2, h3, h4, h5, h6, [role=heading][aria-level]") && el.checkVisibility())
    .map((el) => ({ el, level: Number(el.getAttribute("aria-level") || el.tagName[1]) }));
  const firsts = heads.filter((h) => h.level === 1);
  if (words.length && !firsts.length) found.push({ kind: "headings", text: "the page has no h1", count: 1 });
  if (firsts.length > 1) {
    const text = `the page has ${firsts.length} h1 headings: ${firsts.slice(0, 3).map((h) => name(h.el)).join(", ")}`;
    found.push({ kind: "headings", text, count: 1 });
  }
  const skips = heads.map((h, i) => ({ ...h, after: i ? heads[i - 1].level : h.level })).filter((h) => h.level > h.after + 1);
  add("headings", skips, (h) => `${name(h.el)} is an h${h.level} right after an h${h.after}`);

  const tiny = words.filter((t) => {
    const size = parseFloat(style(t.el).fontSize);
    return !t.el.closest("sup, sub") && ((size < 12 && t.words.length >= 20) || (size < 10 && t.words.length >= 2));
  });
  for (const group of by(tiny, (t) => style(t.el).fontSize)) {
    const who = [...new Set(group.map((t) => name(t.el)))];
    const more = who.length > 3 ? ` and ${who.length - 3} more` : "";
    const text = `text of ${Math.round(parseFloat(style(group[0].el).fontSize) * 10) / 10} px is too small to read: ` +
      who.slice(0, 3).join(", ") + more;
    found.push({ kind: "small_text", text, count: who.length });
  }
  // A drawing shrinks as a whole, its words too: what they say in the source is not what is seen.
  const shrunk = [];
  for (const el of elements) {
    if (el.tagName !== "text" || !el.ownerSVGElement || el.closest("[aria-hidden=true]") || !seen(el)) continue;
    const m = el.getScreenCTM();
    const size = m ? parseFloat(style(el).fontSize) * Math.sqrt(Math.abs(m.a * m.d - m.b * m.c)) : Infinity;
    if (size >= 9 || el.textContent.trim().length < 2) continue;
    let svg = el.ownerSVGElement;
    while (svg.ownerSVGElement) svg = svg.ownerSVGElement;
    shrunk.push({ el, svg, size });
  }
  add("small_text", by(shrunk, (t) => path(t.svg)), (group) => {
    const least = group.reduce((a, b) => (b.size < a.size ? b : a));
    return `the drawing \`${path(least.svg)}\` is shown so small that its words are only ${Math.round(least.size * 10) / 10} px: ` +
      `${group.slice(0, 3).map((t) => name(t.el)).join(", ")}${group.length > 3 ? ` and ${group.length - 3} more` : ""}. ` +
      "Draw it for this width with larger letters, or put its words beside it as text";
  });

  const long = [];
  for (const el of elements) {
    if (!el.matches("p, li, dd, blockquote, figcaption, div, section, article") || el.closest("pre, code, table")) continue;
    const mine = words.filter((t) => t.el === el || (t.el.parentElement === el && style(t.el).display === "inline"));
    if (!mine.length || el.innerText.length < 150) continue;
    const rows = new Map();
    let run = 0;
    let letters = 0;
    for (const t of mine) {
      letters += t.words.length;
      for (const r of t.boxes) {
        run += r.width;
        const row = Math.round((r.top + r.height / 2) / 8);
        rows.set(row, (rows.get(row) || 0) + r.width);
      }
    }
    const longest = Math.round(Math.max(...rows.values()) / (run / letters));
    if (rows.size > 1 && longest > 105) long.push({ el, longest });
  }
  add("long_lines", long, (l) => `${name(l.el)} has lines of about ${l.longest} characters; 60 to 80 read well`);

  // --- Too near its neighbour ----------------------------------------------------------------------------
  // Boxes that touch each other. Parts that are meant to be one piece, such as a field with its button or a
  // tab and its page, have no round corners where they meet.
  const SIDES = ["Top", "Right", "Bottom", "Left"];
  const CORNERS = { Top: ["TopLeft", "TopRight"], Right: ["TopRight", "BottomRight"], Bottom: ["BottomLeft", "BottomRight"], Left: ["TopLeft", "BottomLeft"] };
  const shaded = (s) => s.boxShadow !== "none" && s.boxShadow.split(/,(?![^(]*\))/).some((one) => {
    if (/inset/.test(one) || rgba(/[a-z-]+\([^)]*\)/.exec(one)?.[0] ?? "#0000")[3] <= 0.02) return false;
    // Without blur or spread it is a line along one side.
    const [, , blur = 0, spread = 0] = (one.replace(/[a-z-]+\([^)]*\)/, "").match(/-?[\d.]+px/g) ?? []).map(parseFloat);
    return blur + spread >= 1;
  });
  const lifted = (el) => {
    const s = style(el);
    return /absolute|fixed|sticky/.test(s.position) || s.float !== "none" || s.transform !== "none" || s.translate !== "none" ||
      SIDES.some((side) => s[`margin${side}`].startsWith("-"));
  };
  const frames = elements.filter((el) => el !== root && el !== doc.body && !el.ownerSVGElement && !PICTURES.has(el.tagName) &&
    !el.matches(TICKS) && !/^(inline|contents|table-(?!caption).*)$/.test(style(el).display) && box(el).width >= 40 && box(el).height >= 20 &&
    !el.closest("[aria-hidden=true]") && !lifted(el) && seen(el)).map((el) => {
    const shade = shaded(style(el));
    return { el, b: box(el), held: pin(el), on: layer(el), drawn: SIDES.filter((side) => shade || ends(el, side)) };
  }).filter((f) => f.drawn.length);
  const boxed = frames.filter((f) => f.drawn.length === 4);
  /** Whether `f` has a round corner on `side`, where `o` lies along it. */
  const roundTo = (f, side, o) => CORNERS[side].some((corner) => {
    if (parseFloat(style(f.el)[`border${corner}Radius`]) < 3) return false;
    const x = /Left/.test(corner) ? f.b.left : f.b.right;
    const y = /Top/.test(corner) ? f.b.top : f.b.bottom;
    return /Top|Bottom/.test(side) ? x > o.b.left - 4 && x < o.b.right + 4 : y > o.b.top - 4 && y < o.b.bottom + 4;
  });
  const shares = (from, to, lo, hi) => Math.min(to, hi) - Math.max(from, lo);
  const twin = (a, b) => a.el.parentElement === b.el.parentElement && a.el.tagName === b.el.tagName && a.el.className === b.el.className;
  const stuckTo = [];
  const meet = (a, b, side, other) => {
    const down = side === "Bottom";
    const gap = down ? b.b.top - a.b.bottom : b.b.left - a.b.right;
    const button = down && a.el.matches(FIELDS) && b.el.matches("button, [role=button], input[type=submit], a");
    if (gap < -1.5 || gap >= (button ? 4 : 2) || a.held !== b.held || a.on !== b.on || inside(a.el, b.el) || inside(b.el, a.el)) return;
    const along = down ? shares(a.b.left, a.b.right, b.b.left, b.b.right) : shares(a.b.top, a.b.bottom, b.b.top, b.b.bottom);
    const least = down ? Math.min(a.b.width, b.b.width) : Math.min(a.b.height, b.b.height);
    if (along < Math.max(18, least / 2)) return;
    // The days of a calendar, the keys of a keyboard.
    if (twin(a, b) && [a, b].every((f) => f.b.width <= 64 && f.b.height <= 64)) return;
    const together = a.el.closest("table, [role=table], [role=grid], [role=tablist], [role=radiogroup], [role=menu], [role=listbox]");
    if (together && together === b.el.closest("table, [role=table], [role=grid], [role=tablist], [role=radiogroup], [role=menu], [role=listbox]")) return;
    // Square boxes of one width, one on the other, are made as one: a name and its file.
    const uneven = Math.abs(a.b.left - b.b.left) > 3 || Math.abs(a.b.right - b.b.right) > 3;
    // Parts that fill one frame from side to side are the parts of it.
    const frame = boxed.filter((f) => inside(a.el, f.el) && inside(b.el, f.el)).sort((x, y) => x.b.width * x.b.height - y.b.width * y.b.height)[0];
    const fills = (f) => (down ? f.b.left - frame.b.left < 2.5 && frame.b.right - f.b.right < 2.5 : f.b.top - frame.b.top < 2.5 && frame.b.bottom - f.b.bottom < 2.5);
    if (frame && fills(a) && fills(b)) return;
    // A border left out just there says that the two are joined.
    const open = (f, at) => !line(style(f.el), at) && SIDES.some((s) => line(style(f.el), s));
    if (open(a, side) || open(b, other)) return;
    const framed = (f) => SIDES.every((s) => line(style(f.el), s));
    if (!roundTo(a, side, b) && !roundTo(b, other, a) && !(down && gap > -0.5 && !twin(a, b) && uneven && framed(a) && framed(b))) return;
    stuckTo.push({ a, b, gap: Math.max(0, Math.round(gap)), down });
  };
  const byTop = frames.filter((f) => f.drawn.includes("Top")).sort((a, b) => a.b.top - b.b.top);
  const byLeft = frames.filter((f) => f.drawn.includes("Left")).sort((a, b) => a.b.left - b.b.left);
  const near = (list, from, to, at) => {
    let [lo, hi] = [0, list.length];
    while (lo < hi) {
      const m = (lo + hi) >> 1;
      if (list[m].b[at] < from) lo = m + 1;
      else hi = m;
    }
    const some = [];
    for (; lo < list.length && list[lo].b[at] < to; lo++) some.push(list[lo]);
    return some;
  };
  for (const a of frames) {
    if (a.drawn.includes("Bottom")) for (const b of near(byTop, a.b.bottom - 1.5, a.b.bottom + 4, "top")) meet(a, b, "Bottom", "Top");
    if (a.drawn.includes("Right")) for (const b of near(byLeft, a.b.right - 1.5, a.b.right + 2, "left")) meet(a, b, "Right", "Left");
  }
  // Of boxes in boxes that all end at the same place, the largest are told.
  const size = (f) => f.b.width * f.b.height;
  const related = (a, b) => inside(a.el, b.el) || inside(b.el, a.el);
  const apartTold = [];
  for (const p of stuckTo.sort((x, y) => size(y.a) + size(y.b) - size(x.a) - size(x.b))) {
    if (!apartTold.some((q) => related(p.a, q.a) && related(p.b, q.b))) apartTold.push(p);
  }
  apartTold.sort((x, y) => x.a.b.top - y.a.b.top);
  add("stuck_together", apartTold, ({ a, b, gap, down }) => `${name(a.el)} and ${name(b.el)} ${down ? "below" : "beside"} it are two boxes with ` +
    `${gap || "no"}${gap ? " px" : " room"} between them. Give the box around both a \`gap\`, as everywhere on the site`);

  // Words at the edge of a box they are not in: a heading on top of a table, a sentence that runs into a button.
  const touching = [];
  const letters2 = /[\p{L}\p{N}].*[\p{L}\p{N}]/u;
  const ownBox = (t, f) => {
    for (const a of chain(t.el)) {
      if (inside(f.el, a)) return false;
      if (a !== t.el && style(a).display === "contents") continue;
      if (SIDES.some((side) => ends(a, side)) || shaded(style(a)) || lifted(a)) return true;
    }
    return true;
  };
  for (const t of words) {
    if (!letters2.test(t.words) || t.el.closest(`${CODE}, [aria-hidden=true], caption, legend, label, figcaption, dt, option`)) continue;
    const s = style(t.el);
    const [first, last] = [t.boxes[0], t.boxes.at(-1)];
    const lead = Math.max(0, ((parseFloat(style(block(t.el)).lineHeight) || 1.2 * parseFloat(s.fontSize)) - first.height) / 2);
    const hit = boxed.map((f) => {
      if (f.el.matches(FIELDS) || f.held !== pin(t.el)) return null;
      const wideEnough = (r) => shares(r.left, r.right, f.b.left, f.b.right) >= Math.min(20, r.width * 0.8);
      const under = first.top - lead - f.b.bottom;
      const above = f.b.top - last.bottom - lead;
      if (under > -2 && under < 1.5 && wideEnough(first)) return { f, where: "right below" };
      if (above > -2 && above < 1.5 && wideEnough(last) && !f.el.matches(CONTROLS)) return { f, where: "right above" };
      const beside = [first, last].find((r) => r.top + r.height / 2 > f.b.top && r.top + r.height / 2 < f.b.bottom &&
        ((f.b.left - r.right > -1 && f.b.left - r.right < 2.5) || (r.left - f.b.right > -1 && r.left - f.b.right < 2.5)));
      return beside && !/[([/“‘"'-]$/.test(t.words) && !/^[)\].,;:!?/”’"'-]/.test(t.words) ? { f, where: "against" } : null;
    }).filter(Boolean).find(({ f }) => !inside(t.el, f.el) && !inside(f.el, t.el) && !ownBox(t, f) &&
      !(control(t.el) && control(t.el) === control(f.el)) && !(t.el.closest("table") && t.el.closest("table") === f.el.closest("table")));
    if (hit && !touching.some((o) => block(o.t.el) === block(t.el) && o.f === hit.f)) touching.push({ t, ...hit });
  }
  add("stuck_together", touching, ({ t, f, where }) => `"${short(t.words)}" in \`${path(t.el)}\` stands ${where} the edge of ${name(f.el)}, ` +
    "with no room between them");

  // The name of a field that stands nearer to the field above than to its own.
  const astray = [];
  for (const field of controls) {
    const label = field.matches(FIELDS) && !field.matches(TICKS) && field.labels?.[0];
    if (!label || !seen(label)) continue;
    const own = said(label).filter((t) => !inside(t.el, field));
    if (!own.length) continue;
    const [l, f] = [extent(own), box(field)];
    if (l.bottom > f.top + 2) continue;
    const beyond = [...controls.filter((o) => o !== field && o.matches(`${FIELDS}, button`) && !o.matches(TICKS) && !inside(o, label)).map((o) => ({ el: o, r: box(o) })),
      ...words.filter((t) => !inside(t.el, label)).flatMap((t) => t.boxes.map((r) => ({ el: t.el, r })))]
      .filter((o) => o.r.bottom <= l.top + 2 && shares(o.r.left, o.r.right, l.left, l.right) > 8).sort((a, b) => b.r.bottom - a.r.bottom)[0];
    if (!beyond || !beyond.el.matches(`${FIELDS}, button`)) continue;
    const [above, below] = [l.top - beyond.r.bottom, f.top - l.bottom];
    if (above < 24 && above < below - 1.5) astray.push({ label, above, below, prev: beyond.el });
  }
  add("stuck_together", astray, (a) => `the label ${name(a.label)} stands ${Math.max(0, Math.round(a.above))} px below ${name(a.prev)} and ${Math.round(a.below)} px ` +
    "above its own field: it has to be nearer to its own");

  // A heading nearer to what ends above it than to what it is the heading of.
  const leaning = [];
  for (const el of elements) {
    if (!el.matches(HEADS) || !seen(el) || el.closest(`[aria-hidden=true], nav, table, ${CONTROLS}`)) continue;
    const mine = said(el);
    if (!mine.length) continue;
    const h = extent(mine);
    const around = boxed.filter((f) => inside(el, f.el)).sort((a, b) => size(a) - size(b))[0];
    const others = [...solid.filter((s) => !inside(s.el, el)), ...boxed.filter((f) => !inside(el, f.el) && !inside(f.el, el)).map((f) => ({ el: f.el, r: f.b, frame: true }))]
      .filter((o) => shares(o.r.left, o.r.right, h.left, h.right) > 8 && (!around || inside(o.el, around.el)) && pin(o.el) === pin(el));
    const above = others.filter((o) => o.r.bottom <= h.top + 3).sort((a, b) => b.r.bottom - a.r.bottom)[0];
    const below = others.filter((o) => o.r.top >= h.bottom - 3).sort((a, b) => a.r.top - b.r.top)[0];
    if (!above || !below) continue;
    // A short line over a heading, a sign or a label belongs to it.
    const ended = above.frame || above.el.matches(FIELDS) || (block(above.el).innerText || "").length >= 60;
    const [up, down] = [h.top - above.r.bottom, below.r.top - h.bottom];
    if (ended && up < 20 && up + 8 < down && 1.6 * up < down && down < 80) leaning.push({ el, up: Math.max(0, Math.round(up)), down: Math.round(down), above: above.el });
  }
  add("stuck_together", leaning, (l) => `the heading ${name(l.el)} stands ${l.up} px below ${name(l.above)}, which it has nothing to do with, and ${l.down} px above ` +
    "its own text: turn that round");

  // --- Lines that end or begin where no line may --------------------------------------------------------------
  // No browser begins a line with ")" or ends one with "(": the sentence is in pieces, each a block of its own.
  const pieces = [];
  const inOrder = [...words].sort((a, b) => (a.node.compareDocumentPosition(b.node) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1));
  inOrder.forEach((t, i) => {
    const next = inOrder[i + 1];
    if (!next || t.el.closest(`${CODE}, [aria-hidden=true]`) || next.el.closest(`${CODE}, [aria-hidden=true]`) || pinned(t.el) !== pinned(next.el)) return;
    const [end, start] = [t.boxes.at(-1), next.boxes[0]];
    if (start.top < end.bottom - 3 || start.top - end.bottom > 60 || shares(end.left - 400, end.right + 400, start.left, start.right) <= 0) return;
    if (/[([]$/.test(t.words) || /^[)\]](?:$|[\s.,;:])/.test(next.words) || /^[,;](?:$|\s)/.test(next.words)) pieces.push({ t, next });
  });
  add("broken_word", pieces, ({ t, next }) => `the sentence "${short(`${t.words} ${next.words}`, 60)}" is torn apart: "${short(t.words.slice(-20), 20)}" ends a line in ` +
    `\`${path(t.el)}\` and "${short(next.words, 20)}" begins the next. Its parts are blocks or flex items of their own: keep one sentence in one block, with inline links`);

  // --- Two marks before one entry --------------------------------------------------------------------------------
  const MARK = /^["']?[•·▪◦‣∙●○–—*✓✔→›»-]\s*["']?$/u;
  const marked = elements.filter((el) => {
    const s = style(el);
    if (s.display !== "list-item" || s.listStyleType === "none" || !seen(el) || box(el).left < 14) return false;
    const before = getComputedStyle(el, "::before");
    const dot = before.content !== "none" && before.content !== "normal" && (MARK.test(before.content) || (before.content === '""' &&
      parseFloat(before.width) >= 2 && parseFloat(before.width) <= 12 && parseFloat(before.height) <= 12 && (rgba(before.backgroundColor)[3] > 0 || before.backgroundImage !== "none")));
    return dot || /^[•·▪◦‣∙●]\s/u.test(said(el)[0]?.words ?? "");
  });
  add("shown_twice", by(marked, (el) => el.parentElement), (group) => `each entry of \`${path(group[0].parentElement)}\` has two marks before it, the list's own ` +
    `and one that was added, such as "${short(group[0].innerText)}": take \`list-style\` or the other away`);

  // --- In the wrong place, or too large for what it says ----------------------------------------------------
  // A button as wide as the page for one word.
  const vast = wide < 1000 ? [] : controls.filter((el) => el.matches("button, a, [role=button], input[type=submit]") && box(el).width >= 640 && box(el).height < 90 &&
    ends(el, "Left") && ends(el, "Right") && (el.innerText || el.value || "").trim().length <= 28 && !el.querySelector("img, picture") &&
    !el.matches("[aria-expanded], [aria-haspopup], [role=tab]") && !el.closest("summary, table, ul, ol, nav, [role=menu], [role=tablist], [role=listbox]"));
  add("stretched", vast, (el) => `${name(el)} is ${Math.round(box(el).width)} px wide for so few words: let it be as wide as they are (\`justify-self: start\`)`);
  // A line of the page at the edge of the screen, while its header, its text and its footer stand in one column.
  if (wide >= 1024 && style(root).direction !== "rtl") {
    const spots = (list) => list.map((t) => Math.min(...t.boxes.map((r) => r.left)));
    const heads = words.filter((t) => t.el.closest("h1, h2") && !pinned(t.el) && !t.el.closest("nav, aside, dialog"));
    const edges = words.filter((t) => t.el.closest("header, [role=banner], footer, [role=contentinfo]") && !t.el.closest("main, article, section"));
    const column = Math.min(...spots(heads), Infinity);
    if (Number.isFinite(column) && column > 100 && edges.length && Math.min(...spots(edges)) > Math.max(100, 0.6 * column)) {
      const strays = words.filter((t) => letters2.test(t.words) && !pinned(t.el) && !t.el.closest("aside, table, pre, dialog, header, footer, [role=dialog], [aria-hidden=true]") &&
        spots([t])[0] < column / 3 && spots([t])[0] >= 0 && style(block(t.el)).textAlign !== "center");
      const rows = new Set(strays.map((t) => Math.round(t.boxes[0].top / 12)));
      const letters = (list) => list.reduce((n, t) => n + t.words.length, 0);
      if (strays.length && rows.size <= 4 && letters(strays) < 0.1 * letters(words)) {
        add("out_of_line", [strays], (all) => `"${short(all.map((t) => t.words).join(" "), 60)}" in \`${path(all[0].el)}\` stands ${Math.round(spots([all[0]])[0])} px from the edge of the ` +
          `screen, while the page's own column begins at ${Math.round(column)} px: put it into the container the rest is in`);
      }
    }
  }
  // A card that goes from edge to edge of a phone.
  if (wide < 700) {
    const full = boxed.filter((f) => f.b.left <= 1 && f.b.right >= wide - 1 && f.b.height >= 40 && !f.held && f.on === root && !f.el.matches("dialog, main, header, footer") &&
      ["TopLeft", "TopRight", "BottomLeft", "BottomRight"].every((c) => parseFloat(style(f.el)[`border${c}Radius`]) >= 4) && said(f.el).length);
    add("no_margin", full.filter((f) => !full.some((o) => o !== f && inside(f.el, o.el))), (f) => `the box ${name(f.el)} has round corners and touches both sides of the screen: ` +
      "it stands outside the page's container");
  }
  // A name whose value is missing.
  const empty = elements.filter((el) => el.localName === "dd" && !said(el).length && !el.querySelector(`img, svg, canvas, video, progress, meter, ${CONTROLS}`) &&
    !el.closest("[aria-busy=true]") && el.previousElementSibling?.localName === "dt" && seen(el.previousElementSibling) && said(el.previousElementSibling).length &&
    ["::before", "::after"].every((w) => /^(none|normal|"")$/.test(getComputedStyle(el, w).content)) && el.checkVisibility());
  add("nameless_cells", empty, (el) => `"${short(el.previousElementSibling.innerText)}" in \`${path(el.parentElement)}\` stands there without a value: say "none" or leave the line out`);

  // --- An error where the page should be ------------------------------------------------------------------------
  // Whoever did something on the page before looking may have come to see just that.
  const FAILS = [
    /\b(?:failed|unable) to (?:load|fetch|get|reach|connect|retrieve)\b/i, /\b(?:could ?n[o'’]t|could not|cannot|can['’]t) (?:be )?(?:load|fetch|reach|connect|retriev)\w*/i,
    /\brequest failed\b/i, /\bsomething went wrong\b/i, /\binternal server error\b/i, /\b(?:kan|kon|kunnen|konden)\b.{0,50}\bniet\b.{0,20}\b(?:laden|geladen|ophalen|opgehaald|bereiken|bereikt)\b/i,
    /\ber (?:is|ging) iets (?:mis|fout)/i, /\bn[ãa]o (?:foi poss[íi]vel|conseguimos|p[ôo]de|puderam)\b.{0,40}\b(?:carreg|obter|busc|conect)/i, /\b(?:algo deu errado|falha ao (?:carregar|buscar|obter))\b/i,
    /\bkonnten? .{0,50}\bnicht (?:geladen|abgerufen|erreicht)\b/i, /\betwas ist schief\s?gelaufen\b/i, /\bno se (?:pudo|pudieron|ha podido) (?:cargar|obtener|conectar)/i, /\balgo (?:sali[óo]|ha ido) mal\b/i,
    /\bimpossible de (?:charger|r[ée]cup[ée]rer|joindre)\b/i, /\bune erreur (?:est survenue|s['’]est produite)\b/i, /\bimpossibile caricare\b/i, /\bsi [èe] verificato un errore\b/i,
  ];
  if (!asked) {
    const failing = words.filter((t) => {
      if (t.words.length > 160 || t.el.closest(`${CODE}, article, [aria-hidden=true], ${CONTROLS}`) || !FAILS.some((f) => f.test(t.words))) return false;
      // A sentence about errors in a text is none.
      return t.el.closest('[role=alert], [role=status], [class*="error" i], [class*="alert" i], [class*="danger" i], [class*="fail" i]') ||
        boxed.some((f) => inside(t.el, f.el) && said(f.el).reduce((n, p) => n + p.words.length, 0) < 220);
    });
    add("error_shown", failing.length ? [failing] : [], (all) => `the page says ${all.slice(0, 2).map((t) => `"${short(t.words, 60)}"`).join(" and ")}: nobody has seen yet how ` +
      "it looks when it works. Give it the data it needs (the recipe, a seed, a stand-in for the service), then look again. If the error is what you came to see, all is well");
  }
  doc.adoptedStyleSheets = doc.adoptedStyleSheets.filter((s) => s !== hits);
  scrollTo(0);
  return {
    title: doc.title,
    found,
    links: [...links].slice(0, 300).map(([to, from]) => ({ to, from })),
  };
}
