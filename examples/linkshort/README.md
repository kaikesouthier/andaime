# linkshort

A throwaway test project for Andaime's agents: a small link shortener, Python 3.11+ standard
library only (no packages to install, no network).

## Goal

Build `linkshort`, an HTTP service started with:

    python3 -m linkshort --port PORT --db PATH

It stores links in SQLite at `PATH` (created if missing) and serves JSON:

| Request | Answer |
| --- | --- |
| `POST /api/links` with `{"url": "...", "alias": "..."?}` | `201` and the link. `url` must be an absolute `http` or `https` URL, else `400`. `alias` (optional) is 3-32 letters, digits, `-` or `_`; a taken alias is `409`. Without an alias, a random 7-character code. |
| `GET /api/links` | `200`, every link, newest first. |
| `GET /api/links/<code>` | `200` and the link, or `404`. |
| `DELETE /api/links/<code>` | `204`, or `404`. |
| `GET /<code>` | `302` with `Location: <url>`, and the link's `clicks` goes up by one; `404` if unknown. |

A link is `{"code", "url", "clicks", "created_at"}` (`created_at` in ISO 8601, UTC). Errors are
`{"error": "<message>"}` with the status above. Links survive a restart.

## Rules for agents

- Unit tests go in `tests/` and run with `python3 -m unittest discover -s tests -t .`.
- `acceptance/` is the done-test. Never edit it.
- Standard library only.
