# Traps of the file formats

Read only the part for the format of your project. For all of them:

- Watch the closing quotation mark: in `"title": "Der „Server" läuft"` the text ends after "Server" and the file is
  broken. Close with `“` or write `\"`. Load the file once after editing.
- Keep the encoding of an old file (`file -i` shows it): ISO-8859-1 saved as UTF-8 breaks every accent on the page. New
  files are UTF-8. Write ü as a letter, not as `\u00fc`, unless the file does so everywhere.
- Placeholders and tags are copied, not translated: `{name}` stays `{name}` in every language.
- Generated files (`.mo`, Dart classes, typed keys) come from the project's command, never from your hand. If they are in
  git, build them in the same change.

## ICU messages (next-intl, react-intl, FormatJS, ARB)

- `'` directly before `{` switches the placeholder off: `L'{name}` prints "L{name}". French and Italian fall into this all
  the time. Write the curly apostrophe `L’{name}`, or two straight ones `''`.
- `other` is required in `plural` and `select`. `#` is the number, already in the form of the language.
- Put `select` and `plural` on the outside and the whole sentence into each branch:

```
{count, plural, =0 {No server is running.} one {# server is running.} other {# servers are running.}}
```

- Links and bold: `Read the <link>terms</link>.` with `t.rich('key', { link: (c) => <a href="/terms">{c}</a> })`
  (next-intl) or the same function in the values (react-intl).
- Missing key: next-intl prints an error to the console and shows `namespace.key`; react-intl shows `defaultMessage`, so
  the page looks right in English and the gap stays hidden. In tests let `onError` throw.

## i18next, react-i18next

- The variable must be called `count`. Forms are separate keys: `file_one`, `file_few`, `file_many`, `file_other`, and
  `place_ordinal_one` for "1st". Each language file has its own set.
- `.` and `:` split a key. A sentence as a key ("Note: not saved.") is therefore not found. Use short keys, or the
  project's setting `keySeparator: false`, `nsSeparator: false`.
- A missing key is shown as it is; with `fallbackLng` the other language stands there. In tests set `saveMissing: true`
  and throw in the event `missingKey`; without `saveMissing` the event never comes. Since 27.1.0 a missing plural form is
  filled from `_other` and not reported, so compare the files too.
- Numbers and dates: `{{value, number}}`, `{{price, currency(EUR)}}`, `{{day, datetime}}`.

## gettext: .po and .pot (Django, Python, PHP, C)

```sh
msgfmt -c --statistics -o /dev/null de.po       # format, header, how many fuzzy and untranslated
msgattrib --untranslated --no-obsolete de.po    # what is still empty
msgattrib --only-fuzzy --no-obsolete de.po      # what the tool guessed
```

- The source sentence is the key. Mending a comma in it loses the translation in every language, so run the project's
  extraction (`makemessages`, `xgettext` with `msgmerge`) and mend all .po files in the same change.
- The extraction also renews line numbers (`#: views.py:120`) in all files. Use the options the project uses
  (`--add-location file` leaves the numbers out). Do not add `--no-obsolete` unasked: it deletes old translations.
- Entries marked `#, fuzzy` are guesses and are not compiled: the reader sees the source language. Correct the text, then
  remove the mark and the `#|` line.
- Fill every `msgstr[n]` that `Plural-Forms` announces. Polish: `nplurals=3; plural=(n==1 ? 0 : n%10>=2 && n%10<=4 &&
  (n%100<10 || n%100>=20) ? 1 : 2);`
- `_(f"Hello {name}")` is never found: the value is put in before the search. Write `_("Hello %(name)s") % {...}`.
- Django: `gettext_lazy` for everything read when a module loads (models, forms), otherwise it stays in the language of
  the start. For mail in a job: `with translation.override(user_language):` around subject and body.

## Fluent: .ftl

- Lines that go on are indented with spaces, not tabs. One variant carries the star: `*[other]`.
- Values are wrapped in the invisible marks U+2068 and U+2069, for right-to-left text. A test that compares the sentence
  fails on them. Remove them in the test, do not switch them off in the product.

## Flutter: .arb

- `@key` with `placeholders` stands in the template file; plural messages need it. Set `untranslated-messages-file` in
  `l10n.yaml` and run `flutter gen-l10n`: the report must be empty.
- `''` and quoting only work with `use-escaping: true`.

## Angular: .xlf

- `ng extract-i18n` after each changed text. It writes the source file only; new units are put into each
  `messages.de.xlf` by you or the project's merge tool. Set `"i18nMissingTranslation": "error"` in the build options; the default
  only warns. In `<target>` keep every `<x id="…"/>` or `<ph …/>`.
- Attributes need their own mark: `i18n-title`, `i18n-aria-label`. An id of your own (`@@cartEmpty`) survives a change of
  the sentence.

## Apple: .strings

- Each line ends with `;`. One missing `;` and the file is not read, the app shows keys. On macOS: `plutil -lint`.
- Order of values: `%1$@`, `%2$@`. Plural forms do not fit in here, they stand in `.stringsdict` or `.xcstrings`.

## Android: strings.xml

- `res/values-pl/strings.xml`, Brazil is `values-pt-rBR`. Write `\'` for an apostrophe, `\@` and `\?` at the start, `&amp;` for &.
  Several values: `%1$s`, `%2$d`.
- `<plurals>`: `%d` stands in `one` too, as `one` is also 21 in Russian. `zero` is ignored in English: a sentence for 0 is
  a string of its own.
- `./gradlew lint` reports `MissingTranslation`. What is never translated gets `translatable="false"`.

## Java .properties, .NET .resx

- Texts that go through `MessageFormat` write an apostrophe as `''`; a single one switches the values after it off. Spring
  formats only texts with values, so in the others `''` shows as two. Look at a neighbour.
- Java 9 and later read the file as UTF-8, older ones as ISO-8859-1: there ü is `\u00fc`. Keep what the file does.
- `Strings.resx` is the source, `Strings.de.resx` the translation. A missing name shows the source language without a
  word: compare the names. `dotnet build` does not renew a `Strings.Designer.cs` that the editor made; add the property in
  the same form.

## Vue I18n, Rails, Laravel

- Vue: `@ { } $ |` have a meaning. A mail address is written `info{'@'}example.com`. Plural forms are split by `|`; Polish
  and Russian need a function in `pluralRules`.
- Rails knows only the English plural rule. Polish or Russian needs the gem `rails-i18n` or a rule in the project.
- Rails: YAML reads `no`, `yes`, `on`, `off` as true or false, also as keys. Quote them. In tests set
  `config.i18n.raise_on_missing_translations = true`; use `I18n.with_locale`, since `I18n.locale =` stays for the next
  request. Only keys ending in `_html` may carry markup.
- Laravel: a missing key is returned as it is. `trans_choice` takes `{0} none|{1} one|[2,*] :count`.

Sources: https://unicode-org.github.io/icu/userguide/format_parse/messages/ , https://next-intl.dev/docs/usage/configuration ,
https://www.i18next.com/translation-function/plurals , https://docs.djangoproject.com/en/5.2/topics/i18n/translation/ ,
https://docs.flutter.dev/ui/internationalization , https://angular.dev/guide/i18n/merge ,
https://guides.rubyonrails.org/i18n.html , https://vue-i18n.intlify.dev/guide/essentials/syntax.html ,
https://developer.android.com/guide/topics/resources/string-resource ,
https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/text/MessageFormat.html
