# SearXNG for `web_search` (optional)

`web_search` asks free search services first. A SearXNG instance of your own is the second
tier: a metasearch engine that asks many engines at once and answers as JSON. Andaime works
without one. This is how to run one yourself.

## On the controller's machine, without Docker

`sudo bash deploy/searxng/install.sh` installs it as a service of its own (`searxng`), under a user of
its own, with at most 600 MB of memory. It answers on `127.0.0.1:8888` only. Run it again to update; the
settings in `/etc/searxng/settings.yml` stay as they are. It takes about 200 MB on the disk and 70 MB of
memory. Some engines turn a server's address away at times (DuckDuckGo and Brave do): the others
answer then, and SearXNG asks again later.

## Run it on a worker with Docker

```sh
mkdir -p /srv/searxng
cat > /srv/searxng/settings.yml <<'YAML'
use_default_settings: true
server:
  secret_key: "<a long random string: openssl rand -hex 32>"
  limiter: false          # only Andaime's controller asks it
  public_instance: false
search:
  formats:
    - html
    - json                # web_search reads the JSON API
YAML
docker run --detach --name searxng --restart unless-stopped \
  --publish 127.0.0.1:8888:8080 \
  --volume /srv/searxng:/etc/searxng \
  docker.io/searxng/searxng:latest
curl -s 'http://127.0.0.1:8888/search?q=postgres&format=json' | head -c 300
```

Bind it to an address only the controller can reach (loopback when it runs on the controller's
machine, else a private address behind the firewall): with `limiter: false` anyone who reaches
it can use it.

## Point Andaime at it

```toml
[search]
searxng_url = "http://127.0.0.1:8888"
```

The URL must be `http` or `https`, with no user name, password, query or fragment: a SearXNG
base (its `/search` is added) or an endpoint whose path already ends in `search`. The controller
checks it at start. SearXNG is asked only when the free services found too few results or no
general web engine answered; a refusal or a rate limit makes it rest like any other backend.
Its pace is one request a second (60 a minute, matching common gateway limits).

## Through a gateway with an API key

If SearXNG sits behind a gateway that exposes its search endpoint (for example
`http://10.0.0.5:8080/v1/search` with an `X-API-Key` or `Authorization: Bearer` header), point
`searxng_url` at that endpoint and name the environment variable that holds the key. The key
itself never goes in `andaime.toml`, the panel or a log:

```toml
[search]
searxng_url = "http://10.0.0.5:8080/v1/search"
searxng_api_key_env = "SEARXNG_API_KEY"
searxng_auth = "x-api-key"        # default; or "bearer"
```

Put `SEARXNG_API_KEY=<key>` in the controller's `.env` (or its environment). A key is sent only
when that variable is set and non-blank; a 401 or 403 names the key in the tool's skipped line,
and a 429 rests the backend for the time `Retry-After` asks. The Settings page shows the
gateway's host, the variable's name and whether it is set, never the key.

## A gateway of your own

Any small HTTP server in front of SearXNG's JSON API works: it should accept `GET /v1/search?q=…`
(and may ignore `format=json` and `language=…`, which `web_search` also sends), check the key in
a header, forward to SearXNG's `/search?q=…&format=json` and return JSON with a `results` list of
`title`, `url` and `content` (or `snippet`). Key management, quotas and the 60 requests a minute
limit belong to the gateway, not to Andaime.

SearXNG asks its engines from the machine it runs on, under its own rules: it is a separate
program with its own settings, not part of Andaime.
