// Cards that offer something, each with a price or a button, whose rows do not match: the eye compares them line by line.
({ style, short, box, seen, path }, { add, by, elements, words, HEADS, inside, card, ends }) => {
  const MONEY = /(?:R?\$|[€£]|\b(?:EUR|USD|GBP|BRL)\b)\s?\d|\d\s?(?:[€£$]|(?:EUR|USD|GBP|BRL)\b)/;
  const top = (list) => Math.min(...list.map((r) => r.top));
  const size = (t) => parseFloat(style(t.el).fontSize);
  const told = (k) => `"${short(words.find((t) => inside(t.el, k))?.words, 32)}"`;
  /** The card's price in large letters, and its main button: where each begins. */
  const offer = (k) => {
    const mine = words.filter((t) => inside(t.el, k));
    const usual = Math.min(...mine.map(size));
    const price = mine.filter((t) => MONEY.test(t.words) && size(t) > usual * 1.15).sort((a, b) => size(b) - size(a))[0];
    const button = [...k.querySelectorAll("a[href], button, [role=button]")].filter((b) => seen(b) && b.textContent.trim() && ends(b, "Left")).at(-1);
    return { k, price: price && { y: top(price.boxes), as: `${price.el.tagName} ${price.el.className}` },
      button: button && { y: box(button).top, as: `${button.tagName} ${button.className}` } };
  };
  const rowsApart = [];
  for (const el of elements) {
    if (!/grid|flex/.test(style(el).display) || el.children.length < 2 || el.closest("dialog, [role=dialog], nav")) continue;
    if (el.querySelector("details[open], [aria-expanded=true], [aria-busy=true]")) continue;
    // A list item may hold the card.
    const kids = [...el.children].filter((k) => seen(k) && !/absolute|fixed/.test(style(k).position))
      .map((k) => (card(k) || k.children.length !== 1 ? k : k.children[0])).filter((k) => box(k).height > 100 && card(k) && k.querySelector(HEADS));
    const same = by(kids, (k) => `${k.tagName} ${Math.round(box(k).width / 2)}`).sort((a, b) => b.length - a.length)[0] || [];
    const offers = same.map(offer);
    if (offers.length < 2 || offers.some((o) => !o.price && !o.button)) continue;
    const rows = by(offers, (o) => Math.round(box(o.k).top)).sort((a, b) => box(a[0].k).top - box(b[0].k).top);
    const wrong = [];
    for (const what of ["price", "button"]) {
      // Only what is the same in both cards is compared: a machine that is sold out has another button.
      const pairs = rows.flatMap((row) => by(row.filter((o) => o[what]), (o) => o[what].as)).filter((g) => g.length > 1)
        .map((g) => [...g].sort((a, b) => a[what].y - b[what].y)).map((g) => [g[0], g.at(-1)]);
      const worst = pairs.sort((a, b) => (b[1][what].y - b[0][what].y) - (a[1][what].y - a[0][what].y))[0];
      const off = worst ? Math.round(worst[1][what].y - worst[0][what].y) : 0;
      if (off > 6) wrong.push(`the ${what} of ${told(worst[0].k)} stands ${off} px higher than that of ${told(worst[1].k)} beside it`);
    }
    if (wrong.length) {
      rowsApart.push(`in the cards of \`${path(el)}\`, ${wrong.join(", and ")}: put the empty room above them, so that they stand on one line ` +
        "(the card a flex column as high as its row, `margin-top: auto` on what stands at its end)");
    }
    if (rows.length < 2 || rows[0].length < 2) continue;
    const high = (row) => Math.round(Math.max(...row.map((o) => box(o.k).height)));
    const order = [...rows].sort((a, b) => high(a) - high(b));
    const [low, tall] = [order[0], order.at(-1)];
    if (high(tall) - high(low) > 16) {
      const most = [...tall].sort((a, b) => b.k.innerText.length - a.k.innerText.length)[0];
      rowsApart.push(`the cards of \`${path(el)}\` have two sizes: the row of ${told(low[0].k)} is ${high(low)} px high, the row of ` +
        `${told(tall[0].k)} ${high(tall)} px. Give all rows one height (\`grid-auto-rows: 1fr\`), and let no card carry more than the others: ` +
        `${told(most.k)} has the most in it`);
    }
  }
  add("uneven_cards", rowsApart, (r) => r);
}
