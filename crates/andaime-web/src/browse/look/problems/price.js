// A price that was rounded away.
({ short, seen, path }, { add, elements, words }) => {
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
}
