// The control the keyboard is on now: how a finding names it, and the piece of the page around it
// to take a picture of. `null` when it is on none. With `leave`, moves off it first.
async (page, { leave }) => {
  const { doc, box, name, seen, still, drawn } = page;
  let el = doc.activeElement;
  while (el?.shadowRoot?.activeElement) el = el.shadowRoot.activeElement;
  if (!el || el === doc.body || el === doc.documentElement || el.tagName === "IFRAME") return null;
  if (leave) el.blur();
  // A focus style that fades in is there once it has.
  await drawn();
  await still(600);
  await drawn();
  if (leave) return true;
  const r = box(el);
  const [left, top] = [Math.max(0, r.left - 12), Math.max(0, r.top - 12)];
  const clip = { x: left, y: top, width: Math.min(r.right + 12 - left, 900), height: Math.min(r.bottom + 12 - top, 500), scale: 1 };
  return { name: name(el), seen: seen(el), field: el.matches("input, textarea, select, [contenteditable]"), clip };
}
