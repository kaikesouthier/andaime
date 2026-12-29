// What all parts of the page check share: the findings, what is on the page, and what lies at a point of it.
({ doc, root, everything, chain, seen, pinned, texts, scrollTo }) => {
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

  const elements = everything();
  const words = texts();
  const wide = root.clientWidth;
  const FIELDS = "input:not([type=hidden]), select, textarea";
  const ROLES = ["button", "link", "tab", "menuitem", "checkbox", "radio", "switch", "option"];
  const CONTROLS = `a[href], button, ${FIELDS}, summary, ${ROLES.map((r) => `[role=${r}]`).join(", ")}`;
  const TICKS = "input:is([type=checkbox], [type=radio], [type=range], [type=color], [type=file], [type=image])";
  const controls = elements.filter((el) => el.matches(CONTROLS) && seen(el));
  const CODE = "pre, code, samp, kbd, [contenteditable]";
  const HEADS = "h1, h2, h3, h4, h5, h6";
  // What stands around the page's own content, beside it or over it.
  const FRAME = "nav, aside, dialog, [role=dialog], [role=banner], [role=contentinfo], [role=navigation], [role=complementary]";
  // More than a sign: at least two letters or digits.
  const HAS_WORDS = /[\p{L}\p{N}].*[\p{L}\p{N}]/u;
  const offNow = (el) => el.closest(":disabled, [aria-disabled=true]") !== null;
  const inside = (el, around) => {
    for (const e of chain(el)) if (e === around) return true;
    return false;
  };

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

  return {
    found, add, by, elements, words, wide, controls, FIELDS, CONTROLS, TICKS, CODE, HEADS, FRAME, HAS_WORDS, offNow, inside, at,
  };
}
