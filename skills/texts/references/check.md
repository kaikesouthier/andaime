# Checking texts before you hand in

If the project has its own check for language files, run that one. The scripts here are for projects without one. Keep
them in `/tmp`; they are not part of the change.

## 1. Compare the language files

For JSON, ARB and JS or TS modules with a default export (TS needs Node 22.18 or 23.6 and later). The first file is
the source. With one file per area, run it once for each area. For `.po` see `references/formats.md`.

`node /tmp/keys.mjs en=messages/en.json de=messages/de.json pl=messages/pl.json`

```js
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
const FORM = /_(zero|one|two|few|many|other)$/, uniq = a => [...new Set(a)].sort();
const flat = (o, p = '') => Object.entries(o).filter(([k]) => k[0] !== '@').flatMap(([k, v]) =>
  v && typeof v === 'object' ? flat(v, p + k + '.') : [[p + k, String(v ?? '')]]);
const count = o => o && typeof o === 'object' ? Object.entries(o).reduce((n, [, v]) => n + !Array.isArray(o) + count(v), 0) : 0;
const forms = (lang, type) => { const r = new Intl.PluralRules(lang, { type });
  return uniq([...Array(201).keys()].map(n => r.select(n)).concat('other')); };
const holes = s => { const icu = /,\s*(plural|select)/.test(s); let depth = 0;
  const r = [...s.matchAll(/\{\{-?\s*([\w.]+)|%\((\w+)\)|(<\/?\w+)/g)].map(m => m[1] ?? m[2] ?? m[3]);
  if (icu || !s.includes('{{')) for (const m of s.matchAll(/[{}]/g)) // in ICU every second level of braces is a branch
    if (m[0] === '}') depth--; else if (depth++ % 2 === 0) r.push(/^\{\s*([\w.]*)/.exec(s.slice(m.index))[1]);
  return uniq(r.filter(x => x !== 'count')).join(' '); };
const load = async arg => { const i = arg.indexOf('='), lang = arg.slice(0, i).replace('_', '-'), file = arg.slice(i + 1);
  let data; if (/\.(json|arb)$/.test(file)) { const raw = readFileSync(file, 'utf8'); data = JSON.parse(raw);
    const seen = [...raw.matchAll(/"(?:[^"\\]|\\.)*"(\s*:)?/g)].filter(m => m[1]).length;
    if (seen !== count(data)) say(lang, 'a key stands twice in one object, the last one wins'); }
  else { const m = await import(pathToFileURL(file)); data = m.default ?? Object.values(m)[0]; }
  return { lang, map: new Map(flat(data)) }; };
let bad = 0; const say = (lang, text) => { bad++; console.log(`${lang}: ${text}`); };
const [src, ...rest] = await Promise.all(process.argv.slice(2).map(load));
const isForm = k => FORM.test(k) && src.map.has(k.replace(FORM, '_other')) && src.map.has(k.replace(FORM, '_one'));
for (const { lang, map } of [src, ...rest]) {
  const want = uniq([...src.map.keys()].flatMap(k => isForm(k)
    ? forms(lang, /_ordinal_/.test(k) ? 'ordinal' : 'cardinal').map(f => k.replace(FORM, '_' + f)) : [k]));
  for (const k of want) if (!map.get(k)?.trim()) say(lang, `${map.has(k) ? 'empty' : 'missing'} ${k}`);
  for (const [k, v] of map) {
    const from = src.map.get(k) ?? (isForm(k) ? src.map.get(k.replace(FORM, '_other')) : undefined);
    if (from === undefined) { say(lang, `not in ${src.lang}: ${k}`); continue; }
    if (holes(v) !== holes(from)) say(lang, `placeholders differ: ${k}: "${holes(from)}" / "${holes(v)}"`);
    for (const m of v.matchAll(/,\s*(plural|selectordinal)\s*,/g)) for (const f of forms(lang, m[1] === 'plural' ? 'cardinal' : 'ordinal'))
      if (!new RegExp(`\\b${f}\\s*\\{`).test(v)) say(lang, `no form "${f}" in ${k}`);
    if (lang !== src.lang && v === from && /\p{L}{3}/u.test(v)) console.log(`${lang}: same as ${src.lang}, translated? ${k} = ${v}`);
  }
}
process.exit(bad ? 1 : 0);
```

How to read it:

- `missing`, `empty`, `placeholders differ`, `no form`: mend each one. A form is asked for only when whole numbers from 0
  to 200 need it in that language. A value that one branch lost and another still has is not seen: read those.
- `not in en`: an old key, a typing error, or a key only this language needs. Search the code before you delete it.
- `translated?`: read the line. Names, protocols and words that are equal in both languages are fine, sentences are not.
- `a key stands twice`: JSON keeps the last one without a word. Typical after merging two changes.
- The script does not see a key that the code uses and no file has. For that, run the project with missing keys as errors
  (`references/formats.md`), or list the keys of the added lines and look each one up, with its namespace
  (files git does not know yet are not in the diff: search them as well):
  `git diff -U0 | grep '^+' | grep -oE "\bt\(['\"][^'\"]+" | sort -u`

Keys that no code uses often show where a fixed text stands instead of them:

```sh
node -p 'const f=(o,p="")=>Object.entries(o).flatMap(([k,v])=>v&&typeof v=="object"?f(v,p+k+"."):p+k);f(require("./messages/en.json")).join("\n")' |
  sed -E 's/_(zero|one|two|few|many|other)$//' | sort -u | while read -r k; do grep -rqF -- "${k##*.}" src || echo "unused? $k"; done
```

Long texts with one file for each language (Markdown, MDX): compare the headings and the numbers, for example
`diff <(grep -oE '[0-9]+' en/terms.md) <(grep -oE '[0-9]+' de/terms.md)`.

## 2. Find text that does not change with the language

Run this in the browser on the same page, in the same state, once in each language. It also reads closed select boxes,
hidden dialogs, labels for screen readers, title and description.

```js
(() => {
  const out = new Set(), add = s => { s = (s ?? '').replace(/\s+/g, ' ').trim(); if (/\p{L}{2}/u.test(s)) out.add(s); };
  const walk = document.createTreeWalker(document.documentElement, NodeFilter.SHOW_TEXT);
  while (walk.nextNode()) if (!walk.currentNode.parentElement.closest('script,style,noscript,template')) add(walk.currentNode.data);
  for (const e of document.querySelectorAll('*')) for (const a of ['aria-label', 'title', 'placeholder', 'alt']) add(e.getAttribute(a));
  for (const e of document.querySelectorAll('meta[name=description],meta[property^="og:"]')) add(e.content);
  return [...out].sort().join('\n');
})()
```

Save the results as `/tmp/texts/en.txt` and `/tmp/texts/de.txt` and compare: `comm -12 <(sort en.txt) <(sort de.txt)`. What stands in both is a name, a word equal
in both languages, or text fixed in the code. Do it again with a form sent empty, a search without a result, a failed
request (block it in the browser or stop the test service) and each dialog open.

The page cannot change these; they follow the language of the browser: the bubble of `required` and `type="email"`, the
button of `<input type="file">`, the format in `<input type="date">`. Where the page must speak one language, check the
form yourself, put `novalidate` on it and show your own error text.

## 3. Find what nobody should see

Search the results of step 2, or the built HTML, in every language:

```sh
grep -rnE 'TODO|TBD|FIXME|[Ll]orem ipsum|\[[A-Z][A-Z _-]{2,}\]|\{\{?[a-zA-Z_.]+\}|\bundefined\b|\bNaN\b|\[object |example\.(com|org|net|invalid)' /tmp/texts/
grep -rnE '^[a-z]+([A-Z][a-z]+)?(\.[a-zA-Z_]+)+$' /tmp/texts/   # raw keys such as cart.empty
```

In minified scripts the first search finds much that is harmless, so search text, not bundles. Add the marker the
project itself uses for open facts.

## 4. Look at the room

Open each changed page at 375 px in the longest language, with the longest real name and a large number. Look at
buttons side by side, tabs, table heads, badges and the menu: that is where short words stand that grow most.

Sources: growth by length, https://www.w3.org/International/articles/article-text-size ; messages of the browser,
https://developer.mozilla.org/en-US/docs/Learn_web_development/Extensions/Forms/Form_validation ; date field,
https://developer.mozilla.org/en-US/docs/Web/HTML/Reference/Elements/input/date
