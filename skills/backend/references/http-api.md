# The form of an HTTP API

The form the project already has wins over this page. Open two finished routes and copy their envelope, error body, names
and paging. Use what follows for a new API, or where the project has no answer.

## Status codes

| What happened | Status | Must carry |
|---|---|---|
| created | 201 | `Location`, or the new object with its id |
| accepted, work still runs | 202 | where to read the state; that state can also end in "failed" |
| done, nothing to say | 204 | no body at all |
| body unreadable or a field not allowed | 400 or 422, one of them in the whole API | the field and what is allowed |
| not signed in | 401 | `WWW-Authenticate` (required by the standard); not `Basic` when you have your own sign-in page, or browsers usually open their own password window |
| signed in, not allowed | 403 | |
| does not exist, or belongs to a stranger | 404 | the same body for both |
| wrong method | 405 | `Allow` (required) |
| clashes with the present state, or a duplicate | 409 | what it clashes with |
| changed since the caller read it (`If-Match`) | 412 | |
| too large / wrong content type | 413 / 415 | |
| too many requests | 429 | `Retry-After` |
| fault in our code | 500 | an id that is also in the log |
| a service behind us failed / was too slow | 502 / 504 | |
| cannot work now, later yes | 503 | `Retry-After` |

- After a form sent by a browser, answer 303. A 307 makes the browser send the POST again to the new address. FastAPI's
  `RedirectResponse` and the Next.js `redirect()` in a route handler use 307 unless told otherwise (2026).
- A person who opens a protected page gets the sign-in page. A program that calls the API gets 401 and JSON, never a
  redirect to HTML. Try both: `curl -i -H 'Accept: text/html'` and `curl -i -H 'Accept: application/json'`.

## Errors

- One body for all errors. Without an existing form take RFC 9457: `Content-Type: application/problem+json` with `type`,
  `title`, `status`, `detail`, plus own members such as `errors: [{"field": "port", "detail": "1 to 65535"}]`.
- Give each error a fixed code or `type` that programs can test. Nobody should have to read `detail` to decide.
- Report all wrong fields in one answer, not the first one only.
- The framework makes some errors itself, in its own form. Check these four:

```
curl -i $U/no-such-route
curl -i -X PATCH $U/things                     # a method the route does not have
curl -i -X POST $U/things -H 'Content-Type: application/json' -d '{'
curl -i $U/things/not-an-id
```

## Names and values

- Ids are strings. JavaScript reads whole numbers exactly only up to 9007199254740991.
- Times are RFC 3339 in UTC (`2026-03-01T09:30:00Z`). The unit stands in the name: `size_bytes`, `timeout_ms`.
- A list answer is an object, `{"items": [], "next": null}`, so that something can be added later. Empty is `[]`, not
  `null` and not 404.
- In a PATCH, a field left out means "leave it" and `null` means "clear it". Keep the two apart in the code: `body.get("x")`
  makes them one.
- An unknown field in a request: refuse it, or a misspelt optional field disappears unseen. Leave it as it is when
  existing callers send extra fields.

## Lists and pages

- The order must be total. Add the unique id as last sort key, or rows with equal times are lost or shown twice.
- Page after the last row seen, not by offset, when rows come and go while somebody reads:
  `WHERE (created_at, id) < ($1, $2) ORDER BY created_at DESC, id DESC LIMIT $3`. This short form needs both columns in
  the same direction. Ask for one row more than the page: if it comes, there is a next page.
- The cursor keeps the full precision. PostgreSQL stores microseconds, a JavaScript `Date` keeps milliseconds; a cursor
  made from the rounded value skips or repeats rows.
- The page size has a default and a maximum. A cursor that cannot be read gives 400, not page one.
- Offset is fine for small lists that hardly change, or when people jump to page 7.
- See it: store 2 x page size + 1 rows that all have the same time, walk to the end, compare the ids with the table.

## The same request twice

First choice: a rule in the data (unique order number, PUT to an id the caller chose). Then no key is needed. A POST
that costs money, sends or creates something and has no such rule takes an `Idempotency-Key` header. Do not add it to
every route unasked.

1. Unique constraint on (caller, route, key). Without the caller in it, one customer can get another's answer.
2. In one transaction: insert the key with a hash of the request, do the work, store status and body. After a crash
   neither is there, and the repeat starts clean. A second request at the same moment waits at the constraint and then
   fails there: roll back, read the stored answer and give that one.
3. If the work calls another service, that transaction is not enough: commit the key as "running" first, with a time
   after which it may be taken over, and pass a key of your own to the other side. See `jobs.md`.
4. Same key and same request: give the stored answer. Same key and another request: 422. Still running: 409. Key
   required and missing: 400. (IETF draft 09, November 2026, not yet a standard.)
5. Store final answers only. A refusal for bad input or a 503 must not block the repaired repeat.
6. Delete keys after a time that the document names. 24 hours is common.

DELETE twice: the second answer is 404, or the first one again if the contract says so, never a 500. Deleted rows are
not kept only for this. Where the contract wants the first answer again, a stranger still gets 404.

Two people change the same object: send `ETag` or a version number with it, take it back in `If-Match` or the body, and
put it into the update: `... SET version = version + 1 WHERE id = $1 AND version = $2`. No row changed means 412, or 409
for a number in the body.

## Changing an API that has callers

- Breaks callers: a field removed, renamed or of another type, a new required input, a tighter limit, another default or
  order, another status. A new optional field does not. A new value in a fixed list breaks callers that know them all.
- All callers in the same repository and released together: change both sides at once, no version.
- Otherwise: add the new beside the old, move the callers, see in the log that the old one is no longer used, remove it.
  During a rolling release old and new programs run side by side, so this holds inside one product too.
- To announce the end: `Deprecation: @1767225600` (Unix seconds, RFC 9745) and `Sunset: <HTTP date>` (RFC 8594).
- If the project has an OpenAPI file, it changes in the same commit.

Sources: rfc-editor.org/rfc/rfc9110 (status codes), /rfc9457, /rfc6585 (429), /rfc7396 (null in PATCH), /rfc7493
(numbers); datatracker.ietf.org/doc/draft-ietf-httpapi-idempotency-key-header.
