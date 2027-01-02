# Andaime architecture

How Andaime is built, and why, for people who change it. It is long: [HOW_IT_WORKS.md](HOW_IT_WORKS.md)
tells the ideas in ten minutes, and [GUIDE.md](GUIDE.md) is for those who only use it. Update this page in
the same change as the code it describes.

## How to read this

Nobody has to read all of it. Take what you need:

- **New here?** Read [What runs where](#what-runs-where), [Crates](#crates) and
  [Conventions](#conventions-enforced-not-aspirational). Then you can find your way in the code.
- **Before you change something,** read its part, and search the page for the name of the file.
- **Before you change what agents may reach,** read [Security model](#security-model) first.

"Seen live" marks a rule that is there because of something that went wrong in a real run. A file name such as
`run/pace.rs` or `prove/walk.rs` is below `crates/andaime-controller/src/`, or below `run/` there, unless another
crate is named.

**Contents**

- [What runs where](#what-runs-where)
- [Crates](#crates): [Why this split](#why-this-split)
- [Conventions (enforced, not aspirational)](#conventions-enforced-not-aspirational): [Time](#time) · [Shutdown](#shutdown) · [Idempotency and crash safety](#idempotency-and-crash-safety) ·
  [Observability](#observability) · [Configuration](#configuration)
- [Agents, tasks and the merge gate](#agents-tasks-and-the-merge-gate): [A run's life: running, then done](#a-runs-life-running-then-done) · [The brief: what the owner wrote](#the-brief-what-the-owner-wrote) ·
  [The first wave: find out and plan before building](#the-first-wave-find-out-and-plan-before-building) · [Outcomes: what the finished product must do](#outcomes-what-the-finished-product-must-do) ·
  [Several projects at once](#several-projects-at-once) · [Who works](#who-works) · [One turn](#one-turn) · [What tools take of an agent's memory](#what-tools-take-of-an-agents-memory) ·
  [Pictures in tool results](#pictures-in-tool-results) · [Recovery ladder](#recovery-ladder) · [Compaction](#compaction) · [A route's reach](#a-routes-reach) · [Scheduler](#scheduler) ·
  [Several projects on one account](#several-projects-on-one-account) · [Task graph](#task-graph) · [Repositories and git](#repositories-and-git) · [Merge gate](#merge-gate) · [Oversight](#oversight) ·
  [The Overview](#the-overview) · [All work](#all-work) · [A project's own numbers and findings](#a-projects-own-numbers-and-findings) · [The owner's desk](#the-owners-desk) ·
  [Watching an agent or a worker](#watching-an-agent-or-a-worker) · [The live socket](#the-live-socket) · [What is left out](#what-is-left-out)
- [The fake provider](#the-fake-provider)
- [Pages: someone has to look](#pages-someone-has-to-look)
- [Skills](#skills)
- [The gate's checks in sandboxes](#the-gates-checks-in-sandboxes)
- [Agent sandboxes](#agent-sandboxes): [The tools a repository declares](#the-tools-a-repository-declares) · [Room on the workers](#room-on-the-workers) ·
  [Sandboxes from the controller](#sandboxes-from-the-controller)
- [Web tools](#web-tools): [`web_fetch`](#web_fetch) · [`browse`](#browse) · [`look`](#look) · [`web_search`](#web_search)
- [Services with a hidden key](#services-with-a-hidden-key)
- [Reading the web under one limit](#reading-the-web-under-one-limit)
- [Workers: enrollment and certificates](#workers-enrollment-and-certificates)
- [Worker updates](#worker-updates)
- [Security model](#security-model)
- [Code from Codado](#code-from-codado)

## What runs where

```
                 owner's browser / CLI
                        │ HTTPS (panel port 7300): owner token → session cookie or bearer
                        ▼
 ┌──────────────────────────── controller ─────────────────────────────┐
 │ panel (axum) ── overview snapshot ── live WebSocket                  │
 │ hub: enrollment, control channels, execs (at-least-once, run once)   │
 │ store (SQLite, one writer thread)    provider limiters (per account) │
 └───────────────────────────────▲──────────────────────────────────────┘
                                 │ mutual TLS, WebSocket /v1/control (worker port 7301)
                                 │ workers dial out; they need no inbound port
        ┌────────────────────────┴───────────────┐
   worker w-01 … w-NN: journal, executor, tools (read, write, edit, shell, grep, glob, list,
                      web_fetch, browse, look); one Docker container per sandboxed agent,
                      where its `shell`, `web_fetch`, `browse` and `look` run
```

There is one binary, `andaime`. `--mode controller` and `--mode worker` choose the daemon. The
admin commands (`token`, `workers`, `workers rekey`, `revoke`, `exec`, `owner-token`) are clients
of the panel API.

The agents, the scheduler and the merge gate run inside the controller (see "Agents, tasks
and the merge gate" below), for any number of projects at once. Every model request goes through
the scheduler and a provider limiter, and every tool call goes through the hub to a worker.

## Crates

Dependencies only point down this list. No crate depends on one above it.

| Crate | Owns | Main types |
| --- | --- | --- |
| `andaime` (bin) | Argument parsing, logging, signals, the `.env` file, the admin commands. The only place `anyhow` is used. | `Cli` |
| `andaime-controller` | `andaime.toml`; the panel and its API; the worker hub; the runs, their agents and their sandboxes; the services with a hidden key; the Overview data. | `Config`, `Controller`, `Hub`, `SandboxPlan`, `Services`, `OverviewSource`, `ControllerError` |
| `andaime-agent` | One agent's turns: context layers, reply classification, the recovery ladder, compaction, the scheduler and the circuit breaker. Talks to models and tools only through traits. | `Session`, `Scheduler`, `Ladder`, `Breaker`, `ToolHost`, `Journal` |
| `andaime-worker` | Enrollment, the control-channel session, the exec journal, running tools, the agents' Docker sandboxes, the relay for services with a hidden key. | `WorkerConfig`, `Executor`, `Sandboxes`, `Relay`, `WorkerError` |
| `andaime-store` | SQLite: schema, migrations, the writer thread, every query. | `Store`, row types, `StoreError` |
| `andaime-provider` | The OpenAI-compatible streaming client and the limiter per provider account. | `Provider`, `OpenAiClient`, `Limiter`, `LimitedProvider`, `ProviderError` |
| `andaime-fake` | A scriptable fake of an OpenAI-compatible provider, for tests, chaos runs and end-to-end runs. Depends on no other Andaime crate. | `FakeServer`, `FakeHandle`, `Script`, `Rule`, `Fault`, `Stats` |
| `andaime-tools` | The tools workers run (files, `shell`, `web_fetch`, `browse`, `look`) and their guards. | `Tool`, `ToolCtx`, `Registry`, `PathGuard`, `ShellHost`, `WebSettings` |
| `andaime-web` | Reading the web: HTML to text, the pace per host, telling a block from a page, a hand-written DevTools-protocol client and the browser driver, what `look` measures on a page, the search backends. Depends on no other Andaime crate. | `Page`, `Pacer`, `Block`, `Cdp`, `Plan`, `Search` |
| `andaime-release` | Signed releases of the binary: the key, the manifest, what a worker stages, and the root side that installs one and undoes it. Depends on no other Andaime crate. | `Manifest`, `SecretKey`, `PublicKey`, `Staging`, `Updater` |
| `andaime-pki` | The controller CA, server and worker certificates, the rustls configs. | `Ca`, `ServerIdentity`, `WorkerIdentity`, `PkiError` |
| `andaime-proto` | The control-channel messages and the enrollment token. No I/O. | `WorkerMsg`, `ControllerMsg`, `EnrollToken`, `Capabilities`, `Sandbox`, `ServiceAccess` |
| `andaime-core` | The shared vocabulary: chat requests and stream events, tool specs and outputs. No I/O. | `ChatRequest`, `ChatMessage`, `StreamEvent`, `ToolSpec`, `ToolOutput`, `Picture`, `Usage`, `UsageRole`, `Mask` |

`panel/` is the web panel: strict TypeScript bundled into ES modules (the panel and the login
page), plus hand-written CSS and self-hosted fonts. The controller's `build.rs` embeds the
built files, so a controller is a single file. The texts are packed (gzip) as they are built in,
and the pages name code, styles and fonts with their version (`/assets/app.js?v=…`): a browser
keeps those for good, and asks only for the page itself each time, with its ETag. Without a panel build, the binary still builds and serves a page that says
to run `npm run build`.

### Why this split

- **Protocol and vocabulary carry no I/O.** `andaime-core` and `andaime-proto` are plain types,
  so the controller, the worker and the tests share them without pulling in runtimes.
- **The store is the only code that knows SQL.** Callers see typed methods. A schema change is
  one migration plus the methods that use it.
- **One writer thread** serializes every write. Writes are grouped into one transaction, each
  in its own savepoint, and a caller hears back only after the commit. Reads use a pool of
  read-only connections and never wait for writes (WAL).
- **Workers dial out.** A worker behind NAT, or on a laptop, needs no open port. Mutual TLS
  names the worker: the common name of its certificate is its id. The certificate fingerprint
  is the lookup key.
- **Limits are per provider account, not per agent.** Many providers limit the account as a whole. The
  one Andaime was first built for allowed about 2 request starts a second, shared by every key, model
  and address. So one limiter per account paces request starts with a token bucket, and concurrency is
  a cap beside it. Agents beyond what an account can serve only wait: the scheduler queues them and
  gives starts out by priority (the control lane first). Retries go through the limiter too.
- **Back off exactly, not exponentially.** The limit is per second, so long backoff only wastes
  time. A 429 pauses every start of the account for exactly its `Retry-After` plus at most
  250 ms of jitter, then cuts the rate by ×0.8 (at most once a second). Three seconds after the
  last 429 the rate climbs one step every 1.5 s, back to the maximum within seconds. Two cuts
  within three minutes show the provider's pace: then it climbs like that to 0.9 of the pace only, and
  on from there slowly. With `climb_rps` it also goes on past `max_rps`, slowly, while requests wait
  and no 429 comes. Only a
  429 without `Retry-After` backs off by doubling (1 s up to 8 s). A per-model limit
  (`provider_usage_limit_exceeded`) is its own error kind: it waits as long as the provider says
  (20 s when it names no time), or the caller switches model, and it does not slow the account down. Empty replies, Cloudflare 502s and
  cut connections are retried; nothing is retried once the answer has started. Each key or account has one health
  state (`run/unpaid.rs`): a 402 marks only that key unpaid and left alone while sibling keys serve, with probes
  backing off 1 m, 5 m, 15 m, 30 m and 60 m; the owner hears once per episode (naming the provider, key, scrubbed
  server message and next check), a failed probe stays silent, and a successful answer announces recovery once. A
  401/403 refuses that key until a balance check or restart, a long quota 429 or model-scoped limit cools only
  that key, and a due probe is preferred once ahead of healthy siblings so it is not starved. Run starts never
  reset key health; when no key can serve, the error names the provider and the earliest retry. Role capacity
  follows the healthy keys' streams and counts limiter queues as waiting, so autoscaling sees a pool shrink.

## Conventions (enforced, not aspirational)

| Rule | How it is enforced |
| --- | --- |
| Typed errors: `thiserror` in libraries, `anyhow` only in `crates/andaime`. | Review; no library crate depends on `anyhow`. |
| No `unwrap`, `expect`, `panic!`, `todo!`, `unimplemented!`, `unreachable!` outside tests. | `[workspace.lints.clippy]` deny, with `clippy.toml` allowing them in tests. |
| No `unsafe`. | `unsafe_code = "forbid"` in `[workspace.lints.rust]`. |
| fmt and clippy, with `-D warnings` and a pedantic subset. | `rustfmt.toml`, `[workspace.lints]`, and `scripts/check.sh` before each commit. |
| Licenses, advisories and sources. | `deny.toml`, `cargo deny check`. |
| Tests for every behavior, with no sleeps and no flakes. | `cargo nextest run`. Time-based logic uses `tokio::time` and tests pause the clock. Waits in integration tests wait on events, never on a fixed sleep. |
| Bounded queues and channels. | Every `mpsc` has a named capacity. Maps that grow per item have a cap and an eviction rule. |
| Tool failures are data. | A tool returns `ToolOutput { is_error: true, .. }` for the model to read. Rust errors are for Andaime's own failures. |

### Time

`tokio::time::Instant` is used for every interval, deadline and rate. Wall-clock time
(milliseconds since the epoch, `andaime_store::now_ms`) is only stored and shown. This lets
the limiter, heartbeats and reaping be tested with a paused clock.

### Shutdown

The binary owns one `CancellationToken`, cancelled on SIGINT or SIGTERM.

- **Controller:** the runs stop first, while their workers are still connected: a run without
  workers does not wind down, it loses work. Then the worker sessions end, then the listeners
  (open connections get a short grace period, live panel sockets a close frame) and the
  background tasks; then the store's writer finishes its queue and closes. `Controller::join`
  returns once all of this is done, `LONGEST_STOP` (46 s) at most apart from the store's close;
  the unit's `TimeoutStopSec` leaves room for that, and a test ties the two together. After a
  start the merge gate waits up to 60 s for the workers of the checks that were running.
- **A config that does not load stops the controller from starting**, and a restart stops the old
  one before systemd reads the new config. So run `andaime check-config` before every restart.
- **Worker:** it closes the control channel, cancels running calls (a shell's whole process
  group is killed) and gives them a grace period to record their results in the journal.
  Execs still unfinished stay open in the controller's store and are sent again after the
  next connect; the journal answers them.

### Idempotency and crash safety

- An exec is stored before it is sent. It is sent again after every reconnect until a result
  arrives. Its result is stored once (`finish_exec` reports whether this call stored it).
- A worker journals each exec id before running it (`execs.jsonl`: a `started` record, then a
  `done` record). The `started` record is on the disk before the call runs, unless its tool
  changes nothing; calls that wait for the disk at the same time share one fsync. The `done`
  record is not waited for: when a power cut takes it, the call counts as interrupted. An id it
  has started is never started again; a finished one is answered from the journal. An exec that was running when the worker died
  is answered with an error saying so: a half-run command may have changed files, so running
  it twice is the worse failure. A torn last line is skipped. The journal is compacted when it
  grows past 32 MiB (or twice its compacted size), keeping the newest results and 200,000 finished
  ids, so it stays bounded at about 60 MiB. While the disk is short it is compacted to a much
  smaller set (newest 2 MiB of results and 20,000 ids, `compact_pressure`), enough to answer calls
  re-sent after a reconnect without ever running one again.
- Results wait in the worker's outbound queue across reconnects, so a call that finishes while
  the channel is down is reported when it is back.
- Redeeming an enrollment token is one SQL statement, so two workers cannot share a
  single-use token.
- SQLite runs in WAL mode with `synchronous = FULL`, so a committed write survives power loss.
  Group commit pays for the fsync once per batch.
- A call's `shell` command or output of 4 KB or more is kept packed, as a BLOB. What SQL reads
  a field of stays plain text: the output of `look` and the input of every other tool
  (`execs/packed.rs`).

### Observability

Every connection, worker session and exec runs inside a `tracing` span: `conn{addr}`,
`worker{id}`, `exec{id, tool}`. Agents and tasks will get `agent{id}` and `task{id}`.
Events the owner should see are also written to the store's `events` table, with the run they are
about, if it is one's. Those above
`info` (a worker enrolled, went offline or was refused, an exec failed) feed the panel's "Needs
attention" through the owner's desk (see Oversight), which keeps only what is the owner's to
decide; `info` events (the controller started, a worker came online, a token was made) are
routine and appear only in the activity feed.

### Configuration

`andaime.toml` is parsed with `deny_unknown_fields`, then validated as a whole: addresses,
intervals, cluster ids and masters, and provider limits. The controller does not start on an
invalid config. Each error names the key, for example `providers.bulk.limits.max_rps: must be
greater than 0`. Secrets never live in the file. The config names environment variables
(`api_key_env`, `base_url_env`), which the binary loads from an env file.
`andaime.example.toml` is the reference: it shows every section with its defaults.

## Agents, tasks and the merge gate

A **run** works on one project until its done-test passes on main. Everything a run knows is
in the store: agents, their conversations, the task graph, the gate queue, shared notes. The
controller can stop at any moment and carry on from the rows.

### A run's life: running, then done

Code decides when a run is done, never a model (`run/done.rs`, `run/gate/settle.rs`):

- A task is **open** unless it is merged (research ends merged) or replaced. Held, paused,
  sent-back and gate tasks are open.
- The run is **done** when the project's done-test passed on the commit main is at now and no
  task is open. The gate records the done-test's verdict with the commit it ran on; when its
  merge moves main to that commit and nothing is open, the run is done there.
- All tasks closed but the done-test fails on main: the overseer is told at once, with the
  counts or the first failing line, as for the gate's send-back limit (once per main commit
  while nothing opens).
- No done-test configured: when nothing is open the overseer is told, and it gets
  `finish_run(summary)`. The controller refuses it while a task is open.
- Nothing open, not done, and main's verdict unknown (a run that merged everything before
  this rule existed, or a restart): the gate runs the done-test once on main, on a worker,
  with stable exec ids `settle.<run>.<main commit, 12 hex>.<round>.<step>` (`checkout`, then
  `project-test-<fingerprint>`), so a restart asks the worker's journal and never runs it twice.
  When the worker reports a boot id the done-test step also carries `.e<env tag>` (first 12
  hex of the environment digest: worker, boot id, OS/arch, shell env, and toolchain once
  probed), so a restarted worker process cannot answer an old pass. With the check cache on
  (`[project.gate] cache = "run"`), settling re-runs the checkout and toolchain probe and reuses
  the recorded `MainTest` only when its commit and full environment digest match; a reboot or a
  toolchain change re-runs the done-test and records a new verdict.

These checks run in the gate's loop when its queue is empty, serialized with merges, so main
cannot move while the run is decided. The store sets `runs.done_at`, `done_commit` and
`done_summary` (`17 tests passed`, or the overseer's summary) in one transaction that checks
again that nothing is open, records one Info event "Run done", and fires the run's own stop.

A done run stays the current run: a restart neither opens a new run nor plans again. From the
moment it is done nothing spends money or starts work: the dispatcher hands out nothing, the
plan master plans nothing (a re-plan request is answered "the run is done"), the overseer's
reviews, the watchdogs and the balance loops stop, a restart places and resumes no agent, the
store refuses new tasks, and the panel answers 409 "the run is done" to new tasks and agents,
resume, restart, split, reassign, a message to an agent and resuming a cluster. Pause and stop
still work. `andaime status`, `/api/status` (`run.done_at`, `done_commit`, `done_summary`) and the
Overview's `project` (`done_at`, `done_commit`, `done_summary`) show the end; the Overview's
elapsed time and chart horizon stop at `done_at`, and its panel stops ticking and disables pause
and stop. Starting the next run is the owner's ("New run" on the Project settings page).

### The brief: what the owner wrote

A new project is made from a **brief** (`brief.rs`): plain words, at most 200 KB. The controller keeps it (`meta`,
`brief.<project>`) with a version, and lays it on main as `BRIEF.md` when the project starts, so an empty repository
begins with it as its first commit and a checkout can still be imported before. Without a brief the project's goal is
its brief. An imported repository keeps its own `BRIEF.md` if it has one and nothing else was written; its brief may
also lie outside the repository (`brief_outside`). A project from before has none, and nothing changes for it.

**It is the owner's file.** The merge gate looks at every merge it made: one that changes `BRIEF.md` goes back to the
agent before a check runs, and `finish` says so earlier. No setting switches that off. `POST /api/brief` (`text`,
`outside`) replaces the text; `GET /api/brief` shows it and what is made of it now.

**A project made from the panel or by `POST /api/projects`** gets settings of its own (`config::new_project`): three
clusters, `build`, `research` and `plan`, and as many agents together as asked for (`agents`, 2 to 256), else 30, or
fewer where the online workers (two agents for each call they run at once) or the agent ceiling carry fewer.
From 20 agents on it is a big team: ten research, ten plan, at least ten build, it grows to 128 agents while there is
work (`pool_autoscale`), and begins with a wave of documents (`wave_tasks = 60`, below). Under 20 it is a small one:
exactly so many agents, a sixth of them for research and a sixth for plans (at least one each; with two or three
agents one researches and nobody only plans), no growth and no wave. A project
also gets `lease_model = "optimistic"`, four gate checks at once and at most two on a worker, landings of up to eight,
the checks before `finish`, and one check, `ci`, that runs the repository's `ci.sh` once there is one. The defaults of
a configuration file are what they were.

**The owner changes the team while it runs** (`project/team.rs`): `PATCH /api/projects/{project}` takes `team` (the
agents of each cluster at all times, by its id; `build`, `research` and `plan` are added where they are missing),
`max_agents` (how far it grows, at most 256), `wave_tasks` and `network`: the network profile (see "Network
profiles") of all its agents and, as `[project.gate] network_profile`, of its checks; who joins later is held to it
too. In its place `sites` names the only sites they may open (`[project] sites`): the project's own allowlist, the
profile `own-sites`, without web search, which needs nothing in the controller's file and starts no other project
again. A new project can be made with either from the start (`POST /api/projects`), so none of its agents ever had
another. The installs of declared tools go around it. `model` has all its agents work with that model alone, one of
those `[roles.worker]` names (its `choices` too, which nobody gets who does not name them), or with several of them (`"one, two"`, the preferred one first), and with no other also
when those are away: two projects with the same goal and different models make the same thing twice, apart. `""` gives
it all of them again, like every project. `ai_only` goes further: it ties the whole project to the AI servers it names
(of `[providers]`, or by a model), in every role, those that steer, plan and review among them. A role that has none
of them works with the agents' (`run/tie.rs`). When they are full or away the project waits. The last door before a
request leaves checks it once more, so a mistake in the roles cannot send a text elsewhere. `[]` lifts it.
`fills_in` makes a project whose agents only read what is not to be trusted, and write nothing but answers in the
folders it names (`run/reads.rs`): it sets everything to `offline`, is refused without sandboxes, leaves agents the tools
that read and write files, and starts none of the loops that try goals. The links to the workers (`HubLink`, `HubExec`)
are the last door: besides reads, writes and the machine's own `repo` calls, only the owner's checks pass, word for word.
`reviewer = false` lets those checks decide alone; it is refused for any other project, and for one without a check.
`critic = false` leaves it at the goals: neither the critic nor any type of agent (`run/prove/critic.rs`) looks at what works.
`as_written = true` keeps the tasks the owner hands in (`created_by: "owner"`) as they were written: `amend_task`, `add_tasks` with
`replaces` and the overseer's `split_task` refuse a change of what they ask (`run/plan/as_written.rs`).
`weight`
(0.1 to 10) is its part of the models where several projects want
them. `owned` names the files and folders that only the owner changes, such as the check itself (`[project.gate]
owned`, also when a project is made): every agent reads the list with the project's standards, `finish` refuses a
branch that touches one of them, and so does the gate before any check (`brief::keeps_out`), so they stay on main as
the owner laid them. `owned_from`, a commit on main, puts them back as they were in it, in a commit of the owner's own
(`Repos::put_back`), for a project whose agents changed them before. What is not named stays. The answer has the `team` as
it is now and `takes_effect`: `now` when the project runs (its run stops and starts again with the new settings, as in
an update, and nothing begun is lost), else `at_the_next_start`.

### The first wave: find out and plan before building

A new project with a brief begins with many agents at once (`run/prove/wave.rs`), where `[project] wave_tasks` is not
0. Each writes one document and nothing else.

- **Twenty documents, two kinds.** Ten find things out (`docs/research/`: who else does it, who uses it, what is said
  about it, what it is built with, the law …), ten plan (`docs/plan/`: the parts, the data, the way of a user, safety,
  tests, the order of the work …). The subjects are fixed (`wave/lenses.rs`) and fit any product; each writer gets the
  brief, its own questions and the list of what the others write. Where a subject does not matter, its writer says so
  and takes the most important thing that nobody covers. They are tasks of kind `research` (`TaskRow::plans`) and go
  to the agents that build nothing.
- **Open questions become documents.** The last part of a document names what it could not answer. The first three that
  are new (`paper::same`) get an agent and a document of their own, three deep at most and up to `wave_tasks`
  documents in all. The others are handed to whoever makes the plan.
- **One plan.** When all are there, or after 40 minutes at work, one agent makes `docs/PLAN.md` of them. Code checks its
  form at `finish`, the auditor compares it with the brief and the documents, and what only the owner can decide
  becomes cards on their desk, each with the choice that holds until then.
- **In two steps when it is much** (`wave/parts.rs`). An agent keeps about 74,000 characters in mind, and one wave left
  412,000. So when the documents there have more than 100,000 together, they are joined in areas first: what it is and
  for whom, how it is built, safety and law, tests and running. A further document goes to the area of the question it
  came from, and an area of more than 70,000 characters is shared by several agents. Each area begins as soon as its
  own documents are there, all at once, and writes `docs/parts/<area>.md`: what is decided with forms and numbers, what
  was contradictory and which document was corrected, what it needs from others, its first piece, open questions. Then
  one agent makes `docs/PLAN.md` a map of the parts: a table of each part, its folder and its file in `docs/parts/`, the
  forms that pass between them, rules for all, the order, what is not covered, risks.
- **Nothing is refused for its length.** A document, a part or the plan may be as long as it has to be. Only a single
  file should be readable in one go (12,000 characters): what needs more goes into files beside it
  (`docs/parts/<area>/<what>.md`), each named in a line, and code checks that it is named. Whoever writes a longer file
  hears that once at `finish`; the next `finish` takes it as it is.
- **Two parts of the plan are read by code** (`wave/paper.rs`). `## How it starts` is one block of JSON in the form of
  the recipe: the build, the programs, their settings and folders. It becomes the recipe before any test is written,
  unless there is one already. `## Parts` names each part with the folders that are its own and with what it gives the
  first slice (`First slice: …`, or `none`; a map has a column for it); no folder belongs to two. A plan without that form, such as one made by
  hand, is brought up to it once, if nothing is built yet.
- **The first slice is built by its parts** (`wave/slice.rs`): one task and one builder for each, side by side, each in
  its own folders. The first also makes the frame, so that what the recipe starts is there. A piece that did not get to
  main goes to the next builder with the reason and the branch, three times at most. The goals begin when the frame and
  half of the pieces are through. A project on whose goals work has landed is not cut any more. Where goals were begun
  before the plan and nothing of them landed, it is cut: no further goal begins, whoever is at one makes the frame while
  the other pieces begin beside them, and where nobody is, what the last one left goes to the builder of the frame.
- **Nothing is built before that**, and no test is written, for at most 60 minutes at work: then it begins beside the
  wave. The list of outcomes is made meanwhile. Time without a model does not count. Seats that are empty for this
  reason are no fault, and the Overview says how far it is (`planning`: "planning: 14 of 20 documents").
- **After it** every task is told in one line where the plan is, or before that, where the documents are. Where the plan
  is a map, the line also names the one part whose folder has most of the task's files, and says that these two are
  enough to read; where code cannot tell, only the map. The points under a heading "Open questions" of the plan and its
  parts become documents too (at most 20 at a time, three times; four of them are written at once, after what builds),
  and one task
  brings the plan up to all of them together, as it does to what the owner changes in the brief or answers on a card. A brief
  that is mostly another one begins the wave anew, and what is built goes on.
- **It is kept with the project** (`meta`, `wave.<project>`), so a restart goes on where it was. A task that fails is
  made again; a document that fails for good is left out and named in the plan.
- **A wave made by hand is respected** (`wave/by_hand.rs`). Where tasks that the machine did not make write
  `docs/PLAN.md`, or a new project has three or more that write into `docs/research/`, `docs/plan/` or `docs/parts/`, or
  main has the plan and such a folder already, no second wave begins, also not when the brief is replaced later. Its tasks are left as
  they are and nothing waits for them. From its plan on all of the point "After it" holds, with whatever form
  the plan has.
- **By wish.** `POST /api/projects/{project}/wave` begins one for a project from before that is not being built yet; it
  answers 409 with the reason when one is on, when a plan is there or when work on outcomes has landed. `{"anyway": true}` passes
  the last two. `GET` on the same path shows every document and its state.

### Outcomes: what the finished product must do

A project may have a list of **outcomes** (`andaime-store/src/outcomes.rs`, `run/prove.rs`): what a customer
can do with the finished product, in one sentence and up to 12 steps. With them, the product steers the
run and not who is idle. A project without outcomes runs as described above. The panel calls
them goals.

- **The machine writes the list** when a project has a brief and no outcomes (`prove/look.rs`, the *first look*). An
  agent with a task like the test writers' (kind `research`, `TaskRow::writes_list`; nothing of it reaches the gate)
  writes files in `outcome-list/`: an outcome each, the questions the brief leaves open, each with the default that
  holds until it is answered, and the parts of the brief that no outcome covers, with the reason. The brief is
  numbered by passages (`look/passages.rs`), and code checks the list at `finish` (`look/list.rs`), all faults at
  once: what is quoted stands in the brief word for word, every passage is covered or set aside, 2 to 10 steps, no
  circle in `needs`, a first outcome that needs nothing, has at most five steps and says that the product is still
  there after a restart, nothing that only an insider could check. Then the auditor compares it with the brief, at
  most three times; after that the best list is kept with what is still open. Three agents without a list: the owner
  is asked.
- **Work begins at once.** The outcomes are active as soon as they are kept, except those a person has to look at.
  With "show me the list first" only the first one is, until the owner says yes (`POST /api/brief/agree`). The
  Overview's `brief` says what goes on, and each open question is a card under "Needs you" with the default marked. An
  answer other than the default, or a new text of the brief, starts another look, which may change only what rests on
  the answer or on changed passages; what the owner changed by hand stays. An outcome goes only with the words it is
  quoted from: while they stand in the brief, its writer needs a reason (`gone` in `rest.json`), which the auditor reads.
- **A proof** is a command that uses the running product from outside and prints a line per step. **The
  recipe** says how the product is built and started, and which stand-ins play outside services. A Debian package that
  only the tests need stands in its `packages`: it is installed for each trial beside what the product declares, so no
  builder has to add a test's tool to the product. A program has a minute until it answers, or `start_secs`. Both
  have versions and lie outside the repository. The owner may write them; else the machine does.
  When the owner changes what an outcome says, its proof goes, and what that found no longer counts. The writer of
  the next one finds the old one in its folder.
- **The machine opens the finished pages itself** (`prove/walk.rs`): at most every half hour, when main has moved, the
  pages that agents opened lately are opened again in a checkout of main, at two widths, the way that showed them most
  often (`run/shown.rs`). A way whose commands use a folder below `/tmp` that none of them makes comes last, and one in
  which nothing was shown on main is left out for six hours, so the next walk takes another. A page with an address per language is opened in the next language each time.
  What `look` measures there becomes one task for a builder: at most twelve faults, no kind crowding out the others, and
  a fault goes into at most two tasks. A link counts as dead only when no other part of the product that agents open
  has its page either: a site alone does not have the app's sign-in. So two changes that are right alone and wrong
  together are noticed, and so is what an older check let through.
  No model is asked. A project whose agents never open a page has no walk, and `[project.pages] look = false` stops it.
- **A critic judges what is finished** (`prove/critic.rs`), while builders have nothing to do. No test of an outcome asks
  whether a page looks careless, or what happens to the same request sent twice. So the auditor takes one part and one
  question at a time:
  - a page (`critic/page.rs`), opened as main has it and laid beside another: what would a demanding designer send back?
    What pages share, such as the header, is judged with the first page of each part alone. No verdict counts without a
    picture (`Question::must_see`). `[project.pages] look = false` stops this.
  - an outcome that works (`critic/part.rs`), read with one question in mind: does somebody get at what is not theirs, what
    happens when it goes wrong, does a newcomer get through, would a test notice a break, is it quick with a hundred times the
    data? And last the project as a whole: what slows down whoever works on it next?
  - the whole product, for one thing each: these are types of agents (`critic/lens.rs`, one row each). The fact checker lays
    what the product says about itself beside what it does, and the copy editor reads every text people get to see, in every
    language. `[critic] specialists` names those that are switched on; without it all are. One of them at a time may always
    begin, though no builder is free: a project that never runs out of work would never hear from its red team.

  Each part with faults becomes a task of its own (`created_by: "critic"`, priority `improve`), so they are mended side by
  side. What was only read is a claim: the builder first writes a test that fails because of it, and where nothing can be
  shown the task ends without a change (`TaskRow::suggested`). A page is judged at most three times, an outcome twice, for
  anything else its row says how often, and what was found good is left alone, until a third of the files it was judged by
  are others (`critic/memory.rs`; for a page, twenty page files): then it is judged again by somebody who hears what
  changed, what was named before and what came of it. So the critic does not run dry while others keep changing the
  product, and it judges nothing twice. A page that does not come up is tried with another thing of its kind, three
  times, and then waits for such a change too. At most eight parts are judged at once, four pages among them, and never
  more than there are free builders, and none while more waits in the gate than it takes in two rounds (`gate::a_round`:
  a group for each worker). What is only read is read in one checkout per worker and main; whoever opens a page builds
  the product, and gets a checkout of its own. A run is done only when the critic is through its first pass
  (`prove::is_through`).
- **Five types of agents use the finished product** (`prove/trial.rs`; the rows are in `critic/lens.rs`): the red team wants
  what is not its own, the breaker gives it one bad day after the other, the inspector asks whether what it does really
  happens, the newcomer has never seen it, and the speed tester fills it with a hundred times the data. They begin once a
  first outcome works, two at once and only while builders have nothing to do, and stand on the Agents page: one that is
  paused there does nothing in that project.
  - **Closed off.** The machine checks main out and builds it, as for any test. From then on everything runs there without a
    network ([sealed](#the-gates-checks-in-sandboxes)). Its sandbox is a new one then, with an empty home, so what the
    build left there is carried over. The first try starts the product with nothing to do: where it does not come up, no
    model is asked, and after three times the owner is told. One task then has it start without a network, with the
    product's own words in it (`critic/starts.rs`). Who uses the product waits for that task, and then tries again, once.
  - **The agent** (`Role::Specialist`, 60 answers and 40 minutes at most) has `try`, which starts the product new, with empty
    data, and runs a Python script beside it; `show`, which hands a finding over; `done`; and the tools that read. It gets
    the brief, the outcomes that work, the recipe and three tests to learn from, and what those before it tried. The
    newcomer reads no file and gets none: it has the pages, by `look` in the way that agents showed them last, and what the
    product says of itself.
  - **A finding is a script of two steps:** the usual way works, and then what must not happen happens. The machine tries it
    twice in a second checkout, which the agent never touched. What does not happen there both times is not passed on.
    Whoever mends it is not closed off, so a script that names an address other than this machine's or one for examples
    is not taken (`trial/hosts.rs`), and the task says to run it against a copy on 127.0.0.1 alone.
  - **What comes of it:** one task with the scripts in it: before anything new for the red team (`path`), `improve` for
    the newcomer and the speed tester, else `normal`. A script shows what happens, not that it is wrong: where the brief
    wants it so, the builder says so and changes nothing.
  - **Whoever mends it** has `prove`, eight times: the machine runs the same scripts on their branch, built and closed off in
    the same way (`prove/mend.rs`). `finish` does so once more, unless they were gone on this very commit, and refuses once
    while one of them still shows its fault. What cannot be tried, or no longer tells, holds nobody up. Who has mended
    some of it and gives the rest back is asked once to hand in what works, with why the rest cannot be done: three
    builders in a row had closed the same hole, and none of it reached main. Where something still happens, `prove` says
    how the machine builds and starts the product, for a project may hold two copies of the same program.
  - **Whether it is gone** the machine sees for itself (`trial/again.rs`): once the task is closed and main moved, the same
    scripts run in a new closed copy, and no model is asked. What still happens goes back to the builders with the words of
    the last one, twice at most, or once if that one knew of it. Then it is looked at anew, and the owner is told.
    They also hear of it when the builder says that it is meant so. What a script no longer tells is left to the next
    hunt.
  - **How often:** the red team and the breaker are done after two hunts in a row without a finding or four with one, the
    others after one without, or two (inspector), three (newcomer) and one (speed tester) with. How much each claimed, how much of it was
    seen and how much of that is gone is kept (`Judged::claims`, `shown`, `gone`), and `GET /api/specialists` tells it for
    each type with its state, what it tried and what is still open (`critic/account.rs`).
- **The owner is asked what only they can judge** (`prove/yours.rs`): an outcome of the kind `approval`, such as "home
  and pricing look finished". Once what it needs works, and the critic is through with its pages or had a day for them,
  a card shows its words and the newest pictures of its pages on main, wide and on a phone. Its pages are those its words
  and steps name, else the newest of the product; a project without pages shows the words alone. "Looks good" makes the
  outcome work, with the commit it was said for, until its words change. "Change this" takes a sentence, which becomes a
  task for each page it names, or one for all; when they are closed and there are new pictures, the card comes again and
  says what was not done. Nothing waits for the answer.
  A document the outcome speaks of and main does not have, such as the README, is written first: there would be
  nothing to look at. If nobody gets that done, the card says that it is missing.
- **The machine writes the proofs that are missing** (`prove/write.rs`), in the order of the outcomes, those that are
  wrong first: as many at once as there are agents without work, researchers before builders. Builders whom an outcome
  with a proof needs are left to it, and while nobody is free up to four wait in the researchers' line. Whoever wrote or
  mended a proof does not build for that outcome, and the other way round (`TaskData::not_by`). The writer is
  an agent with a task like any other (kind `research`, with an outcome; `TaskRow::writes_test`), but nothing of it
  reaches the gate or main: the machine reads the draft from `outcome-test/<id>/` on the task's branch
  (`prove/draft.rs`). It finds there the proofs and the recipe that hold, a long goal whole, and `robot.py`, which
  reads pages, fills in forms and makes values that are new in every run (one file there; its parts lie in
  `prove/robot/`, and `prove/robot.rs` joins them). What is hard to play in the pretend product it makes for the exam
  lies there ready to use where its outcome speaks of it (`prove/ready.rs`: an SFTP server, and a certificate authority
  that speaks the real protocol, so that `certbot` or a product's own client gets a certificate from it; the outsider has
  them too). A draft that passed its exam and was still not kept (the auditor sent it back too often, or its writer gave
  up) is kept with its task (`test.<task>` in `meta`): the next writer finds it in its folder with the reason, also where
  it was to take the place of an older test, and the auditor what was asked for before. A writer who wants to give such a
  draft back is told once what that means: that the product lacks something yet is no fault of a test, and where the
  auditor is mistaken, what the writer says in `done` reaches the next one. Three writers without a proof: the outcome is *stuck* for a while. The builder is
  always shown the recipe, the auditor as long as nothing is built, or it does not start.
- **With a plan all proofs are written at the same time** (`prove/beside.rs`), also those of outcomes that need each
  other. Without one there is nothing to agree on, so only the test of the first outcome is written at first (its
  writer decides how the product is built and started), and each waits for the tests of what its outcome needs.
  What keeps them together with a plan: the plan says how the product starts, and while nothing works a draft that
  changes that is refused; the writer has the steps of the outcomes it needs; the first test that is kept for a part
  sets its names, and those still writing hear of it at their next `try_test` or `finish`, once and by name, and find
  it in `given/`. A stand-in that its writer changes right there, where it lies to be read, becomes the writer's own
  (`draft::takes_over`). What another test adds to the recipe in the meantime sends nobody back: a finished draft is tried
  once more with it, only on the good pretend product, and read by nobody again. The auditor compares the names.
- **What is taken off the list ends its work** (`Prover::take_off`): open tasks that write its proof or build for it are
  closed at the next look, and the session of whoever has one ends within half a minute. It is nobody's failure. What
  is in the merge gate goes through.
- **A proof counts only once it was seen failing** (`prove/exam.rs`, the tool `try_test`, and `finish`). The writer
  also makes a small pretend product. The proof must pass on it, and at each of its faults the step that is about it
  must say so. An earlier step may notice the fault too: the robot then goes on up to the one that has to (`GO_ON_TO`), or
  writers would make the earlier step weaker to pass. Faults that a step notices in the same words are named in the report
  (`prove/exam/twins.rs`): they show one look of the test, and what else the step promises nobody has seen it notice. It must fail without each stand-in in `through`; those that work, whole or in part, must come as far as before with the
  changed recipe (unless main does not build with the old one either); and on main it must give an answer. An exam runs on
  a worker that reaches the machines which any of these tests makes, and one that could not be tried says nothing. What
  went on with a recipe is not asked again in the same writer's next exam with that recipe: seen live, one writer paid
  25 times for three other outcomes, and each time one of them got no server where the exam ran. What is left is shared
  among up to four more checkouts, each on another worker, one for every four minutes of work (`prove/exam/others.rs`):
  each takes the next outcome, the longest first, and what one of them loses is tried in the exam's own. These places have
  seats of their own (`prove/kept/room.rs`), so no batch waits for them, and none tries anything on a worker that takes
  no new work (`gate/helps.rs`). What came of each is kept at once: an exam that begins again, because its writer had to
  leave its worker, asks for the rest only. After a restart of the
  controller an exam goes on with the main, the recipe and the `robot.py` it began with, on the same worker, for some take
  more than an hour; what others changed in the recipe since is fitted to it afterwards. Then the auditor reads it, with
  all its files laid beside the project in its checkout, and with the recipe and the stand-ins as they are with that test,
  each once (`draft::around`), and approves it or sends it back, at most five times. A product
  that is only run, such as a command-line tool, is tried the same way: `pretend.env` points to the pretend program.
- **Somebody who never saw a test tries it too** (`prove/outsider.rs`, `[project] second_opinion`). The writer makes
  the pretend product as well, and both hold what that one writer took the words to mean: a test that asks for more than
  the words passes its exam all the same. So before the auditor reads a test, an outsider gets the outcome's words and
  names and the stand-ins, but neither the test nor the writer's product, and builds one product that is right and made
  otherwise than most would, and up to three that are wrong. The machine runs the test on them. A right one that fails and
  a wrong one that passes are disputed: the outsider is told what a builder would be told, and mends its product or
  stands by it with a reason. The auditor, who reads the test anyway, then answers one more question first: do the words
  allow this product? If they do, the test goes back to its writer with what was seen. One exam is one session of two to five
  answers (14 at most, 20 minutes, three products) and one to four runs of the test for each product handed in. The
  products are kept with the outcome (`made.<run>.<outcome>`): the next version of the test costs the runs alone, and new
  ones are made when the words, the names or the stand-ins they talk to change. It holds nothing up: where no model
  answers, no worker can try it, or the outsider stands by nothing, the test is read as it would be without. A test that
  makes machines is not tried so.
- **What works must come from where it says.** When an outcome is green for the first time, and when a builder's branch
  is, it is tried once more without each of the product's programs in `through`. If all steps pass all the same,
  something in between only pretends, and the last step counts as wrong. The machine also asks that program's `ready`
  then: an answer means that the product starts a copy of its own in its place, which is the product's fault where the
  program plays a service outside. Seen live: a start script ended the test's mod shop and started one that came with the
  product, and seven agents took the test for wrong. What the product starts itself, such as a game
  server, cannot be played by a program that runs already: no honest product asks it. Such a stand-in is a small program
  under the real one's name in `stand-ins/bin/`, which comes first in `PATH` while a test runs. Seen in one day: 101 of
  164 failures of this kind were six outcomes of one project whose game server was already running, and builders made
  the product ask whether it was. A test that installs the product on a machine it makes goes through nothing in the
  checkout (`Proof::installs`): its `through` may be empty, and the product's own programs do not count in it.
- **The prover** (`prove/round.rs`) checks out main on the least busy worker, builds the product once,
  and for each proof starts it with an empty data folder, runs the proof and stops everything again,
  inside one command. It looks when work on an outcome landed, when the owner asks, when a proof is new,
  and else at most every 10 minutes that main moved. What did worse than the last time, or failed by itself,
  is tried twice, and one that worked on this very commit with the same proof and recipe is tried on another worker
  before anything worse is believed. So is all of a product that started the last time and does not now, for a slow
  worker looks just like a product that nobody can build. And so is one that worked the last time and fails after others
  were tried in the same checkout: a product that keeps something beside `$RUN`, in the folder of its build or in `/tmp`,
  hands it on from one outcome to the next. If it works elsewhere, the repair of what works only sometimes
  (`prove/shaky.rs`) is made at once, and names the files that stayed (`prove/left.rs`). It never blocks a merge. A round goes on after a restart with the same exec ids
  (`prove.<run>.<ulid>.<step>`). An outcome that cannot be tried does not keep the others from it; after two in a row
  the round ends and is tried again later. While main holds nothing but the brief and documents nothing is tried: each
  outcome counts as not started, and no test is found wrong for it. A round begins with the outcomes on which work
  landed, then takes what does not work before what does, and in each what was not tried for the longest, for it ends
  after 25 minutes. Where that work was on an outcome that worked once and broke, all others that worked once come right
  after it: what broke several is mended by one change. What does not start, a program or a stand-in, is waited for by two outcomes in a row, and the others
  take that answer.
- **What somebody waits for is tried at once** (`prove/apart.rs`): an outcome on which work landed, whose test is
  new, or that failed on main while a batch was tried, in a checkout of its own beside the round, three at a time, and the round leaves it out. A round took 11 to 30
  minutes in every project looked at, and until its end, and then for its turn in the next, nobody could go on with
  that outcome. What a round finds on an older main than such a try is not kept.
- **Workers with room help a round** (`prove/apart/now.rs`). While nobody waits, two others take those of its outcomes
  that need a minute or more, each in a checkout of its own. One worker alone needed 48 minutes for 22 outcomes. So the
  round broke off after 25, and one outcome in ten was looked at only every two hours. While one test of a round runs,
  tests are begun and work is handed out as between two of them.
- **All tests share the stand-ins.** The recipe says how each is started and holds its program, so a test that brings a
  file of the same name gets the recipe's all the same, and a new test with such a file is not taken. What a stand-in has
  to do otherwise is a change of the recipe, and the tests that work today are tried with it before it counts.
- **A file of a test travels once** (`prove/travel.rs`). The robot, the recipe's files and the test's own stay in the
  checkout's sandbox, outside the checkout and under their SHA-256, and the next command only names them. Each command
  looks at the hash of what it took, for the product runs in the same sandbox and may have changed it. When one is
  missing the command says so and ends before anything starts, and it is sent once more with those that are missing. That
  is no try, neither of the product nor of the test. The first try in a new checkout brings all of them, the first of
  an outcome its own; files under 1000 bytes always travel. The ids end in `.kept` and `.laid`. A worker without
  sandboxes keeps nothing: there a builder could read the test.
- **A round stops nothing else.** Once a minute, between two outcomes, tests are begun and work is handed out on what is
  known so far (`Prover::meanwhile`). A test that is kept may change the recipe, and then every outcome is tried again;
  until then a step that did not work still does not, so the work on it goes on (`next::holds`). What works, what did not
  start and what failed by itself is tried first.
- **How the product starts is the tests' business, and it can be wrong too.** No builder can change the recipe. One who
  hands work back because the product cannot start by it is heard like one who says that a test is wrong: the auditor
  looks at the commands, and one writer mends them for all outcomes (`Doubt::starts`, `THE_START`). A recipe that runs a
  file below `$PROOF` which it does not bring is refused (`Recipe::check_named`).
- **Tests are written a few at a time** (`Width::tests`): four, or one for every four agents if that is more, and as many are
  mended beside them. All agents share the turns the models have. Builders write none while an outcome can be begun, also in
  advance. Where several tests fail by themselves over the same stand-in, one of them is mended for all. A test
  that was tried since and does not fail by itself any more is mended no further.
- **A test can switch one program off and on** (`robot.switch_off("backend")`, through `$RESTART off <name>`): a program
  of the recipe or a stand-in. The pretend product plays all the product's programs, so for it that is a file in
  `$RUN/off/`, and the test does not learn which of the two it runs on. A test that began and stopped without a word
  ended its own shell (`pkill -f` finds the text in its own command line): that is a broken test, not a silent worker.
- **Whether an outcome works is read from its last run on main.** Nobody can set it. One of the kind `approval` has no
  proof: it works when the owner said so.
- **What does not work makes work** (`prove/next.rs`): an outcome that has what it `needs` (others that worked once, or
  with `"A2:3"` only the first three steps of one) gets one build task at a time, which the machine makes itself
  (`TaskRow::own_piece`): no planner reads the same code first. It names the step that does not work, no files and no
  done-test, and its builder looks for the cause. The next one follows when that task is closed and main was tried
  again; one that its builder hands back, that the gate held too often or that is paused for 45 minutes (10 where other
  outcomes wait for it) is given up, and the next goes on from its branch. Where others wait and one builder has had the
  step for an hour, a second one builds it beside them, from main and in another way (`TaskData::beside`): what is on
  main first counts, and the other one is given up. Three tasks without a new step: another approach. Three more: the outcome is *stuck*. Steps are
  large, so a run on main that stops where none did before gives one more task, up to six (`prove/stop.rs`). An outcome
  that others wait for gets six approaches.
- **How many are worked on at once** (`next::Width`) follows what main carries and the size of the team, by rank.
  Without a plan the first outcome is worked on alone, for all others stand on it; once one worked it is 24, or as many
  as the team has agents if that is more. With a plan: none while the first slice is built by its parts, then half the
  team (at least 8), and the same as without one once an outcome worked. While half of the open pieces came back from
  the gate twice, half as many. The gate counts the builders too: without a `gate_wip_limit` its limit grows by the
  number of builders the project may have. Work that an outcome waits for (priority `path`) may pass that limit by a
  quarter, so that small improvements that cannot land yet never keep it from beginning (`FlowLimits::wip_limit_for`). While main holds only the brief and documents nothing worked yet, whatever
  is remembered, and the plan is asked for its first slice.
  A project that began with a repository that had work in it (`Brief::stands`: more at its top than words and settings,
  seen once, when its brief is first laid) has its ground from its first day, with or without a plan: no outcome is built
  alone first, and whoever makes the list is told that the others do not wait for the first one.
- **Work in advance** (`prove/ahead.rs`): with a plan on main nobody waits for what is made at the same time. An outcome
  is built while its needs do not work yet, while its test is still being written (once an agent has that task, so that
  who builds never writes the test), and while a wrong test is mended. Its steps come one after the other, each a piece of
  its own that names its step, is shown by its builder's own tests and passes the same merge gate; all outcomes get a
  first piece before one gets its second. It comes after all other work and is no try: its proof cannot see it yet, and
  only the proof says that the outcome works. A step that two builders gave up waits until the machine can try it. One
  that its builder found done already is seen to, and the next step is begun: a second builder would find the same. There
  are as many pieces as the team may have builders, not as it has: the pool adds an agent only for work that waits.
  Where the machine can try such an outcome already and its proof stops at a step that was built, that is mended before
  more is built on it, though a need does not work: by two pieces at most within four hours, whose builders are told what
  is missing below and that it is not theirs. Then it waits, for the cause may be the need. So is a step that two
  builders gave up, once its proof says what is wrong; and who built in advance and says that the test is wrong is heard
  as any other builder is (`prove/doubt.rs`).
- **What is stuck is tried again** (`prove/again.rs`), with one approach more each time, when builders are free and
  nothing else needs them: after 30 minutes, then after twice as long each time, up to 8 hours; and at once when its
  proof, the recipe or what works of its needs changed, or others wait for it. The owner has a card with "Try now" and
  "Leave it alone", and nothing waits for the answer; only the second one ends it. The card leaves when the outcome is
  worked on.
- **What broke is repaired first** (`prove/broke.rs`). A step back in what an outcome needs does not stop the work on
  it: it goes on at the step it had reached, and its builder is told what is broken below it and that somebody else
  repairs that. Its proof cannot see past the break, so after one piece of work landed the next one waits for the repair.
  Outcomes that broke within the hour and stop in the same words, those that worked and broke on the same commit with
  a sentence of eight words in common (what the product said to both), and those that worked and stand on what broke, wait
  for one repair: two hours, and up to eight as long as it is worked on or in the gate. Its builder reads which they
  are, and what landed on main between the last run that was good and the first that was not (`Repos::landed`), at most
  15 of it. The repair goes before all other work (`run/first.rs`), the more outcomes wait for it the sooner: when tasks
  are handed out, when the gate starts attempts, when places are short, and when it lands. What broke
  only because its own test was found wrong holds nobody up: that says nothing of the product, and so long as
  the test is mended the work above it goes on by its own test. Nor does an outcome wait for a repair while its own test is
  in question (`Prover::is_in_question`): somebody looks at that, or the change on main says that it has to follow.
- **What works keeps working** (`prove/kept.rs`). While a batch runs its checks, what works on main for a customer is
  tried on its combined tree: a small round of its own in a checkout of its own, at most eight at once over all projects
  and two on a worker. Who waits for room stands in a line: first the batches whose checks are over, then those of the
  project with the fewest trials; after a minute an overloaded worker is taken as well. An outcome that fails twice there and works on the main below makes the batch
  fail as with a check: it is parted, and the one at fault goes back with the step, what the test saw and what to do.
  Whether main works is known from its last round if that tried this commit; else, and always before a single change
  goes back, main is tried on the same worker. If main stopped at the same place within a day and works again, the
  batch gets four tries instead of two. One that failed after others were tried in the same checkout is tried once more
  in a new one, with the batch's own tree, before the batch is at fault. A round in which nothing started says nothing of
  that, so what the one before found still counts. So it does after a new recipe, until a round has used that: main is
  asked with it when something fails, and once one outcome does not work there either, the others wait for the round.
  If the recipe or a test changes during a trial in which something broke, the trial begins again with the new one.
  Outcomes that do not work on main, those a member is for, and those whose test is doubted or written anew are not
  asked. A batch waits at most five minutes after its checks for its trial, ten from the start at the least, twenty where
  no worker had room, five more once it has it, and up to 25 where something failed; without a
  worker or with a fault of the machine it lands on its checks. What is carried, because another batch landed first, was
  tried on another main. The outcomes that take the least, a minute of them together, are tried on it once more, and
  it waits three minutes for that at most, six where no worker had room: each of two changes can work alone and leave a
  dead product together. Such short trials have six places of their own beside the long ones, for nobody else lands
  meanwhile. The quick outcomes are tried first, for a batch may have to land before all of it was. Where what is left
  takes many minutes, up to two other workers help (`kept/beside.rs`), each with a checkout of its own, and begin at the
  other end of the line. If a task demands that something goes another way, its
  builder says so in `done` ("The test of A4 has to change: …"), the auditor of the change judges that, it lands, and
  then the test is looked at and mended.
- **What works only sometimes is repaired** (`prove/shaky.rs`). A step that fails and passes on the same files right
  after, in a round on main or in a trial of a batch, counts as working, and is noted with what the test saw and asked
  last. When an outcome has three of these within a day, the machine makes one task of all that are known, for one cause
  often shows in several outcomes: a payment that was booked a moment after the page said so failed five of them, each in
  other words. One such task is open at a time, three a day at most, and what was noted before it landed is forgotten.
- **The next step does not wait for the merge gate** (`prove/ahead.rs`). When all open pieces of an outcome are in the
  gate and `prove` saw the last of them get further, the next piece is made of what that run found
  (`TaskData::builds_on`): its branch starts from the other's, and the gate checks it on top of the other and lands
  it after that (see *Merge gate*). At most two may be in the gate while a third is built. Nobody builds on what was
  sent back or did not get further. Merges keep both parents, so what the two branches share is there once. In a
  project whose tasks claim files (`lease_model = "legacy"`) the next piece still waits, for the one below it claims
  them all.
- **What a field took before is the product's to take** (`prove/took.rs`). The robot types nothing that a browser would
  not send, and a test that tries is at fault. But where the same test typed it before and got further, the product
  changed: that counts as broken by it, on main, in the merge gate and on a builder's own work. Seen live: a page asked
  for `[0-9]6` instead of six digits, nobody could sign in any more, and three agents were sent to mend tests.
- **Whoever is still at an outcome hears that it works** (`supervisor/session/follow.rs`). When a try on main finds all
  steps green that were not before, the agents at work on that outcome are told at once: a builder ends with
  `already_satisfied`, and who writes the test decides whether it has to change all the same. Before that, 37 agents in
  three days went on for about an hour each.
- **What the product asked outside services is told where a step fails** (`prove/heard/sitecustomize.py`,
  `prove/robot/heard.py`). No builder sees a stand-in, so none could know what it answers. Python reads a small file before
  each stand-in, which notes every request that `http.server` gets and what it answers; the product is started without
  it. `robot.py` tells those of the failed step, or that the product asked nobody. What the test asked itself and all below
  `/_test/` is left out: how a step is checked stays unknown to who builds. Seen live: a panel looked for
  `dependency_type: "loader"`, which its mod shop never says, and nobody found that in twelve tries. Where every step works
  although a service is switched off, `prove` says what that service was asked while it was on: a pretend certificate
  authority answered at one address that no real one has, so every honest product went past it, and eleven builders were
  told that theirs only pretends.
- **Of several like buttons, a test says which it means** (`of=` of `send` and `press` in `robot.py`; `prove/write/which_form.rs`
  tells a writer whose test chooses a form and does not say so). Without that the robot presses the first, and what is told
  of a failed step says that there were others. Seen live: a test removed the mod above the one it meant.
- **Days go by when a test says so** (`robot.later(days=15)`; `prove/clock.rs`, `prove/clock/clock.c`). Every program of
  such a try reads a small library before the C library, which maps the machine's clock to a later one: the product, its
  stand-ins and the test see the same time, also those that go on running, and what was written before a move is that much
  older. How long a program sleeps stays as it is. Programs that ask the kernel past the C library, as Go's do, are not
  reached; then the step is `Stuck`, which is no fault of the product. Seen live: "after 14 days" was tested through an
  address that made a payment older, which no real product has, so builders took it out and the test asked for it again.
- **Time and memory are measured by the robot** (`measure` and `holds_mb` in `robot.py`; `prove/write/measures.rs` tells a
  writer who does it by hand). Memory that could not be seen is `Stuck`, never little. Seen live: four versions of one test
  got it wrong, and the last read `/proc` after the program had ended, saw 0 and was content with every product.
- **A stand-in that answers one connection after the other is named** (`prove/write/one_by_one.rs`) to who writes the
  test: the product that holds one open looks stuck, and five tasks looked for the fault there.
- **A product has no door for tests, and asks for none** (`prove/doors.rs`). What a stand-in has under `/_test/` no real
  service has. Whoever hands in a product that asks for such an address or answers there is asked once; the writer and the
  auditor of a test are told when only its pretend product has an address that the test wants. Seen live: a panel ran shell
  commands for the test of its goal, and all letters of a shop went to an address that only the stand-in had.
- **Code that is only there to please a test says so itself** (`prove/pleasing.rs`): "so the test finds it", "the harness
  reads this". Of 778 changes in 36 hours, 61 brought such a line into a product. Whoever hands one in is asked once, and
  the auditor of the change is asked too: is something done, written down or shown only for the test, or is it other than
  what happened? The words are a sign and no proof, so nothing is refused for them. Seen live: a game panel ran a script of
  its own under the game's name, wrote down for the test how it had ended, and five steps of six were fine. The lines that a
  change brings are found in one place (`prove/brought.rs`), also for the doors above.
- **A page is searched as a whole and told in short** (`prove/robot/page.py`, `Words`). `page.words()` gave its first 160 characters,
  made for messages, and nine tests searched in them: one looked for a certificate that stood further down, and ten pieces
  of work went into a product that showed it. What a test gets now is all of the text, which only a message cuts.
- **A file is uploaded as a browser does it** (`prove/robot/forms.py`, `_File`): with all other fields of its form, also those nobody
  sees. Seven tests had put their uploads together by hand, and a product that began to check the token of its forms was
  then wrong in three of them. A form that would send only the file's name is told as such, and who reads what was asked
  sees the names and sizes of files instead of their bytes.
- **What a page does not mark as needed is said** (`prove/robot/forms.py`, `_left_empty`). When a form is refused, the message names
  what was left empty because the page has no `required` on it. Seen live: a box for the maker's terms without it, six
  goals of one product red at once, and a mend of the test begun for three of them, though one word in the page was
  missing.
- **A test can be wrong** (`prove/doubt.rs`). When a piece of work ended and brought no new step, and once before any
  work with a test that never came past its first step, the auditor compares the test with the product before anybody
  builds, in the background and beside other work. It gets the tests that work today, to see whether this one signs up,
  pays or makes a server in another way than they do. Where an honest
  product would get the same result, a writer mends the test, is told why, and the tries begin anew; its outcome waits
  so long, as one does whose proof failed by itself. The writer may say that the test is right: then the product is
  worked on again. While one approach goes on, a test is found wrong at most twice at one and the same step; but no
  approach is given up, and no work begun again after the owner said so, before the test was looked at once more. An
  auditor who calls the test wrong but names none of its files is asked once whether the product is meant
  (`VerdictTool::about`): one had listed three faults of the product, and a right test was handed on to be mended. A
  builder who wants to end its task as `blocked` because of the test is answered while it waits (`prove/claim.rs`), twice
  for a task at most: the auditor compares the test with the builder's own work, as the test and the recipe of now saw
  it. Where they did not see it yet, the builder is told to try it first, and where the try passed, that the test is not
  what stops it: 15 of 17 pieces in a night were handed on for such a test that nobody had compared with anything.
  Where the test is right, the builder
  hears what is missing and goes on with all it knows; that was so for four of five in a day in which 144 pieces of work,
  a fifth of all that the models did, were given up for it. Where the test is wrong, the builder finishes, its work is not
  measured by that test, and a writer mends it meanwhile. What was handed back all the same because nobody could answer
  is heard before the next one builds, once for a commit and a test and three times a day at most. So is the writer who
  was to mend a test and gave that back without saying that the test is right: it counts again only when somebody has
  looked at it with what the writer says. The auditors of the
  merge gate are heard too, once they sent the same piece back twice: a test that asks for what only a test would use,
  such as an address that runs commands on a customer's server, sets the builder against them, and no builder can end
  that. Where the auditor who compares finds so, the test is mended, and the piece goes on without it: its builder takes
  out what only the test asked for, and the rest lands. A step whose test was mended
  twice and is wrong again is written anew from its words. Nobody who could not say holds anything up.
- **At the third piece of work without a new step somebody looks for the cause and builds nothing** (`prove/cause.rs`,
  `[project] second_opinion`). Each builder begins with a guess, and may not know the test. So before a fourth is sent, and
  where an approach is over, one session gets a checkout with the product built in it, the test, the recipe, what the
  earlier pieces changed and reported, and where the test stopped each time. It may run what it likes there, beside the
  finished product too (`run` with `product`: the machine starts stand-ins and product as for a test), and may suspect
  the product, the test, the recipe and the worker. It ends with a cause, its place, the number of the run that shows it
  and what to do next, and the machine makes that task: a piece of work on the product that begins with the cause, or
  the mending of the test or the recipe. That run's command and output are kept as the machine saw them. What a
  builder is to read must not name or quote the test: that is handed back twice, and then taken out. A worker at fault is
  the owner's news. Before it, the test is tried on an outsider's products too, and whoever looks for the cause
  answers whether the words allow them. It takes the place of the auditor's comparison above, which comes after it only
  where no model answers or nothing was found. A product that never starts has its cause looked for as well, by one for
  a project at a time. Where the last approach ends with a known cause in the product, there is one more, once. It costs
  one session (45 answers and 25 minutes at most) and the outsider's runs or session. Over all projects four go on at
  once (`SEATS`); who waits half an hour for a place gets the comparison alone. While the cause
  of one outcome is looked for, builders begin on others. Nothing of it outlives the controller
  but the names of its checkouts (`looks.<run>`), which are cleared at the next start.
- **A program that only plays the product is told of** (`prove/played.rs`). The writer's pretend product lies outside the
  repository, but a builder can commit one too, and a recipe that starts it has every step work while nothing is built.
  The sign: only tests, texts and what starts it name the program, and it names no other file of the product. That is no
  proof, so nothing is refused for it: the auditor of a test and whoever looks for a cause are told to read it. A
  product of fewer than four other files with code is let pass, and so is whatever is unclear.
- **What a test asked** (`prove/robot/talks.py` and `programs.py`). A builder never sees the test, and "not found" alone does not say where it looked:
  27 pieces of work went into two products that were right. So `robot.py` listens to what the test's program asks over
  HTTP, by whichever part of the standard library, and when a step does not work prints the last five talks before it
  (`WENT GET /keys -> 200: {"data": {"ssh_keys": […]}}`): short, without values of this run, passwords or tokens. They
  stand at the end of the run's log, for the builder, the writer and the auditor. The same goes for the programs a test
  starts with `subprocess`: how each of the last four ended, and up to 14 lines of what they printed into a file or a
  pipe, those that share the rarest words with what is wrong and the last two of each. A command line product is judged
  by nothing else, and 80 of 166 tests started one: over the words of one line a builder and a writer each held the
  other's part for wrong for three hours, for neither saw what was printed.
- **The builder** sees the outcome, how the product is started, the last run and what was tried before, and may call
  `prove`: the same proof on the product built from its own branch. It gets six runs for each place where they stop, and
  twenty in all. It is told nothing of the run's values. The auditor sees what the builder saw: why the last run on main
  stopped, what this task's own last runs said, how the product is started, and whether this very commit was tried.
- **What stops:** the feeder asks for no tasks for idle agents, the first plan is not made, and an overseer's
  re-plan adds at most one task.
- **Done** is every outcome working on the one commit main is at, with no task open, and the
  project's done-test passing there if it has one. An outcome without a proof does not work yet. Those the owner was
  asked to look at and did not answer keep nothing up: they are named beside the others ("17 of 19 outcomes work, 2 wait
  for your look"). A wish for a project that is done opens its next run.
  When only stuck and waiting ones are left, the machine rests until one is tried again, and says so.

`GET /api/outcomes` lists them with the versions in use. The owner alone changes them:
`POST /api/outcomes/{id}` (`rank`, `data`, `proof`), `POST /api/outcomes/{id}/state` (`active`, `waits`,
`retired`), `POST /api/recipe` and `POST /api/run/prove`. One that waits for something the owner can say
(`asks`; one of kind `approval` has a card of its own) stands under "Needs you" with a
field for the answer: `POST /api/outcomes/{id}/answer` (`text`, by whoever may answer the desk) keeps the
words with the outcome and makes it active, and the builder and the auditor of its pieces are told
them. The Overview's `outcomes` is what the panel's "What works" shows.

The owner can pause the run (`runs.paused`): **a paused run spends nothing and starts no work.**
Running sessions hold at their next turn boundary (and before every model request or compaction
summary) until the run resumes, then continue from the same journal and state; the dispatcher,
the merge gate and settling, the plan master, the feeder, the overseer, the desk and the
watchdogs all wait while paused, so no request is sent and no plan is enqueued. An agent resumed
from the panel while the run is paused stays idle with its task and launches no session; resuming
the run carries it on (and a controller restart on a paused run resumes no session either).
Pausing an agent or stopping the controller still ends a waiting session cleanly at its
boundary.

### Several projects at once

One controller runs any number of projects at the same time, on the same workers and the same
providers' accounts (`ProjectRegistry`, `project.rs`). Each has its own run, settings, repository,
agents, gate and desk, and starts, pauses, stops, is archived, finishes and fails by itself.

- **Names are unique by construction.** Agent ids are one namespace, and sessions, calls, folders,
  sandboxes and networks hang on them. So a project has a name prefix, `<project>_`, and all its
  agents have it: `shop_builder-01`, `shop_overseer` (`run/names.rs`). A project's id holds no `_`,
  so the first one in an agent's id ends the project's, and no two projects can make the same id. An
  id is at most 64 characters; a long project's prefix is cut to 32 and stays its own. One project
  has plain names (`builder-01`): the one that had them before there were others, or else the first
  that starts. The prefix is stored with the project (`projects.agent_prefix`) once and never
  changes. Task ids (`T-4398`) are counted over all projects. In an address of a project, the plain
  name of one of its agents finds it as well.
- **What happened belongs to a run.** Events and calls carry their run (`events.run_id`,
  `execs.run_id`). A run holds a store that is bound to it (`Store::for_run`), which sets the run on
  what it writes, and reads back only its own and what is of no run: a worker, a token, an update,
  which concern every project. Nothing inside a run can write or read another's by leaving something
  out. The controller's own store sees everything: `/api/events` and `/api/execs` are the whole
  controller's.
- **The workers are shared.** A worker's load, the choice of one for an agent, the pool's room and
  the provider's ceiling count the agents of every run at work, and the runs place their agents, grow
  and evacuate a worker one after another under the shared placement lock, so two do not take the
  same room. A repair, an update or an evacuation of a worker reaches the agents of all of them,
  through the hub, which knows the supervisor of each run at work. One doctor looks after the workers,
  not one per run. A project that is stopped keeps its agents' places and folders but weighs on no
  worker.
- **Folders** are an agent's (`agents/<agent>/<task>`) or name their project
  (`gate-attempts/<project>/…`, and so on). A worker deletes only what it is told to, by name; it
  never clears folders of agents it does not know.
- **What ran runs again.** That the owner wants a project to run is stored with it
  (`projects.wanted`): set by start and by a new run, cleared by stop and archive. When the
  controller starts, it starts the project of its own `[project]`, then those, one after another.
  One that cannot start is shown with the status `error` and why, and has an event; the others and
  the controller go on.
- **Deleted for good** is only an archived project, by an owner who types its id
  (`POST /api/projects/{project}/delete`, `project/forget.rs`). Its folder and its repository move to
  `<data_dir>/deleted`, and one write takes what the store has under its name, so the answer comes at
  once and the name is free. The rest goes in the background, in small writes: what its runs left in
  the store, the moved folders, and on each worker the agents' folders and containers, the checkouts
  and the copy of the repository. It goes on after a restart, and a worker that is away is told when it
  is back. `deleted_projects` keeps what that needs: agents' prefixes and task ids are never given out
  again, since a late call of the old project would hit the new one. Last, the store's log is emptied, so that
  no word of the project is left in either file (`Checkpointer::empty`). The audit log and older backups
  keep what they have. A project that `andaime.toml` names is refused.
- **How many** may run at once is `[controller] max_running_projects` (16). A paused project counts,
  a done one does not. One more is refused with the names of those that run.

`/api/projects` lists every project with its status, its agents at work and in all, its outcomes
proven and in all, and how many things wait for the owner.

### Who works

- **Agents are rows, not slots.** An agent has an id (`builder-07`, with its project's prefix
  before it where it has one; this text leaves it out), a role, a cluster, a worker it works on,
  and at most one task. An agent never changes its project. Its `origin` (`configured`, `extra` or
  `owner`) says who may retire it. It holds an API stream only while a model answers it. While its
  tool call runs, the stream goes to the next agent in the scheduler's queue.
- **The center:**
  - `overseer`, on the control lane: a review every
    `review_every_mins` (15) when something changed, and on escalations, but not twice within
    four minutes unless the owner asks: what comes in meanwhile joins the next review. It can
    pause, resume or message an agent, ask for a re-plan, split or reprioritize a task, close an
    obsolete one (`retire_task`), move the phase, and flag something for the owner. It never
    edits code.
  - `master-plan` (bulk): reads the repository and turns the project goal into the task graph.
    It runs again when the overseer or the feeder asks for a re-plan or a task is split, in up to
    three sessions at once. A request joins one that waits for the same cluster or tasks
    (`run/plan/queue.rs`), and one a planner already works on is not queued again.
  - `master-audit` (bulk): the audit lens of the merge gate.
  - Dispatch, file leases and merge order are rules in code (the **dispatcher**), not a
    model: they must be fast, cheap and predictable.
- **Clusters** come from `[[clusters]]`: `agents = N` agents of one `role` (`builder`,
  `researcher` or `auditor`), a playbook and a network profile (used when sandboxes are on,
  below). Lower `agents`, and those beyond the new number finish what they hold, get nothing new
  and retire; raise it again and they are back.
- **Roles decide the tools.** Builders get the worker tools (read, write, edit, shell, grep,
  glob, list, web_fetch) plus `look`, `report`, `note`, `finish` and `web_search`. Researchers
  get the same with `browse` in place of `look`, and their tasks end in notes, not merges (see
  Web tools). The plan master gets the read-only worker tools plus `add_tasks`, and the owner's whole brief, up to
  24,000 characters: with its beginning alone it planned tasks that the rest of it forbids.
  Where a change is a list whose lines name pages of the web as their sources (`gate/sources.rs`), and whenever work
  comes back, it gets `web_fetch` too: it compares some lines with their pages, and looks where the builder says
  that a point was wrong (`gate/rounds.rs`), for from memory it says what is not there. Under a limit of `[reading]`
  it is also told which of those pages never gave anybody a page, by the record of all requests: nothing can have
  been taken from there.
  Where a change adds a command that fetches or installs something from an address the owner's brief does not name
  (`gate/fetches.rs`), it is asked whether that address is right: an agent can make one up.
  The audit lens gets the read-only tools plus `look` and `verdict`; it is told that builders have
  more, for it took its own tools for theirs and had a page that was read called unread. The overseer
  gets only controller tools.
- **The feeder keeps clusters busy** (`run/feed.rs`). It calls no model. Every ten seconds it
  compares what is ready for a cluster, or soon will be, with what its idle agents could take
  within the cluster's WIP cap and, for builders, the gate's. Under half of that for 30 seconds,
  it asks the plan master for the difference. Research goes past the gate, so its ask follows the
  idle researchers (24 at most). It asks for nothing while the gate is full (builders), the masters
  have moved to the worker model or the Fill budget is spent, and it skips the control cluster, a
  run with no tasks yet, and a held planner. When a running task's lease blocks every ready one, it
  asks the plan master to narrow or release that lease.
- **What is handed in stands on main as it is now and does what it is for** (`run/tools/ready.rs`,
  `prove::tool::at_finish`). If main moved on, `finish` merges it into the branch first; files that both changed
  go back to the agent at once, with the merge left in its checkout. Then the machine tries the outcome of a piece
  of work on exactly that commit, or takes the run that `prove` made of it. Only work that gets further than the
  last run on main goes to the gate: more steps, or a stop where none was before. What does not is tried once more,
  for chance, and stays with its builder; when its runs are used up it is handed back, and the next one goes on
  from its branch. What cannot be tried is not held up.
- **How a task ends** (`run/tools/closing.rs`). `finish` sends the work to the gate. With
  `outcome` = `already_satisfied` the controller itself runs the task's done-test on the current
  main and closes the task only if it passes and says something about this task. With `blocked` the
  task is paused and the overseer decides. Before that (`tools/newer.rs`), when main has newer files of the
  owner's than the checkout (the brief, `[project.gate] owned`), the latest main is merged into it and the
  agent tries again.
- **Research documents land in groups** (`run/dispatch/landing.rs`). A research task that changed
  only plain documents under `docs/` skips its own gate attempt: the waiting ones are merged
  together, the project's checks run once on the result with the tools the repository declares,
  and main moves at once: a batch that the gate checks meanwhile is carried over to it. Without a
  landing lane (see *Merge gate*) it moves at
  a moment that costs no running attempt its CI, or after 15 minutes. Anything else goes through
  the gate, and so does a group's member whose checks fail; when main fails the same check by
  itself, none of them is at fault and they wait until main moves. Main fails a check only if its
  tree never passed that command: one worker failing what another passed is the worker's fault
  (`BaselineVerdict::FailedHere`), which gets a pause while the attempt is made again. A worker
  whose load is more than twice its processors gets no new check while another one's is not.
- **A lent agent.** The pool lends idle agents to a cluster that has more tasks than hands. Over a restart such an
  agent stays in the cluster of the task that it holds: its role decides which tools its session has, and its sandbox
  is that cluster's. At the first start without a task it is back in its own cluster.
- **Placement spreads idle agents.** Every agent without a task sits on an online worker that can
  take it and has the fewest agents, of any project (`Supervisor::place`): as workers connect one
  after another, idle agents move to the new worker, with their old sandbox removed there. An
  agent on a task stays on its worker, where its checkout is; an agent no online worker can take
  is reported and waits. New work goes to the idle agent on the worker with the fewest agents at
  work for its slots (`dispatch::least_busy_first`), so uneven workers even out as tasks end.
- **The dynamic pool is opt-in** (`[project] pool_autoscale = true`, off by default). The pool
  creates or re-activates `extra` agents in configured worker clusters up to `pool_max_extra`
  rows (active and retired) and `pool_max_extra_per_cluster` active per cluster, capped by the
  worker headroom that can fit the cluster's sandbox and by the worker model's capacity
  (`2 x streams` agents, those of every project at work together, held while the provider is capped, warning, or the scheduler queue
  depth/wait passes `pool_max_queue_wait_ms`). A long line or a full gate holds up no runnable task that others
  wait for (priority `path`, or `run/first.rs`): it gets an agent of its own at once, for its answers and its checks
  go before the rest. Agents that build nothing have room of their own on a
  worker, four where one that builds fits (`scale::LIGHT_PER_ROOM`); only those with something to do take
  it or count for the model, so the idle agents of other projects keep none away, and a full gate does
  not hold them up. `sum([[clusters]] agents)` is the permanent
  floor: configured and owner-created agents are never retired, and only idle, taskless, unheld
  extras with no open session and no pinned sent-back work stop with `pool: retired` after
  `pool_scale_down_after_secs` of quiet, at most `pool_scale_step` per cluster per pass; one stays for
  each piece of work in the gate or waiting for another. An agent beyond the configured ones that has
  no work is no empty seat and no fault. A new project adds up to 32 per cluster every 5 seconds and lets
  them go after 5 quiet minutes. Rows
  are never deleted, but no page, count or digest shows them; their address still opens what they
  did. Re-activation (in the same cluster or re-homed) reuses the row. Each scale
  up/down records a `pool` event with the agent ids, provider queue, worker headroom and
  per-cluster decisions.
- **What passed the merge gate stays passed** (`[project] gate_parallelism`, 1 to 64, default 4;
  `gate_batch_size`, 1 to 8, default 8). Up to `gate_parallelism` tasks are checked at once, each
  alone on main as it was when it began, in a checkout of its own; what passed lands together with
  whatever else is ready (see *Merge gate*). `gate.parallel_off.<run_id>` is the live kill switch
  (`POST /api/projects/{project}/gate/parallel`): new work is checked one after the other, while
  active attempts finish without being cancelled and no branch or directory is deleted. With
  `gate_parallelism = 1` and `gate_batch_size = 1` the gate is serial: each entry's first attempt
  is number 0 and every landing is checked on the very main it lands on.
- **Finish-time preflight and the verified check cache are off by default**
  (`[project.gate] pre_gate = false`, `cache = "off"`); a project made in the panel has the preflight.
  With `pre_gate = true`, `finish` runs the checks marked `pre_gate = true` and the task's done-test
  (unless that is one of the gate's long checks, or `pre_gate_done_test = false`), but not a check
  whose `ignore` patterns match every changed file, and with `CHECK_BASE` set to the commit the change starts
  from, so that a check can begin with what the change touches,
  on a fresh clean verified checkout of the pushed head in
  `preflight/<project>/<task>/<short head>-<ulid>` on the same worker, under the hard
  `pre_gate_timeout_secs` budget (checkout, probe and checks included). A real check failure is
  a tool error with what failed, in the gate's own form, and whether main passes the check; the checks after it run all
  the same, and one answer tells of all that fail (`run/reasons.rs`). The task stays running under its owner, no gate entry or
  send-back is created, and the result is stored in `TaskData.preflight`. Infrastructure
  problems, a missing worker, a full disk (what programs say when they can write no more), a
  budget overrun or a timeout/signal fail open with
  `PreflightState::Unknown` and the task enters the gate normally. With `cache = "run"` (which
  requires a `toolchain_probe`), passing checks are cached for 24 h keyed by schema, run,
  project, slot (`check:<name>`, `done-test`, `project-test`), controller-computed tree and base
  OIDs, command, normalized timeout and the full environment identity (project, worker id, boot
  id, OS/arch, shell env digest and toolchain probe digest); only a pass from a verified clean
  checkout is stored, and preflight buffers its entries and flushes them only when the whole
  preflight passes. The gate looks up the same keys and never skips a check on the preflight
  receipt alone: an exact hit marks the `GateCheck` `cached: true` and runs no shell, while a
  moved main, different tree, changed command/timeout, rebooted worker or changed toolchain
  misses and runs the check. Failures, timeouts, broken checks, skipped results and audit
  verdicts are never cached. A check with `gate = false` runs at `finish` only: the quick parts of
  a long check, which the gate runs whole.

### One turn

1. The scheduler gives the agent a stream (see below), and the provider limiter a start.
2. The request is the agent's context: five layers, most shared first, so the provider's
   prompt cache hits.
   1. *Machine charter*: the same for every agent and every run. How to work, what done means,
      what is forbidden. Nothing volatile, and nothing that a tool says about itself.
   2. *Role card*: the role's duties. With the charter, a builder's stays under 4,500 characters
      (a test holds it there): some providers show their model only the end of a long request.
   3. *Playbook*: the cluster's playbook, versioned by content hash.
      The *skills* that go with a task are in its packet, not here: how good work of one kind is done in any
      project (see "Skills" below).
   4. *Task packet*: the task, its contract, done-test, file lease, branch, the absolute
      workspace path, and the start of up to five shared notes that fit it. This is the
      first user message, not the system prompt, so layers 1 to 3 stay byte-identical. It stays
      with the agent for the whole task, so long texts are told in short: 1,800 characters for all
      the notes, and of what the gate said the lines that name the failure. When something was
      left out, the whole lies beside the work in `.andaime/notes.md` and `.andaime/sent-back.md`
      (`supervisor/aside.rs`), a folder that git ignores and that is moved away while a check runs at
      `finish`; if it cannot be laid there, the packet names no file. A note fits (`Store::notes_for`) by the rare words it shares with the task,
      those in a title counting double, by the files both name, and by who left it: the task
      itself, one it depends on or replaces, its parent or a helper. Too little of that, and it
      is not shown.
      A done-test that is one of the gate's long checks (`Check::long`: not `pre_gate`, a time limit
      above 5 minutes) is left to the gate: the packet says to run only the parts that cover the
      change.
   5. *Live turns*: the conversation since the last compaction.
3. The reply is classified. A **good turn** ends in at least one complete tool call. Text
   alone is a lazy turn, even when it is polite.
4. Tool calls run: read-only calls of one reply in parallel, the rest in order. Each worker
   tool call is an exec with the id `<agent>.<seq>.<n>`, so after a restart the same call is
   asked for again and the worker's journal answers it without running it twice.
5. Before an exec is sent, **rules in code** check it: an absolute path outside the agent's
   workspace is answered with an error that names the workspace, without running anything; a
   write outside the file lease of a serial task is refused the same way.
6. The assistant message and the tool results are stored, then the next turn starts.

### What tools take of an agent's memory

The tools' descriptions go out with every turn and their results stay in the conversation, while
some providers give a model only 85,000 characters in all (see *A route's reach*). So both are
kept short.

- **A description** says what the tool is for and the one thing that is easily done wrong; a
  parameter is explained only where its name does not say it. The rest is told where it is
  needed: an error says how to call the tool right, a result how to go on, and `look` and
  `browse`, which have many options, explain all of them when called with `help: true`. All tools
  of a builder together stay under 11,000 characters: a test in `run/host_tests.rs` adds them up and
  names the biggest.
- **A result** of a tool that reads has at most 12,000 bytes (`OutputLimits::usual`), and says how to
  get the rest.
  `read`, `web_fetch` and `browse` give up to 30,000 to a call that asks for more with `limit`. Of a longer
  output of `shell` or `test`, the agent gets the start, the end and the lines that name a failure
  (`run::host::for_agent`); the exec keeps up to 64 KB, which the merge gate and people see.
- **Only what a task can use** is offered: `run::host::offered` by role, and `Supervisor::spec` by
  task (`prove` with an outcome or a fault that somebody showed, `try_test` to those who write its test).

### Pictures in tool results

A tool result may carry pictures (`ToolOutput.images`: at most 8, 1 MiB each, each with a label
in words), so an agent sees what `look` and `browse` saw.

- **Where they are.** The controller keeps the files in `<data_dir>/pictures/<sha256>.<jpg|png|webp>`
  (`pictures.rs`), the kind read from the bytes, never from what the worker says. SQLite holds
  only a picture's name and label, with the tool message it belongs to. They go after 7 days, or
  oldest first beyond 2 GB.
- **What the model gets.** A chat API takes pictures only in a user message, so each request is
  laid out anew from the stored messages (`andaime_agent::pictures`): after all results of a
  reply comes one user message, with a line "Picture N: label" before each picture. The stored
  conversation keeps its shape, and resumes, whatever the next model can see.
- **How many.** The newest 12 to 24: when there are more than 24, all but the newest 12 become
  their lines alone. Cutting in steps keeps the start of the request the same from turn to turn,
  for the prompt cache. Compaction keeps the lines and drops the pictures; the token estimates
  count them.
- **Models that cannot see.** A provider says `accepts_images = true` in `andaime.toml`; without
  it the lines are sent alone, saying that the pictures cannot be seen. While the newest results
  have pictures no model has seen, a role with several routes tries those that can see first. A
  picture whose file is gone is its line too.
- **For people.** `GET /api/pictures/<name>` serves one to whoever may read agents. The agent's
  window shows them small under the call that made them; a click or Enter opens one large, with
  the arrow keys for the others.

### Recovery ladder

Bad turns are thrown away and redone; the conversation only ever holds good turns. A
half-received tool call is never run. Every retry takes a fresh start from the limiter.

| Bad turn | What happens |
| --- | --- |
| Error before any output (429, 502, transport, empty reply) | `LimitedProvider` retries: exactly `retry-after` plus at most 250 ms after a 429. |
| Stream dropped after output; empty reply; content-filter stop | Retry the same request. |
| Lazy: text without a tool call | Retry the same request with `tool_choice: required`. A model whose thinking mode refuses a forced choice is noticed at the first refusal and has `tool_choice` left out from then on. The second time, add the fixed reminder "Continue: act now with a tool call…". The record quotes the start of the text. A session whose turns all end in a call goes on, however often one was redone; three such turns in a row only make it prefer another route. |
| The model was given only part of the prompt | Thrown away, whatever it says, and redone with a shorter request (see "A route's reach"). At the lowest limit there is, the session compacts first. |
| Fewer tokens than the answer before, though more was sent | Thrown away and asked for once more, since a provider may lose a part of a prompt that is too small to show in one request alone. The same count again is taken for its way of counting, unless a quarter or more is missing: then the session compacts (`talk.rs`) |
| Cut off by the output limit | Retry with the reminder to split large writes, and a larger `max_tokens`. |
| Unparseable arguments, unknown tool | Not a retry: the call gets a tool error the model can act on. |
| Model limit (`provider_usage_limit_exceeded`) | A named wait of 10 s or less is waited out once; else, or if it refuses again, the cluster's fallback model at once. |
| Timeout, or an error without a status | The next route, as for a failed one; no compaction. |

After `max_turn_retries` (5) bad attempts in a row the ladder climbs: **shrink** (compact the
live turns and try once more), **rescue** (one turn on the rescue model, by default another
bulk model, never the paid control provider), then **park**: the agent pauses with its state
kept, its task goes back to the queue, and the overseer hears of it. Between retries the
agent waits min(attempt, 5) s plus up to 250 ms of jitter; the limiter's pacing does the rest.
Three content-filter stops in a row go straight to rescue.

A **circuit breaker** per provider watches bad turns. Above 20 % over 2 minutes (with at least
10 turns) it opens: new turns wait, one probe turn goes through every 30 s, and the first good
probe closes it.

### Compaction

When the live turns pass 60 % of the model's context window (stored reasoning counted on a route
that sends it back, not on one that does not), the agent's older turns are
summarized on the bulk provider into a checkpoint (goal, done, files changed, decisions, open
problems, next step). The newest turns stay verbatim: up to 20 % of the window after the
first compaction, 10 % after the second, and none after that, so a long task keeps fitting.
The summarizer gets three tries; if all fail, a plain digest of the dropped turns stands in.
A checkpoint has at most 4,500 characters, since it is part of every request after it. The
summarizer is asked for 4,000, with the signatures and line numbers of the files that matter and
the failing output word for word; it reads more of the newest results than of the older ones. A
longer answer loses its middle, never the goal at its start nor the next step at its end.
Rows are never deleted: the session's `checkpoint_seq` says where its live turns start.

### A route's reach

A provider may take a long prompt and give the model only its end, without an error. One provider began
to turn all but the end of a prompt above about 110,000 characters into an "attached file": the model
no longer saw its rules, its task or its tools, and commented on the text instead of working. Only the usage told, with 8,436 prompt tokens for
126,000 characters. The limit is on the prompt as the provider writes it out, tools included: a
builder's requests were cut from about 77,000 bytes on, a test with one small tool not at 105,000.

- **Noticing it.** A prompt of 40,000 bytes or more that comes back with fewer than one token per
  5.5 bytes was cut (text has three to five). The answer is a bad turn of kind `cut`, and the
  route (one provider and model) gets a limit that all its sessions share: the longest prompt that
  arrived whole, 90,000 bytes when none is known, always below what was cut and never under
  60,000, for with less an agent has no room to work.
- **Staying within it.** Every request on the route, a summary's too, is within the limit as it is
  sent, the lines of its pictures included. Stored assistant reasoning counts in that size on a
  route that sends it back (`send_reasoning` with tools), as it does in the token estimates and
  the compaction split; on other routes it does not, since the wire omits it. One that is longer
  is shortened for that route alone (`shorten.rs`), what the agent misses least first: results that later calls replaced (a file part
  it read again or wrote anew, a command it ran again); the texts of its `write`, `edit` and
  `apply_patch` calls, which are on the disk; other tools' output from more than three answers ago;
  then all earlier results, the oldest first, so the files it read stay longest; and only then the
  middle of its long texts and of the newest results. A file leaves an outline, what it defines and
  on which lines (`outline.rs`), while there is room for that; anything else leaves a short line.
  Every call keeps its result and valid arguments, and the stored conversation keeps everything. A call that repeats
  such a line as the text of a file is refused. Replayed reasoning is never cut: all of it is needed back, so if it
  cannot fit under the route's limit the request does not fit that route.
- **The prompt cache.** A request over the limit is taken a quarter of the turns' room below it (at
  most a fifth of the limit), so the next ones only grow and their start stays the same. The cuts
  are worked out anew each time from the conversation alone: each answer was given to the messages
  before it, so the same ones come out, after a restart too.
- **When that is not enough.** A request that is still too long is never sent: it goes to the next
  route of the role that takes it, else the session compacts. What the rules, the tools, the task and
  the checkpoint leave is the room of the session's turns. It compacts once these, as short as they
  get, leave less than three quarters of that room (or a quarter of the limit) for the results it
  works with: with less, two files push each other out, and the agent reads them again and again. It
  then keeps a tenth of the room, counted that way, and the two files it read last if that takes at
  most a sixth. What a task starts with is short for the same reason (see *One turn*).
- **Going in circles.** An agent that wants to know more files than fit reads them in turn, and each
  pushes out the next one it needs: a third of all reads were of lines read before and not changed.
  From the third time on, such a result comes with the advice to write down what it needs, for its
  own words stay. After four of them the session compacts: the summary is written with the whole
  conversation at hand, so it holds what the agent went round for.
- **Forgetting it.** The limit holds for an hour after the last cut prompt, then rises by a quarter
  every ten minutes. One cut prompt brings it back at once to where it was.

### Scheduler

The scheduler hands out **streams**. There is one pool per provider account (configured as
`streams` on the provider, 4 by default), since the account is what the
provider limits. A stream is held from the request until the last byte, never during a tool
call. Waiting agents are served by priority, then by how long they
have waited:

- P0 control: the overseer and the masters.
- P1 critical path: a task that others depend on (the queue shows how many it unblocks).
- P2 normal.
- P3 improve.

A waiting turn gains one priority level every `age_secs` (60), so nothing starves. The
limiter still paces every start; the scheduler only decides who goes next. In our runs 16 to 24
streams kept an account with 2 starts a second busy; more agents than that simply wait in the
queue, cheaply.

### Several projects on one account

What an account allows does not depend on who asks. So everything that belongs to it exists once in
the controller, in the **`ModelHub`** (`run/model_hub.rs`), made at its start: the clients, the
limiters, the scheduler pools, the breakers with each route's reach, the state of every key, and the
one budget with its balance check. A run *joins* the hub and gets `ProviderModels`: its project's
`[roles]` over those accounts. What an account has shown stays when a run ends.

- **Turns.** Each run asks on its project's *share*: its name and its weight (`[project] weight`,
  0.1 to 10, default 1). Of two waiting turns with the same priority, the one goes first whose
  project holds fewer streams for its weight; where that is equal, the projects take turns. A
  project alone in line gets every stream, so nothing stays empty for one that does not ask. Within
  a project the order is the scheduler's, as above.
- **Priority and aging stay above that.** A control turn of any project goes before every worker,
  and the stream kept for control turns is one per pool, not one per project. It is kept while a run
  with a control role on the pool goes on. Age still lifts a turn, but a project that already has its
  part cannot age its whole line past the others: there only the time since that line last moved
  counts. So nothing waits for ever, and sixty waiting agents do not outrank four. A turn gains one rank a
  minute, and stands beside the control turns only after five.
- **Starts.** The limiter does the same with the starts per second: control turns of all projects first, in
  the order they came, and they cost their project no turn. Then the projects take turns by weight. A turn is worth as
  much as the project's requests usually take (`limiter/held.rs`, a running mean of each): what an account that allows 15
  requests at once has to share is the time of its places. When every turn was worth the same, a project whose answers
  took a minute held 25 of 32 places beside one of the same weight whose answers took twelve seconds. In a
  project's line the more urgent one goes first (the pieces of a goal that does not work, then work that others wait
  for or that the gate sent back, then the rest). Each rank counts like five minutes: a small wish goes before a repair
  only when it came ten minutes earlier. After ten minutes a request stands with the control turns, each rank below
  urgent work after five more, so none is starved. With 30 seconds for a rank, as it was, priority said nothing in a line of minutes: repairs waited 212 s and
  small wishes 174 s. An audit of a project of weight 1 waited 25 s for each answer before audits went first, behind
  the builders of projects of weight 10, and held its place at the gate for as long.
- **A priority that changes** counts from the agent's next answer on (`andaime-agent/src/urgency.rs`): whoever works on
  a task goes on as urgent as the task is now. Ordinary work counts as urgent when others wait for it, when the gate
  sent it back, and when it repairs what broke for everybody. Work for a goal that does not work on main, its test
  included, goes one rank earlier until that goal works (`prove::is_missing`), and its last open piece counts as one
  that others wait for: of 117 goals 111 worked, and the pieces of the last six had waited three and a half minutes for
  each answer, in one line with four times as many others. This order holds within a project and takes nothing from the
  others.
- **An auditor's time** (450 s, 900 s where it looks at pages; `gate/audit/clock.rs`) is counted from the first word of
  an answer to the next question: what it waits in a line costs it nothing. After four times as long it ends all the
  same. The clock is the same for all who judge and for the agents who try the product.
- **Requests at once.** A 429 that says how many requests of the account may run ("already has 15 requests
  running") sets that many streams at once and leaves the start rate alone. Refused again there, somebody else has
  a place: one stream less, for some seconds. Every half minute one more than stated is tried, so a limit that
  was raised is found out.
- **Money.** The cap is the account's, for all projects together. When a provider's keys bill
  different accounts (`billing_account` on a key), each key's usage is charged to its own
  account's budget and reservation, so a capped account skips only its keys; a provider without
  explicit keys keeps its one account as before.
- **The end of a run.** Closing its view takes its requests out of every line and ends the answers
  still under way, so streams, permits and reservations are back at once, even from a session that
  hangs. The breaker does not count such an answer as the provider's fault.
- **A paused run** lets the answers under way end, and takes nothing more: a turn that still waits
  for a stream when its time comes passes it on, and waits for the run to go on.
- **A bad configuration stays with its project.** A provider that cannot be built (a malformed
  endpoint, a key no header can carry) stops only the projects whose roles name it. Key health is
  shared by all projects and is not reset when a run starts: a refused (401/403) or unpaid (402)
  key stays skipped for every project until the controller restarts, a balance check re-enables it
  (`ModelHub::retry_unpaid_for_account`), or an unpaid key's capped probe succeeds. A due probe is
  preferred once ahead of healthy siblings; a model-scoped 429 cools only the key that hit it and
  another eligible key serves; when every key is unavailable the error names the provider and the
  earliest retry without opening the provider breaker.

The Providers page and the Overview's spend read the hub, so they show the accounts when nothing
runs, too. A project's own Agents page shows the streams in use by all, and only its own line.
An account whose keys have per-key limiters (`provider/key` under `rate_scope = "key"`) shows as
their sum: streams in use and concurrency, waiting calls, start rate, requests and 429s of each
distinct limiter added up (`pages/providers.rs`, `run/models/accounts.rs`), and its rate history
adds the key limiters' minute points together (`pages/history.rs::points_of`). A legacy or
account-scope limiter keeps its own name and series; each key remains a row of its own with its
limiter, in-flight count and billing account.

### Task graph

```
waiting ──(every dependency merged)──▶ ready ──(claimed)──▶ running ──(finish)──▶ gate
   ▲                                     ▲                    ▲  │                  │
   └── re-plan                           └── reassign / park  │  └─ paused          │
                                                          sent back ◀──(a check failed)
                                                                    merged ◀──(all passed)
```

- A task has an id (`T-012`), a title, a kind (`build` or `research`), a cluster, a
  priority, its dependencies, a contract, a done-test, a file lease (`files` globs, advisory
  `reads`, hard `exclusive` scopes and its `lease_mode`), its `lease_rev`, the `actual_files`
  its commit changed, its `base_sha`, and an owner.
- **Helper tasks** (off by default, `project.helper_tasks`): a running builder or researcher gets
  one controller tool, `spawn_helper`, which adds a research child task (`TaskData.parent`,
  `spawn_depth`; no dependencies; cluster and bounded priority inherited; `exec:<id>` marker for
  replay). The store checks the caps (`max_children_per_task`, `max_open_children_per_task`,
  `max_helper_depth` 0..4, `max_helper_tasks_per_run`), rejects model-supplied `done_test` (and
  build helpers until an allow-listed source exists), requires another non-held agent of the
  cluster that is not itself blocked at a helper barrier (closing the two-parent/two-helper
  deadlock), and requires a child with files to have a lease disjoint from every ancestor and open
  sibling — including a non-research ancestor/sibling with empty `files` (the any-file lease) and
  `exclusive` scopes, while a research task with no `files` is read-only. Helpers are ordinary
  ready tasks in the parent's cluster; a research helper merges without a commit. A parent's
  `finish` (both tool pre-check and the `finish_task` transaction) is refused while any helper is
  open, and a task with open helpers cannot be replaced/split; a live parent receives a quoted,
  untrusted-framed message in its inbox when a child merges or is replaced, the fresh-session
  packet and planner/digest lines list helpers, and the watch escalates stalled helpers (paused,
  held owner, or no available agent) once per episode. Build helpers with main sync into the
  parent checkout are a later slice.
- **Leases** are one shared model (`andaime-store/src/lease.rs` and `run/lease.rs`): the
  dispatcher, feeder, gate ordering, pool balancer, resume check, digest and planner packet all
  ask the same occupancy oracle. The default run policy is `legacy`: a task's `files` is a hard
  work lease, so overlapping tasks never run at the same time (unless the holder's owner is
  paused or stopped and no live session still works on it); `exclusive` entries are additional
  hard locks (path globs or exact `resource:<name>` names), and `reads` never blocks. A folder or
  file named in brackets, such as the route `[id]`, is that name; `[a-f]*` is a pattern. Leases
  compare exact paths, directory prefixes and glob literal prefixes at path boundaries,
  erring toward waiting where a wildcard is uncertain. Under the opt-in `optimistic` policy,
  `files` is write intent: overlapping writers run in their own checkouts and the merge gate
  auto-merges or sends the second back with the conflict files; only `exclusive` scopes (and a
  serial task waiting on a writer) serialize. The legacy policy is the kill switch. On the first
  optimistic start of a run, its non-terminal serial build tasks migrate once (`lease_mode`
  becomes optimistic, `lease_rev` bumps, `files` is left untouched) and the `lease_migration.<id>`
  marker is written in the same transaction. Merge-conflict send-backs are counted separately in
  `TaskData.conflict_send_backs`; under the optimistic policy (or an explicit non-zero
  `project.max_conflict_send_backs`) conflicts and other causes hold separately at
  `max_conflict_send_backs` (default `max_send_backs`) and `max_send_backs`, and a conflict-caused
  gate event's detail starts with `merge conflict: `. Under the legacy default and
  `max_conflict_send_backs = 0` every send-back counts alike, as before. Digest and planner task
  lines show `; sent back Nx (K conflict)` when conflicts were counted.
- One answer of `finish` names every rule that the commit breaks, the pages its agent has not looked at, and what it and main
  both changed (`tools/finish/told.rs`). What takes long, the quick checks and a try of the goal, follows once nothing of
  that is left.
- At `finish`, the worker's commit reports the files actually changed (`actual_files`). A serial
  task whose commit changes a file outside its effective write intent (`files` plus `exclusive`
  paths, matched with globset) is refused and stays running until the file is reverted or moved;
  an optimistic task records an event and leaves overlap to the merge gate: its `files` are a
  forecast, which `write`, `edit`, the watchdogs, the packet and the overseer all treat as one
  (`Lease::enforced_globs`). An optimistic task without `files`, such as the machine's own, may change any; once it
  finished it stands for the files it changed, so that the gate can put it together with others. The task's
  checkout `head` is recorded as `base_sha`. `finish_task` merges the stored row's lease fields
  inside its transaction, so a lease narrowed or released while the commit ran is kept (and a
  serial commit outside the narrowed lease is refused there too).
- Lease scopes change only monotonically: `narrow_lease` replaces a list with a subset (proved
  conservatively for globs: a concrete file must match the old scope; a non-exact scope must be
  identical or under an unconstrained directory prefix) and `release_lease` removes exact
  entries, keeping at least one `files` entry on a build task. Both use compare-and-set on
  `lease_rev`, are allowed while a task is ready, waiting, running, sent back or paused and
  refused in the merge gate, and broaden only through a planner split or replacement. The plan
  master and overseer have both tools; a running builder may release only its own task's scopes;
  the owner has `task.lease` endpoints. Every change records a `lease` event and wakes the
  dispatcher and the gate.
- **Work outlives its session.** A session that ends before `finish` (parked, out of turns, its
  task split, handed back or taken) has its open changes committed and pushed to the task's branch
  before the task goes on. The next packet of that task names the files on its branch, and the
  packet of a task that replaces another names the old task's branch and what is on it. Such a task
  also carries what was first asked for: the description and the done-test of the first task of its
  line (`run/origin.rs`), for its agent and for the audit, because the planner's new descriptions
  are short. A commit
  that leaves a file of the project empty is told to the agent once, with the command that brings
  the file back. So is one that takes back what others brought in the last seven days (`git/undone.rs`,
  `run/undone.rs`): most of an earlier change's lines in a file are gone and what stood there before is there
  again, as a file copied whole from an older branch does without any conflict. The auditor reads the same
  list. What the owner wrote to an agent stays in the overseer's digest for six hours.
- **An agent that used all its turns** (`max_turns`) is free at once: that says something about the task,
  not about the agent. The next session goes on from what was pushed. The third session of one task that
  ends so holds the task, and recovery decides what becomes of it.
- **An agent that leaves a worker** (an update, a repair) has its work committed and pushed first,
  and its checkout is made again elsewhere, where it goes on at once. Up to eight of a project leave together, for saving
  the work of one can take a minute. It is told that installed packages, build results and
  files outside the checkout stayed behind. A call the move cut off is answered from its row if it
  ended, asked again if it only reads, and otherwise reported as cut off. While there is room, an
  agent at work goes to a worker with the newest version, so an update moves it once; among those,
  to the one with the fewest others at work, however many idle agents it holds.
- What the gate sent back goes to its owner, and to another agent of the cluster after three
  minutes; on the path at once, if the owner is at work on another task. A task that was held goes to an agent that
  did not work on it, if one is free.
- The dispatcher gives a ready task to an idle agent of its cluster whose worker is online,
  unless the occupancy oracle reports a hard lease conflict with a task that occupies its lease
  now. Claiming the task, giving it to the agent and writing its generation-tagged active claim
  in `task_claims` is one write (`Store::dispatch_task_leased`), so a crash leaves both or
  neither; at start-up a running task no agent holds goes back to the queue. Inside that write
  transaction the stored row's current lease and generation decide, the active claims of the
  run are re-checked with the same lease algebra (stale generations ignored), and only the
  dispatcher-owned fields are written, so a race with a lease edit or another dispatch can
  neither widen a lease nor double-claim a conflicting serial/exclusive lease. Claims are kept
  while a task runs, is in the gate or is sent back, refreshed by `narrow_lease`/`release_lease`,
  and released in the same write when the task merges, is held, is reassigned/replaced, or its
  agent is parked/released. On every startup (even while the run is paused) `resume_all`
  rebuilds/validates claims: gate and sent-back reservations hold first, then running tasks in
  dispatch order; a later task whose lease hard-conflicts is released to Ready with its agent
  idled and a `kind = "lease"` warning event. A paused or stopped owner's running task holds no
  claim while paused. The write only takes an existing idle agent with no task yet (a
  conditional update), and starting a session re-reads the agent and refuses a paused, stopped
  or moved agent, so a pause or stop landing between the dispatcher's snapshot and its claim
  never assigns a task or launches a session.
- A running task whose owner is paused or stopped holds no lease: its work is not going on,
  so other tasks may take overlapping leases meanwhile. Its task stays the agent's own with
  its checkpoint and journal; pausing at a turn boundary keeps the lease until the live
  session has ended. When the agent is resumed, the task holds its lease again and the resume
  is refused (`409`, or an error to the overseer) while another task still occupies an
  overlapping lease, so no two agents ever edit the same files. Work the gate sent back and
  work in the gate always hold their leases.
- A task that is stuck, including one still `running` under a paused, failed or stopped
  agent, can be split: the agent's session stops at once and never resumes on the task, the
  agent keeps its hold (or is idle) and no longer holds the task, and the task is held for the
  plan master's replacement pieces. A task in the merge gate, merged or replaced cannot be
  split. Reassigning a task ends only its owner's session on that task: a stale owner that is
  already working on another task keeps that session and its task.
- Carrying a session on (a resume, or work the gate sent back) checks the agent's checkout on
  its worker first; when it is gone it is checked out (or brought back from the worker's held
  folder) before the session runs, so no turns are spent on a missing workspace.
- A research task ends with its notes and goes straight to merged.
- History is events with the task id as subject.

### Repositories and git

- Each project's repository lives on the controller, a bare repository in
  `<data_dir>/repos/<project>.git`. `andaime repo import <dir>` seeds it with a git checkout's current commit.
- Workers reach it over the worker port, with the same mutual TLS:
  `https://<controller>:7301/v1/git/<project>.git`, served by `git http-backend`. A
  pre-receive hook accepts only `task/*` and `gate/*` branches. Only the controller moves
  `main`, by compare-and-swap (`git update-ref main <new> <old>`). The repository's settings bound
  what git holds in memory to pack a fetch (`pack.windowMemory`, `core.bigFileThreshold` and
  others, set by `Repos::init` at every start): after a restart every checkout fetches at the same
  moment, and with git's defaults one fetch can take gigabytes when the history holds large files.
  The service files say `OOMPolicy=continue`, so a git the system stops for want of memory fails
  alone and does not take the controller with it.
- Agents never run git plumbing. The runtime does, through the worker's internal `repo`
  tool, which models are not offered: check out the task branch in the agent's worktree,
  commit and push at `finish`, merge for the gate, and diff for the audit lens. A commit takes
  everything in the checkout but four things (`repo_left_out.rs`). Crash dumps are the memory of a
  program that crashed, told by their first bytes, never by name or size; `finish` names them, and
  one that is on main already stays. Files over 20 MB that are new or changed stay out from the
  first commit of a branch on, for a file that was pushed once is in every copy of the repository
  for ever. The worker names them with their sizes at each commit (`too_big`). The controller stops
  the agent once for them (`finish`, `prove`, `try_test`) with what to do instead, and names them
  in each later answer (`run/tools/too_big.rs`). A new program of more than 1 MB is what a build made, and is
  treated the same way. Compiled Python, `node_modules`, an editor's copies (`.orig`, `.rej`) and folders that hold a
  `CACHEDIR.TAG` stay out without a word, and what an earlier commit of the branch took of them is taken
  out: one review in ten sent work back for such files. A project that wants one says so in its
  `.gitignore` with a `!` before the name. All of these stay on the disk and are ignored in
  that checkout while they are what they are; a small sample in the same place goes in. A branch that brings more
  than 1,000 new files is stopped once at `finish`, with the folders they are in and how to take them out
  (`closing::heap`): a test's databases once landed as 8,400 small files, for the auditor sees only the start of so
  long a list. `run/shape.rs` keeps the repository easy to work in: a file of code with 800 lines or more is named in the
  packet of a task that is expected to change it, and `finish` stops once for a branch that makes such a file more than 40
  lines longer, writes a new one of that length, or brings leftovers (a hidden folder of its own at the top, a `.diff`, a
  log). The agent that calls `finish` again without a change has answered, and after two such stops a task is left in
  peace. A task that may write only the files it names is not asked to take one apart. Its git
  commands carry the worker's certificate in `-c` options, never in a config file. Workers
  that advertise `checkout_commit`/`verify_checkout` also materialize an exact commit in a
  clean throwaway checkout (`checkout_commit`, only below the workspace and never in an
  agent's folder) and report a checkout's `head`, `tree` and `clean` state
  (`verify_checkout`, and on checkout/commit/sync/merge answers); an exact commit tree is
  still computed by the controller from its own bare repository.
- A checkout's git directory is the worker's, not the agent's: `<hash>.git`, the hash being
  SHA-256 of the work tree's full path, in `<data_dir>/git-dirs/agents/<agent>/` for a work
  tree in `<workspace>/agents/<agent>/` and in `<data_dir>/git-dirs/` for any other. Every git
  command names both (`--git-dir`, `--work-tree`), so nothing the agent writes in its folder (a
  `.git` folder, file or link, hooks, configuration) is read, and hooks, fsmonitor, attributes
  files, submodules, credential helpers, signing and every protocol but the controller's are off
  on the command line. No other configuration is read: no system or global file
  (`GIT_CONFIG_NOSYSTEM`, `GIT_CONFIG_GLOBAL=/dev/null`, `GIT_ATTR_NOSYSTEM`), and `HOME` is
  `/dev/null`. The git directory itself must hold only what the worker's git writes there,
  checked at the start of each call: no `commondir`, alternates or grafts, and in its `config`
  only the format, the one `origin` (a project's URL on the controller) and branches' upstreams,
  so no filter, driver, include or other URL. The work tree gets a `.git` file pointing at the
  git directory, so an agent's read-only git works: in a sandboxed agent's checkout it names the
  path in the container (`gitdir: /run/andaime-git/<hash>.git`), never a path of the worker.
  Git's output is read as it comes and capped (64 MiB; a diff's patch at what it shows): past
  the cap git is killed.
- **A new git directory comes from the worker's store of the project** (`repo_store.rs`), not from
  the controller: one bare repository per project in `<data_dir>/git-stores/`, which no sandbox
  mounts. The call brings the store up to date (one fetch at a time; whoever waited takes what that
  fetch brought), links its packs into the new git directory and copies its branches. That is all
  there was when the call asked, so nothing more is fetched; only when the store could not be
  brought up to date does the git directory fetch for itself. Ten checkouts of a repository of 100 MB took 1.05 GB
  over the wire before, and take 4 KB now. A store that is broken is made anew, a pack that cannot
  be linked is copied, and without a store the whole repository is fetched. Small packs are folded
  when there are many. The controller's regular question for finished tasks (`task_checkouts`) also
  removes stores that no checkout was made from for three days (an hour on a disk that is nearly
  full), and any after two weeks, so that what left the history leaves the disk.
- **A checkout is held while git runs on it.** Git goes to its work tree by name: it turns
  `--work-tree` back into a path (even `/proc/self/fd/<n>`) and changes into it. An agent's
  processes can rename what is in its folder, so a folder swapped for a link between a check
  and git would make git commit the worker's data directory, or check a branch out into it.
  On Linux a checkout in an agent's folder (or any of a call confined to one) is therefore
  moved for the length of the call to `<workspace>/.andaime-held/<hash>`, which no sandbox
  mounts, and git is given that path: the folder is opened from the workspace down following
  no link, moved from the folder so opened, and must be the same folder (device and inode)
  after the move and before and after every git command; it goes back when the call ends. A
  sidecar file beside it in `.andaime-held` records the folder it belongs to, is fsynced (and
  its folder too) before the checkout moves, so a checkout a crashed call (or a failed move
  back) left held goes back at the worker's next start (after containers are reset) and before
  any of the agent's tool calls (off the runtime thread): never through a link, never over an
  occupied folder (which is logged and left held). A restore holds the checkout's claims lock
  across its move, so a concurrent repo call on that checkout waits for it instead of failing
  `ResourceBusy`, and only one restore per workspace runs at a time. A process in the container
  whose folder is inside it cannot follow it out: `..` fails once a folder leaves a bind mount.
  Other systems run no sandboxes and use the path as it is.

### Merge gate

One committer moves main per project, and nothing lands that was not checked as it lands. Every try
is a durable `gate_attempt` row with its own immutable checkout
(`gate-attempts/<project>/<entry>.<attempt>.<ulid>`), gate branch
(`gate/<task>.<entry>.<attempt>.<ulid>`), attempt number, plan fingerprint and environment tag (the
worker, boot id, OS/arch and shell environment; a reboot changes it and supersedes the attempt with
a new number). The runner never moves main or writes terminal rows.

1. Merge `task/<id>` into main in the attempt's checkout and push it as the attempt's gate branch
   (a fresh, unguessable name, so nobody can push it first). Work that builds on other waiting work is
   merged onto that (see *Work on waiting work*). A conflict sends the task back with
   the files only when the conflict's base is still main; a conflict on a stale base supersedes
   the attempt and retries. The controller does not take the worker's word for the merge: in its
   own repository the commit must be the pushed branch's head, with main and the task branch's
   head as its parents. JSON files that git cannot merge by line are merged by key, in every merge
   the worker makes (`json_merge.rs`): texts and settings that two tasks add at the same place do not
   conflict, two different changes of one value do. That main moves meanwhile changes nothing for an attempt as long as main
   still has the commit it was built on: what passed lands in a batch. Without batches the attempt
   is superseded (a sibling landing of this run does not count towards the external-move hold; an
   external move does).
2. On a worker that reports `verify_checkout`, prove the attempt checkout is the merge commit's
   tree (computed by the controller from its own repository) and clean; the verify exec id
   carries the environment tag so a rebooted worker cannot replay an old proof. A mismatch
   breaks the attempt and runs no check. With the check cache on, a fresh toolchain probe runs
   in the attempt checkout before the checks so its digest joins the environment tag and cache
   key. Then run the project's checks in order (`[[project.checks]]`, each a command and a
   timeout), then the task's done-test; a cacheable check (all of them when `cache = "run"`,
   unless it sets `cache = "off"`), the task done-test and the project done-test each check the
   verified cache for an exact key hit first. A command runs once on a tree: a check with the
   same command (trimmed) as the task's done-test or the project's answers for that as well, and
   gives main's verdict when it is the project's. The gate does not read inside a command; it
   logs at start when a check seems to run the project's done-test under another command. The
   first failure sends the task back with the check's name, its exit code and a bounded report
   made from the whole output: the lines that name a failure, what comes right before the first of
   them (a script may sum up after it has told what it found), what follows it and the end,
   without the lines that say something passed. Before the task is blamed for a check,
   the same check runs on the base. It need not when main's recorded verdict or the cache answers for
   it, or when that check passed on that very tree in an attempt or a batch of the last day, with the
   same command, image and environment (`gate/baseline.rs`): so a main that was checked as it landed
   is known good. For a check that ran out of its time, or a short one in which a program says that it waited in vain, none of
   that answers: main itself has to do it in time, on the same worker and now. If it does not, though it passed before, the worker is at fault: the
   entry stays in the gate, uncharged, and that worker rests (`gate/rest.rs`), for five minutes the first
   time and twice as long with each fault soon after, up to an hour. One that fails there too leaves the entry in the gate, retried after a pause that doubles from one
   minute to 30 until main moves. If the audit has its reasons by then, they go back with the
   failed check, so the agent hears everything at once. Test counts are parsed when the output
   has them; a done-test whose counts show no test run, or a failed one, fails even when it exits
   0. Passing checks record their measured wall time in `GateCheck.duration_ms` and a cached pass records
   `cached: true` without a shell run. A done-test that is not valid shell (a quote that never
   closes, or the shell's own word for it) is a fault of the packet: the task goes back
   uncharged, in the first case before any attempt.
   When the audit sends the work back while the checks run, the task goes back at once and the checks
   go on in their place. What fails in them is added to the reason and told the agent that is at work
   on it. They are stopped when a new version of the task is in the gate.
   A check that takes minutes, by what its last runs took (`pace::slow`), comes last and waits for the
   audit: it begins once the work is approved, and for work that goes back it does not run at all.
3. The audit lens reads the task packet and the diff, and files only in its workspace, and
   answers `verdict`: approve, or send back with reasons. From the second round on it gets the points
   of its earlier rounds (`gate/rounds.rs`) and is asked two things only: is each of them mended, and is
   something in the change dangerous. Whatever else it sees it says as a remark, which the agent reads
   and which sends nothing back. On workers that report
   `checkout_commit` and `verify_checkout` its workspace is a dedicated clean checkout of the
   exact merge commit in `gate-audit/<project>/<entry>.<attempt>` (re-materialized and verified
   for each audit attempt, with the verify exec id environment-tagged), separate from the
   attempt checkout the checks and done-test write into; older workers keep auditing in the
   attempt checkout. The workspace must resolve from a successful `pwd` to that checkout's
   absolute path: an error, a relative path or another directory makes the audit end without a
   verdict (never with unrestricted paths), and a path-rule error fails closed the same way.
   Only when no audit model is configured does a change merge on its checks alone. While one is
   configured but cannot be used (its budget for the day is spent) no attempt starts, and one
   that finds out during its audit ends, so none keeps a worker until the next day. An audit
   that ends without a verdict (out of turns, parked, no workspace) is done again once; then the
   entry is held. One whose worker leaves (an update, a drain) ends there, and the attempt goes on
   on another worker without counting it. An approval is stored with the digest of what the auditor was shown (the task
   branch's head, the packet, the diff against main and the checks) in the attempt's `audit`
   check. A later attempt of the entry with the same digest takes it over; anything else is
   audited anew.
4. An attempt that passed is **ready**. If main is still where it was built on, it lands as it is.
   Otherwise it lands in the next batch (below). The committer lands under the run's landing lock,
   which also serializes pause writes with landings: either pause is recorded first (no landing
   follows) or a landing writes its books before pause returns. It re-verifies the attempt, gate
   entry, task, plan fingerprint, task branch head and candidate; if main is still the candidate's
   base it compare-and-swaps main and writes the gate, task, test sample and main verdict in one
   strict conditional transaction. If the candidate is already on main (crash after CAS), it writes
   only the books and records main's verdict only when it matches the current main. Otherwise it
   supersedes the attempt (sibling or external move) and the entry retries with a new attempt
   number, dir, branch and exec ids; a terminal entry deletes its task branch and gate branches.
   Ready attempts land in this order: most lost to siblings, then priority, then longest ready. A
   landing of research documents, which needs no attempt, moves main with the same compare-and-swap
   and counts as a sibling's for the attempts that lose main to it.

**Work on waiting work** (`gate/below.rs`, with a landing lane). A task that builds on another one in the
gate (`TaskData::builds_on`) is merged onto that one's branch, checked and audited there at once, after
the entries that wait for nobody, and lands after it. What was found holds as long as the lower
one waits as it was, and after that once it is on main. When the lower one goes back, the result of the
upper one is void (`below_moved`), and it is checked again when the lower one is there again. A
check that fails on the lower work by itself blames nobody (`below_fails`): the upper one waits until
that changed. A conflict with the lower work goes back at once.

How many attempts are checked at once is the smaller of `gate_parallelism` and what the eligible
workers have room for: each connected, non-draining worker with the `repo` tool (and ready gate
sandboxes when `[sandbox] enabled`), minus `exclude_workers`, checks up to `gate_per_worker` (1 to
16, 1 by default) at a time, each in a checkout of its own. That same count of gate-capable
workers caps the gate's effective concurrency in flow and saturation (feeder, pool, planner
packet), the Overview's `cap_effective` and gate health (`gate_no_worker`). The free worker with
the fewest attempts gets the next one, and of these the one
whose processors have the least to do. One with more than one and a half times as much to run as it can
gets nothing new, and one that just got a check gets no other for a minute and a half, unless it has
little to do: that is how long a check needs to show in its load. Checks that share too few processors
do not end sooner together, and tests in them run out of their time. A group takes half
of those places, for its checks are the long ones, and goes to a worker that checks no other group; a
second one goes there only where both fit. More than one
is worth it on a machine whose cores a single run of the checks leaves idle.

**Failures by chance** (`run/gate/chance.rs`). A check that fails with a task's change and passes on
main alone is the task's doing, unless every test that failed also failed with another task's change
in the last 12 hours, or is known to fail by chance. Such a check runs once more, in a fresh checkout
of the very same files. If it passes, the task goes on and its check says so. If it fails again, the task goes back as
ever, with the word that it was no accident. When only some of the failed tests are such ones, there
is no second run, but the agent hears which of them may not be its own, and gets what the output says
of those that are. That is so where a second run takes all of the check. Where it takes
only the files that failed (below), it costs seconds, and a change that goes back costs its agent an hour: there a
failure that nobody else had is tried again too, unless the change wrote in one of these files itself. A test that failed three
second runs and passed fewer than one in four is not run again where that takes all of the check: many changes break the same rule of
the project. Where only its file runs, it is: main is asked for that file alone and may pass it for that reason, so the change
is asked the same. Seen live: two tests that need more time than a full worker leaves them failed in half of all runs of a long
check, main passed them by themselves, and for three hours every group in turn took the blame. A group's second run is made even
when a member wrote in one of the files, for it tells what is that member's and what is nobody's. When all that is left the second
time holds nobody up (main fails it too, or it is in repair, both below), the change goes on. A test that others failed too gets a
third such run before main is asked: main runs next on the same worker, where everything is at hand by then, and some tests pass
only in so quick a run. What second runs showed is kept for three days (`chance.<project>` in `meta`). A batch's
checks follow the same rule.

**Only the test files that failed run again** (`run/gate/again.rs`). A second run, and the run on main that
says whether the change is to blame, need no more than the tests that failed. Which those are stands in
`CHECK_ONLY`, a space between the files, such as `CHECK_ONLY='tests/test_a.py tests/test_b.py'`: a check
that knows it runs those and leaves out the other tests, and nothing that is no test. Whether it knows it is
seen from its text: its command, or a script of the project that the command names, mentions `CHECK_ONLY` on
the commit that is checked. All of it runs, as without this, when it does not, when a failure names no file
of that commit, when the output was cut, when the check ran out of its time, and with more than 24 files.
Such a check has to go on after a failure and name every one: what one that stops at the first has not come to
would not run the second time either. Main does not fail a test file that it does not have, so it is not asked about one.
Where the output was cut or too many files failed, main runs six of them first, none that is known to fail by chance: if it
passes those, the change is to blame whatever else failed, and only otherwise all of the check runs there. What main did with a part
of a check is remembered for that part alone; what it did with all of it answers for each part. The quick
checks at `finish` ask main in the same way, and a test that fails there as well is not held against the agent.

A check that ran out of its time before any test failed runs once more too, whether or not that
happened to others: on a crowded worker it takes several times as long, and that is not the change's
doing. If it runs out of its time again, main is asked on the same worker, and only if that is through in
time does the change make it hang and go back. So that it seldom
comes to that, the containers of gate checkouts weigh about four times an agent's on a worker's
processors (`--cpu-shares`, `GATE_SHARES`): work that is done goes before work that is being done,
and before what agents try out in checkouts of their own (`preflight/`).

A test can fail so often that it does twice in a row, and then the word "no accident" would be
wrong. So when everything that failed the second time also failed with the work of three or more
other tasks in those 12 hours, or when the two runs have no failed test in common (what a change
breaks fails each time, tests that race for a folder or a port fail in turns), nobody is blamed: the
task stays in the gate, uncharged, and is checked again a moment later (its attempt ends
`superseded`, cause `everybodys_tests`). After two such attempts the task goes back all the same, told how often
these tests failed with it: a change that truly breaks them does not wait for ever. A batch that
fails so ends without looking for one at fault, and its members stay ready.

**Repairs** (`run/gate/repair.rs`). A test that failed and passed on the very same files twice, or once
and also failed with the work of two others in the last 12 hours, fails by chance. The machine makes one task of
all such tests, at the priority of outcomes, with what each said last. Two such tasks are worked on at once. One that is
finished and waits for the gate takes neither place, so that what fails since then does not wait for it; five are open at most.
While one is open, for a day at most, a check on which nothing but its tests failed counts as passed: no
second run, no run on main alone, and the check's detail names the tests and the task. A test that
fails by chance can also be broken, so this holds only where chance is the likely answer: the test
passed at least as many second runs as it failed, and it says what it said on one of the last three
occasions that proved to be chance (three in five of the words are the same; numbers do not count).
After five times in a row the check runs again, to see that it is still so. Before that rule
five such tests took three quarters of the gate's time. What a change really breaks in those tests shows
at the latest when the repair cannot pass them: its own check has to, and there none of this applies.
Twenty minutes after it landed, when no check runs the old tests any more, what was known of them is
forgotten. A test that fails by chance again gets another task, three in all; then, and for tests that
fail with everybody's work but were never seen to pass, the overseer is asked, once a day for each.
A whole check that ran out of its time with nothing failed and then passed on the same files stands in the same book, as
`HANGS: <check>` with its last lines, which say what still ran. The second time it gets a task too: to find the test that
waits, and to give each test a limit of its own.

**What main fails too.** When a check fails with a change and on main by itself, the tests that main failed
are noted with what they said. A change that fails nothing else, and in the same words or in the same case of that test (a check
shows a piece of a long report, and seldom the same one), is no worse than main:
it goes on, alone or in a group, and the next ones with it, without asking main each time. After five in a
row main is asked again. The tests are repaired as above, at once and also when they were never seen to pass, and three passes of
their check in a row end it. Four things keep that narrow: only named tests count, never a check that ran out
of its time or a build that broke; a day after main was first seen to fail a test, it holds everybody up; a
check that is also what proves the task done has to pass; and so has a repair, which goes back with the word
that its tests still fail. No such check is remembered as passed, so main is never taken for green. A change that
fails a test of its own beside main's goes back with that one named, and a group with either of them is parted: the
repair goes alone, or whoever the failing test points at, and the others land. Seen live:
three tests that measure their own speed failed on main in seven runs of nine. Each change cost three runs of
twenty minutes and then waited for another main, which seldom came, for the repairs waited too.

**The pace of the checks** (`run/pace.rs`). A check grows with every test somebody adds, everybody
waits for it twice, and each agent knows one run of it. So the gate notes how long each check took
that passed at its first try, and the lines of its output that name the longest times
(`pace.<project>` in `meta`). One that takes four minutes or more in the middle of its last runs (six at least)
becomes one task, with those lines: do once what several parts do each, split what is longest, stop
waiting, and check no less. When that task is over the check is measured anew. After three tasks it
rests for twelve hours and is then asked about again, now with what was tried before and what its
slowest parts have in common: three repairs of single parts seldom reach the cause they share. A check that
does not know `CHECK_ONLY` is asked for that as well, and one that left greedy programs running is told which. Seen
live: tests ended the program they had started and not the server that one had started. Two or three such
servers took a third of the processors of each run, and up to 5 GB each. No model is asked.

**Crowded files** (`gate/crowded.rs`). Every conflict that goes back, or with which a member falls out of a
batch, is noted for each of its files (`crowded.<project>` in `meta`), once an hour for a task and a file. A
file that was in four or more within a day becomes one task: move its areas into files of their own, in
small steps that land one by one, with the old names kept as thin forwards while others work on it. Files
that are nearly always in conflict together are one task that names them all; while one of them is taken
apart, the others wait to see how. Up to three such tasks are open at a time, and none for the same file
within three days, unless it is in as many conflicts as before: then there is the next one after eight hours. They go
before other work, right after the repair of what broke. No model is asked.

**The landing lane** (`gate_batch_size` above 1). Checks take minutes, and tasks finish faster than
that. If every landing made the others start over, most runs of the checks would be thrown away. So
an attempt's result holds: its task fits with main as it was. What is still open is whether the
ready ones fit with each other and with what landed since, and one run of the checks answers that
for all of them. In one batch, several ready attempts are merged one onto the other on main as it is
now, checked once together and landed with one move of main. It takes the next free slot, and the
other slots go on with new tasks beside it. A batch takes as many as there were changes to one at
fault within the last six hours (six as long as little is known), at most `gate_batch_size`: larger
ones nearly always have somebody at fault in them.

- Batches are checked side by side, as many as the workers have room for (eight at most), each on
  main as it is when it starts. None of them depends on how another one ends. The first one, a full
  one and a part of one that failed take the next free slot, any other only a slot nobody else needs.
- What passed while another batch or research documents landed is carried: all of that is merged
  together onto main as it is now, and only the short checks run on it. The long ones it had pass
  already. What came together this way is in the main that the next batches are checked on in full; if
  it does not fit, main fails there by itself and is mended. So something is carried only while the
  gate has more work that is checked after it, and else is checked in full. After a restart nothing
  counts as carried. While something is carried, another batch that passed waits with landing, and is
  carried next: else what is carried would begin again whenever another one lands.
- A batch that fails the checks is parted, and both parts are checked at once, until the one at fault
  is found. If the lines of the output that name the failure speak clearly of one member's files
  (`gate/guess.rs`), that one is parted off at once, else each part is a half. Only the one that fails
  alone goes back, told what its work does not fit with, and to merge main first. Nobody else loses
  anything. When every part passes, it is what they do together that fails: the part that passes last
  waits for the others and is checked in full on the main that has them (`gate/parting.rs`).
- **A part runs only what failed for its group** (`gate/parts.rs`). The group's run says of all other tests that they
  pass with everybody's work, so of a long check a part runs the test files that failed, and what comes after it in
  full: two minutes instead of a quarter of an hour. It needs a check that can run a part of its tests, a failure
  that names its files, and a run that came to its end: what the check shows of its tests is compared with the last run
  that passed, for one that stops at the first failure says nothing of the rest. A group that broke something that
  works for a customer had passed all checks, so its parts are only tried on that. As with what is carried, the next
  group checks main in full, and without other work a part is checked in full itself.
- **What takes long runs once for the group** (`gate/groups.rs`). An attempt leaves the checks that may
  take over five minutes, and the project's done-test, to the batch it lands with. What it runs itself
  says quickly whether the task is any good: the merge, the short checks, its done-test and the audit. A
  check it left is `queued` and says so, and such an attempt never lands without a batch, not even alone
  on the main it was checked on. Fewer than half a batch waits up to four minutes for others that are
  being checked. Where groups are already running and what waits for its first look would fill the places
  that are left, one that is not full waits up to ten minutes: a first look takes three minutes and a
  group half an hour, and what passes the look makes the group larger. And while anything waits for its first look,
  groups take only half of all places, full or not, unless one is urgent: the parts of groups that failed are small,
  and with all places theirs, whatever followed was as small. The same goes where the project's own checks
  are short and something works for a customer: trying that takes as long. Then one that is not full also waits up to four
  minutes while all places for such trials are taken. The more groups find somebody at
  fault, the smaller they get, down to one task each. They never stop: an attempt that ran the long check
  itself would hold a place as long as a group does, and its task would need the same check again to land.
- **A worker with room checks more than the settings say** (`gate/scheduler/room.rs`, `places`). While something waits and a
  worker has less to run than 60 % of what it can, a run gets one place more each minute, up to twice as many as
  `gate_parallelism`: only after that time a worker's load shows what was begun on it.
- **What main fails too holds nobody up, and nothing else gets by with it** (`gate/chance/main_too.rs`). A file that fails on
  other cases when it runs by itself is not excused because main fails it by itself. Then main runs all of the check,
  once: if it passes, the change is at fault, and if it fails as the change did, nothing holds that up. Each way in
  which main failed a file is remembered until the file is repaired. What a long report shows of a
  group's own failures is the group's, though more may have failed than there is room for. The repair of such a test goes
  before all other work, as that of an outcome that broke does (`run/first.rs`).
- **What failed lately goes first** (`gate/lately.rs`). It is mostly the same few test files that catch a change: in five
  hours a long check of a thousand of them failed in 13, and each time a group ran all of it to hear that. So the files
  in which a long check failed with a change at fault, and passed on main, are kept for a day (`lately.<project>` in
  `meta`). A change whose auditor approved it runs up to eight of them by itself before it is ready, and a group with a
  member that did not runs them before all the rest. A change at fault goes back then, and no group is as small for it.
  Of the files that failed together two are enough: what breaks the start of a product fails sixty.
  Whatever else comes of it says nothing: the group still runs the whole check, also where main fails the same files.
  Only a check that can run a part of its tests does this (`CHECK_ONLY`).
- A member git cannot merge leaves the batch, and the merging goes on where it is: with the members
  after it, and with the next one that is ready in its place (`gate/left_out.rs`). The batch keeps who
  left it, in which files, and with whose work they conflict. Who conflicts with members before it leads a
  batch once main moved; who conflicts with main alone goes back with the files.
- Who waits for its turn hears of a conflict with main as soon as main has it, once for each task
  (`gate/clash.rs`): the controller asks git in its own repository, where main changed a file that the
  change has too.
- If main fails the check by itself, nobody is at fault. The overseer is told once, and the lane
  waits (one minute, doubling to 30) until main moves or something new is ready: that may be the
  repair, so it goes first. Until then no batch is started beside another, and the parts of one that
  failed wait.
- When main moves under a batch (someone pushed), it is built again; after several such moves in
  a row the overseer is told.
- A batch that ends for a non-task fault (`worker_gone`, `infra`, `worker_fault`,
  `worker_lost_checkout`, `everybodys_tests`, or an environment fault classified as `infra`) counts
  once toward each member attempt's consecutive non-task failure streak, never charging the task's
  send-backs. Below `HOLD_AFTER` (five) the members stay ready and are checked together again after
  the backoff; at five each member's entry is held for the overseer like any other bounded fault.
  A pooled single attempt whose landing is superseded for a bounded fault gets the same bound.
- What is ready lands by priority, then by how long it is ready. Files may overlap: git and the
  combined checks decide. A declared exclusive resource keeps two members apart.

When the done-test a task's attempt runs is the project's, its verdict is recorded with the
merge's commit: it is main's verdict once the merge lands (see *A run's life* above).

Every step is an exec with a stable id (`gate.<task>.<entry>.<attempt>.<step>`), stored before it
is sent, so a restarted controller asks for the same execs and the worker's journal answers
those that ran. A check's id carries a fingerprint of its command, so a changed check runs
again; when the worker reports a boot id, check, done-test, project done-test, verify and settle
checkout ids also carry `.e<env tag>` derived from the worker, its boot id, OS/arch, shell
environment and (when the cache probe ran) the toolchain digest, so a worker process restart or
a toolchain change cannot be answered with an old pass or clean-checkout proof. The toolchain
probe is the only deliberately non-deterministic exec id (`probe-<fingerprint>-<ulid>`): a
journal replay would hide the very change the probe exists to see. Each audit has its own
number, since an audit is always done from its start. The bare repositories fsync refs and
objects (`core.fsync=all`), as durable as the store.

The scheduler's pass runs when an attempt ends, when the queue, a task, the plan or the run
changes (at most four times a second), when another set of workers can host the gate, and at its
next deadline: a back-off, a clean-up, or five seconds after an entry found no room on a worker.
What agents say wakes nothing. A pass reads the open tasks only, reads a waiting branch once for
each main, and settles only after something changed.

When the run is paused (`runs.paused`) the gate starts no attempt, check, audit, CAS or settle:
active attempts stop at their next boundary and resume with the same dirs, branches and exec
ids. A worker that drains or goes away loses only its own attempt (`worker_gone`): open execs of
that attempt are abandoned, its exact gate branch is deleted and the entry is claimed again on
another eligible worker with a new attempt number. One that only went silent (`Hub::away`: too much
to do, so no heartbeat for a minute or two) is waited for up to 240 s after its last word: it comes
back with its checks still running, and those of many minutes are not begun again. Nothing new
goes there meanwhile. The scheduler cleans terminal attempt and
audit directories after a grace (`clean_gate` on workers advertising `gate_cleanup`) across all
runs of the project, filtering to eligible cleanup-capable workers and cooling down failed rows
so stuck rows cannot starve healthy ones (a path the worker refuses for good leaves the queue with
one warning), and runs one final pass once the run settles done so the last attempts and the
settle checkout are not left behind; it sweeps orphan gate branches
that no active attempt owns and cleans the legacy `gate/<project>` checkout once. The worker's
own `sweep_gate_dirs` is not run by age at startup (it cannot tell active checkouts apart) and
remains an explicit operator path. Settling runs only with no open entry, active attempt or
running attempt task: the check of main uses its own `gate-main/<project>/<run>.<round>.<ulid>` checkout (a legacy
stored check without a directory bumps its round; exec ids are `settle.<run>.<commit>.<round>.*`
with an environment-tagged checkout step). With the check cache off, a stored verdict for the
current main is reused without a worker call; with it on, the checkout and a fresh toolchain
probe run and the recorded `MainTest.env` digest must match the environment before reuse. The
final “declare done” re-acquires the landing lock and re-verifies pause, main, open work and
the verdict for that exact commit.

A task sent back goes to its owner with the reason, which continues on the same branch. The
newest reason is told whole if it is short, else by its telling lines; each earlier one is a line. An
entry that cannot get through is **held** so the queue moves on: a send-back that reaches
`max_send_backs` (3), five non-task gate faults in a row (any of `infra`, `env_*`,
`worker_fault`, `worker_lost_checkout`, `worker_gone`, `audit_unavailable` or
`everybodys_tests`; never charged to the task's send-backs), five external moves of main (sibling
gate landings do not count), or two audits without a verdict. A configured check that fails on main
itself (`baseline_red_main`) is never held or charged as the task's: the entry keeps waiting on
main with a doubling backoff, and after five tries on the same main the owner is told again that
main itself needs repair. The entry ends unmerged with its true cause, its task is
paused with the reason, which stays in its record (`TaskData::held_for`) when it is handed out again,
and the overseer is told why; the owner hands the task on (reassign) or splits it (the
overseer splits it through `split_task`), and it comes back to the gate when it is finished
again.

Under the optimistic lease model, gate admission treats hard conflicts and active gate attempts
as blocking but allows optimistic write overlap with non-gate running writers; the check and
audit bind to the immutable merge commit/tree and the writer's later gate reconciles the merge,
so dispatch and the gate no longer deadlock each other. Parallel claims are clamped to what the
eligible workers have room for, head-of-line blocking is bounded to one true waiter (never a
transitive broad-glob closure; an entry that attempts alone have kept out for ten minutes keeps
its turn).
Workers that return deterministic merge/checkout faults cool down before new claims. No-op and
already-merged task branches are classified before/inside the gate instead of looping into
holds. Flow control (`run/flow.rs`) snapshots every task state and live-idle agents; the feeder
stops adding work when gate WIP/queue or cluster WIP is saturated, planner requests are
structured/budgeted and default Fill tasks to `improve`, dispatch defers build work past gate
WIP, and pool/scale demand counts gate/waiting work. In a run with outcomes, `run/seats.rs` looks every minute
how many agents work, how many are free and why: what is being done, and what the goals wait for that nobody works on
(the first test, the first slice, goals they need). More than half free for 30 minutes, with outcomes open and more to
build or to judge, is a fault (`idle_no_work`), over only after ten minutes without it. Run health (`overview::RunHealth`) is
derived from durable gate/agent/task state and surfaced in status, overview, desk, watch and the
overseer digest; desk status cards expire or close when live facts contradict them. When nothing landed for an hour and
six groups or more failed since, that is a standstill (`gate_standstill`, bad after two hours), and it names the tests
that most of them failed on: such a test is hardly the fault of each change, and the overseer sees to it that one task
repairs it. A provider that has all the places it allows in use is the pace there is, said on the panel and nowhere
else; an agent whose call is open is at work, however long it takes; and in a paused run everybody rests with their
tasks.

### Oversight

- **Rules in code**, on every turn: the same tool error three times, no new passing test and
  no file change for 20 minutes and at least ten turns, the same edit undone three times, writes
  outside the lease.
- **Watchdogs** wake only when a rule flags an agent: up to three votes on the control
  provider's fast model, each with one lens (progress, scope, safety), reading the agent's
  status block and a digest of its recent turns. Two are asked in parallel and the third only
  when they do not agree. Two votes to pause pause the agent and
  escalate to the overseer. Watchdogs only pause and flag.
- **Budget.** The control provider is paid. `[budget.<provider>]` caps the dollars its account
  spends per UTC day (every provider of the account, each at its own prices): $2 warns, $5 is
  the cap. Every request on the account is admitted first: past the cap it is refused before it
  is sent, so a session that started under the cap stops there too. Masters then move to the
  worker model, behind the workers; watchdog votes are lost, so the rules alone pause; the
  overseer's review ends and reviews wait for the next day, with an event saying so. Each
  admitted request reserves the most it can cost until it ends, so requests in flight together
  pass the cap by at most one request's reservation (cents).
- **What the budget counts.** Andaime's own spend, priced from the usage each response reports;
  never the account balance, because the account is shared with other users. Every attempt that
  was sent is booked exactly once, by whoever saw it end: the session (or the watchdog vote, the
  audit) books an answer whose stream reached it, the limiter's usage sink (the budget) books an
  attempt that failed before its output, or that the caller dropped while it was out. An attempt
  that reported no usage is booked at its `Ceiling`, the most it can have cost: every prompt byte
  a token (byte-level tokenizers give each token at least one byte) plus the chat template's
  framing, all at the cache-miss price, and the output that arrived, or the request's whole
  `max_tokens` when the answer was cut short (a broken stream, a runaway, an abort), since the
  server may have gone on writing it. An estimate can therefore only count high. An attempt
  refused before it ran (an error status such as a 429, no connection) is not billed and books
  nothing. Budgeted requests always carry a `max_tokens` (the provider's, if the caller set none),
  so the ceiling holds. Tests prove it end to end against a fake provider over HTTP
  (`crates/andaime-controller/tests/budget/`): a recorded streamed answer books exactly its
  priced usage into the budget, `usage_daily` and `usage_by_role`; a 429, a stream cut before
  output, one cut after output, an abort mid-answer and a non-streamed body each book once, at
  their ceiling where they reported nothing.
- **The account balance is a floor alarm.** If the budget names a `balance_url`, the balance is
  read at the controller's start and once a UTC day. It is shown as the account's balance, shared with other
  users (`balance_shared: true` in the API), never as Andaime's spend: it is never compared with
  the spend and no spend is inferred from its drops. Below `balance_floor` ($15 unless set; 0
  turns it off) one warning event says "the <provider> account's balance is below $<floor>"
  (linking to Providers), the Overview lists it first under "Needs you" while it lasts,
  and `andaime status` ends with a warning line.
- **Usage per role.** Every request is also counted under the role that sent it
  (`UsageRole`: overseer, desk, plan, audit, research, build, dispatch, watchdog, worker, summary),
  in the store's `usage_by_role` beside `usage_daily`, in the same write, so a day's rows per
  role add up to its rows per provider and model. A session books its turns under its agent's
  role (a builder is a worker, an auditor and the gate's audit are the audit master's) and its
  compaction summaries as `summary`; watchdog votes book as `watchdog`. The attempts the limiter
  retries never reach the caller, so each request starts inside a `booked_to(role)` scope (a
  Tokio task-local) that the limiter's usage sink reads; one started outside any scope books as
  `unattributed`, as does what was counted before the table existed. The budget reads only
  `usage_daily`. `andaime status`, `/api/status` and `/api/providers` show today's rows per role,
  priced where the provider has prices.
- **Usage per project.** And under the project it was made for, in `usage_by_project`, in the same
  write: the share a request was made on names it (a Tokio task-local as well, so attempts nobody
  saw count too). A request no project made is in no row of it. `/api/providers` shows today's sums
  as `usage_by_project`, and each account's streams per project as `shares`. No cap reads it.
- **Usage per key.** And under the provider key that served it, with that key's billing account,
  in `usage_by_key`, in the same write as the other tables (so their sums stay identical). A
  provider's pool names the key on the session's `Caller` when an attempt succeeds, and the
  limiter's usage sink carries the key of every failed or dropped attempt; a provider without
  explicit keys books with no key. The budget charges each key's usage to that key's
  `billing_account` (prices from its provider) and records the account in `usage_by_key`; a key
  on an unbudgeted account is stored there and never charged to another key's budget. On a
  restart the budget reads today's spend per account from `usage_by_key`, falling back to the
  provider's account for empty-key rows (legacy providers and rows counted before V25).

### The Overview

The page is what the owner looks at first, so it says only what they need (`panel/src/overview.ts`): one
line on what goes on now (`now-model.ts`), one on how many agents work, how many are free and why (`seats`), the mesh as the stage, whose numbers are its legend, and three
cards: "What works" (how many outcomes, and the one worked on with its steps), "Needs you" (the owner's
desk, below) and "Newest pages". Everything else (each outcome with its last try, tests, speed, reviews,
what the machine handled by itself) is under "Details", folded until it is opened; the browser remembers
it. A cluster shows under the mesh once it is picked there.

All of it is of the page's own project, but for what concerns every project: a worker, a token, an
update, the spend of the accounts. An event about a worker is the machine's, never a project's own,
even when a project has the worker's id (`w-01` is valid in both): worker ids are left unclassified
by the store's subject lookup and stay out of a project member's own lists.

"Newest pages" are the pictures the agents' own page check took (`look`; `run::shots`): each page of the
project once, as it looked when an agent last looked at it, at most six. They are read from the run's
latest 5,000 calls, at most every 15 s, and sent as the Overview's `shots` to those who may read agents.

### All work

`/all` shows every project a person may see at once (`panel/src/all.ts`; it is in the navigation from two projects on).
At the top how many agents are at work, what is finished today and how much needs the owner; then the full mesh, a row for
each project (`views/work-rows.ts`), and what needs the owner in any of them, with the same cards and calls as on the
project's own page. Rows keep their places for a while, so that nobody clicks on one that just moved.

- **The mesh** is the Overview's (`views/mesh-stage.ts`, `mesh.ts`: `layoutProjects`), with a band and an overseer for each
  project and the workers, which all of them share, once. Agents without work are small and quiet; a project that rests
  has only such ones. Pointing at a project makes the others step back. A dot says who it is under the pointer, on the
  keyboard (the mesh is one stop; arrows go from dot to dot) and after a tap (`views/mesh-tip.ts`); then it opens the agent
  in its own project. A worker fills up as it gets busy. While nobody sees the tab, nothing is drawn.
- **The feed** (`pages/all.rs`) sends the whole page once (`all`) and then only what differs from what that socket was sent
  (`all_changes`: heads, desks, agents by id, `gone`, `removed`), at most once a second, or every 500 ms for a question to
  the owner. What is read of a project is shared by all sockets: its state and agents are read after its events, its
  goals, cards and what landed at most every 2 s, everything again after 15 s. Nothing is read while nobody has the page
  open, and never the execs. The numbers over the mesh (`pages/all/numbers.rs`) move every 2 s: how fast all agents read
  and write is counted in memory as answers end (`run/meter.rs`), all tokens so far are in `usage_daily`. They go to
  those who may see the providers. The number at work is the Overview's (`seats`).
- **Whose it is.** Each message is made for the person as they are then. A project that is not theirs is in no count,
  name, card or error; one that is taken from them is `removed`. The machines go to those who may see the fleet; others see
  the workers their own agents are on, and how many of their own commands run there.
- **Left out:** a card about pictures links to them, as reading them here would read the execs.

### A project's own numbers and findings

Goals and tasks say how far the work is, not how good the result. A project that is measured by its results (how many
cases a checker judges right, what a search for faults found) says so itself, in two files on its main that its own
command writes and that land like any change. Andaime knows nothing about what they count.

| File | Holds |
|---|---|
| `docs/progress.json` | a title, when it was measured, at most 4 headline numbers, at most 12 bars of good, bad and open, a note |
| `docs/findings/*.jsonl` | one finding a line: what it is, its state, how it was confirmed, the proof, links, how many of its kind can be seen |

The whole form with an example is in `skills/results/SKILL.md`, which comes with the tasks that change these files and
which every agent can open. Whoever makes the list of goals is told in one line that it exists.

- **Git keeps them** (`run/results/`). No table and no file of the controller's: the history of the numbers is the latest
  200 commits on main that changed the file, read again from git after a restart.
- **A stamp says when to look.** Every few seconds the Overview asks what main is; only when it moved, what the ids of the
  two are. The ids go out as `results` in the Overview, and an open page asks again only when one of them changed.
- `GET /api/projects/{p}/progress` answers the last numbers that could be read, their landing and the history; and, when
  the file on main cannot be read, why and since which landing. `GET /api/projects/{p}/findings` answers a page of the
  findings, by `state`, `group`, `result`, `q` (words), `question` (whose number came from the same question), `sort`
  (`newest` or `seen`), `offset` and `limit`, with the counts of all. With `since`, a commit of main, those that are new
  or have another state are marked. Both need `project.read`, as the Overview does; without the files both are 404 and the
  page shows no card.
- **Strict, and never silent.** An unknown field, a text that is too long, a character that cannot be seen or a link that
  is not http or https is refused with the reason. Of the findings only the line is left out, counted and named. Of two
  with one id the first in the order of the file names is shown. `confirmed` without a word on how counts as found.
- **Bounded**: 32 KB for the numbers; 1 MB a file, 16 MB and 20,000 lines in all for the findings. At most three lists of
  findings are kept in memory, for five minutes after the last look.
- **It is text from strangers.** The panel sets it as text and opens links in a new tab without handing over where they
  were clicked.
- `finish` refuses a task that leaves one of the files unreadable and says why, unless main's was unreadable before: a
  project may use the name for something else.
- `seen` in a finding is how many of its kind a public search counted. It is never called the number of affected ones, and
  a noun that says so is refused.

### The owner's desk

The Overview's "Needs you" is the owner's desk (`run::desk`): what only the owner can
decide, in a few words, answered with a click. Everything the machine is built to solve stays off
it. Each project has its own; a worker gone offline or a spent budget shows on every one. It has two
layers.

- **Rules in code**, always, with or without a model (`run::desk::rules`). Only a closed list of
  *owner matters* is ever the owner's: **spend** (the budget, its cap, the balance floor),
  **scope** (the goal, going past what was agreed), **approval** (accounts, DNS, real payments,
  publishing, legal text, production machines, port 25 and mail), **security** (a finding, a sandbox problem, a refused enrollment) and
  **infrastructure** (a worker, machine or port only the owner provides: a worker gone offline,
  an agent no worker can take, a role with no model). Stuck or paused agents, failed tools,
  sent-back or held tasks, re-plans, flaky checks, timeouts, placement and idle agents are the
  machine's: never a card, only a count in a folded "Handled by the machine". Resolved items
  leave: an agent's failed call once the agent has a call succeed, starts a new session or its
  task moves on (a failed call names its agent as the event's subject); a watchdogs' pause once
  the agent works again; a task's gate event once the task changes; an offline worker once it is
  back; a budget alarm once the UTC day turns or the spend is back under it. Identical items
  collapse into the newest, with a count. A machine item still open after 10 minutes whose kind
  nothing else reports (a failed call, a gate send-back, a task or plan problem) is handed back
  to the overseer once, as one escalation from `desk`.
  An answer may take the owner's words with it (`CardOption::words`, `text` in `POST /api/decisions/{id}`), and a card
  may show pages (`shots`): the look at pages has both.
- **The desk agent**, a control session of its own (agent `desk` in the center, role `desk`,
  booked under `desk` in `usage_by_role`), on the same providers, limiter and budget code as the
  overseer. It runs only when something new needs the owner: a question of the overseer, or an
  owner item no card covers and no finished pass has seen; at most one pass every
  `[desk] every_secs` (60 s), so what arrives meanwhile is one pass. Past the budget's cap it
  calls no model (one "The desk waits for tomorrow" event a day); the rules go on and owner items
  show as they are. While the owner holds the center, its cards wait. Its packet is the
  overseer's digest, the overseer's open questions, the open owner items (by event id), the cards
  on the desk and the count of machine items. It writes only through strict-schema tools:
  `decision_card` (a question of at most 15 words; two or three options, each a label of one to
  four words, a one-line consequence and one action: a message to the overseer, pause or resume
  the run, pause a cluster or restart an agent; exactly one recommended; folded details; what
  waits on it) and `status_card` (a headline of at most 12 words and one line). A card must speak
  for open owner items of its matter (`covers`) or for questions of the overseer (`asks`, which
  fold under it); a machine item is refused. Nothing a card does spends, deploys, merges or
  creates accounts. A status card whose items are all resolved leaves the desk.

The overseer reaches the owner only through `ask_owner` (matter, question, two or three options
with consequences, one recommended, what waits). It is refused, with "decide it yourself", unless
the matter is an owner matter and the question or its details say so (the budget, the scope,
the account, the finding, the worker); at most five wait at once, a question already open or
answered is not asked again. `withdraw_question` takes one back that the run has settled since, if
it came from the overseer. `flag_owner` tells without asking, on the same matters. The
digest lists the questions waiting for the owner; the machine goes on with everything they do
not hold up.

The owner answers with `POST /api/decisions/{id}` and `{"option": "a"}` (signed in, and
`X-Andaime-Request: 1` with a cookie, as every change). The card is claimed first, so it is
answered once (409 after); an unknown card or one of another run is 404, a status card or an
unknown option 400. The choice runs through the panel's own code (the overseer's message path,
the run's pause, the cluster pause, the restart); if that fails the card reopens. Answers to the
overseer's questions, and the option's message, reach the overseer together as one escalation
from the owner, so its next review acts on them. An event records "Owner decided: <question> →
<label>". Cards live in `desk_cards` (schema version 8). A done run keeps only the owner's look at
an outcome, also when paused; its other cards leave the desk with the reason. `[desk] enabled =
false` turns the desk agent off; the rules still sort the list.

### Watching an agent or a worker

Clicking an agent (the overseer and the plan master included) in the Overview's mesh or on the
Agents page opens a floating window with its current session, read live; clicking a worker in
the mesh or on the Workers page opens one with the agents placed on it. Windows are non-modal
dialogs: dragged by the title bar within the viewport, resized from the corner, put back where
they were in the same browser session, several open at once. Each is a subscription on the panel's
live socket (below) while it is open. The same reads are there over HTTP:

- `GET /api/agents/{id}/messages?session=&after=` reads `agent_messages` for the
  agent's latest session: the rows after `after`, the newest 498 at most, with `skipped` counting
  the newer ones left out. Each entry carries its role, text, the reasoning the provider sent
  (stored with the assistant message), the tool calls with their arguments,
  and for a tool result its call, tool name and pictures (name and label). Every text is cut at 16 KB, its middle replaced
  by a marker. The system prompt is not stored: on a first read it is rebuilt from the role
  card and the cluster's current playbook, so it can differ from what the session was given.
  The packet and the checkpoint come folded. A `session` that is no longer the latest starts
  over at the new one. An agent without a session answers an empty session 0; an unknown agent
  404. The mesh's Research, Build and Dispatch masters are not agents, the audit master's
  sessions are not stored (its journal keeps only bad turns and usage) and the watchdogs are
  single calls, so those windows say there is no such agent in the run.
- The same answer's `live` is the turn in flight while the agent is thinking, null otherwise: its
  reasoning and text so far, the tool calls as they form, when it started and how many bytes were
  trimmed from its start. The session's journal fills it from the stream (`Journal::streaming`):
  each event is appended under a short per-agent lock (`run/live.rs`), at most 64 KB a turn, the
  oldest reasoning cut first; a retried or abandoned attempt clears it, and storing the assistant
  message replaces it with the entry. It is memory only and changes nothing sent to a provider.
  The window shows it at the end of the transcript, its thinking open and dimmed while it
  streams, and gets it once a second at most while there is one.
- `GET /api/workers/{id}/agents` is a worker's state and what it has, with each
  agent on it: role, state, task and title, and when its current session began.

### The live socket

A panel tab has one WebSocket, `/api/live`. It follows one project and one page (`watch`), and
carries the windows' subscriptions and the read requests, which can name another project without
changing the one it follows. While it watches All work, the project's Overview goes out once, for the
panel's frame, and then only every 30 s, as in a hidden tab. `crates/andaime-controller/src/panel/live.rs` (`live_loop`) is the server
side, `panel/src/live.ts` and `panel/src/sync.ts` the panel's.

- **What goes out when.** A page is pushed at once when it is watched, then after changes: the
  Agents page at most every 500 ms, the Tasks page and the Overview every 2 s. A card for the owner
  or a change of the run does not wait for the Overview's 2 s. The sockets of a project share one
  built Overview for a second, so ten open tabs cost one build. A panel whose browser can unpack
  says so as it connects (`small=1`): it gets every longer message packed, as a binary one, and
  after a project's first Overview only the parts that changed (`overview_changes`, which the panel
  reads as the whole Overview they make). That is 6 KB instead of 130 KB for a project with 30
  goals, every two seconds (`crates/andaime-controller/src/packed.rs`). An agent's window is pushed after
  its events, and once a second while it thinks; a worker's after changes, checked every 2 s.
- **The Tasks page** holds every open task, then the last merged ones, 500 in all unless more are
  open; its counts are the whole run's. `GET /api/tasks?offset=&limit=` pages on in that order.
- **Errors.** What could not be built is said on its page: `page_error` names the page, or the agent
  or task open on it (`detail`), and the page shows it over the data it had until the next good
  message. A window whose read fails is told once and read again after 1 s, then up to 30 s; only
  401, 403 and 404 end it. `watch_error` is about the project itself: gone, or not this user's.
- **The sign-in** is checked every 5 s, so a revoked session's socket is closed within that; a store
  that cannot answer is not a revoked session.
- **The panel's end.** A message that does not fit the schema is reported on its page and skipped.
  A dropped socket is opened again after 1 s, then up to 30 s, and starts from 1 s again once good
  messages came for ten seconds. The page keeps what it shows meanwhile, and says "Reconnecting…"
  only after 2 s.
- **A hidden tab** (behind another tab, or in a window that others cover) keeps its socket. After
  10 s it says so (`{"type":"visible","on":false}`). The controller then sends the Overview and the
  watched page at most every 30 s, nothing for the windows, and `{"type":"alive"}` every 10 s; hidden
  tabs share one built Overview for 15 s. On `"on":true` all that changed goes out at once, on the
  same socket and with the same cursors, so the page is right after one round trip. What happened
  meanwhile makes one pop ("While you were away"), and no hand-off is played late in the mesh. Nobody
  uses a hidden tab, so its socket does not keep the session alive: it still ends after 12 hours.
- **Is the socket dead?** Browsers run the timers of a hidden tab late, up to a minute, and a frozen
  tab or a sleeping computer runs none, so a timer alone proves nothing. The panel measures the
  silence by the clock. After 15 s it sends `{"type":"ping"}`, which the controller answers with
  `{"type":"pong"}`, and it gives up only when 4 s later nothing came (1.5 s after more than 30 s of
  silence) and what waits in line had a turn. When the tab is shown or focused, the page comes back
  or the network does, it does not wait for a timer: a socket that was silent for 2.5 s is asked and
  gets 1.5 s, and without a socket the panel connects at once, without the check over HTTP that
  comes before other tries.
- **A tab the browser threw away** to save memory loads its page anew when it is looked at. It draws
  what it showed when it was hidden, from the tab's `sessionStorage` (`panel/src/kept.ts`), until the
  socket brings news. This is kept only while the tab is hidden, and forgotten when the session ends.
- **During an update** either side may be the older one. Both ignore messages they do not know: an
  older controller goes on sending all of it to a hidden tab, which answers the `ping` too, and an
  older panel closes its socket when hidden for 30 s.

- **The page's window.** The Network page's last hour is filtered by time in the store
  (`at >= since`), with each profile's total over every row in the window and the listed
  requests bounded separately; the live socket rebuilds Network every 30 s while no run event
  arrives so the hour ages out while the run is idle. Each cluster card names the workers its
  own agents run on and up to three open task titles, and SentBack tasks count in the Tasks
  page's `held` total.

At scale (measured with `node scripts/preview.ts --load --perf`: 64 agents, 200 tasks, an
80-agent mesh, a push every 500 ms, headless Chromium) the JSON is not the cost: an Overview push
is 10 KB and handled in under 1 ms (3 ms at 4x CPU throttle). A transcript window drew every
entry it had (up to 498 rows) and re-set every row on each poll; it now draws the newest 120 rows
("Show earlier" adds 120 more), leaves rows whose entries did not change alone, and its typing
indicators animate opacity only. With three windows open on the Overview: DOM 13,700 to 4,000
nodes, a poll 3.8 to 0.85 ms (25.7 to 5.9 ms at 4x throttle), main-thread time 185-195 to
138-161 ms a second (772 to 661 at 4x). What remains is the mesh's SVG animations (breathing
neurons, travelling spikes): SVG is not composited, so while any of it moves the page restyles
and lays out about 60 times a second, roughly 100 ms of main thread a second at 1x. The mesh
pauses them when scrolled out of view; drawing the neurons as composited HTML would remove it.

### What is left out

- **Sandboxes are off by default** (`[sandbox] enabled = false`; turning them on is below).
  Off, a shell call runs as the worker's user and can read the worker's key, so agents work
  only on test projects on workers that hold nothing else.
- Best of 3, moving an agent with a task to another worker, and a separate research master.

## The fake provider

`andaime-fake` serves `POST /v1/chat/completions` (streamed or not), `GET /v1/models`,
`GET /fake/stats` (requests by outcome, fault and rule) and `POST /fake/script` (a new script,
in TOML or JSON). Every request needs the configured bearer key. It is how Andaime's tests,
chaos runs and end-to-end runs get a model without paying for one or sharing a real account's
rate limit.

- **Same wire format as real providers.** Answers stream in `chat.completion.chunk` events: a
  role chunk, text and `reasoning_content` in pieces, each tool call opened with its id and
  name and its arguments split over many chunks, the finish reason, then `usage` when
  `stream_options.include_usage` asks for it, then `[DONE]`. Errors use the providers' bodies,
  so `andaime-provider` classifies them as it would a real one; its own integration tests run
  against the fake for every behavior.
- **A script decides.** Rules are matched in order on the model, the system prompt, the first
  and the last user message, the last tool result (substrings or regexes), the tools offered,
  `tool_choice`, the last message's role and the turn. A rule answers with text, reasoning and
  tool calls; a list of replies is walked by a cursor per rule or per conversation turn.
  Values in replies are templates: `{{task}}` from a regex's named group, so one rule serves
  many agents.
- **Faults on purpose, repeatably.** Each fault fires with a probability from the script's
  seeded random numbers, on every n-th request, or on listed requests, globally or for one
  rule: account 429s with `Retry-After` in seconds or as a date, model-scoped 429s
  (`provider_usage_limit_exceeded`), 5xx with JSON or a proxy's HTML page, empty, lazy, cut,
  `length` and `content_filter` answers, invented absolute paths, broken tool-call JSON, a slow
  first token and a token rate. A start limit (a token bucket of request starts) imitates a
  provider account's, and a concurrency limit answers 429 past it. The whole decision for a
  request runs under one lock with no wait inside, so the same seed and the same requests in the
  same order give the same answers.
- **Bounded.** Request bodies (8 MiB) and requests in flight (256) have limits; a request
  stops counting as in flight just before its last bytes go out, so a client that read them can
  start its next request at once.
- **Two ways to run it.** In a test, `FakeServer::start(script)` serves on a free loopback port
  and returns the address and a handle (`base_url()`, `stats()`, `set_script()`,
  `shutdown()`). As a process, `andaime fake-provider --script fake.toml` logs one line per
  request. `examples/tryout/script.toml` drives a tiny end-to-end run: a planner that adds two
  tasks, builders that write a file, run its tests and finish, an auditor that approves, and
  low-probability faults. [QUICKSTART.md](QUICKSTART.md) starts it.

## Pages: someone has to look

Tests cannot see. A change to a file that shows on a page (`run/pages.rs`: style sheets, HTML,
templates, components, and what `[project.pages] files` adds; tests and fixtures never) needs a
`look` at the page twice, on workers that have the tool:

- **The builder:** `finish` is refused while no `look` of the session succeeded after its last
  `write`, `edit` or `apply_patch` to one of the changed page files (`tools/closing/slips.rs::unseen`,
  read from the session's own execs). After two failed looks it goes through: the audit decides.
- **The audit:** its packet names the page files, it gets `look` (420 s) next to its read tools and
  900 s in all, and `verdict` refuses to approve before a look succeeded. After two failed looks it
  may approve only with `unseen`, the reason why the project has no page that shows the files yet;
  that is an event the owner sees. It can always send the change back.

Nobody has to find out alone how the project is built, served and signed in to (`run/shown.rs`). The
calls that showed pages to agents of the run in the last two days are counted by how they reached
them (`build`, `root`, `start`, `port`, `sign_in`, `cookies`), without anyone's checkout in them, and the three
that worked most are told: in the packet of a task that may change a page, in the answer of a `look`
that failed another way, and to the audit when the task's own builder never saw a page. A look that signed in on the form
with the `actions` of its one page counts as one with `sign_in` (`run/shown/form.rs`), so the others get in the same way.

`[project] standards` is what every change must meet. The planner reads all of it. An agent and the
auditor get the sections for the files of the task (`run/skills.rs`): a section whose heading is
followed by a line such as `for: pages` is left out elsewhere, named at the end, and opened with
`read_skill standards`. They stand below the cluster's playbook in the system prompt, so they are
cached with it, one variant for each kind of task.

## Skills

A skill says how good work of one kind is done, in any project (`run/skills.rs`). Andaime comes with some: each
folder below `skills/` is one, and `build.rs` puts them into the binary, so a new skill is a new folder and nothing
else. A project may bring its own in `.agents/skills/`; one of the same name stands in for Andaime's.

- A task gets at most two with its packet, by the files it changes and the kind of work. The packet names the others
  with one line each, and `read_skill` opens them. One that is for files of a kind is named only where the task or
  the project has such files, or the task's text names one. What a project has is read once for each commit of main
  and remembered (`run/known.rs`).
- A skill may keep parts in `references/`, for what only some of its tasks need. `read_skill` opens one by its name.
- The auditor reads the skills that fit what was really changed. It has no `read_skill`, so it is not told of parts.
- The version is a hash of the text and its parts. A task remembers the versions it came with
  (`TaskData::skills`) and those its agent opened (`TaskData::skills_opened`).

The page Skills (`pages/skills.rs`, `panel/src/skills.ts`) says what each is, how agents get it and how work with it
went. All its numbers come from one walk over the tasks (`andaime-store`, `skills.rs`): it takes the few values it
needs out of each task's data and leaves the rest unread, about 30 ms for 20,000 tasks. It runs when somebody looks,
at most every half minute, once for all who look. Then each viewer gets the sums of the projects they may see: a skill
of Andaime's counts in all of them except where a project's own stands in for it, and a project's own counts there
alone. A share is shown from 30 landed tasks on, and beside it stands that it proves nothing about the skill: hard
work comes back more often, whatever the text said.

## The gate's checks in sandboxes

With `[sandbox] enabled`, everything the gate runs *in* a checkout (checks, done-tests, the
toolchain probe, the audit's reads and looks, the preflight's checks) carries
`SandboxPlan::gate_sandbox(dir)`: a container named after the checkout, which sees only it, with the
limits of `[sandbox.gate]`. Repo actions work on the checkout from outside and carry none. Only
workers that report `SandboxCaps.gate` and `SandboxCaps.ready` are gate workers while
`[sandbox] enabled`: one whose sandboxes are not ready (Docker missing or failing, the image not
built, the worker running as root), or an older worker that does not run gate checkouts in
sandboxes, gets none of the gate's, preflight's or proof's calls in a checkout, and never runs
them as the worker itself, where the tools a repository declares are not brought. Without
`[sandbox] enabled` the checks run as the worker as before. Gate-capable workers are counted by the
same predicate everywhere (the scheduler, `WorkerCapacity`, flow limits for the feeder/pool and the
planner packet, and the Overview's gate health): live, not draining, with `repo`, not excluded,
and with ready gate sandboxes when sandboxes are on.

Some calls must have no way out, whatever a project's settings are: an agent that attacks the product runs its own scripts.
`GateExec::exec_sealed` runs them in the same checkout's container without any network, so without the services of the
worker's relay too, or not at all: a project without sandboxes, a worker that has none now, `repo`, a call that names no
checkout and a checkout that is not under `preflight/` are errors, never the gate's usual way (`gate/exec.rs`, `seal`). Such
an agent's tools hold only `Sealed`, which knows no other way. The checkout is built before, in the open, by the machine
alone; once a sealed call ran in it, open ones are refused there until it is thrown away. The worker fetches nothing for it
either (`Network::Sealed`): what the checkout declared when it was sealed stays, and what its files name after that is not
looked at. A worker that does not report `SandboxCaps.sealed` is too old for it.

An exec that could not get the tools its repository declares never started and says why in
`metadata.environment`: `invalid` (the declaration is wrong) counts as the change's failure,
`unavailable` (the worker could not fetch them now) as the worker's, which is tried again.
`metadata.environment_digest` is part of the toolchain digest, so the check cache never answers for
another image or tool.

## Agent sandboxes

An exec may carry a `sandbox` (`andaime_proto::Sandbox`): the agent's name, its folder relative
to the worker's workspace (`agents/builder-03`), the image, limits on CPUs, memory and
processes, the network (`default`, `none` or `proxy`), and with `proxy` its egress profile.
The worker checks every field; a bad one, or a network it does not know, fails the exec before
anything runs. Without a sandbox an exec runs as before.

- **The folder is the agent's:** it must be `agents/<agent>`, the sandbox's own name; any other
  folder fails the exec, so an agent can never be pointed at another agent's folder.
- **One container per agent**, long-lived. It is made on first use (`docker run --detach
  --init --entrypoint ""`, then `sleep infinity`, or `socat` on the `proxy` network: the
  image's own entrypoint never runs), reused across calls, and made again when it stopped or
  its settings changed (the image's id included; the `andaime.spec` label records them). It is
  removed (`docker rm --force --volumes`) when the worker drains and on `RemoveSandbox`; when
  the worker starts and when it stops, every container it made is removed, with whatever still
  ran in them, and at start the egress folders an earlier run left too. A worker keeps at most
  128; past that the least recently used idle one goes. An agent's container also goes after an
  hour from its last call's end, when nothing holds it and no cleanup is pending; its folder stays,
  and the next call makes a new one. Containers are named
  `andaime-<worker>-<agent>` and labelled `andaime.agent` and `andaime.worker`. The worker
  drives Docker through its CLI, with a timeout on every command and a cap on the output it
  keeps.
- **What a container gets:** the agent's folder at `/work`; the git directories of its
  checkouts (`<data_dir>/git-dirs/agents/<agent>`), read-only, at `/run/andaime-git`, where the
  `.git` files in the checkouts lead, so `git status`, `diff` and `log` work; with the `proxy`
  network, its egress socket's folder, read-only; and nothing else of the worker. Every
  capability dropped; `no-new-privileges`;
  `--ulimit core=0` (a program that crashes leaves no dump of its memory);
  `--cgroup-parent andaime.slice` where the machine has that slice (`deploy/andaime.slice`): all sandboxes
  together get 88 % of its memory, so that the worker, Docker and whoever logs in still get an answer when it
  runs out. A process that pays for its neighbours says so in the output, and a check of the gate that it
  belonged to is run again elsewhere, not held against the task;
  `--pids-limit`, `--memory` (and half as much again in swap), `--cpus`; a read-only root with a tmpfs
  `/tmp` (also `HOME`) when the image's `andaime.sandbox.read-only-root` label allows it. `/tmp`
  takes at most half the sandbox's memory, and programs may run from it: `go test`, Rust's build
  scripts and many installers do that. It is in memory because tests write many small files there and
  sync each; what they leave behind moves to the swap file that `install-worker.sh` makes. The image is named by its id, never pulled. The
  container's own processes run as `nobody`. The tools the worker installed for repositories are
  mounted read-only at `/opt/andaime/tools` (see "The tools a repository declares").
- **A gate checkout** has a container of its own in the same way, named after its folder
  (`gate_sandbox_name`), with that checkout alone at `/work`. Its `.git` file names its git
  directory by the worker's path, so that one directory, found by the checkout's path and never by
  what the file says, is mounted read-only at the same path. The container goes with the checkout
  (`clean_gate`, `sweep_gates`), or after 10 minutes from its last call's end. Checkouts do not wait
  for each other. One made again at the same path gets a new container.
- **A container that stops under a command** is told apart by who did it (`sandbox::Stopped`). When
  the command used up the memory (Docker's `OOMKilled`), it fails by itself, with its exit code and
  a line that says so. When someone or something on the machine stopped it, the result starts with
  "The sandbox was stopped from outside", is an error and has no exit code, so the merge gate takes
  it for the worker's failure and not the change's. The next call has a new container either way.
- **The image** (`deploy/sandbox/Dockerfile`: Debian trixie, Python, git, build tools, curl, socat,
  mise, Chromium and Xvfb) is `andaime-sandbox:<version>-<hash of its files>`, the same in
  controller and worker (`andaime_proto::DEFAULT_IMAGE`). Its files are in the binary. A worker
  that has Docker but not the image builds it by itself, in the background, one build at a time and
  30 minutes at most. The image gets its name once `git`, Python, the compiler, mise and Chromium
  have run in it the way the worker runs it. A failed build is tried again, after 1 minute and then
  later each time, up to 30. Meanwhile the worker reports `sandbox.preparing` and what it is at.
  Afterwards it removes older images of ours that nothing uses, but keeps the one before, which a
  worker put back to its previous version needs; the worker's periodic disk hygiene also prunes
  stopped containers of its own labels, dangling images and unused Docker build cache (a build
  running now is left alone). `deploy/build-sandbox-image.sh` builds the same
  image by hand.
- **Networks**: `default` is Docker's bridge, unfiltered; `none` has only
  loopback; `proxy` has only loopback too, plus a relay to the worker's egress proxy, which
  lets out what the agent's profile allows:
  - The worker serves one Unix socket per agent (`<data_dir>/egress/<hash of the agent>/
    proxy.sock`), mounted read-only at `/run/andaime-egress`. The container's own process is
    `socat` (as `nobody`), relaying `127.0.0.1:3128` to it; `HTTP_PROXY`, `HTTPS_PROXY` and
    their lowercase forms name it, and `NO_PROXY` covers loopback. The image says it has the
    relay with the `andaime.sandbox.egress-relay="socat"` label.
  - The proxy (`andaime_worker::egress`) takes `CONNECT host:port` (tunnels, never opened: no
    TLS interception) and absolute `http://` URLs (forwarded with the path alone, `Host` from
    the URL, hop-by-hop fields dropped, `Connection: close`). One request per connection: the
    body goes by its `Content-Length` (a chunked one is refused with 411), and whatever the
    client sends after it is dropped, so no second request passes unchecked. A destination
    passes when a rule of the profile allows its host and port: `pypi.org`,
    `*.pythonhosted.org` (names below it), `192.0.2.7`, each with `:port` or the default 80
    and 443. Names are resolved by the worker, only once allowed, and must lead to globally
    reachable addresses (IANA's special-purpose ranges are refused, NAT64 and IPv4-mapped forms
    included) that are not the worker's own (read at start); the container has no DNS.
  - Bounded: 16 KiB and 100 fields of request head, 10 s for the head and for connecting,
    300 s idle, 32 connections per agent and 512 in all; past those, 431, 408, 504 or 503.
  - Counted: what each call's requests were (`metadata.egress` of a `shell` result: profile,
    allowed, blocked, up to 16 refused destinations), and the worker's totals in every
    heartbeat (`load.egress`). Refusals answer 403 with `X-Andaime-Egress: blocked` and a line
    saying which profile refused what. A forwarded plain-HTTP response has any
    `X-Andaime-Egress` field from the origin (and its folded continuation) removed before it
    reaches the client, so an origin cannot forge that trusted verdict.
  - A new profile applies to the next connection, without making the container again. The
    proxy stops when the sandbox is removed or the agent's network changes.
- **`shell`** runs through `docker exec`, as the uid and gid that own the agent's folder: the
  worker's user, never root. No image knows that user, so its list of users with one more is
  mounted over its `/etc/passwd` (`Sandboxes::users_of`): `ssh`, `whoami` and a database's first
  start ask who runs them. It behaves as a local shell call does: live output, the output
  cap, the exit code (a death by signal shows as 128 + the signal), the timeout and
  cancellation. Stopping sends SIGTERM, then SIGKILL, to every process of that uid in the
  container (`kill -1`), which also catches processes that left the command's process group.
  When a command exits, whatever it left running gets a second, then is killed, and the output says so. It
  names what took ten seconds of a processor or 200 MB: a server that outlived its test slows down every test after
  it, and nothing else tells. When a command runs out of its time, the output names what ran then and for how long
  (`docker top` before the first signal): that is where it hung. The working
  directory maps from the call's `cwd` to `/work/...`.
- **After every shell call, the worker's check**, whatever the command did: it freezes the
  container through its cgroup (`docker pause`, the cgroup freezer: nothing in it runs or
  forks until it is thawed, whatever its signals, threads or tracers), lists every process the
  cgroup holds (`docker top`, from `cgroup.procs`), and thaws it if none runs as anyone but the
  container's own `nobody`, a dead zombie aside. A process whose main thread exited while
  others run still counts, and a chain of forks cannot slip past a frozen list. If any is left,
  or the check cannot be made, the container is removed, which kills everything in it, and
  must be gone; the next call makes it again. If even that fails, the call fails, saying so,
  and the agent's lock is given to no one until a later check succeeds. These questions, and
  whether the image and the container are there, go straight to Docker's socket
  (`docker_api.rs`), since a `docker` process for each took longer than most commands. What the
  socket does not plainly answer is asked again through the CLI.
- **The file tools** (`read`, `write`, `edit`, `apply_patch`, `grep`, `glob`, `list`) run in the worker,
  confined to the agent's folder (`PathGuard::confined`): every path must stay inside it once
  symbolic links are followed, so a link the agent's shell makes to the worker's key, to `/`
  or to another agent's folder is refused. `/work/...` names the folder, as in the container.
  On Linux they then open the path from the folder down, one name at a time, following no link
  (`O_NOFOLLOW`), and write by a new file renamed into place: a link swapped in after the check
  is refused, never followed. Walks never follow links and leave out what is not reached that
  way. A call's `cwd` must be inside the folder too; it defaults to it. `apply_patch` changes files
  through the same guard: a unified diff keeps each line's own LF or CRLF ending (the final newline
  follows the resulting last line), and its `write` refuses a read-only file as `write` and `edit` do.
- **No race with the agent's own processes.** An agent's shell calls run one at a time and
  never while its file tools run (a lock per agent: shared by file tools, exclusive for
  `shell`, `web_fetch`, `browse` and `look`, given back only once the check has confirmed the
  call's processes gone). So no agent process runs while a file tool checks a path and opens it, and the opens above hold
  even if one did.
- **The worker's own tools** (`repo`) run in the worker, since they need its certificate. With
  the agent's sandbox, a call may touch only the agent's folder and holds the agent's lock
  alone: none of its processes runs meanwhile. The controller sends the agent's sandbox with
  the agent's `repo` calls; the gate's calls carry none.
- **Capabilities:** a worker reports `sandbox.ready` (Docker answers, the image is present, the
  worker does not run as root), `sandbox.egress` (the image has the relay: the `proxy` network
  works), `sandbox.gate` (it has Docker, so the gate's checks belong in sandboxes, also while they
  are not ready), `sandbox.preparing` (it builds the image), the image and Docker's version, or the
  problem. It looks again every minute and tells the controller of a change
  (`capabilities`) without a new connection; that sandboxes stopped working it believes only after
  four looks. Workers
  from before there were sandboxes report not ready, and those from before network profiles no egress. The
  controller places sandboxed agents only on ready workers, `proxy` agents only on workers
  with egress, runs the gate's checkout calls only on workers with `sandbox.gate` and
  `sandbox.ready`, and sends `RemoveSandbox` only to ready ones: an older worker cannot read that
  message. Each worker process also reports a random `boot_id`, a digest of its
  `PATH`/`SHELL`/`LANG`/`LC_ALL`/`TMPDIR` (`shell_env_digest`), and whether it understands the
  guarded repo actions (`checkout_commit`, `verify_checkout`, `gate_cleanup`); older workers send
  empty/false defaults and keep the legacy gate behavior (no checkout verify, no environment-tagged
  exec ids, no preflight or check cache, audit in the gate checkout).

### The tools a repository declares

What a repository declares at the top of a checkout is installed for every `shell`, `test`, `env`
and `look` call in it, an agent's or the gate's (`andaime_worker::tools`). Nobody logs in to a
worker, and nothing depends on what a machine happens to have. A repository that declares nothing
runs as before.

- **What is read:** `mise.toml` and `.mise.toml` (the `[tools]` table alone), `.tool-versions`,
  `.nvmrc`, `.node-version`, `.python-version`, `.ruby-version`, `.java-version`, `.go-version`,
  `rust-toolchain.toml` and `rust-toolchain` (channel, components, targets), `go.mod` and the
  `packageManager` of `package.json` (npm, pnpm, yarn, bun; Node's LTS comes along if no Node is
  declared). What `mise.toml` or `.tool-versions` says wins over the rest. `Aptfile` lists Debian
  packages, one per line.
- **Read as data.** The worker reads the files itself, at most 64 KiB each and through no link.
  mise never sees them: its own files can run hooks and plugins. Names and versions must match a
  strict pattern and are limited in number. They reach the fixed scripts as arguments, never as
  part of a command. Tools are those of mise's registry that come from its core or its `aqua`
  backend, whose downloads are verified; backends that run other people's scripts are off.
- **Language tools** are installed once per worker with [mise](https://mise.jdx.dev), in a
  throw-away container that sees only the folder of that one tool, into `<data_dir>/tools`. What a
  tool's folder holds depends on its name and version alone, and sandboxes see the store read-only,
  so no project can change another's tools. `PATH` and variables such as `JAVA_HOME` come from a
  record kept beside each tool. Places that tools write to (`CARGO_HOME`, `GOPATH`, npm's global
  folder and the like) are in `/tmp`. A version such as `22` is looked up once per worker and stays
  as found.
  A Python comes with the sandbox's own pytest, last on its path and unseen by pip, so a version the project
  installs goes first. A Python too old for it (before 3.11) comes without.
- **Debian packages** make an image on top of the sandbox image, by its hash and the list of
  packages. An agent's container is made from it at the next call.
- **Waiting.** Everyone who needs the same tools shares one install, which goes on when they stop
  waiting: 10 minutes at most, three at once. The command's own time starts once its tools are
  there; the worker says so (`exec_waits`), and whoever waits for the exec waits that much longer.
- **When it cannot be done** the command does not run. `metadata.environment` is `invalid` when the
  declaration is wrong (the text names the file, the line and what exists instead) or `unavailable`
  when the network or Docker failed. The file tools never wait for tools, so an agent can always
  correct the file.
- **What a result says:** `metadata.environment_digest` (the image, tools and packages as one
  value) with every such call, `metadata.tools` and `metadata.packages` when some are declared. The
  `env` tool lists them and says how to declare more.
- **Disk:** the store keeps to 20 GiB and the images with packages to 10 GiB; the least recently
  used go first, never one in use. The limits are enforced both after an install and by the
  worker's periodic hygiene, which lowers them fourfold while the disk is short. The package mirror
  keeps its own 8 GiB cap (a fifth of free space, at most) and is swept again by the same hygiene.

### Room on the workers

Each task has a checkout of its own on the worker of its agent, with the packages it installed and
what it built. It stays while the task is open.

- **Giving back room** (`run/tidy.rs`, `repo/tidy.rs`, `repo/hygiene.rs`). Once a minute the
  controller asks each worker which tasks' checkouts it keeps (`task_checkouts`) and names those it
  can give back (`tidy_checkouts`), of its own project only. It uses every run of the project, not
  only the current one: a task merged or replaced an hour ago (five minutes on a short disk), and
  every task of a run that was ended or done that long ago, is over. Checkouts whose agent is no
  longer on this worker (moved, evacuated, retired or gone) are cleaned while their task is open
  too, and folders of tasks the store no longer knows go when the worker reports them in `older`
  (untouched for a day, an hour on a short disk). A checkout of a paused or stopped agent that is
  still on this worker with its task is never named. A worker with nothing left is asked again
  after ten minutes, unless it is short of disk: then it is asked again next minute, and the
  `tidy_checkouts` answer's free-space fields are checked so a still-short worker is not put to
  rest. A draining or quarantined worker that says `task_cleanup_draining` is still tidied (and
  its old gate checkouts still guarded-cleaned), because a disk-full worker must be able to give
  back room before and during its repair. Older workers do not say `task_cleanup` and are not
  asked, nor are those the project excludes.
- **Nothing is lost.** The worker removes a checkout and its git directory only when no call uses
  it, nothing in it is uncommitted, and its head is in its pushed branch or main. Any other
  finished checkout keeps its files and loses only what the project ignores: installed packages,
  builds and caches, and untracked ELF crash dumps (removed as disposable). The removal is retried
  at once after stripping, so a checkout kept only by a crash dump goes in the same round. One
  that still holds other uncommitted work is tried again after six hours.
- **The gate's checkouts** (`hub/ops/leftovers.rs`, `repo/checkouts.rs`, the store's `in_use.rs`). Whoever makes one has it
  cleaned at its own end, and an attempt gives its own back once it is ready: it lands from its
  branch, and may wait for hours. An end that never comes, because the controller or a session
  stopped, would leave its checkout for good. So every half hour the controller asks each worker
  for those nobody touched for six hours (`gate_checkouts`), or every five minutes for those of two
  hours when it is short of disk, and removes what no running attempt, open batch or note of any
  run names, whichever projects run. Workers that do not say `gate_listing` are not asked.
- **The worker cleans by itself** (`disk_care.rs`, `executor/hygiene.rs`, `repo/hygiene.rs`).
  Every five minutes, and aggressively when the disk is below its headroom, it removes git
  directories whose work tree no longer exists (named by the work tree path's hash, protecting
  live calls, claimed checkouts and those held in `.andaime-held`), half-made `.git.partial`
  directories, empty agent or task folders, unused project stores, stopped containers of its own
  labels, dangling images and unused build cache, tools and package images over their limits, and
  old files in the worker's own `.npm`, pip, uv, Go and Cargo caches under its data directory. It
  also compacts the exec journal on a short disk. `deploy/install-worker.sh` caps the systemd
  journal at 1 GiB (256 MiB runtime).
- **A disk that is nearly full** has under 20 GiB and under a tenth free, or under 10 GiB and under a
  fifth, or takes under 1.5 million
  more files and under an eighth of all it can: a disk formatted as ext4 takes only so many, however
  small they are. Heartbeats carry these numbers for the tighter of the workspace and data
  directories. New sessions, checkouts, master reads and gate work never start on such a worker,
  autoscaling and the pool count no room on it, and its idle agents move to a worker with room
  while there is one; once it has stayed so for 20 minutes, the panel says so and of which of the two it runs out
  (`worker_disk_low`).
  With every worker short of disk, agents wait (no checkout is tried and no task is paused for it)
  and go on by themselves once a heartbeat reports room again. Checks go to other workers, finished
  tasks are cleared after five minutes, and a write that fails because the disk is full (`fs_full`)
  holds the worker out of new work at once (until a heartbeat reports room, at most five minutes)
  and is kept as one fault episode per minute, however many queued calls hit it: a full disk never
  quarantines a worker by itself.
- **Before a heavy call** (`executor/hygiene.rs`) — a checkout, merge, sandbox, shell, test, look
  or tool install — the worker checks that its disk has at least 10 GiB and 1.5 million files free
  (or the fractional floor for smaller disks). A small write needs only the critical floor (1 GiB
  and 200,000 files); reads and cleanup always run. Below the headroom it runs its hygiene pass
  first; if room is still short, the call is refused before anything is created for it, with a
  typed `fs_full` result marked `worker_fault = false` so the controller does not quarantine and
  evacuate the worker for refusing safely. The heartbeat's `short_of_disk` keeps new work away in
  the meantime.
- **Worker faults and quarantine** (`hub/faults.rs`). Hard worker faults (unreadable or corrupt git
  data, disk, permissions, lost checkout) go into a bounded per-worker ledger; reports of one failure
  from the same source within five seconds are one fault, and a stream of repeats stays one until it
  pauses. Two distinct hard faults inside ten minutes quarantine the worker: it is stored so the
  quarantine survives a restart, excluded from every role's worker selection like a draining worker
  (placement, dispatch, master reads and gate capacity all skip it), and an automatic repair is
  queued (drain, evacuate, `repair_workspace`, doctor verify, clear quarantine, undrain) with a few
  paused retries. First quarantine lasts 15 minutes and doubles per strike up to six hours. The faults
  ledger is a fresh window after every verified repair or owner undrain: old faults are cleared, and a
  quarantine that ended by time ignores faults reported while it lasted, so one new fault does not
  quarantine the worker again. Finished-task cleanup (`tidy`, including `clean_checkout`) and guarded
  old gate cleanup are allowed on a draining or quarantined capable worker so a full disk can be freed
  before and during the repair finishes.
- **A worker the owner drains** gets no new calls, and its agents go on elsewhere at once
  (`Hub::free_drained`), as before an update. With no other healthy worker with room they wait there.
- **A worker that stays away** keeps its agents for 10 minutes (`hub/gone.rs`). After a restart, an
  update or a short cut they go on there with everything they have. After that each goes on on
  another worker from what it last pushed: its task branch, or where that starts from. Nothing is
  asked of the worker that is gone, and its open calls are given up. The agent is told once that
  what it changed since then is lost, and one warning per worker says how many went.
  - With no other worker that can take them they stay as they are, not paused: it may be the
    controller that is cut off. A worker takes none of them in its own first two minutes, since
    after such a cut all come back one by one.
  - The time counts from when the controller first saw the worker to be away, so from its own start
    at the earliest. Held agents and paused runs stay; they leave once they go on.
  - A worker that is drained, updated or repaired, or waits for that, is left alone.
  - An agent of a worker being drained, updated or repaired that has no healthy alternative (or
    whose worker is short of disk or quarantined) waits paused on it with its task and checkout, and
    the owner gets one warning per worker and run in ten minutes. It resumes or moves on by itself
    when any worker is repaired, undrained, connects or has room on its disk again: in place when
    its own worker is healthy, or after a checkpoint commit and push to the healthy worker. A
    session that could not start a fresh checkout for a full disk requeues its task and stays free;
    a resumed or sent-back session waits with a resumable capacity hold (`Worker capacity paused
    this agent: …`) lifted the same way. One whose work could not be checkpointed stays paused for
    the owner, and the automatic retry never lifts an evacuation or capacity hold.
  - Back again, it is told to cancel what it still runs of theirs and to remove their sandboxes; a
    late result changes nothing. Checkouts a moved agent left for tasks still open go on the next
    tidy round if clean and pushed (guarded cleanup; uncommitted work stays); those of tasks still
    on that worker stay until their tasks are over. A push from one
    could not replace newer work: the repository takes no push that drops commits.

### Sandboxes from the controller

- **Turned on** with `[sandbox] enabled = true` in `andaime.toml`. The same section sets the
  limits of every agent's sandbox: `cpus` (2), `memory_mb` (8192; a worker gives one sandbox at
  most half of its machine's), `pids` (4096, threads included), and `image`,
  by default Andaime's own. A worker runs its own build of that, whatever its version, so agents
  work on while the workers are updated one after another, and a file that names
  `andaime-sandbox:<version>` keeps working (`sandbox::image_on`). Each value is checked as the worker checks it, so a bad one stops the
  controller at start, naming its key (`sandbox.cpus`).
- **Network profiles** are `[network.profiles.<name>]` with `kind = "direct" | "allowlist" |
  "offline"` and, for an allowlist only, `hosts` in the worker's rule syntax (`pypi.org`,
  `*.pythonhosted.org`, `192.0.2.7:8080`; 1 to 256 of them). `web_search` goes from the controller, past the
  list, so who has an allowlist is not offered it unless the profile says `web_search = true`. Two are built in and cannot be
  redefined: `direct` (the `default` network: unfiltered) and `offline` (`none`). A cluster's
  `network_profile` must name a built-in or defined profile, with sandboxes on or off; it
  defaults to `direct`. An allowlist becomes the `proxy` network with the profile as its egress
  profile, named after it. With sandboxes on, the controller warns at start about each cluster
  left on `direct`.
- **Every agent call carries the agent's sandbox**, built from the settings alone, so a resumed
  session gets the same one: named after the agent, its folder `agents/<agent>` (exactly that
  agent's, its tasks' checkouts below it), the cluster's profile as its network. That is the
  session's checkout and `pwd`, every tool call and the commit `finish` makes. The `repo`
  calls carry no `cwd`: they run from the workspace, confined to the agent's folder. Each
  exec stores its sandbox (`execs.sandbox`), so a call sent again after a reconnect goes out
  with the same one.
- **Placement.** The dispatcher places an idle agent only on an online worker that can run its
  sandbox: `sandbox.ready`, the same image, and `sandbox.egress` for an allowlist
  (`andaime_controller::sandbox::fit`). It moves an agent off a worker that no longer can, and
  gives a task only to an agent whose worker can. An agent no online worker can take is taken
  off its worker, says why in what it does (`waiting for a worker that can run its sandbox:
  w-1: ...`) and gets one warning event (kind `agent`) until a worker can take it. A session
  that would start on a worker that cannot run the sandbox does not start: the agent is held
  with the reason, and a new task goes back to the queue.
- **Never unsandboxed.** With sandboxes on, nothing an agent does runs as the worker. The hub
  checks again as it sends each exec: one that carries a sandbox goes only to a worker that can
  run it; to any other it is failed unrun (`cannot run this agent's sandbox now`), never sent
  without it. The gate's commands, goal tries and exams follow the same rule: a worker that is not connected, as all are
  just after a restart of the controller, counts as one with containers (`sandbox::sandboxes`).
- **Removing.** When an agent moves to another worker, is taken off one, changes cluster (its
  network changes) or is no longer configured, the controller sends `RemoveSandbox` to its
  worker, if that worker is connected and runs sandboxes. One that agents left while it was away
  is told when it is back.
- **What the profiles refused.** For a sandboxed call whose result reports refused requests
  (`metadata.egress.blocked > 0`), the hub records a row per call in `egress_blocks`: the
  agent (from the sandbox sent, not from the worker), the profile, the counts, up to 16
  refused destinations and the time, kept as long as events. `Store::blocked_requests(run,
  limit)` gives a run's newest first; `Hub::egress_totals` adds up the connected workers'
  heartbeat totals.
- **Not in a sandbox:** the merge gate's repo actions (merge, diff), and the masters' reads. The
  gate's other calls run in the sandboxes of its checkouts (see "The gate's checks in sandboxes").
  The gate works in its attempt's own checkout
  (`gate-attempts/<project>/<entry>.<attempt>.<ulid>`), which no agent's folder holds; the
  preflight runs in its own fresh verified `preflight/<project>/<task>/<short>-<ulid>` checkout;
  the audit lens reads in its own clean checkout (`gate-audit/<project>/<entry>.<attempt>` on
  workers with guarded repo actions, else the attempt checkout), with path rules confined to the
  resolved absolute workspace; the settle check of main uses `gate-main/<project>/<run>.<round>.<ulid>`;
  the plan master only reads (no shell, no writes) in checkouts of its own. The owner's own
  execs run as the worker too.

## Web tools

Agents read the web with three tools: `web_search` (in the controller), then `web_fetch` and
`browse` (on the worker, in the agent's sandbox). A fourth, `look`, shows them the pages they
build, and reads nothing from the web. Builders get `web_search`, `web_fetch` and `look`;
researchers get `browse` in place of `look` (`run::host::offered`, checked both where the tools are offered
and where a call is answered). The logic is in `andaime-web`; the tools around it are in
`andaime-tools/src/web` and `andaime-controller/src/run/search.rs`.

The rules are in code, the same for every tool:

- **Who asks.** `web_fetch` sends `andaime-fetch/<version>` as its user agent and `web_search`
  `andaime-search/<version>`; `browse` is Debian's Chromium with its own user agent and an empty
  profile for each call.
- **Robots.txt is not consulted**: the URL rules, the pace and the page cap apply, and no robots.txt
  request is made. A project under [one limit](#reading-the-web-under-one-limit) is the exception.
- **Pace.** One request a second per host at most: callers of a host take turns, one at a
  time and in order, each starting at least 1 s after the one before it ended, so a program
  that starts late cannot bring two requests closer (for `browse`, the turn ends when the
  browser is let send the page's request). A caller that would wait more
  than 15 s gives up ("<host> was asked too often lately": try another source first). At most
  4 requests in flight and 2 browsers per worker. The pace is per worker process, not
  cluster-wide.
- **A refusal ends the call.** A page that answers 403 or 429, or whose check for humans is
  not passed, ends the call with "This site blocks automated access: use another source".
- **No credentials typed.** No password or token is ever sent by the tools; URLs with a user
  name are refused; the browser starts from an empty profile each call, its managed policy
  allows session-only cookies (the profile is deleted after the call)
  and turns off passwords, autofill and downloads, and `type` refuses password, username,
  email, login, account, one-time-code and payment fields (checked by type, autocomplete,
  name, id and aria-label, including inside shadow roots), a field whose form (`form` attribute
  included) or root has a password, and any non-form field on a page with a password; plain
  search and text fields still work.
- **Proxy.** `[web]` names `proxy_url_env`, the variable with the URL of a proxy, for networks that
  need one. It travels only on the wire with `web_fetch` and `browse` execs (never stored or in the
  config), is ignored on an allowlist network (its egress proxy applies), goes to the program as
  `HTTP(S)_PROXY`, and the browser answers proxy auth over CDP (`Fetch.authRequired`), so no
  credential is in a command line. The Settings page shows its host and port and the variable's name.
- **URLs**: `http` and `https` only, at most 4096 characters, and no loopback, private or
  specially purposed address written as such. The literal check is strict, as the egress proxy's:
  IANA special-purpose ranges are refused (multicast, documentation, benchmarking, shared
  carrier NAT, 6to4, Teredo, NAT64 and IPv4-mapped forms included). A host name is resolved when
  the URL is admitted, and again on every redirect hop and browser navigation: every resolved
  address must be globally reachable and none may be the worker's own (its addresses are read
  from the kernel's tables at start). A name with any private, metadata or own answer, or none
  at all, is refused before the request leaves. The resolver is injected in `WebSettings`
  (`urls::Resolve`; the system's in production), so tests need no real DNS; test mode
  (`allow_private`) skips these checks.
- **Results are text, never HTML.** Pages go through html5ever (the browsers' parsing rules)
  into a small arena tree, walked without recursion, and come out as markdown-like text:
  title, headings, paragraphs, lists, code blocks, tables as rows, images by their `alt`,
  hidden elements left out, the `main` element alone when it holds the content, and links
  numbered with their absolute URLs listed after the text (only those the text kept). JSON is
  pretty printed; PDFs and binary files are refused with a note. A call gets one part of the
  text, 12,000 bytes with its links unless `limit` asks for more, cut at a line end: `offset`
  goes on where the last part ended, `find` goes to the first place where some words stand and
  names the others, and the last line says which part it is and how to get the next
  (`andaime-tools/src/web/part.rs`). Nothing is kept between calls: each part is a new request.
  Parsing does work in proportion to nesting depth, so a
  page is fed in chunks and its parse stops past a work budget (far above real pages), saying
  the page was read in part.

### `web_fetch`

curl, run where the agent's commands run: in its container (`docker exec --interactive --user
65533:65533 --workdir /tmp`), so the network profile and egress proxy apply, or on the worker
without sandboxes. `-q` (no `.curlrc`), `--proto =http,https`, 20 s per request, 10 s to
connect, 5 MB per response (`--max-filesize`, and the reader stops past it, which also bounds a
compressed body), `--compressed`, no redirect followed by curl: the tool follows up to 5 itself,
each one checked and paced. curl's `--include` puts the status line and headers at the start of
standard output, where the worker parses them (never cut by a stream cap), and
`--suppress-connect-headers` keeps a proxy's own answer out of there; standard error
carries only curl's own error text and a tiny `--write-out` status line (`http_code`,
`http_connect`) tagged with a per-call nonce the origin never sees, so a response header cannot
forge the report or truncate it. An egress refusal (a `CONNECT` 403, or the proxy's
`X-Andaime-Egress: blocked` on a plain-HTTP answer) reads "the network profile of this agent's
cluster does not allow <host>". An HTTP error answers with its status and the start of its
text, as an error.

### `browse`

A real Chromium, driven over the DevTools protocol by `andaime_web::cdp` (a hand-written
client, about 150 lines) and `andaime_web::browse` (the driver). **No WebDriver**: no
chromedriver, no WebDriver BiDi, no crate built on them, and no debugging port: the browser runs
with `--remote-debugging-pipe`, reading commands on its descriptor 3 and writing on 4, which
the helper script points at `docker exec`'s standard input and output. Nothing else in the
container can reach the debugger.

- **The helper** (`andaime-tools/src/web/browser.rs`, `HELPER`, shared with `look`) runs in the container as uid
  65533, a user of its own: not the agent's, so a page that took the browser over cannot touch
  the agent's files, and not the container's own (65534), so the check after the call counts
  what it leaves. It makes a fresh profile in `/tmp/andaime-browse.*` (removed on exit), starts
  Xvfb on a free display (`-displayfd`, `-ac -terminate`) so Chromium runs as a normal headed
  browser at 1920x1080 (Chromium's own `--headless=new` when Xvfb is missing), passes the proxy as
  `--proxy-server=host:port` (never the credentials), and starts Chromium in the foreground.
  WebGL is drawn in software, for a container has no GPU. Exit code 3 means no Chromium: the tool then
  says the image needs rebuilding and to use `web_fetch`.
- **`--no-sandbox`** is unavoidable: Chromium's sandbox needs user namespaces, which Docker's
  default seccomp profile refuses, or its setuid helper, which `no-new-privileges` refuses.
  The container is the sandbox: no capabilities, no new privileges, read-only root, memory and
  process limits, its network profile, and the separate user. So `browse` runs only in an
  agent's sandbox: without sandboxes (`[sandbox] enabled = false`) it refuses and points to
  `web_fetch`, which then runs curl as the worker.
- **The driver** opens one tab (`Target.createTarget`, flat sessions) and pauses every request
  the tab makes (`Fetch.enable`, every resource type at the request stage): before a main-frame
  document leaves, the gate checks the URL rules, the pace and the page cap (10 per call); a
  refusal fails it in the browser (`BlockedByClient`) and the call says why. Every other request
  (a sub-frame's document, a script, an image, an XHR/fetch) is held to the URL rules and the
  address checks without the page's pace or count, and a refused one fails just that request.
  Documents are also paused at the response stage, so the main frame's status and headers are
  kept for the block check. It reads messages while it waits for any answer, so a paused request
  never deadlocks a navigation. It also auto-attaches the page's out-of-process iframes and
  workers (`Target.setAutoAttach`, paused until `Fetch` is on for them too; enabling it is
  awaited and fails the call rather than resuming them ungated), so their contents can be read
  and their requests are checked as well. Nested out-of-process frames are not chased, and a
  pop-up is closed only once announced, so its first request may go out before that. A page counts as loaded at
  `networkIdle` (lifecycle events), or 3 s after `load`, or after 20 s, saying so. Then
  `wait_for` (a CSS selector, at most 10 s), then up to 20 actions: `click` (scrolled into view, a real mouse press at
  its centre, `target` attributes removed so links stay in the tab), `type` (focus,
  `Input.insertText`, optional Enter), `scroll`, `wait_ms`, `wait_for`; an action that starts a
  navigation waits for the new page. Pop-ups are closed, JavaScript dialogs dismissed. Finally a script marks what the reader does not see (computed
  `display: none` or `visibility: hidden`) and returns the URL, the title and the HTML (at most
  3 MiB), which becomes text as above; `screenshot: true` saves a PNG under the agent's folder
  in `screenshots/` (never in a task's checkout), gives its path
  (`/work/screenshots/browse-<ms>.png`) and shows the agent the picture as a JPEG of at most
  1600 px a side. The whole call has 150 s; the exec, 180 s.
- **Afterwards** the tool closes the pipe (`Browser.close` first), waits for the helper, then
  kills every process of uid 65533 in the container and waits until none is left; the worker's
  usual check after the call (`Sandboxes::settle`) then confirms the container clean.
- **The image** (`deploy/sandbox/Dockerfile`) has `chromium`, `xvfb`, Latin, emoji and
  symbol fonts (no CJK fonts), the managed policy `/etc/chromium/policies/managed/andaime.json`
  and the label `andaime.sandbox.browser=chromium`. `deploy/build-sandbox-image.sh` checks that
  the browser starts as uid 65533 in a locked-down container. The image tag still follows the
  worker's version: a worker with an image built before this has no browser until the owner
  runs the script again.

**Captchas.** A captcha on a page is found and named in the answer. A checkbox that greets the page is clicked once; with
`{"captcha": "auto"}` the agent asks for a longer try of the same kind. Both are free and stay in the container. What
does not pass ends there: the answer says so, and that another source is the way on.

**Paid solving is off until you turn it on.** With a key of [2Captcha](https://2captcha.com) or
[CapMonster Cloud](https://capmonster.cloud) in a worker's `/etc/andaime/worker.env`, an agent may ask for `{"captcha": "solve"}`
(`andaime_web::captcha_solver`):

| Variable of the worker | Means |
| --- | --- |
| `TWOCAPTCHA_API_KEY`, `CAPMONSTER_API_KEY` | The key of the service. Without one, nothing is ever sent to it. |
| `ANDAIME_CAPTCHA_SERVICE` | `2captcha` or `capmonster`, when both keys are set. |
| `ANDAIME_CAPTCHA_DAILY_CAP_USD` | The most this worker spends in a day, 1 dollar unless you say otherwise. `0` turns it off. |

It works for reCAPTCHA and Turnstile, never for hCaptcha or Cloudflare's "Just a moment" page. The worker sends the service the
page's address without its query, the site key and the browser's user agent, and no cookies. The price is
set aside before the request, so the day's limit holds. Many sites forbid automated access in their terms: whoever turns this
on decides that it is allowed where the agents go. Projects under [one limit](#reading-the-web-under-one-limit) have no
`browse`, so none of this: there a bot check stops the site.

### `look`

How an agent sees what it builds: `andaime-tools/src/web/look.rs` builds and serves the project,
`andaime_web::browse::look` opens the pages in the same Chromium as `browse`, over the same pipe,
and the answer is their pictures with a list of what is measurably wrong. It needs an agent's
sandbox and no network: the browser gets no proxy and only opens the call's own server.

- **A call** names up to 50 `pages`, `widths` (375 and 1440 px by default) and `themes`, of which it
  shows 8 views and names the rest for the next call, and where they come from: `root`, a folder of files, served by a small Python server
  (which finds `/about` in `about.html` and answers a missing page with `404.html`), or `start`,
  the project's own server, with its `port` (also in `PORT`). `build` runs first. `actions`
  (`hover`, `key` and those of `browse`) come before each picture; `wait_for` is a CSS selector.
  Paths are relative to the call's `cwd`.
- **Its life.** The build has 240 s, and the server as long to answer while it prints something new,
  for many build the project first: 90 s of silence end the wait. A page has 30 s to load, all views
  120 s, the call 390 s; the controller's exec has 420 s, so the tool always ends first and says
  what it saw. The server runs as the agent's user in the container, the browser as uid 65533.
  Both are gone when the call ends or is stopped: the browser first, then the server.
- **Pages behind a sign-in**: `sign_in` names the page with the form and what to do there; it is done once, and the
  browser keeps the session for every page after it. If the browser is still at a sign-in page then, no page is opened.
  `cookies` are set anew for each view: a session the server knows from its start. A page that sends the browser to a sign-in page is said to be that
  one, worst first, so nobody takes its picture for the page that was asked for.
- **A view** is a fresh tab at that size and theme, a touch screen below 768 px. Before it is
  photographed its fonts arrive, placeholders (`aria-busy`, skeletons, spinners) give way to
  what they stand for (8 s at most, 2 s once the page has shown that they never do), it is
  scrolled once to the end for its lazy pictures, and its animations end. The picture is a JPEG
  of at most 1600 px a side and about 150 KB: a page taller than that is laid out in columns,
  left to right, and cut at 6000 px, saying so.
- **What is measured** (`look/problems/`, a file for each subject, joined to one script that runs in an isolated world of the page, and the browser's
  own events): nothing to see, still loading, failed requests, console errors, no viewport,
  scrolling sideways, text that overlaps, is cut off, runs out of its box or touches the edge of
  the screen or of its box, table columns out of sight, a table stacked for a phone whose values no longer
  say which column they are from, section headings of one rank in three sizes or out of line, a heading beside its own centred
  text or left of a list in the middle, two links side by side that lead to the same place, neighbours with no room between them, a menu bar
  with more in one row than fits (its last entry cut off, a short one on two lines), words torn over several lines, cards that stand crooked (a heading in the cards' own grid, cards
  one below the other with room for more beside them, boxes in a column whose words begin elsewhere in each, or a short text
  centred beside a longer one that begins at the left, or cards with headings that end at different heights in one row), what stands
  a few pixels off (a logo's sign and its word, one entry of a row, a list in the footer and its heading, the second line below a bullet,
  a header with more in its column than fits), a control that looks like plain text, "create your first server" with nothing on the page
  that does it, two fields of one form with more than 96 px of nothing between them, two sizes ("4 GB", "40 GB") that do not say of what, a side
  menu whose groups are a little larger than their entries, no bolder and with no room above them, bars at the top taller than a quarter of a phone's screen, broken pictures
  and links (up to 60 of the page's own), placeholder text (also what a program answered, `{"error": …}`, an address of the site written out as text, and the raw key of a text that is missing, such as `schedules.time_unknown`), text in another language than the page says it is in (told by
  the small words of seven languages), no styles or a style lost (a button in the browser's own font, a heading like
  plain text, a font nobody brings), low contrast, controls without a name, small targets on a
  phone, no visible focus, layout that jumps, missing `alt`, headings out of order, small text (in a drawing
  as well, which shrinks as a whole on a phone),
  uneven or long lines, no icon. Worst first, each with a CSS path and the words on it, 12 a view
  (fewer when the answer would pass 12,000 bytes) and then counts; what one view of a page said is not repeated for the next. A false alarm costs an
  agent more than a missed one, so every rule leaves out what only looks wrong
  (`tests/pages/traps.html` and `tidy.html` hold the known cases). Before a rule is added it is run over well-made public
  pages too, and one that names something there is narrowed or dropped. Taste is not measured: the answer tells the
  agent to judge the pictures, and what a program cannot tell for sure (a stub among full cards, a half-empty last row, the same fact
  twice, sections with uneven distances) the critic is asked for.
- **What is named holds nothing up.** `finish` and `verdict` ask for a look, not for one without faults, so a new rule sends no
  merged work back. What it finds on finished pages the walk (`prove/walk.rs`) puts into its next task, each fault in two tasks at most.
- **The answer's `metadata`:** `looked: true` once at least one page answered below 400 and was
  shown, with `pages`, `widths`, `themes`, `views` and `problems` (a count per kind). A call that
  shows nothing is an error, with `stopped` (`build`, `server` or `browser`) and the end of what
  the build or the server printed.
- **Tests:** `tests/look_browser/` in `andaime-web` runs the driver in a real browser on small
  pages (`--ignored`; it needs a Chromium), and `tests/sandbox/` in `andaime-worker` the whole
  tool in Docker. `ANDAIME_LOOK_PROJECT` and `ANDAIME_LOOK_INPUT` point the latter at any project.

### `web_search`

A controller tool (`run/search.rs`): the query (at most 400 characters, optional `site`,
`lang`, and up to 20 results) goes to the search backends from the controller, which reads no
agent file. An agent whose cluster's profile is `offline`, or an allowlist without `web_search = true`, is not
offered it. Each backend is a
small `Backend` trait object (`andaime_web::search`): the request it makes, and how it reads
the answer, tested against recorded answers.

- **First, optional:** a service of the owner's that answers in SearXNG's form (`[search.first]`, `url`
  and `api_key_env`; the key travels as `Authorization: Bearer`). It is told how many results are asked
  for, five searches start in a second at most, and the tiers below are asked only when it fails,
  rests or finds too little.
- **Tier 1, free, no account, asked together:** DuckDuckGo's HTML page
  (`html.duckduckgo.com/html/`, results read from `.result` blocks, ads dropped, `/l/?uddg=`
  redirects unpacked), Marginalia's public API, and the public APIs of Wikipedia (in the
  query's language), GitHub repositories (unauthenticated: one search every 6 s), Stack
  Overflow (Stack Exchange) and Hacker News (Algolia). The site-specific ones sit out a
  `site` filter for another site, and count only when their results look on topic.
- **Tier 2, optional:** a self-hosted SearXNG or a SearXNG gateway, `[search] searxng_url`
  (its JSON API: `deploy/searxng/README.md`). A base has `/search` added; an endpoint whose path
  already ends in `search` (a gateway's `/v1/search`) is used as given. A gateway's key comes
  from the environment variable named by `search.searxng_api_key_env` and travels only in
  `X-API-Key` (default) or `Authorization: Bearer` (`search.searxng_auth`), never in the file,
  a URL or a log. Its pace is one request a second (60 a minute), and a keyless direct
  instance works unchanged.
- **Tier 3, optional:** the Brave Search API when `BRAVE_SEARCH_API_KEY` is in the
  controller's environment (read by name, sent only in its header, never logged).
- A later tier is asked only while the merged list is short of the results asked for or no
  general web engine answered. Each backend has its own pace, a 10 s timeout and a 2 MB cap;
  redirects are not followed (a key never travels to another origin, and a backend that
  answers one fails with its status); one that refuses or answers with a bot check rests 10 minutes, one that rate-limits rests
  for the time it names (`Retry-After`, GitHub's reset time; an hour when Stack Exchange's quota
  is spent), and the others carry on. The output names which backends answered and which were skipped and why.
- **Merged** by reciprocal rank fusion (k = 60; general engines weigh 1, specialised APIs 0.6),
  duplicates joined on a canonical URL (no `www.`, scheme, fragment, tracking parameters or
  final slash), each result with its title, URL, snippet and the backends that found it. A
  specialised API counts only when one of its first five results holds a quarter of the query's
  significant words (operators, filler and scripts without spaces excepted; at most three words
  are needed). A backend's answer is capped at 100 results and 2,000-character URLs, and a
  duplicate keeps the longer snippet.
- **Settings** shows the search backends read-only: the host that is asked first, the SearXNG host, the API key's variable
  name and whether it is set, and whether Brave is configured. Key values are never sent to the
  panel.

## Services with a hidden key

Agents, and the tests they write, sometimes need a real service that wants a key: a Proxmox to make
virtual machines on, a data API that is asked for counts. They can use it and never see the key. The
owner names the service in `andaime.toml`, and the controller stands between: it checks each request
and adds the key (`andaime_controller::services`).

```toml
[services.census]                       # its name: 1 to 32 lowercase letters, digits and -
url = "https://census.example"
projects = ["fieldwork"]                # who may use it
env = "CENSUS_URL"                      # the variable that holds its address in their commands
about = "Counts of companies."          # told to the agents
header = "X-API-Key"                    # the key's header, and the variable the key is in
key_env = "CENSUS_API_KEY"
allow = ["GET /api/v1/count"]           # nothing else passes
at_once = 2
per_day = 2000
```

`andaime.example.toml` has this one and a Proxmox with a certificate of its own, a key from a file,
uploads and places. All keys:

| Key | Means |
| --- | --- |
| `url`, `projects`, `env`, `allow` | Required. `env` may not be a name that means something to other programs (`PATH`, `HTTP_PROXY`, `GIT_*` …). |
| `header_file` | A file with the whole header on one line, `Name: value`. Read on every use, so a new key needs no restart. |
| `header`, `key_env`, `key_prefix` | Or: the header's name, the environment variable of the controller that holds the key, and what stands before the key, such as `Bearer ` (nothing by default). |
| `cert_sha256` | Exactly this certificate is taken, whatever its name and dates. Without it, the usual roots decide. |
| `about` | At most 2,000 characters, in the instructions of every agent of the project. |
| `at_once`, `per_minute`, `per_day` | Limits, of all users of the service together. A day is one of UTC and is counted across restarts. |
| `max_body_kb` | The largest request body, 1 MB by default, 64 GB at most. |
| `answer_headers` | Headers of its answers that callers get besides those about the answer itself. |
| `places`, `release` | Parts only one call may use at a time (below). |

**The way of a request:**

1. **The address.** When the hub sends a call that runs a command (`shell`, `test`, or `look`, which
   starts the project's server) for a project that has services, an agent's or a check of the merge
   gate, it adds a token and the names of the variables (`ServiceAccess`). The token is the call's
   id and an HMAC of it (`<data_dir>/services.key`, made once, mode 0600). It is worked out anew
   each time a call is sent and stored nowhere. The worker sets
   `CENSUS_URL=http://<its relay>/<token>/census` for that one command: with
   `docker exec --env NAME`, the value in the client's environment, so that neither the container
   nor a list of processes has it. The code of the token is taken out of what the command prints,
   live or at the end.
2. **The relay on the worker** (`andaime_worker::services`) takes the request and hands it to the
   controller's worker port (`/v1/service/…`), over a connection of its own with the worker's
   certificate. Both ways stream. It has no key and decides nothing.
3. **The go-between on the controller** passes a request on only when all of this holds: it comes from
   an enrolled worker; the token's code is right (compared in constant time); its call is open and
   runs on that worker; the call's project has the service; method and path match a rule; the body is
   not too large; and the limits have room. Then it replaces whatever the caller sent in the key's
   header by the key, sends the request, and passes the answer back.

**A rule** is a method, or `*`, and a path: `*` in it is one segment, `**` at its end the rest, also
nothing. Case counts. A query string always passes. The path is read once, and what was checked is
what is sent: `..`, `.`, `//`, `\` and double encoding are refused, however they are written. An
encoded slash is checked both as part of a name and as a separator, and both must be allowed: under
`/content/**` Proxmox's `local:iso%2Fa.iso` passes, and `/api/v1%2Fcount` does not pass for
`/api/v1/count`. Headers that make some servers take a request for another one
(`X-HTTP-Method-Override`, `X-Original-URL` and the like) stay behind. CONNECT and TRACE never pass.

**What a caller reads.** Every refusal is JSON with `"from": "andaime"`, a `code` and a sentence that says
what to do: `not_allowed` with the list of what is, `too_many_today` with `Retry-After`,
`call_ended`, `no_key` and so on. A request beyond `at_once` waits up to 20 s for its turn first. A
redirect is passed on, never followed.

**Where the key is.** Only in the controller: read when it is used, sent only in its header, only to
`url`, past any proxy. It is in no log, no row of the store, no message to a worker and no error. A
service may repeat it, so it is masked in the answer, as it is and as JSON and URLs write it, however
the bytes are cut; answers are asked for uncompressed, and a compressed one is refused. Of the
answer's headers only those about the answer pass (`Content-*`, `Location`, `ETag`, `Retry-After`
…): others can name the account or hold a session of it.

**Long requests.** A body passes through piece by piece, with the length its sender gave. One of
unknown length is held in memory first, up to 16 MB, because not every service takes it otherwise;
past that the caller is told to send `Content-Length`. The service has 120 s to begin its answer after
the last piece of the body, and 60 s between two pieces of the answer. Neither limits the whole.

**Places.** Some things only one call may use at a time, such as the ids and addresses for test
machines. `[[services.<name>.places]]` lists them, each with keys and values of any names.
`GET $PROXMOX_URL/.place` answers `{"place": 1, "ids": "9100-9119", "until": "this command ends …"}`; asked again in the same call,
it is the same one. When none is free it waits up to 60 s and then says so (503, `Retry-After`).

- A place is given back when its call ends, however it ends, with `DELETE $PROXMOX_URL/.place`, or when
  the call's worker has been away for 5 minutes. A call that comes back after that is refused: its
  place may be another's.
- Then the `release` program runs on the controller, once nothing of the call is on its way any more.
  It gets `PLACE`, `PLACE_IDS` (one variable for each of the place's keys), `SERVICE_NAME`,
  `SERVICE_URL`, `SERVICE_HEADER_FILE` and, with a pin, `SERVICE_CERT_SHA256`, and nothing else of the
  controller's environment. The place is free only after it ended with 0. Otherwise it runs again,
  after 10 s and later each time, up to 10 minutes; the third failure in a row is an event for the
  owner. `deploy/services/proxmox-release.sh` removes the guests in `PLACE_IDS`.
- Who holds what is in the store, so a restart forgets none.
- `workers` names the workers that reach what is made in a place, where not all do. On another one a call gets
  no place, and the machine tries a test that makes machines on one of these, whoever asked for it.

**A ready program.** `helper` names a file that `GET $PROXMOX_URL/.helper` hands to whoever asks, read on
every use. Each agent wrote its own program to make a server, with the same mistakes.
`deploy/services/proxmox_server.py` is one: a server that answers by ssh in one call, 28 s after it was
ordered, with `put`, `run`, `restart` and `power_cut`. The ids of the templates at its top are the owner's to
fill in; the pool and the router it finds out itself.

**Outcomes on a real machine.** "Installs with one command on a fresh server" is not shown by a folder that
plays the server. When a project has a service with places, whoever writes the test of an outcome is told to try such
a step on a real one (`robot.place("PROXMOX_URL")`), and the auditor sends back a test that only plays it. A
test like that takes minutes, so it is always tried beside the rounds (`run/prove/apart.rs`): two at once, each in a
checkout of its own, when work on the outcome landed and else once an hour; and no change waits for it at the
gate. When no place is free or no server comes up, the try says nothing about the product and is made again
later. A test counts as one of these when it asks for a place or gives the product the real service; the variable's
name alone says nothing, for most tests ask the stand-in that the recipe puts there.

What gives the place may be a stand-in the test brought along, and that may break. The answer then holds the end of
what the broken program printed, and tells whoever writes the test to mend it first. Without that they called the same
test six times, five minutes each, and heard every time that it was not the test's fault.

A recipe may set the same variable to a stand-in. Then `$REAL_<name>` holds what the setting hides, `robot.place` takes
that, and `"env": {"PROXMOX_URL": "$REAL_PROXMOX_URL"}` in `test.json` starts the product with the real service for this
one test.

**Who hears of it.** The agents' instructions name each service: its variable, `about`, the rules, the
limits and how places work, and that a test without the variable says so and is skipped, never
passed. The planner and the auditor read the same in short. The owner sees in the overview API
(`services`) how many requests were allowed, refused and failed, how many went today, who asked last
and how many places are taken.

**Who reaches the relay.** It starts with the first call that has services, or the first sandbox on the
`default` network. A sandbox on the
`default` network reaches it at the address of Docker's bridge (asked from Docker, port 7311 or
`--services-port`), a command without a sandbox on loopback, and one on the `proxy` network through the
egress proxy's socket, whatever its profile allows. A sandbox without a network gets no address. Each listener is
bound to that one address, never to all, and closes a connection from an address that is neither the
machine's nor in the bridge's network. A neighbour that forges such an address gets no answer: that
goes to the bridge. If the relay cannot listen, the call runs without the variable and its output says
why. A firewall on the worker has to let the containers in: `ufw allow in on docker0 to any port 7311
proto tcp`.

**The package mirror** (`andaime_worker::packages`) is behind the same listener. Every checkout installs its
packages anew, and a sandbox forgets what it fetched: seen live, three workers loaded a terabyte in 17
hours, nearly all of it npm's and pip's same files, until their line was too slow for the checks.

- *How they get there.* A sandbox on the `default` network has a global `npmrc` (`NPM_CONFIG_GLOBALCONFIG`)
  and an `/etc/pip.conf`, mounted read-only, that name the mirror. A project's own registry goes before
  both. Before the first one a container of the image has to get an answer from the mirror; if a firewall
  keeps it out, there are no such settings, the worker's log says so, and npm and pip ask the registries;
  it is tried again after a quarter of an hour.
- *What it keeps.* Files of one version for good, lists of versions for ten minutes; after that it asks
  whether they changed, and serves the old ones when the registry does not answer within five seconds.
  Several who want the same share one download and read along. At most 8 GB, and no more than a fifth of
  what the disk would have free; what nobody wanted for longest goes first (`<data_dir>/packages`).
- *Who fills it.* The worker alone, over HTTPS from `registry.npmjs.org`, `pypi.org` and
  `files.pythonhosted.org`. It takes an address and nothing else, passes no key on and writes nothing to a
  registry, so no agent can lay a package here for the gate to install.
- *What shows of it.* Nothing in a lock file: npm's lists stay as they are, and pnpm's name the mirror,
  since pnpm notes every address that is not its registry's. Yarn 1 reads npm's settings and uses it as
  well; uv, Cargo and Go ask as before.

**Old and new.** A worker says in its capabilities that it can relay (`services`). To one that cannot, the
call goes as before, without the variables, and the controller logs that once per worker. A new worker
under an older controller has its relay for packages only.

**What it does not protect from:**

- *What the rules allow.* A key that can make keys gives one away: with a rule for
  `POST /api2/json/access/**`, an agent could make a Proxmox token and read it. Keep such paths out,
  and give the service a key that itself can do no more than the tests need.
- *The key in another form*, such as base64 or in two parts, in an answer of the service.
- *Leaving one's place.* Places are handed out, not enforced: the go-between does not look for ids in
  requests. A key that is limited to the ids of the places does.
- *A check that is answered from the cache.* With `cache = "run"` a passing check is not run again, and
  the service not asked. Set `cache = "off"` on a check that needs one.
- *WebSockets*, such as Proxmox's consoles: they do not pass.

## Reading the web under one limit

The rules of the web tools hold for one worker, and a command an agent writes keeps to none of them. That is
too little when many agents take thousands of pages from a few sites. For such projects the controller itself
fetches every page, and there is no other way to a site (`andaime_controller::reading`).

```toml
[reading.tables]                        # its name: 1 to 32 lowercase letters, digits and -
projects = ["tables-a", "tables-b"]     # all of them together; they may be made later
user_agent = "TableBot/1.0 (+https://example.org/about-our-bot)"
every_secs = 1                          # from one request to a site to the next
keep_days = 30                          # how long a page is given from the store

pages_per_site = 20                     # left out: as many pages as they need
web_pages_only = true                   # left out: files too
refusals_are_final = true               # left out: until you release the site

[reading.tables.hosts]                  # sites with a longer pause
"api.example.org" = 60
```

Such a project names its sites (`sites`, the profile `own-sites`), and sandboxes are on; with any other network its
settings are refused. Every site on that list is under the limit, also one that is added later; none has to be named here. A
project is under one limit at most. Where two limits read the same site, they share its pace, and nothing else.

**What holds**, for all agents and checks of all these projects, on whichever worker they run:

- **One request at a time to a site**, and `every_secs` from the start of one to the start of the next. Who comes first
  is served first. A `Crawl-delay` in the site's `robots.txt` counts where it is longer. Sites do not wait for each other.
- **A page is fetched once.** A 200 is given from the store for `keep_days`, to every project of the limit. One that
  moved, or that is not there (404, 410), is kept for a day at most. Whoever asks for a page that is on its way gets the same.
- **A site that refuses is left alone.** When a page answers a 429, a 403, a bot check, or when the site does not connect, nothing more goes to
  it, for none of the projects, until the owner releases it. So it is after three requests in a row without a whole
  answer. Pages read before are still given. A 5xx with `Retry-After` is a pause of that length, an hour at most.
- **`robots.txt` is kept to.** It is read before a site's first page, by the same turn, and again after a day. While a site
  answers its `robots.txt` with a 5xx, nothing of it is read. A 4xx `robots.txt` (401 and 403 included) is
  unavailable, which RFC 9309 takes as allowing access: it is kept as none, and the site is not refused for it.
- **One name.** Every request has the `user_agent` above, and no header, cookie or key of who asked.
- **It outlives the controller.** What is stopped stays so, and the first request after a restart waits the whole pause.

**What an owner may ask for besides:**

- **`pages_per_site`: so many pages of a site, and never one more**, by all the projects together. Every request counts, one that
  leads on, finds nothing or breaks off too. Its `robots.txt` does not, and a page from the store does not. After the last one the
  site answers from the store only, and who asks is told so. The count is written down before the request goes; no restart and no
  release sets it back. A larger number in the settings allows the difference. Pages that moved or are not there are kept as long as
  the others then. A site is what stands in the address: `example.org` and `www.example.org` are two.
- **`web_pages_only`: HTML and plain text** (`text/html`, `application/xhtml+xml`, `text/plain`). Anything else, and what has no
  type, is dropped after its headers and never passed on; so is a file that is only called text, after its first bytes. It is
  remembered, and not asked for again.
- **`refusals_are_final`: no release lifts a refusal.** That is a 429, a 403, a bot check (also one that is sent as a page), and with
  this rule also a sign-in: a 401, a page that leads to a sign-in address, or one that shows only a sign-in. A site that did not
  connect or gave no answer has not refused, and can be released.

**How agents and checks read.** `web_fetch` of these projects runs on the controller. `browse` and `web_search` they do
not have. A command, a test or a check of the merge gate finds an address in `PAGES_URL`, for that one call, and puts the
page's own behind it:

```sh
curl -sS --fail-with-body --retry 5 -L "$PAGES_URL/https://docs.example.org/page"
```

It answers as the site did, with `X-Andaime-Page: from the site` or `from the store`, and a redirect leads through the same
address. What is not the site's answer is JSON with `"from": "andaime"` and a `code`: `refused_by_the_site`, `robots_txt`,
`not_on_the_list`, `no_answer`, `too_large` (past 32 MB), `no_pages_left`, `not_a_web_page`, or `wait` with `Retry-After`. A command waits 60 s for its turn and
`web_fetch` 100 s; the page is fetched all the same and is there the next time. The requests go the way of those to
[a service with a hidden key](#services-with-a-hidden-key), and the agents read all of this in their instructions.

**Only what was read before.** A check that holds what a file says against the page it names must not send a request, and must not
wait. It asks as one asks any HTTP cache, with `Cache-Control: only-if-cached`, in an agent's call as in the merge gate:

```sh
curl -sS -L -H 'Cache-Control: only-if-cached' -w '\n%{http_code}' "$PAGES_URL/https://docs.example.org/page"
```

It answers at once: the page as the site sent it, with its age in seconds in `Age`, or **504** and the code `not_in_the_store`, where it
was not read in the last `keep_days`. No request goes out either way, also where the site is left alone. That a page moved or is not
there is told as long as a page is kept; who may have the site asked again gets that for a day.

**Why there is no way around it.** The sandboxes are on the `proxy` network with a list that has no site on it (one name
that never exists), so the worker's egress proxy opens nothing but the way to the controller. What agents may not do is not
asked of them.

**The record.** `GET /api/projects/{project}/reading` has each site with its requests, pages from the store, refusals, what was held
back, who waits, its pause, the pages it was asked for where they are counted, and since when and why it is left alone. `GET …/reading/requests` is every request that went
out, one a line: time (UTC), site, status, bytes, milliseconds, project, who asked, address. `POST …/reading/release` with
`{"host": "docs.example.org"}` lets a site be asked again, without `host` all of them, and `"every_secs": 5` gives it a longer
pause from then on. `closed` in its answer are those whose refusal is final. All three speak of the whole limit, whichever of its projects is named.

The requests leave from the controller, so that is the address the sites see. When its own line is cut, sites look as if they
did not connect: release them once it is back.

## Workers: enrollment and certificates

- **Enrollment.** The owner makes a token (`andaime token create`):
  `andaime1.<id>.<secret>.<CA fingerprint>`. The worker connects without a client certificate,
  trusts the controller through the pinned CA fingerprint, makes its own key and sends `Enroll`
  with a signing request. The controller redeems the token (one SQL statement), signs the
  request for a new id (`w-NN`) and answers `Enrolled`. The certificate names the id, is for
  client authentication only and is valid for 365 days. The worker saves its key (0600), the
  certificate, the CA and its id, then connects with mutual TLS. The certificate's fingerprint is
  the worker's lookup key.
- **Renewal.** At connect and once a day, a worker whose certificate ends within 30 days
  (`andaime_pki::RENEW_BEFORE_DAYS`) makes a new key and sends `Renew` with a signing request on
  its session. The key never leaves the worker. The controller (`hub/renew.rs`):
  - signs it for the session's own worker id, taken from the authenticated connection; whatever
    the request names is ignored. The rules are the enrollment's (`Ca::sign_worker_csr`);
  - refuses a revoked worker, a request for the current key (compared with the connection's
    certificate), a request that does not verify, and more than one renewal an hour per worker;
  - records the new fingerprint beside the current one (`workers.next_fingerprint`), logs the
    signing, records an event and answers `Renewed`.

  The worker checks the certificate (its key, its id, its CA). It saves it beside the current
  pair (`worker.next.key`, `worker.next.pem`), each file written to a temporary file, synced and
  renamed, the key 0600. Then it reconnects with it while its old session is still open. The
  controller makes the new certificate the current one when that session says `Hello`, and
  refuses the old one from then on. Once welcomed, the worker writes the new pair over the old,
  removes the renewed files and closes the old session. To the panel this is one connection
  replacing another, not the worker going away.
- **Crash safety.** At every step one pair works. Until the renewed pair is whole on disk, that
  is the current one, which the controller accepts until the new one is used. After that it is
  the renewed one, which a restarted worker tries first. If the controller refuses the renewed
  pair, the worker deletes it and goes back to the current one.
- **Rekey.** `andaime workers rekey <id>` (`POST /api/workers/{id}/rekey`) sends `Rekey`: the
  worker renews at once, whatever its certificate's end, and the owner's request is not held to
  the hourly limit. The command waits up to 30 s for the switch and says whether it happened.
  This rotates a key that may have been exposed without a new enrollment or a restart; running
  calls go on. Only workers that report `cert_renewal` in their capabilities get `Rekey`; older
  ones are refused with a message saying to update them.
- **Limits.**
  - A worker that stays offline past its certificate's end cannot renew: enroll it again.
  - The controller's own server certificate is renewed at start, not while it runs; it lasts
    two years.
  - A `repo` call (git reads the key and certificate files) that starts in the instant between
    the controller's switch and the worker rewriting its files may fail once, as a tool error.

## Worker updates

A worker opens no port, so a new version reaches it over the connection it opened itself. The owner
builds and signs a release on their own computer, stores it on the controller and starts the
roll-out, from the Fleet page or with `andaime update-workers`. Nothing is ever updated by itself.

- **A release** is the binary, a manifest that names its exact bytes, version, commit, build and
  target, and an Ed25519 signature of the manifest. The build is the time of the build in unix
  seconds (`ANDAIME_BUILD`); it is what "newer" means, and it only goes up. The binary carries the
  same facts in a mark, so signing one for Linux works on any system.
- **Three parties, one decision.** The controller (`releases.rs`, `hub/update.rs`) offers a release
  and serves its bytes on the worker port (`/v1/release/<sha256>`). The worker (`update.rs`)
  downloads it beside its other work, goes on where it was cut, and leaves it in its data dir. Root
  (`andaime-update.path` starts `updater apply-update`) copies it to where only root can write,
  checks the signature with `/etc/andaime/release.pub`, the bytes, the target and the build, and
  only then installs it. Root believes nothing the worker or the controller says.
- **A bad release undoes itself.** Root restarts the worker and waits, 3 minutes at most, until the
  new process says the controller welcomed it. If it does not, the version before comes back. The
  updater is a copy of the last version that proved itself, so a version that does not even start
  is undone too. A journal lets an update cut short by a power loss be finished or undone. If the
  version before cannot be put back, the update ends `Failed` and keeps its journal: the next runs
  try the undo again and leave any newly staged release alone. After 6 such runs the journal is set
  aside as `journal.abandoned.json` for a person; a newer release can still be installed then.
- **What a worker goes through.** The checks of changes and of main it runs get 30 minutes to end,
  for on another worker they would start over, and it gets no new ones. Then the worker is drained
  and its calls get 15 minutes to end. Agents that run none of them move to other workers at once,
  for their next calls would wait as long, and the rest when theirs have ended. This goes on beside
  the look at the other workers, for it can take minutes. Then it installs the
  release, its doctor must find nothing that it did not find before, its sandboxes must work if they
  did before, and it takes work again (unless it was drained before). While it builds the sandbox
  image of the new version, which can take 30 minutes at most, it keeps its place in the roll-out
  and says so.
- **One worker first, then several at a time.** The first goes alone: it is the proof that the
  release works. Then up to half of the roll-out's workers are under way at once, and each that is
  done makes room for the next: 1 at a time of 2 or 3 workers, 3 of 6 or 7, 10 of 20.
  - Never more are away than stay at work, of all workers and of those each running project may use
    (`Hub::may_leave`): the agents and the checks that leave need a place. This is asked when a
    worker starts, and again before it is drained. A worker that is offline does not count as
    staying; one that was drained before takes nothing away. One worker may always go.
  - Those at work with sandboxes go first, and among them those with the fewest checks to end.
    Agents that leave go to no worker that is about to leave as well, while there is another.
  - A worker that is offline at its turn, which comes last, has 90 s to come back, then it is left
    out.
- **A failure or a stop** ends it for every worker that has not started, and for those under way
  whose root does not have the release yet: they take work again. The others go on to their end.
  Each failure is told to the owner. Until the last one has ended, the roll-out is `stopping`.
- **Each step of each worker is stored** before it is taken, all in one row that one task writes, so
  a controller restart goes on with all of them. A row of the version before, with one worker under
  way as `step`, is read as well.
- **Old and new live together.** A worker from before this, or one whose machine is not set up for
  it, works as ever. The panel says that it needs a manual update once:
  `deploy/install-worker.sh` with `--release-key`.
- **Limits.**
  - On a worker installed with `--docker`, the signature protects this way of updating only: the
    worker's user can become root through Docker, so code that takes over the worker process needs
    no update to change the machine.
  - An update brings the binary, and with it the sandbox image. New unit files still need
    `install-worker.sh`. A release with another version number than the controller's is refused for
    workers with sandboxes, whose image is named by it.
  - The controller is not updated this way. When the version number changes, update it first.
  - Whoever has the signing key can install code on every worker that trusts it. It belongs on
    the owner's computer and in a backup, never on the controller or a worker. To change it, run
    `install-worker.sh` with the new public key on each worker.

## Security model

- **Panel:** the owner token is 256 random bits, kept in `<data_dir>/owner.token` with mode
  0600. The panel exchanges it for a session cookie (HttpOnly, Secure, SameSite=Strict); the
  store keeps only the cookie's hash. A request that changes something and comes with a cookie
  must carry `X-Andaime-Request: 1`. The CSP is strict and allows no inline script or style.
  - The panel port serves HTTPS with a certificate from the controller's own CA, made on first
    start; its SHA-256 fingerprint is logged at every start, so the owner can check it in the
    browser. Plain HTTP (`panel_tls = false`) is only for loopback or behind a TLS proxy.
  - Both ports cap connections. On the panel port every connection counts as anonymous (sign-in
    is at the HTTP layer): at most 256 in all and 64 from one address (IPv6 per /64), so one
    client cannot hold all slots; on the worker port connections without a client certificate
    are capped at 64 in all and 8 per address. A WebSocket keeps its connection's place until
    it closes, and a client gets 10 s for its TLS handshake and each request head.
  - API answers (`/api/*`) carry `Cache-Control: no-store` and `Pragma: no-cache`; the embedded
    panel files are kept for good when the address names their version, else revalidated by ETag.
    Only answers to `GET` are packed: one to a change may hold a new token, whose letters its
    packed length could give away to a page that makes the browser ask again and again.
  - Failed sign-ins, on the login page or as a wrong bearer token, are limited per client
    address (5 in a row, then one every 12 s; IPv6 per /64) with `429` and `Retry-After`.
  - The worker port can be bound to loopback (`worker_listen = "127.0.0.1:7301"`) when every
    worker runs on the controller's machine. Otherwise a firewall should let in only the
    worker hosts; every connection needs mutual TLS on top.
  - `deploy/install-worker.sh` installs a worker as a systemd service. It takes the enrollment
    token on standard input, never as an argument, and deletes it once the worker has enrolled.
    With `--docker` it installs Docker and adds the worker's user to the `docker` group, which is
    root on the machine (see "Tools" below); the worker then builds the sandbox image. With
    `--release-key` root also installs versions signed with that key (see "Worker updates").
- **Workers:**
  - An enrollment token pins the CA fingerprint, so it cannot be replayed against another
    controller.
  - The worker makes its own key and sends only a certificate signing request.
  - The issued certificate is for client authentication only.
  - A revoked worker's fingerprint is refused, and a revoked worker cannot renew: its renewed
    certificate, if it has one, is refused too.
  - Certificates are renewed with a new key over the session, signed for the session's worker
    id only; the old certificate is refused once the new one is in use (see above).
- **Tools:**
  - The file tools refuse paths inside the worker's data dir (its key, certificate, CA and
    journal), checked after resolving symlinks; for a sandboxed agent they also open what they
    checked through no link.
  - Without a sandbox, `shell` runs as the worker's user and can read the worker's key. Such
    calls are for trusted work only: the owner's own execs.
  - **With a sandbox, isolated:** the worker's data dir and key, the rest of the
    workspace and other agents' folders (neither mounted nor reachable by the file tools,
    links included), the worker's processes and environment, the image's files (read-only),
    privileges (no capabilities, `no-new-privileges`, Docker's seccomp and AppArmor profiles,
    never root), the machine's resources (processes, memory, CPUs), and time: nothing an
    agent's call starts outlives it.
  - **The `repo` tool's git** runs as the worker, but never reads what the agent can write
    beyond the files it commits: the git directory is the worker's, git never looks in the work
    tree for one, and everything that could start a program is off on the command line. Agents see their git directories read-only. Git never
    follows a checkout the agent swaps for a link: it runs on the checkout held out of the
    agent's reach (see Repositories and git).
  - **The `proxy` network** lets out only what the profile allows, through the
    worker's proxy: no route, no DNS and no other container is reachable, and an allowed name
    cannot lead to a private, special-purpose or the worker's own address.
  - **Services with a hidden key** are used through the controller, which adds the key: no worker,
    sandbox, log or answer has it. What an agent can do with such a service is what its rules allow
    (see "Services with a hidden key").
  - **The web tools** run their programs in the agent's container as uid 65533, apart from
    the agent's files; the browser has no sandbox of its own (`--no-sandbox`, see Web tools),
    so a browser exploit is held by the container alone. They take the agent's sandbox lock
    alone, like `shell`, and leave nothing running: each web program runs in a session and
    process group of its own whose leader's pid is recorded in `/tmp`, so stopping one program
    after it ends touches only its own processes. A program run on the worker without a
    sandbox also has its local process group killed after a normal exit, not only on timeout.
  - **Not isolated yet:**
    - *The `default` network* (the `direct` profile). Docker's bridge, unfiltered: an agent
      can reach the internet, the controller's ports, the local network and any cloud
      metadata endpoint. Give clusters an `allowlist` profile, or `offline`.
    - *What an allowed host passes on.* The proxy checks where a connection goes, not what it
      carries: anything the agent can read can be sent to an allowed host.
    - *The gate's checks on a worker without Docker,* or on one older than the gate's sandboxes.
      They run as the worker, on code an agent wrote: a project's tests can read the worker's key.
      Update such a worker, or keep the gate off it.
    - *Installs of declared tools.* They run in containers of their own that see no repository, but
      on Docker's bridge, whatever the agent's network profile: an agent without network can still
      make its worker fetch a tool or a Debian package it names, and what its publisher put in it
      then runs in the sandboxes that asked for it. A Debian package's own scripts run as root
      while its image is made, in a container with few capabilities.
    - *The worker's uid.* Containers have no user-namespace remapping: a container escape (a
      kernel or runtime bug) would act as the worker's user.
    - *Web search queries.* `web_search` sends the agent's query from the controller to
      third-party search services (and to SearXNG or Brave when set), outside any sandbox:
      an agent can put what it read in a query. Only `offline` clusters are refused.
    - *The `docker` group.* The worker's user is in it, which is root on the machine: a
      compromise of the worker process itself (not of an agent) is one of the machine. Sandbox
      workers should hold nothing else of value.
    - *Disk.* `/work` has no quota, so an agent can fill the workspace's disk (new work then goes to
      other workers, see "Room on the workers"); `/tmp` counts
      against its memory limit. The worker cleans stale folders and caches every five minutes and
      refuses heavy calls before it reaches zero, but an agent writing inside its own checkout can
      still use what room it has. `git add` copies what the agent wrote into the worker's git
      directory and pushes it, with no size limit either.
    - *Folders inside a held checkout.* Holding a checkout keeps its own name out of the
      agent's reach, not the folders in it: a process of the agent's that outlived its call
      (which the cleanup exists to prevent) and works inside the checkout could swap one of them
      for a link while `git add` walks it.

## Code from Codado

Andaime reuses ideas and code from Codado (MIT, same author), version 0.6.2 at commit 55c8c00.
It does not depend on Codado. Code is taken only where Andaime needs it, then cleaned up and
adapted. `docs/PROVENANCE.md` lists what came from where.
