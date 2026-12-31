// Words that nobody should see, and words in another language than the page's.
({ doc, root, style, short, seen, path, name }, { add, by, elements, words, CODE }) => {
  // --- Words nobody should see -----------------------------------------------------------------------
  // "TODO" alone is a word in Spanish and Portuguese.
  const PLACEHOLDER = [
    /lorem ipsum/i, /\bTODO[:(]|\[TODO\]|^TODO$|\bFIXME\b/, /\[(CONFIRM|TBD|PLACEHOLDER|INSERT)\b[^\]]*\]/i, /\bexample\.invalid\b/i,
    /\b(?:in|for|until|by|after) (?:this|the next|a later) (?:milestone|sprint)\b/i, /\b(?:deze|volgende|latere) (?:mijlpaal|sprint)\b/i, /\b(?:nest[ea]|dest[ea]|pr[óo]xim[oa]) (?:marco|sprint)\b/i,
    /\b(?:not (?:yet )?implemented(?: yet)?|nog niet ge[ïi]mplementeerd|ainda n[ãa]o (?:foi )?implementad[oa])\b/i,
    /^inline svg (showing|of|with|depicting|representing|illustrating)\b/i, /\[object \w+\]/, /\{\{[^{}]+\}\}|\{%[^%]+%\}|\$\{[^{}]+\}/,
  ];
  const BROKEN = /(^|[\s$€£:(])(undefined|NaN)($|[\s.,;:%)])/;
  // The key of a text that is missing, such as `schedules.time_unknown`. No name of a file or a host ends like that. In
  // letters of one width it is the name of a setting.
  const KEY = /(?:^|[\s(])([a-z][a-z\d]*(?:\.[a-z\d]+)*\.[a-z\d]+(?:(?:_[a-z\d]+)+|[A-Z][A-Za-z\d]*))(?=$|[\s,;:)])/;
  const odd = (text) => PLACEHOLDER.map((p) => p.exec(text)?.[0]).find(Boolean) ||
    (text.length <= 60 ? BROKEN.exec(text)?.[2] : undefined);
  const key = (text) => (text.length <= 60 ? KEY.exec(text)?.[1] : undefined);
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
    const what = odd(t.words) || (!typed && key(t.words)) || (!typed && ANSWER.exec(t.words)?.[0]) || (address && led.some((p) => p.endsWith(address)) && address);
    if (what) leftover.push({ what, where: name(t.el) });
  }
  const title = odd(doc.title) || key(doc.title);
  if (title) leftover.push({ what: title, where: "the page's title" });
  for (const el of elements) {
    const what = odd(el.getAttribute("alt") || "") || key(el.getAttribute("alt") || "") || (seen(el) && odd(el.getAttribute("placeholder") || ""));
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
}
