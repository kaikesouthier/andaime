// Pictures that did not load, and those without a text for who cannot see them.
({ short, box, path }, { add, elements }) => {
  const images = elements.filter((el) => el.tagName === "IMG" && el.checkVisibility());
  const source = (el) => short((el.currentSrc || el.src || "").replace(location.origin, ""), 80);
  // Another host may well answer where the page will live, if not here: the report names it instead.
  const elsewhere = (el) => /^https?:/.test(el.currentSrc || el.src) && !(el.currentSrc || el.src).startsWith(`${location.origin}/`);
  const broken = images.filter((el) => (el.complete && el.naturalWidth === 0 && !elsewhere(el)) || !(el.currentSrc || el.src));
  add("broken_image", broken, (el) => `\`${path(el)}\` ${source(el) ? `did not load: ${source(el)}` : "has no source"}`);
  const mute = images.filter((el) => !el.hasAttribute("alt") && !el.closest("[aria-hidden=true]") && box(el).width > 2 &&
    !el.matches("[role=presentation], [role=none], [aria-label], [aria-labelledby], [title]"));
  add("missing_alt", mute, (el) => `\`${path(el)}\` (${source(el)}) has no alt text`);
}
