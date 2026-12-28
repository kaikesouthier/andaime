---
name: security
description: Sign-in, sessions, access checks, tokens, secrets, uploads, limits. Open it for a new route or action, files or addresses from users, or a secret.
---
# Security

## No second way in

- Shipped code holds no built-in account, password, code, test token or magic address, also not "only in development".
  Tests make an account, set the ordinary settings and sign in like everybody. A command that fills a development
  database is fine if the product never calls it.
- An unset or placeholder secret closes that feature with a message that names the setting, never with a known value
  instead. A condition such as `env != 'production'` opens the door on the day the variable is missing.
- See it: search the added lines outside test folders for test, demo, fake, bypass, password and the environment's
  name, and the removed lines of guard and sign-in for conditions that are gone. Start the program with no settings: it
  refuses to start, or protected routes answer 401 and every password, code and token in the repository is refused.

## Three questions in every route, on the server

1. **Is the session or token real?** Call the project's one guard before you look at the input. It finds the session in
   the store and checks its expiry.
2. **May this person do this?** Role and state (verified, blocked) come from the stored account, never from the request.
3. **Is this record theirs?** Put it into the query: `WHERE id = $1 AND account_id = $2`. Lists, counts, exports,
   downloads, ids inside other ids and ids in the body need it too.

- A check in a layout, middleware or proxy does not replace the one beside the data. Never cure
  a page that will not load with an exception in the guard. Name a route that is open on purpose in the report.
- With a session in a cookie, GET changes nothing, and POST, PUT, PATCH and DELETE refuse what another site sends.
- Without a valid session: 401, for a page the redirect to sign-in. A foreign record gets the same answer as a missing
  one. 403 is for an action the person may know of but not do. The project's own contract goes first.
- Take named fields from the body. A customer who sends `role`, `account_id` or `price` changes nothing.
- See it: call each new or changed route signed out, with an invented token, an expired session or too low a role, as
  another customer and as the owner. Call it once signed out with bad input: still 401. After each refusal the stored
  data is unchanged. Keep the calls as tests.

## Tokens, secrets, logs

- Tokens and codes come from `secrets`, `node:crypto` or `crypto/rand`, never from `random` or `Math.random`.
- A token counts when it is found, belongs to this account and purpose, is neither expired nor used, and has the scope
  this route needs. Try one that fails each point. Using it up is one conditional UPDATE.
- No secret in an address, in files the browser gets, or at another service (a QR picture drawn elsewhere).
- A real secret in the repository must be replaced where it was issued. Report it without its value.
- Do not log raw bodies or headers. Mask by parts of the name (pass, secret, token, cookie, authorization, api_key), and
  hide the whole value, also a list or object. See it: log `[{"a": [{"client_secret": {"x": 73519}}, {"password": 73519}]}]`
  and search the output for 73519.

## Values that go into something else

- SQL: values as parameters. A column or direction to sort by cannot be one: take it from a fixed list.
- Programs: a list of arguments, no shell. Put `--` before a value from outside, or refuse one that starts with `-`.
- Pages: raw HTML only through a maintained sanitizer. A user's link starts with http, https or mailto.
- Templates: text from people is a value, never part of the template's source.
- Paths: resolve the full path with its links, then check it with `is_relative_to` or `path.relative`. With `startswith`,
  `/data/12` lies inside `/data/1`.

## Limits

- Sign-in, codes, sign-up and all that sends messages or costs money have a limit for the account and for the source, in
  a store that all processes share (one process: its memory will do). Above it: 429. See it with one call too many,
  spread over the processes.
- The source address is the one your own proxy added. The caller writes the first value in `X-Forwarded-For`.

## Packages

Open the registry page before you add one: exact name, repository, age. Models make up names, anybody can register
them. Run the audit (`npm audit`, `pip-audit`), mend what your change brings in, report the rest. No
`npm audit fix --force`: it jumps to new main versions.

## Not more than needed

- A tool only its own user runs needs no sign-in. But if it listens on a port, a web page this person opens can reach
  it: listen on 127.0.0.1 and answer 403 to a foreign `Host` or `Origin` (`references/browser.md`).
- A hole outside your task goes into the report with file and line. Fix it only if your change opens or worsens it.

Unpacking, converting or running what strangers send: `isolation`.

## More

- `references/access.md`: a route, page, action, socket or job touches data of somebody.
- `references/sign-in.md`: passwords, sessions, reset links, second factor, passkeys, sign-in through others, API tokens.
- `references/files-and-addresses.md`: users upload a file, or give an address that the server opens.
- `references/browser.md`: cookies, cross-site requests, local web tools, redirects, headers, scripts in pages.
