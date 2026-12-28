# A request gives the wrong answer

## Hop by hop

1. Take the one failing request from the network list of the browser: method, full address, status, response headers,
   body. The page often shows only "could not load".
2. List the hops, for example browser, proxy, web server, API, database.
3. Send the same request to each hop yourself, with the same method, body and login. Start at the back. A POST or DELETE
   does its work each time: on a system that people use send only what reads.

```sh
# straight to the API, past everything in front of it
curl -sS -i -X POST http://127.0.0.1:8000/api/items -H 'Content-Type: application/json' -H "Cookie: $C" -d @body.json

# through the proxy on this machine, with the real host name
curl -sS -i --resolve app.example.com:443:127.0.0.1 https://app.example.com/api/items

# who answered, and where the time went
curl -s -o /dev/null -w '%{http_code} %{remote_ip}:%{remote_port} first=%{time_starttransfer} total=%{time_total} to=%{redirect_url}\n' URL
```

4. The first hop that gets a right request and gives a wrong answer has the fault. Read its log at that second.

If curl gets no status at all, its exit code says why: 6 name not found, 7 no connection, 28 timeout, 35 TLS handshake
failed, 52 empty answer, 60 certificate not trusted.

## What the sign means

| Sign | Look here first |
|---|---|
| 502 | The proxy got no valid answer. Does the program listen on the address and port the proxy uses (`ss -ltnp`)? The error log of the proxy says which case it is. In nginx: `Connection refused`: nothing listens there. `prematurely closed connection`: the program died or dropped the request, read its own log. `too big header`: the response headers, mostly cookies, do not fit into `proxy_buffer_size` (one memory page, 4 or 8 KB, unless set) |
| 504 | The program took longer than the proxy waits. In nginx 60 s without a byte, unless set. Find what the program waits for (`leaks.md`, "It hangs"). A longer limit is right only if the work really takes that long |
| 404 | Whose 404 is it? The proxy, the framework and your own "no such record" have different bodies and headers. Then: is the route in the build that runs, was a path prefix cut off or doubled on the way, does the id exist in the database this process uses? In nginx, a `proxy_pass` with a path replaces the matched part of the address, one without a path passes it on whole |
| 401, 403 | Does the request carry the login at all? Look at the request headers, then at the path, domain and age of the cookie, then at the check. An open route is not a repair |
| 405 | The path is right and the method is not, or a redirect changed POST to GET |
| 500 | The trace is in the log of the server, not in the page |
| `Unexpected token '<'` | The code expected JSON and got HTML: a login page after a redirect, or an error page. Look with `curl -i` at the status and the first line of the body |
| 200 and an empty list | See below |
| curl works, the browser does not | Cross-origin rules, a cookie that is not sent, `http` inside `https`, a service worker with an old copy. The reason stands only in the browser console: code in the page is told no more than that it failed |
| The browser works, curl does not | A cookie, a token against forged requests, or a header (`Accept`, `Origin`) is missing in your curl |

## 200 and an empty list

Go from the back to the front and stop at the first empty answer:

1. Which database does the running process use? Read it from the process or its log, not from the example file. A
   relative file path gives another database in another working directory.
2. Run the query by hand with the same user and filters. Then take the conditions away one at a time until rows appear.
   The last one you took away is the reason: another owner, another status, a date in another time zone, a type that
   does not match.
3. Call the API directly. Are the rows there, but under another name than the page reads (`items` or `data.items`)?
4. Look for the place where an error becomes an empty list: `catch`, `except`, `?? []`, `|| []`. Print the error there.
   An error must not look like "nothing there".
5. Does the server that renders the page pass the login of the visitor on to the API? A call from server to server
   carries no cookie unless the code adds it.

## Example

Report: "The page of invoices is empty for new users."

- What it looked like: the page calls `/api/invoices`, gets 200 and `[]`. A first repair reloaded the list after two
  seconds. It came back, because the page was still empty.
- Hops: the database has 3 rows for the user. The API called directly with the user's cookie gives 3 rows. The same
  address through the web server gives 0. So the web server is the first wrong hop.
- Inside it: the call to the API is answered with 401, and `catch { return [] }` hides it. The cookie is passed on only
  if its name is `session`, but the login has written `__Host-session` since the last release. Old users still have the
  old cookie.
- The sentence: "When a user logged in after the last release, `api.ts:41` looks for the old cookie name and sends no
  login, so the API refuses and the page shows an empty list." It also explains why old users see their invoices.
- The change: the name comes from the one place that also writes the cookie, and the `catch` passes the error on.
- The proof: the same address through the web server gives 3 rows with the change and 0 without it.

## Sources (read in December 2026)

- Status codes: https://www.rfc-editor.org/rfc/rfc9110.html
- nginx: https://nginx.org/en/docs/http/ngx_http_proxy_module.html
- curl: https://curl.se/docs/manpage.html and https://everything.curl.dev/cmdline/exitcode.html
- Cross-origin errors: https://developer.mozilla.org/en-US/docs/Web/HTTP/Guides/CORS/Errors
