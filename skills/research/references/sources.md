# Sources: where facts stand first hand, and how to check them

Checked in December 2026. Addresses and limits change, so look again when much depends on one.

## Where to look

| Fact | First hand | Trap |
|---|---|---|
| Newest version, release day | `npm view <name> dist-tags time --json`, `https://pypi.org/pypi/<name>/json`, `git ls-remote --tags --refs <repository>` | The newest day can belong to a test release or to a repair of an old branch. Documentation sites open at the newest version: read the pages for the version that the project uses. |
| Which package to take | `npm view <name> license deprecated repository.url --json`, the PyPI page, then its repository | A name you remember may not exist, or belong to somebody else: the repository must name the same package. Install it once with the runtime of the project, and count what else comes with it. |
| End of support | The maker's release page. `https://endoflife.date/api/v1/products/<name>` leads there (`links.releasePolicy`). | The list itself is second hand. |
| Licence | The LICENSE file at the tag you will use: `https://raw.githubusercontent.com/<owner>/<repo>/<tag>/LICENSE` | The main branch may already have another licence. Single folders, models, fonts and data often have their own. |
| Internet standard (RFC) | `https://www.rfc-editor.org/rfc/rfc<n>.json`: read `obsoleted_by`, `updated_by`, `errata_url` | The text of an old RFC never tells that it was replaced: 7231 does not say that 9110 took its place. |
| Web standard (W3C) | The status section at the top of the document | A Working Draft is unfinished, and a Community Group report is not a W3C standard. Cite the address with the date in it. |
| EU law | EUR-Lex, with article and paragraph | The consolidated text is easy to read but has no legal effect; the Official Journal counts. A directive works through the law of each country. What the law means for the owner is an open question for a lawyer. |
| Price, quota | The maker's price or limits page | Write down country, currency, with or without tax, month or year, first term or renewal, set-up fee, what is included, and the day. The page may show other prices to other countries. |
| How a product behaves | Its code at the tag, or a trial | The documentation may describe another version or a paid edition. |
| How good or how popular it is | Your own trial, or users who name version and setup | Figures of the maker and lists of "best tools" prove nothing. |

Known security holes: open `vulnerability-checks`.

## Read a page without filling your memory

This prints status, final address, how much of the page is text, and the surroundings of each hit. Keep it outside the repository.

```python
# look.py ADDRESS WORD...
import html, re, sys, urllib.request
url, words = sys.argv[1], sys.argv[2:]
req = urllib.request.Request(url, headers={"User-Agent": "note-check/1.0"})
r = urllib.request.urlopen(req, timeout=30)
raw = r.read().decode(r.headers.get_content_charset() or "utf-8", "replace")
text = re.sub(r"(?is)<(script|style)\b.*?</\1>|<[^>]+>", " ", raw)
text = " ".join(html.unescape(text).split())
print(r.status, r.url, len(raw), "characters,", len(text), "of them text")
for w in words:
    hits = [m.start() for m in re.finditer(re.escape(w), text, re.I)]
    print(f"--- {w}: {len(hits)} hits")
    for i in hits[:3]:
        print("  ", text[max(0, i - 150):i + 150])
```

`python3 look.py https://docs.example.com/limits "per hour" "per minute"`

For a PDF: `pdftotext -layout file.pdf - | grep -n -i -C2 "<word>"`.

No hit does not prove that the page is silent. Try the other form of the word, the number alone (`60`, `1,000`, `1000`) and the page in its own language.

## The page does not open

| What you see | What to do |
|---|---|
| 200, but hardly any text | A script builds the page. Open it in the browser, or search the raw file for `application/ld+json`, `__NEXT_DATA__` or `__next_f`, where the data often stands. |
| 200, but another page | Compare the final address and the title. Many sites send old addresses to their start page. |
| 404 | It moved. Search the site for the title. The documentation is often a text file in the maker's repository. |
| 403, 429 or a robot check | Open it once in the browser, as a reader would. Still closed: do not work around it. Take another first-hand place: the repository, the text that comes with the package (`npm view <name> readme`), a PDF, the release notes. |
| 403 or 429 from the GitHub API | Without login it allows 60 requests an hour for each IP address. `git ls-remote` and a shallow clone do not use that API. |
| Login or payment | You have not read it. Say so, and do not cite it from the summary of somebody else. |
| No answer | Try twice more with a pause, then look for an archived copy. |

An archived copy: `https://web.archive.org/web/2026id_/<address>` leads to the copy nearest to that year, without the frame of the archive. Cite the address you end at, which holds the day of the copy, and write "as of" that day. It proves what the page said then, not what holds now, so do not take prices or limits of today from it.

## How a citation looks

Good:

> Without login the API allows 60 requests an hour (GitHub Docs, "Rate limits for the REST API", https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api, opened 2026-12-26).
> Orders are deleted after 90 days (`src/jobs/cleanup.ts:41`, commit `3f2c1ab`).
> Setup fee: not found. Looked at the price page, the terms and the help pages on 2026-12-26. To settle it: ask their sales.

Comes back: "according to earlier research", "industry standard", a bare link to a start page, a section number you did not look up, "cross-checked" without the second place.

A source that says something close is not a source for your claim. Page: "backups can be encrypted". Your sentence: "backups are encrypted". That is a different claim.

## Check the citations of a note

```sh
n=docs/research/my-note.md      # run it from the root of the repository
grep -oE '`[^` ]+`' $n | tr -d '`' | grep -E '/|\.[a-z]{1,5}(:|$)' | grep -v '://' | sort -u |
  while read -r p; do [ -e "${p%%:*}" ] || echo "no such file: $p"; done
grep -oE 'https?://[^] )>"`|]+' $n | sed 's/[.,;]$//' | sort -u |
  while read -r u; do echo "$(curl -sSL -o /dev/null -m 20 -w '%{http_code}' "$u") $u"; done
```

- The first part also lists web routes and new files. Each line it prints needs a reason.
- 200 proves that a page is there, not that it carries the claim. Use `look.py` with the key word for that.
- 403 can mean that the site refuses `curl`: see the table above before you drop it.
- For `file:line`, print the line (`sed -n '41p' <file>`) and read it.
- Task numbers, section numbers and names of notes are citations too: `git grep --untracked -n "<number or name>"`.
