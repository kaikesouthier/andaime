---
name: integrations
description: Talking to services of others. API clients, webhooks, OAuth, sending and reading mail, crawling. For a change that calls one or is called by one.
---

# Integrations

Done means: the real client ran once from the user's action to the request on the wire, and a failure on the other side
looks like a failure on ours.

## Before you write

- Take the contract from the maker's documents or a recorded answer: required fields, limits, error form, paging,
  how repeats are treated. Put the page's address beside the client and send a fixed API version if there is one. What
  you could not look up goes into the report as open, not into the code as a guess.
- Open the installed client library: its real method names and what it does by itself (time limit, retries, idempotency
  keys). Two layers with three tries each make nine calls.

## What comes back most

- **The stand-in is kinder than the service.** Only it knows the new field, or it takes input the service refuses. Best
  is a small HTTP server: the real client runs in every test and only the address differs. It refuses a missing field,
  an unknown value and a wrong key with the service's own status and error body. An object in memory is fine for code
  above the client, if the same tests run against both. See it: the new field stands in the body the server recorded.
- **The real path never ran.** Address and key are settings, read in one place at start. If one is missing, stop with
  its name or show the feature as not set up. Never fall back to the stand-in. See it: start the program as in
  real use, with an invented key and the address of a local server, and go the whole way.
- **Invented answers.** Silence becomes an empty list, a default value, "sent". Keep apart: there is nothing, it failed,
  not known yet. Old data may be shown with its date. See it: stop the other side and use the feature. The user reads
  what did not work, the log has the cause, nothing is stored as done.
- **Half a message.** Recipient, currency or reference is missing. Read what the stand-in received.

## Every call

- **A time limit.** Python `requests` and `urllib` and Go's `http.Client` have none by default; `fetch` in Node waits
  300 s for the headers. Look yours up. In Python the limit starts again with every byte, so a slow answer passes it: set
  a deadline around the call where the total counts.
- **Retry what can pass:** no connection, timeout, 408, 429, 500, 502, 503, 504, and a 409 that says your first try with
  this key still runs. Not other 4xx. Wait `Retry-After` (seconds or a date), else a random time between 0 and a limit
  that doubles up to a cap. Stop after a few tries, or if the wait is longer than you have, and report it. While a person
  waits: one quick retry at most, the rest is a job. A PUT of the whole state and a DELETE may be repeated, and 404 on
  the second DELETE is success. A POST: see the next point.
- **After a timeout the result is unknown, not failed.** The order may exist. Store an idempotency key before the first
  try and send the same key and body each time. If the service has no keys, look the thing up by your own reference
  before sending again. No key and no lookup: do not repeat, show it as open. Some services answer a repeated key with
  the stored 500 (Stripe API v1, 2026): look it up then too, a new key could do it twice.
- **Rate limits count for the account or the address:** all workers share one limiter.
- **Check the answer:** status, content type, then the fields you use. HTML with 200 from an API is a failure. Ignore
  new fields, name a missing one in the error, keep an unknown state as unknown. Read every page of a list.
- **Redirects:** 301 and 302 turn a POST into a GET in `fetch` and `requests`. With `http:` or a missing slash in the
  address you get 200 and nothing was created. Do not follow them on calls that change something, and count 3xx as
  failure yourself: `raise_for_status` lets it pass.
- No call inside an open database transaction: its locks wait for the other side. (Exception: refreshing a token.)
- Log service, operation, status, duration and their request id. Not the body or key.
- **When it stays down** and the work must not be lost, keep it in a queue that shows its age, try one call now and
  then, and catch up without a person. See it: stop the server, make three items, start it, count three, not
  six. Where the user can press again, a clear error is enough.

## Show that it works

- For a client you write or change, the local server plays: a slow answer, a closed connection, 500 then 200, 429 with
  `Retry-After`, HTML with 200, a missing field. Assert what the user sees and how many requests came.
- Tests never call the real service. A run against the maker's sandbox is separate and needs a key you were given.
- The report says what it was tried against: stand-in, sandbox or real service, and what that leaves unproven.
  "Works with X" only when X answered.

## More

- `references/webhooks.md`: when you receive or send webhooks. Signatures, deadlines and repeats of known makers.
- `references/oauth.md`: when users connect an account or sign in through a provider, or tokens must be refreshed.
- `references/mail.md`: when mail must arrive, bounces or unsubscribing are handled, or mail is read by the program.
- `references/crawling.md`: when pages of others are fetched. robots.txt, pace, change of layout.
