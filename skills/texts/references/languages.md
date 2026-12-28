# Plurals, numbers, dates, money, faults of each language, adding one

Values below: CLDR 48 as Node 24 prints them (2026). They change a little between versions. Ask the program you run:
`node -p "new Intl.PluralRules('pl').resolvedOptions().pluralCategories"`

## Plural forms for whole numbers

| Language | Forms | Try |
|---|---|---|
| en, de, nl, sv, da, nb, fi, el, it, es, pt-PT | one: 1; other | 0, 1, 2 |
| fr, pt-BR, hi | one: 0 and 1; other | 0, 1, 2 |
| pl | one: 1; few: 2-4, 22-24, 32-34; many: 0, 5-21, 25-31 | 0, 1, 2, 5, 12, 22 |
| ru, uk | one: 1, 21, 31; few: 2-4, 22-24; many: 0, 5-20, 25-30 | 1, 2, 5, 11, 21 |
| cs, sk | one: 1; few: 2-4; other: 0 and from 5; many: fractions (1.5) | 1, 2, 5 |
| hr, sr | one: 1, 21, 31; few: 2-4, 22-24; other | 1, 2, 5, 11, 21 |
| ro | one: 1; few: 0, 2-19, 101-119; other: 20-100 | 1, 2, 20 |
| ar | zero, one, two; few: 3-10; many: 11-99; other: 100-102 | 0, 1, 2, 3, 11, 100 |
| he | one, two, other | 1, 2, 3 |
| ja, zh, ko, th, vi, id | other | 1, 5 |

- `one` is a form, not the number 1. In French it also serves 0, in Russian 21. So the number stays a placeholder in it:
  `{{count}} fichier`, never "1 fichier" or "a file". For a special sentence at 0 or 1 use the exact case: `=0`, `=1` in
  ICU, `_zero` in i18next.
- `other` is always needed, also where whole numbers never reach it (Polish 1.5).
- fr, es, it and pt have a form `many` for whole millions (1 000 000, not 1 000 001). Without it ICU takes `other`;
  i18next does so since 27.1.0, older ones need the key where such numbers occur.
- First, second, third have forms of their own (`selectordinal`, `ordinal: true`).

## Money and numbers

| | 1234.5 euros | 12345.5 | 4 March 2026, short |
|---|---|---|---|
| en-US | €1,234.50 | 12,345.5 | 3/4/26 |
| en-GB | €1,234.50 | 12,345.5 | 04/03/2026 |
| de-DE | 1.234,50 € | 12.345,5 | 04.03.26 |
| de-CH | EUR 1'234.50 | 12'345.5 | 04.03.26 |
| fr-FR | 1 234,50 € | 12 345,5 | 04/03/2026 |
| nl-NL | € 1.234,50 | 12.345,5 | 04-03-2026 |
| pt-BR | € 1.234,50 | 12.345,5 | 04/03/2026 |
| es-ES, it-IT | 1234,50 € | 12.345,5 | 4/3/26, 04/03/26 |
| pl-PL, pt-PT | 1234,50 € | 12 345,5 | 4.03.2026, 04/03/26 |

- Never build these by hand, also not in the fixed text of a selling page: the same price then looks different in two
  places of one page.
- The spaces are not normal ones: U+00A0, and U+202F between the thousands in French. A test that compares with a typed
  space fails. Make them equal first: `s.replace(/[\u00a0\u202f]/g, ' ')`, or build the expected value with the same
  formatter.
- `en` alone means the United States (month first), `pt` alone means Brazil. Set the region when it matters.
- The language decides the form, never the currency. Changing the language must not turn 10 USD into 10 EUR.
- Percent and units differ too: 50% and 50 %, 5 GB and 5 Go. Use `style: 'percent'` and `style: 'unit'`.

## Dates and times

- `new Date('2026-03-04')` is midnight UTC and shows 3 March in all of the Americas. Format a value without a time with
  `timeZone: 'UTC'`. To see the fault: run the tests once with `TZ=America/Sao_Paulo`.
- 04/03/2026 is April for some readers. In mails, invoices and tables that people of several countries read, write the
  month as a word: `dateStyle: 'long'`. `medium` is still digits in German and European Portuguese.
- A deadline or a planned interruption needs its zone: `timeStyle: 'long'` adds it. `dateStyle` together with
  `timeZoneName` throws a TypeError.
- "Yesterday", "in 3 days": `Intl.RelativeTimeFormat(lang, { numeric: 'auto' })`. "a, b and c": `Intl.ListFormat`.

## Sorting, capitals, names of languages

- Sort names with `Intl.Collator(lang).compare`. Plain `sort()` puts Ä and all small letters after Z.
- CSS `text-transform` follows `lang`: Turkish i becomes İ, Dutch ij becomes IJ. A wrong `lang` gives wrong letters.
  Never change codes or keys with `toLocaleLowerCase`: in Turkish "IP" becomes "ıp".
- A list of languages names each in itself: Deutsch, français, português (Brasil). A flag is a country, not a language.
- The formatter needs data. Python's `setlocale` changes the whole program and fails when the container lacks the
  language; use Babel. .NET with `InvariantGlobalization` on has no language data at all.

## What to look for when you reread

- **Every language:** letters with accents are written out: "für", "não", never "fuer", "nao". Headings are written like
  sentences; capitals on each word are an English habit. A name put into a sentence
  brings its gender: "Le {type} a été supprimé" fails for "facture". Write one sentence for each type.
- **German:** compounds have no gap: "Kundenkonto", "E-Mail-Adresse", not "E-Mail Adresse". du and Sie never mixed.
- **Dutch:** compounds are one word, also with English parts ("mailinglist"), with a hyphen where vowels clash and in
  "e-mailadres". je and u never mixed.
- **French:** a no-break space before : ; ! ? and inside « », or the mark falls alone onto the next line. Canada sets
  it only before the colon. Buttons in the infinitive: "Enregistrer".
- **Portuguese:** Brazil and Portugal are two texts: arquivo, tela, senha and "carregando"; ficheiro, ecrã,
  palavra-passe and "a carregar".
- **Spanish:** ¿ and ¡ open the sentence. tú and usted never mixed.
- **Polish, Czech, Russian:** words change their ending after a preposition, a placeholder cannot. Put a noun before it:
  "na serwerze {name}". Avoid the past tense for a person, it shows their sex.
- **Arabic, Hebrew:** `dir="rtl"`, margins as `inline-start` and `inline-end`, addresses and commands in `<bdi>`.
- **Japanese, Chinese:** 。、？ in full width, no space between words. zh-CN and zh-TW are two texts.

## Adding a language

The file is the small part. Search the code for a language that is there already, for example
`grep -rnE "\bnl\b|nl-NL|nl_NL" --exclude-dir=node_modules --exclude-dir=.git .`, and take each hit as a place for the new one:

- list of languages, addresses, switcher, `<html lang>`, choice by the browser's setting, region for dates and money;
- `hreflang`: every version names itself and all others, with the full address, or search engines ignore it; sitemap;
- mails, PDF, error pages, legal pages, texts in the database, the column that stores the language of an account;
- the font has the letters (ą ł ő ș ї), the search and the tests run in it too.

The switcher leads only to pages that exist in that language. A text only a lawyer may translate stays out and is named
in the report. Offer the language to visitors when the script in `check.md` finds nothing missing.

Sources: https://www.unicode.org/cldr/charts/48/supplemental/language_plural_rules.html ,
https://developer.mozilla.org/en-US/docs/Web/CSS/text-transform ,
https://learn.microsoft.com/en-us/globalization/internationalization/punctuation-separators ,
https://nos-langues.canada.ca/fr/writing-tips-plus/punctuation-standard-spacing-in-english-and-french ,
https://www.duden.de/haeufige_fehler/E-Mailadresse ,
https://www.vlaanderen.be/team-taaladvies/spellingregels/engelse-woorden-aaneenschrijven/engelse-woorden-aaneenschrijven-1-hoofdregels-voor-samenstellingen ,
https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Date/parse , https://docs.python.org/3/library/locale.html ,
https://developers.google.com/search/docs/specialty/international/localized-versions
