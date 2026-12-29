// How lines begin and end: a sentence in pieces, and two marks before one entry.
({ style, short, box, seen, pinned, path }, { add, by, elements, words, CODE, rgba, shares }, { said }) => {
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
}
