---
name: texts
description: Words a product shows, such as labels, errors, mails, selling pages, language files. For any change to them or to the form of plurals, dates, money.
metadata:
  for: "**/messages/** **/locales/** **/locale/** **/i18n/** **/translations/** *.po *.pot *.ftl *.arb *.xliff *.strings"
---

# Texts

## What comes back most

- **Text fixed in the code.** Forgotten most: `aria-label`, `alt`, placeholder, options of a select box, page title and
  description, toasts, server errors, mails, the word to type to confirm, labels made from a file name or an enum. Each
  gets a key. See it: open the page in two languages, force the error, empty and waiting states, and list what reads
  the same in both (script in `references/check.md`).
- **A language left behind.** A new key, a changed sentence and a removal reach all language files in one change. English
  copied into the others is a gap. Compare keys, placeholders and plural forms with the project's own
  check or the script in `references/check.md`. Exception: a translation service writes the other files (`crowdin.yml`,
  `.tx/config`, a note for contributors). Then change only the source file and say so.
- **Words that promise more than the program does.** "We sent you a mail", "other sessions were signed out", "all actions
  are logged", "last deploy" above the creation date. For each half of the sentence find the line of code that does it.
  If there is none, the sentence goes, in every language, unless the task asks for the function.
- **Unfinished text on the page:** `[CONFIRM]`, TODO, lorem, "coming soon", a raw key like `cart.empty`, `{name}`,
  `undefined`. Search the rendered pages with header and footer, not only the source. When a fact is open, leave the
  whole line out and name the gap in your report. If a test demands the marker, change only that line of it and say so.
  `example.com` is right in a code sample, wrong as a contact or a link.
- **Sentences nobody would say in that language.** Write from the meaning, not word by word. Search the file first for
  the words and the form of address (du or Sie, tu or vous) it already uses, and keep them. Then read the changed
  sentences of each language without the source beside them: verbs, articles, endings, words of another language.
- **Agreed wording changed.** Copy it letter for letter and find it again with `grep -F`.

## Build it so that it can be translated

- One message is one whole sentence. Never join pieces such as `t('delete') + ' ' + name`. Values are named
  placeholders; a link or bold part is a tag inside the message.
- Use the library's plural forms, each language with its own. `n === 1 ? a : b` is wrong in Polish, Russian and Arabic,
  and for 0 in French and Brazilian Portuguese. Look at 0, 1, 2, 5 and 21.
- Two meanings, two keys, even if English has one word: "Open" on a button and "Open" as a state.
- The server answers with a code and values, and the page makes the sentence. An unknown code shows a general sentence
  and is logged. Where the server writes itself (mail, PDF, push), it takes the language stored with the recipient, not
  that of whoever set it off.
- Give every formatter the page's language, the amount's own currency and a named time zone. The defaults come from the
  machine, so server and browser disagree.
- The first HTML is already in the right language: `curl` the address and look at `<html lang>`, title and first heading.
- A missing key shows the fallback language, never the key. If you set the library up, make it fail the tests.

## Say what helps now

- **Button:** verb and thing, "Delete server". The dialog and the message afterwards use the same verb.
- **Error:** what happened, what to do, what was kept. "Enter 3 to 40 characters", not "Invalid input".
- **Empty** is three texts: nothing here yet (what will stand here, the first step), nothing found (clear the filter),
  could not load (try again).
- **Still running** is "is being created". "Created" only when it is there. A value that does not exist is "never" or
  "-", not a neighbouring value.

## Room

Short English labels grow most: up to 10 characters become two to three times as long, long text a third longer. Look
at 375 px in the project's longest language: nothing cut off, no button outside its row. Let the box grow rather than
cut a translation down to something unclear.

## When this does not hold

- One language and no language files: write the text where its neighbours stand. Add no translation library and no
  language unasked.
- One changed word: it is enough to look at its place in each language.
- Logs and internal errors stay in the language of the code; protocols, product names and commands as they are.
- Keep order and format of a language file, so the diff shows only your keys. Delete a key your change left unused, but
  search first for keys put together at run time (`'status.' + s`).

Report the languages and states you looked at, and the sentences a native reader should check.

## More

- `references/check.md`: before handing in: scripts that compare language files and find untranslated text.
- `references/languages.md`: when you add a language, or for plurals, dates, money, sorting and the faults of each one.
- `references/formats.md`: when you edit ICU, i18next, .po, .ftl, .arb, .xlf, .strings, strings.xml, .properties, .resx,
  YAML or PHP files.
- `references/wording.md`: for dialogs, errors, mails and selling pages, with words the law binds.
