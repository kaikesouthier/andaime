# OAuth: connecting accounts and signing in

Take a maintained OAuth or OpenID Connect library if the project may add one. These points stay yours with any library.

## The way out and back

- Authorization code flow with PKCE, `code_challenge_method=S256`. For browser, phone and desktop apps it is a must, for
  servers it is recommended. The implicit flow and sending the user's password are out (RFC 9700, 2025).
- `state` is random, used once and bound to the browser session. Without a match: stop, exchange nothing. Where the user
  should land afterwards is kept in your session, not as an address in `state`.
- With more than one provider, remember which one was asked and refuse an answer from another: compare `iss` where the
  provider sends it (RFC 9207), otherwise give each provider its own callback address.
- `redirect_uri` is compared character by character: scheme, case, slash at the end. Build it from a setting, not from
  the request: behind a proxy the request says `http` and an inner host name.
- The callback also comes with `error=access_denied` when the user says no. That is no fault: go back with one sentence.
- The code works once and for a short time (about 1 minute at Microsoft, 10 at GitHub). Redirect after the exchange, so
  that reloading the page does not send it again.
- The token request is a form, `application/x-www-form-urlencoded`, not JSON. GitHub also answers as a form unless you
  send `Accept: application/json`.
- An access token says what you may call, not who is there. For signing in, check the ID token (signature, `iss`, `aud`,
  `exp`, `nonce`) and know the user by `iss` plus `sub`. A mail address can change and may be unproven.

## Keeping the connection alive

- **Users can untick single rights.** Compare `scope` in the answer with what you need; if it is missing there, you got
  what you asked for. Switch off only the parts whose right is missing and say so.
- **One refresh at a time per connection.** Many providers replace the refresh token at each use, and some end the whole
  connection when an old one comes again. Lock the row of this connection in the database (not a lock inside a process),
  read the token again after getting the lock, refresh only if it is still old. This is the one call that may run while a
  row is locked: give it a time limit of about 10 seconds and lock nothing else. A program for one user on one machine
  can use a lock in the process.
- Store the new refresh token before you use the new access token. If the answer has none, keep the old one.
- Refresh about a minute before the end. `expires_in` can be missing: then refresh on the first 401.
- On 401: refresh once, repeat the call once. A second 401 is an error, not a loop. 403 is a missing right; refreshing
  does not help.
- **`invalid_grant` on refresh is final.** Mark the connection as "must be connected again", stop its jobs, tell the
  user once with a button. A timeout or 5xx from the token address is not final: keep the token, try later.
- Tokens are stored encrypted, never in an address, a log or a page. Open `security`.
- Disconnecting deletes your tokens and calls the provider's revoke address, if it has one.

## What providers do differently (2026)

| Provider | Trap |
|---|---|
| Google | A refresh token comes only with `access_type=offline`, and only at the first consent. Lost it: `prompt=consent`. |
| Google | While the app is in "Testing" for external users, refresh tokens end after 7 days, unless it asks only for name, mail address and profile. Otherwise after 6 months without use. |
| Google | 100 refresh tokens per account and client. The oldest dies without a word: do not ask for a new one at each sign-in. |
| Microsoft | A refresh token comes only with the scope `offline_access`. Each use gives a new one: store it. |
| Microsoft | For a redirect address of type `spa` it ends after 24 hours; the user passes the sign-in page again. |
| GitHub | A user who agreed before is sent back with the rights given then. Read `scope` in the answer. |

Device flow (a program without a browser): wait `interval` seconds between questions, 5 if none is given. Go on at
`authorization_pending`, add 5 seconds for good at `slow_down`, stop at every other error (RFC 8628).

## See that it works

A small local server plays the provider. It refuses a wrong verifier, a code used before, another `redirect_uri` and an
old refresh token. With it try:

- the whole way through a browser: agree, refuse, change `state`, reload the callback page;
- a token that has ended and ten calls at once: the server sees exactly one refresh, all ten calls succeed;
- `invalid_grant`: the job stops, the user sees what to do, no request follows every minute;
- fewer rights than asked for;
- the refresh answer is lost (close the connection after the server has changed the token): the user is asked to connect
  again, and nothing loops.

A real provider needs a registered app and its secret. If you have none, say in the report that the real sign-in was not
tried, and name the redirect address and the scopes the owner must register.

Sources: rfc-editor.org/rfc/rfc9700, rfc6749, rfc7636, rfc8628, rfc9207; developers.google.com/identity/protocols/oauth2;
openid.net/specs/openid-connect-core-1_0.html; learn.microsoft.com/entra/identity-platform;
docs.github.com/en/apps/oauth-apps
