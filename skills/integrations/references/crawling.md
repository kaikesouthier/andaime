# Fetching pages of others

First look for something better than pages: an API, a feed, a sitemap, a file to download. It breaks less and costs the
other side less.

A page that is refused (login, 403, a captcha, robots.txt) stays refused. Do not change the name, the address or the
headers to get past it. Write it down as "not available" and tell the owner of the task.

## robots.txt (RFC 9309)

Fetch `/robots.txt` once for each scheme, host and port, with your own HTTP client, name and time limit.

| Answer | Then |
|---|---|
| 200 | use the rules, also when some lines are broken |
| redirect | follow at least 5, also to another host; the rules count for the first host |
| 4xx | no rules, all may be fetched |
| 429 | not in the RFC; wait, as for 5xx |
| 5xx, timeout, no connection | **nothing** may be fetched; a copy you already have may be used |

- Keep it for 24 hours at most. Read at least the first 500 KiB.
- A group with your name replaces the `*` group, they are not added up. Several groups with your name are one.
- The longest matching path wins, not the first line. Same length: `Allow` wins. `*` and a `$` at the end are patterns.
- `Crawl-delay` is not in the RFC. If it is there, keep to it; if it is so long that the job never ends, ask.
- Python: `urllib.robotparser` before 3.13.14 and 3.14.5 takes the first matching line and knows neither `*` nor `$`.
  `read()` also asks under the name `Python-urllib` and without a time limit. Fetch yourself, then use `parse()`, and
  test with `Disallow: /a/`, `Allow: /a/b/` and `/a/b/c`: it must be allowed. If not, use the package `protego`.

## Pace

- The name says who you are and where to complain: `examplebot/1.0 (+https://example.com/bot)`. It comes from the
  settings; if there is none, ask for it, do not make up an address. robots.txt is checked for the same `examplebot`.
- One request at a time per host with at least a second between them, across all workers. Slower when answers get slower.
  More only if the site's own rules allow it.
- 429 and 503: wait `Retry-After`, for the whole host. After several failures in a row leave the host for hours and
  report it.
- Second visit: send `If-None-Match` with the old `ETag` or `If-Modified-Since`. 304 means nothing to do.
- Keep the raw pages. Then a mistake in reading them is repaired without fetching again. While you write the reader,
  work on saved pages.

## Not getting lost

- One form for each address before you compare: host in lower case, no `#…`, sorted query, known tracking fields out. Do
  not lower the path: `/A` and `/a` can differ.
- Limits for depth, pages per host, bytes per page and time. Calendars and filters make endless addresses.
- Stay on the hosts that were named, also after a redirect. If users give the addresses, open `security`: they can point
  into your own network.
- Store what is done and what is open, so that a stop costs one page and not the whole run.
- Look at `Content-Type` before reading. Take the character set from the header, then from the page.

## When the page changes

- Look for data in the page first (`application/ld+json`, a JSON answer the page itself loads), then for ids and labels,
  last for the position in the layout.
- A field that must be there and is missing is an error with address and field. Never store an empty value over a good
  one.
- **Count.** Zero results, or far fewer than last time, is a failure of the run and not a quiet day. Stop before old
  records are marked as gone.
- Store address and time of fetching with each record.

## See that it works

- A local server with a `robots.txt`, a page that leads to itself, a page that is forbidden, a slow one, a 429 and one
  without the expected field. Then read its log: no request to the forbidden page, the pauses are there, nothing was
  fetched twice, the name is right.
- Run it a second time: every page that did not change is answered with 304.
- Against the real site take a handful of pages, and say in the report how many and when.

Sources: rfc-editor.org/rfc/rfc9309; docs.python.org/3/library/urllib.robotparser.html (rules changed in gh-138907);
developers.google.com/search/docs/crawling-indexing/robots/robots_txt
