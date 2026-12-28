# Access: who may call this, and for which record

Open this when a route, page, action, socket or job reads or changes something that belongs to somebody.

## The table comes first

Write it before the code and turn it into the test. The project's contract wins where it names other answers.

| Call | no, invented or expired session | other customer | owner | staff |
|---|---|---|---|---|
| GET own record | 401 | 404 | 200 | as the task says |
| GET a missing id | 401 | 404 | 404 | 404 |
| PATCH or DELETE own record | 401 | 404, nothing changed | 200 or 204 | as the task says |
| GET list, export, count | 401 | only their own rows | only their own rows | as the task says |
| staff route | 401 | 403 | 403 | 200 |

- The foreign and the missing record answer alike in status, body and headers. "Not yours" tells that the id exists.
- Add a column for every account state that matters: not verified, blocked, deleted, removed from the team.
- An id nobody can guess (UUID) does not replace the check. Ids travel in links, logs and screenshots.

```python
CASES = [  # method, path, body, other customer, owner, staff
    ("GET",   "/api/orders/{order}",   None,          404, 200, 200),
    ("GET",   "/api/orders/{missing}", None,          404, 404, 404),
    ("PATCH", "/api/orders/{order}",   {"note": "x"}, 404, 200, 403),
    ("GET",   "/api/staff/audit",      None,          403, 403, 200),
]

@pytest.mark.parametrize("method,path,body,other,owner,staff", CASES)
def test_who_may(app, method, path, body, other, owner, staff):
    path = path.format(order=app.order_of_owner, missing=app.unused_id)
    for session in (None, "invented", app.expired_session):
        assert app.call(method, path, body, session).status == 401
    before = app.stored_rows()
    assert app.call(method, path, body, app.other_session).status == other
    assert app.stored_rows() == before
    assert app.call(method, path, body, app.owner_session).status == owner
    assert app.call(method, path, body, app.staff_session).status == staff
```

`app` is the project's own test helper. Its sessions come from the real sign-in. The expired one is a real session whose
expiry the test moved into the past in the store.

## A new route is closed until somebody opens it

One test that walks over all routes finds the one that was forgotten. Everything not in a short list of open routes
(sign-in, health, public pages, incoming webhooks with their own signature check) must answer 401 or the redirect.

Where the list of routes comes from: `flask routes`, `bin/rails routes`, `php artisan route:list`, `app.routes` in
Starlette, `find app src/app -name 'route.*' -o -name 'page.*'` together with `grep -rln "use server"` in Next.js. In
FastAPI use `iter_route_contexts(app.routes)` from `fastapi.routing`: since 0.137 (2026) `app.routes` is a tree, and a
plain loop over it misses every included router. Let the test also demand that one known route of each part is in the
list, or a list that lost half of them passes. If the project has no such test and your task is one route, test your
route and name the gap in the report.

## Where the check is forgotten

- **Ids inside ids.** `/orders/7/items/9`: item 9 must belong to order 7, and order 7 to the account.
- **Ids in the body or query.** `server_id` in a POST needs the same check as one in the path. An `account_id` from a
  customer is never used; the account comes from the session.
- **Side doors to the same data.** Search, autocomplete, totals, CSV and PDF, thumbnails, signed download links, mails
  that a stranger can have sent to himself.
- **Writes of the whole body.** `update(**body)`, `Object.assign(row, body)`. Send `role`, `verified`, `balance` and
  `owner_id` as a customer and read the row afterwards.
- **Answers that say too much.** The whole row with password hash, internal notes or the address of others. Name the
  fields that go out.
- **Caches.** A key without the account, or a shared cache in front of a personal page. Personal answers carry
  `Cache-Control: private, no-store`. Load the address as customer A, then as B.
- **Jobs.** A job runs later and with full rights. Store who asked, and check again if the right can be lost meanwhile.
- **Sockets and event streams.** The browser sends cookies along and CORS does not apply: compare `Origin` with your own
  address when the connection opens, check each subscription as you would a route, and close it when the session ends.
- **Headers that name the user.** `X-User-Id` from a proxy counts only when nobody reaches the program past the proxy and
  the proxy deletes what the caller sent under that name. Call the program's own port with the header set.
- **A right that was taken away.** Role in a long-lived token or in a cache: take the role from somebody who is signed
  in and repeat the call with the old session.
- **The first or last administrator.** "The first account becomes administrator" is a door for whoever comes first on a
  public address. Bind it to a setting or to a command on the server.

## Traps of single products (checked 2026)

- **Next.js**: a layout is not rendered again on navigation and does not stop the page below it from running. Server
  Actions and route handlers are public addresses. The makers call the check in `proxy` (before version 16
  `middleware`) a first filter only. Check in the function that reads the data. What a server component hands to a
  client component is readable in the browser, so hand over fields, not rows.
- **Flask**: `@app.route` stands above `@login_required`. The other way round registers the unprotected function.
- **Django**: `LoginRequiredMixin` stands first in the list of base classes. `LoginRequiredMiddleware` (from 5.1) closes all
  views, and `@login_not_required` opens single ones.
- **Django REST Framework**: without `DEFAULT_PERMISSION_CLASSES` everything is open. Object permissions do not filter
  lists, and an own `get_object` must call `check_object_permissions`.
- **FastAPI**: put the guard on the router (`APIRouter(dependencies=[Depends(guard)])`). Apps added with `mount` do not
  get it.
- **Express**: `app.use(guard)` protects only what is registered after it.
- **Database reached from the browser** (Supabase and the like): every table in an exposed schema needs row level
  security switched on, a view passes it by unless it has `security_invoker = true` (Postgres 15 and later), and the
  secret key never gets into the page.

Sources: nextjs.org/docs/app/guides/authentication, flask.palletsprojects.com/en/stable/patterns/viewdecorators,
docs.djangoproject.com/en/stable/topics/auth/default, django-rest-framework.org/api-guide/permissions,
supabase.com/docs/guides/database/postgres/row-level-security, fastapi.tiangolo.com/release-notes,
cheatsheetseries.owasp.org/cheatsheets/WebSocket_Security_Cheat_Sheet.html
