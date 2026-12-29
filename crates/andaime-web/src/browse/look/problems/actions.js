// Actions nobody finds: a control that looks like plain text, and one that is not there at all.
(
  { doc, up, chain, style, short, box, path, name },
  { add, words, controls, HEADS, FRAME, offNow, inside, ends, control, alike, card, leftOf, upTo },
  { said },
) => {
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
}
