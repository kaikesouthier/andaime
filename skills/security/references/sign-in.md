# Sign-in: passwords, sessions, links, second factor

If the project has a sign-in library, use it and check its settings against this page. Do not write a second one. Numbers
are from NIST SP 800-63B-4 (2025) and OWASP, checked 2026. A number in the task or in the project goes first.

## Passwords

- Length: at least 15 characters where the password is the only factor, 8 with a second one. Allow 64 or more, spaces and
  pasting. No rules about capitals, digits or signs, no change every few months. Refuse known common passwords by a list.
- Hash, one of these, with its settings stored in the hash:

| Method | Least settings | Trap |
|---|---|---|
| Argon2id | 19 MiB, t=2, p=1 | built into Node from 24.7 (`crypto.argon2`), in Python `argon2-cffi` |
| scrypt | N=2^17, r=8, p=1 | Node needs `maxmem` raised above its default for this |
| bcrypt, where it is there already | cost 10 | reads 72 bytes only: Node's `bcrypt` drops the rest silently, Python's from 5.0 raises ValueError. Refuse longer input by bytes, not characters |
| PBKDF2-HMAC-SHA256 | 600,000 rounds | only where a standard asks for it |

- Hashing takes its time on purpose: keep it off the event loop. When settings go up, hash again at the next sign-in.
- Old rows with MD5, SHA-1 or plain text do not wait for that: many people never come back. Hash all rows now, new hash
  over the hex text of the old one, with a mark in the row, and put the plain new hash in its place at the next sign-in.
  Try it on a copy: everybody still gets in, and no row keeps the old value.

## The same answer for everybody

A wrong password and an unknown address get the same text, status and time. For an unknown address check the password
against a fixed dummy hash. "Forgot password" always says that a mail is on its way if the account exists. See it: 20
calls of each kind, compare bodies and the middle of the times. If the product shows at sign-up that an address is taken
and the task leaves that as it is, only limit it.

## Failed tries

- Count for each account and for each source. Counting only sources misses one account tried from a thousand addresses.
- NIST allows at most 100 failures in a row for one account. Stay below with waits that grow. A hard lock lets any
  stranger lock the owner out, so signing in by reset link still works.
- Codes from second factor, mail and SMS count too. Asking for a new code or opening a new session does not set the count
  back.

## Sessions

- The value is 128 random bits or more. The store keeps its SHA-256, so a copy of the database signs nobody in.
- Give a new value at sign-in and whenever rights go up, and drop the old one.
- Sign-out deletes the row, not just the cookie. See it: save the cookie, sign out, send it again: 401.
- A new password ends all other sessions. Changing password, address, second factor or payout asks for the password or
  second factor again. A new mail address counts after a click in the mail to it, and the old address is told.
- Expiry is checked on the server: NIST names at most 30 days with a password alone, and 24 hours or 1 hour without use
  where a second factor is demanded.
- Cookie: `__Host-session=<value>; Path=/; Secure; HttpOnly; SameSite=Lax`. `__Host-` allows no `Domain`. Delete it with
  the same name, path and flags. Over plain http, Chrome and Firefox take `Secure` cookies from localhost only, Safari
  not even from there (2026). Test there or with TLS, and do not take the flag out.

## Links and codes that work once

```sql
UPDATE tokens SET used_at = now()
 WHERE hash = $1 AND purpose = 'reset' AND used_at IS NULL AND expires_at > now()
RETURNING account_id;
```

No row means refused, one answer for every reason. Two calls at once: one wins.

- Random links and API tokens (128 bits or more): SHA-256 is enough. A six-digit code is guessed from its hash at once,
  so it lives by few tries and a short life: 10 minutes by SMS, at most 24 hours by mail.
- Build the link from the address in your settings, never from the request's `Host` header. See it: ask for a reset with
  `Host: evil.example` and read the mail.
- Opening a link changes nothing, a button on the page does. Mail filters open links before people do.
- The page with the token in its address sends `Referrer-Policy: no-referrer` and loads nothing from other hosts.
- A new link ends older ones for the same purpose. After a reset the person signs in the normal way, second factor
  included, and gets a mail about it.
- "At most N live tokens" counts neither expired nor used ones.

## Second factor

- Between password and code the session has no rights. Call a protected route in that state: 401.
- It is on only after the first right code. Draw the QR picture yourself: its address holds the secret.
- A code is good once: store the last accepted time step and refuse it and older ones. Allow one step (30 seconds) of
  clock difference.
- Recovery codes: 64 random bits or more each, stored as hashes, shown once, each good once.
- Turning it off asks for a factor. Staff who can turn it off for others leave a log entry.

## Passkeys (WebAuthn)

- Take a maintained library. The challenge is random (16 bytes or more), stays on the server with this session, works
  once and ends after minutes.
- Origin and relying party id come from your settings, not from the request. The id cannot be changed later without losing
  all passkeys: `app.example.com` or `example.com` is a decision to put into the report.
- A passkey that replaces password and second factor needs `userVerification: "required"`, and the server checks the UV
  flag in the answer. The wish in the browser alone proves nothing.
- The user handle is a random id, not a mail address. A counter of 0 on both sides is normal; one that does not grow is a
  sign of a copy, not a proof.
- Keep a second way in: another passkey or recovery codes.
- See it: send an answer a second time, one with the challenge of another session, one without UV. All refused.
  WebDriver's virtual authenticator makes them without a device.

## Sign-in through others (OAuth, OpenID Connect)

- Code flow with PKCE. `state` belongs to this browser and works once; with OpenID Connect check `nonce` too. The return
  address is compared as a whole, not by its beginning. No implicit flow, no password grant (RFC 9700, 2025).
- The account key is `iss` plus `sub`. An e-mail address can change or go to somebody else. If an account with this
  address exists, link the two only after the person has signed in to it.

## Signed tokens (JWT)

- The checker names the algorithm and the key; it does not take the algorithm from the token. Check `iss`, `aud` and
  `exp`. An HS256 key is 32 random bytes, not a phrase (RFC 8725).
- A JWT cannot be called back. Where sign-out, blocking or a lost role must act at once, look the session up as well or
  let it live for minutes. Do not replace server sessions with it unasked.
- Try: `alg` set to `none`, a token for another service, an expired one, one with a changed role. All refused.

## API tokens

Shown once, stored as a hash, with a readable start to recognise it by, scopes, expiry, last use and a way to end it. The
route demands the scope; a list of scopes nobody checks is decoration. Creating a token can never give more than its maker
has.

Sources: pages.nist.gov/800-63-4/sp800-63b.html, cheatsheetseries.owasp.org (Password Storage, Forgot Password,
Authentication, Session Management), w3.org/TR/webauthn-3, rfc-editor.org/rfc/rfc9700, rfc8725 and rfc6238, openid.net/specs/openid-connect-core-1_0.html
