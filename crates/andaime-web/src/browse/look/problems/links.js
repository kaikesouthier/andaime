// Where links lead. Tells which pages of the site they name, for `look` to follow.
({ doc, short, name }, { add, elements }) => {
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

  return { links };
}
