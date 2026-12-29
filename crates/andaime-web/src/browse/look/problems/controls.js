// Controls without a name, and those too small for a finger.
({ up, style, box, path, name }, { touch, add, controls, FIELDS, offNow, inside, at }) => {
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
}
