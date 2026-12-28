# Browser: other sites, redirects, headers, scripts in pages

## Requests that another site sends for your user

This matters where a cookie signs the person in. A route that takes only an `Authorization` header needs none of it.

- GET and HEAD change nothing: no sign-out, no confirming, no deleting by link.
- Use what the framework has (form tokens in Django, Rails, Laravel; `http.CrossOriginProtection` in Go from 1.25). If it
  has nothing, one function in front of all routes does this for POST, PUT, PATCH and DELETE:
  1. `Sec-Fetch-Site` is `same-origin`, or `none`: go on. `cross-site` or `same-site`: refuse with 403.
  2. The header is missing (old browsers, plain http except localhost): `Origin` must equal your own address from the
     settings, compared as a whole. `null` is refused.
  3. Both are missing: not a browser of today. Refuse, unless scripts that carry a session cookie are wanted.
- Allow `same-site` only if every subdomain is yours. `SameSite=Lax` alone does not stop a neighbouring subdomain.
- A JSON route takes only `Content-Type: application/json`. A form of another site can send `text/plain` with JSON in it.
- Webhooks and the return from sign-in at others come from outside: open them by name, with their own check.
- See it: `curl -i -X POST -b "$COOKIE" -H "Sec-Fetch-Site: cross-site" -H "Origin: https://evil.example" <address>` gives
  403 and nothing is stored. The same without both headers, as your rule says.

## A local tool with a page or an API on a port

It has no sign-in, so it must know who calls. A foreign page can send to `http://127.0.0.1:PORT`, and with a name of its
own that it points at 127.0.0.1 it also reads the answers. A firewall does not help, the browser sits inside. Chrome asks
the person first since version 142 (2025); that is one click, so do not count on it.

- Listen on 127.0.0.1, not 0.0.0.0. In a container listen on all, and publish with `-p 127.0.0.1:PORT:PORT`.
- On every route, GET and sockets too: `Host` is `localhost:PORT`, `127.0.0.1:PORT` or `[::1]:PORT`, and `Origin`, if there
  is one, is one of these with `http://`. Else 403. Programs that send no `Origin` still work.
- See it: `curl -i -H "Host: evil.example" <address>` and `curl -i -H "Origin: https://evil.example" <address>` give 403.
- Others in the house or office shall reach it too: then it needs a sign-in.

## CORS

CORS lets other sites read answers. It protects no route: a plain POST runs even if its answer stays hidden. No other site
needs the API: send no CORS headers. Otherwise compare `Origin` with a list of whole addresses, send that one back with
`Vary: Origin`, and `Access-Control-Allow-Credentials` only when cookies are really needed. Never send back whatever came, never
compare with "ends with" or "contains". See it: send `Origin: https://yourname.example.evil.example` and `Origin: null`.

## Redirect to an address from the request (`?next=`)

Browsers read `/\evil.example`, `//evil.example` and `/<tab>/evil.example` as another host. A check for a leading `/` lets
them through, and Python's `urlsplit` sees no host in the first one.

```js
function safeNext(value) {
  try {
    const { href } = new URL(value ?? "/", OWN_ORIGIN);    // from the settings, no slash at the end
    if (href.startsWith(OWN_ORIGIN + "/")) return href;    // not the path alone: "/.//evil.example" becomes "//evil.example"
  } catch {}
  return OWN_ORIGIN + "/";
}
```

Without such a parser: it starts with one `/`, the second character is neither `/` nor `\`, and it has no backslash and no
control characters.

## Headers

| Header | Value | When |
|---|---|---|
| `Content-Security-Policy` | see below | every page |
| `X-Content-Type-Options` | `nosniff` | every answer |
| `Strict-Transport-Security` | `max-age=31536000` | only over TLS. `includeSubDomains` when every subdomain has TLS. `preload` is the owner's decision: it is hard to take back |
| `Cache-Control` | `private, no-store` | personal pages and answers |
| `Referrer-Policy` | `no-referrer` | pages with a token in the address. Elsewhere the browser's default is good |

Leave out `X-XSS-Protection`: it can open holes in old browsers. One place sets the headers, the program or the proxy, or
they stand there twice. See it: `curl -sI` for a page, an API answer, an error page and a file.

**Policy that helps**, with a new random nonce in each answer:

```
script-src 'nonce-R4nd0m' 'strict-dynamic'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'
```

- `script-src` with `'unsafe-inline'` and no nonce stops nothing. Beside `'strict-dynamic'`, `'self'` and host names are
  ignored: every script tag needs the nonce.
- `frame-ancestors`, `form-action` and `base-uri` do not take over `default-src`. Name them. `frame-ancestors` does not
  work in a `<meta>` tag.
- `form-action 'self'` also stops, in Chrome, a form whose answer redirects to another host, such as payment or sign-in at
  others. Name those hosts.
- A nonce needs a page made for each request. A page built beforehand, or kept in a shared cache, has a fixed one: use
  hashes there. In Next.js a nonce makes all pages dynamic (2026): only where the project wants that.
- A policy for a site that has none is a task of its own. First `Content-Security-Policy-Report-Only`, click through all
  pages, read the console, then switch.
- See it: open each kind of page with the console visible. No violation, and everything still works, payment and maps
  included.

## Text from people in the page

- Frameworks escape text. Look at the ways around that: `dangerouslySetInnerHTML`, `v-html`, `{@html}`, `|safe`, `mark_safe`,
  `raw`, `innerHTML`, and Markdown that lets HTML through. Each needs a maintained sanitizer (DOMPurify, nh3) as the last
  step before output, not before storing.
- Addresses in `href` and `src`: parse them, allow `http:`, `https:`, `mailto:`. Escaping does not stop `javascript:`.
- Data inside `<script>`: `JSON.stringify` leaves `</script>` as it is. Replace `<` with `\u003c`.
- See it: store `"><img src=x onerror=alert(1)>` as a name and open every page, mail and PDF that shows it, the staff side
  too.

## What the browser gets

- Settings with a public prefix (`NEXT_PUBLIC_`, `VITE_`) are written into the scripts at build time. After the build search
  the output for each secret: `grep -rlF -- "$SECRET" dist .next/static`. Try it once with a public setting: that one is
  found. An empty variable matches every file.
- Session tokens belong in an `HttpOnly` cookie, not in `localStorage`, where every script on the page reads them.
- Open the page with the network list visible: each foreign host has a reason, and no address holds a token, a mail address
  or a secret. Bring fonts, pictures and QR codes from your own host.
- `postMessage`: the receiver compares `event.origin` as a whole, the sender names the target and not `*`.

Sources: cheatsheetseries.owasp.org (Cross-Site Request Forgery Prevention), developer.mozilla.org (Set-Cookie,
Sec-Fetch-Site, CORS, CSP, Strict-Transport-Security, X-XSS-Protection), pkg.go.dev/net/http#CrossOriginProtection,
modelcontextprotocol.io (Transports, security warning on local servers), developer.chrome.com/blog/local-network-access,
nextjs.org/docs/app/guides/content-security-policy, vite.dev/guide/env-and-mode
