# Dockerfile, Compose, Kubernetes

Form: `docker build --check .` and `docker compose config -q`. Without `-q`, `config` prints the file with all values
filled in, secrets too: do not paste that into a report.

## Image

| Fault | What to do | How to see it |
|---|---|---|
| `CMD npm start` runs under a shell that does not pass SIGTERM on | `CMD ["node", "server.js"]`; a start script ends with `exec "$@"` | `docker stop` returns in under 10 seconds and the exit code is not 137 |
| Even as process 1 the program ignores SIGTERM: the kernel gives process 1 no default action | Handle the signal in the program, or `init: true` in Compose | the same |
| `COPY . .` brings `.git`, `.env`, a local `node_modules` | `.dockerignore`, or copy named folders | `docker run --rm --entrypoint sh IMAGE -c 'ls -la'` |
| A token as `ARG` or `ENV`, or deleted in a later line: it stays in the image | `RUN --mount=type=secret,id=token …` | `docker history --no-trunc IMAGE` |
| Runs as root, or as a user who cannot write its folder | Create the folder, give it to the user, then `USER 10001` | Start it as it will run and use a function that writes |
| The health check calls `curl`, the small final image has none | Let the program check itself, or use what the image has | `docker inspect -f '{{json .State.Health}}' NAME` says `healthy` |
| `FROM image:latest` | A full version; with `@sha256:…` it cannot change | A digest gets no fixes either: name what raises it |

A named volume starts with the files and the owner of the image's folder, once, when it is empty. A folder of the
machine mounted in its place keeps the machine's owner and hides what the image had there.

## Which command brings which change

| Changed | Command |
|---|---|
| Compose file, `env_file`, `.env` | `docker compose up -d` |
| Dockerfile or source | `docker compose up -d --build` |
| The tag points to a newer image | `docker compose pull`, then `up -d` |
| A mounted settings file | Reload or restart that service. If the file was replaced and not written in place, a mount of the single file still shows the old one: mount its folder |

`up -d` stops the old container before the new one runs, so there is always a gap. `order: start-first` works only in
Swarm. Without a gap: two services behind a proxy, see SKILL.md.

## Compose

- `depends_on: [db]` waits until the container runs, not until the database answers. Use `condition: service_healthy`
  and a `healthcheck` with a `start_period`. The program still has to survive a database that goes away later.
- `restart: unless-stopped` acts when the program ends. A container that is `unhealthy` stays as it is: a program that
  hangs has to end itself.
- `.env` fills `${NAME}` in the Compose file. The container sees a value only through `environment` or `env_file`.
  Write `${NAME:?set it in .env}` for what must be there; plain `${NAME}` becomes empty with only a warning.
- A `$` meant for the container is written `$$`.
- Container logs have no size limit by default. Set `max-size` and `max-file`, in quotes, for the service or for the
  whole machine.
- `docker compose down -v` deletes the data. It does not belong in an update script or in a runbook without a warning.
- A secret from a file is mounted with the owner and mode it has on the machine; `uid` and `mode` in the Compose file
  do nothing for it. A user inside the image who is not that owner cannot read a file of mode 0600. Way out: the file
  0644 inside a folder 0700, which keeps the machine's other users out.
- "Permission denied" on a mounted folder although owner and mode are right: SELinux (RHEL, Fedora). Add `:Z` to the
  mount, or `:z` when several containers share it; never on `/home` or `/usr`. SELinux stays on.
- For a try-out beside other people's containers use a name of your own (`docker compose -p try-7f3 …`) and free
  ports. Take down only that name.

## Data of database images

- Find the data folder in the image's own documentation, for that version. The official `postgres` image keeps it in
  `/var/lib/postgresql/data` up to 17; from 18 on mount `/var/lib/postgresql`. A mount at the wrong place loses the
  data when the container is made again.
- `POSTGRES_PASSWORD`, `POSTGRES_DB` and the start scripts count only while the data folder is empty. Changing them
  later changes nothing: do it in the database.
- A new major version does not convert the old data. Plan dump and restore, or the database's own upgrade tool.
- Proof: write a row, `docker compose down` (without `-v`), `up -d`, read the row.

## Kubernetes

Before any `kubectl` that changes something: `kubectl config current-context` names a test cluster. Form, with access to
one: `kubectl apply --dry-run=server -f DIR`.

- `kubectl apply` returns before the new version runs. `kubectl rollout status deployment/NAME --timeout=180s` waits and
  ends with an error. A rollout that is stuck is not taken back by itself: `kubectl rollout undo deployment/NAME`.
- On a stop, SIGTERM and the removal from the Service happen at the same time, so requests still arrive. Keep serving for
  some seconds: `preStop: {sleep: {seconds: 10}}` (1.30 and later) or in the program. The kill comes 30 seconds after
  the start of the stop, `preStop` included; `terminationGracePeriodSeconds` changes that.
- A failed liveness probe restarts, a failed readiness probe only stops traffic: no database in the liveness probe. A slow
  start gets a `startupProbe`.
- A changed ConfigMap restarts nothing. As a variable or a `subPath` mount the old value stays until
  `kubectl rollout restart deployment/NAME`. Kustomize's generated names with a hash do it by themselves.
- A Secret in a manifest is base64, not encrypted: not into the repository.

## Example

```yaml
services:
  app:
    build: .
    init: true
    restart: unless-stopped
    ports: ["127.0.0.1:8080:8080"]     # the proxy on this machine is the only caller
    environment:
      DATABASE_HOST: db
      DATABASE_PASSWORD_FILE: /run/secrets/db_password   # only if the program reads such a file
    secrets: [db_password]
    depends_on:
      db: { condition: service_healthy }
    healthcheck:
      test: ["CMD", "/app/server", "--check"]          # the program asks its own address
      interval: 10s
      timeout: 3s
      start_period: 30s
    logging: { driver: json-file, options: { max-size: "10m", max-file: "3" } }
  db:
    image: postgres:18.7               # the newest 18.x on the day you write this
    restart: unless-stopped
    environment: { POSTGRES_PASSWORD_FILE: /run/secrets/db_password }
    secrets: [db_password]
    volumes: ["db:/var/lib/postgresql"]
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -h 127.0.0.1 -U postgres"]
      interval: 5s
      start_period: 60s
volumes: { db: {} }
secrets: { db_password: { file: ./secrets/db_password } }
```

`docker compose up -d --wait --wait-timeout 120` waits until all are healthy and ends with an error if they are not.
Without `-h 127.0.0.1` the check says yes too early: on the first start the image runs a server for its own setup that
listens only on the local socket.

Sources (read in December 2026): docs.docker.com/reference/dockerfile, docs.docker.com/reference/compose-file/services,
docs.docker.com/reference/cli/docker/compose/up, docs.docker.com/compose/how-tos/startup-order,
docs.docker.com/engine/storage/bind-mounts, github.com/docker-library/docs/tree/master/postgres,
kubernetes.io/docs/concepts (pod termination, probes, deployments, ConfigMaps)
