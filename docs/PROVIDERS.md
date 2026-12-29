# Model providers

Andaime does not run models. It asks a **provider**: a public service, a gateway, or a server of your own. This page
says what a provider must be able to do, how to find out how much it can take, and how to set it up.

**On this page:** [what it must be able to do](#what-it-must-be-able-to-do) · [measure it](#measure-it-first) ·
[settings](#settings) · [which model does what](#which-model-does-what) · [several keys, several
providers](#several-keys-several-providers) · [how the pace is kept](#how-the-pace-is-kept)

## What it must be able to do

Andaime sends `POST <base_url>/chat/completions` with your key as `Authorization: Bearer …`, in the form of the OpenAI
chat API. The provider needs:

- **Streaming.** Every answer is read while it is written.
- **Tool calls**, with `tool_choice` `"required"` and with a named tool. Agents do everything through tools. A model that
  does not call them well is of no use here, however clever it is.
- **A limit for the length of an answer**, as `max_tokens`. If a model asks for `max_completion_tokens` instead, as
  OpenAI's newer ones do, Andaime notices it at the first request and says it that way from then on.
- **Room for a long conversation.** The setting `context_window` begins at 65,536 tokens. With less, agents have to sum up
  what they did more often, and forget more.

It is good to have:

- **`usage` in the answer**, with the cached tokens. Andaime asks for it with `stream_options.include_usage`. Without it,
  the daily limit counts the most a request can have cost.
- **`Retry-After`** with "too many requests" (429). Andaime then waits as long as it says.
- **A prompt cache.** Every request of an agent begins with the same long text as the one before. A lower price for that
  part can matter more than the price of the output.
- **Pictures as input** (`accepts_images = true`). Without it, agents get a picture of a page as a line of text, and nobody
  sees whether the page looks right.

The address is `https://…` for a service somewhere else. Plain `http://` works too and is meant for your own machine or
network: your key and your code travel unencrypted then, and the controller says so in its log.

We keep no list of services that work. Services change, and we do not promise what we have not tested. Measure yours.

## Measure it first

`andaime bench` asks the provider small questions and finds out how fast it answers, how many requests it takes in a
second, how many at the same time, and whether its word about waiting is true. The settings are those of your
`andaime.toml`.

```sh
sudo -u andaime-controller andaime bench --provider main \
  --env-file /etc/andaime/providers.env --out /var/lib/andaime/bench-report.json
```

This costs a little: it sends real requests, 2000 at most (`--max-requests`), with short answers. An example, made with
the pretend provider that comes with Andaime:

```text
main (account main, 127.0.0.1:8099)
  fake-large
    speed        first token p50 0.16 s, p95 0.16 s · 581.5 tok/s p50 (5 samples)
    rate         1/s ok · 2/s 38% 429 · 3/s 67% 429 → sustains 1/s, accepted at most 1.25/s
    concurrency  1 ok (peak 1) · 2 ok (peak 1) · 4 40% failed (peak 1) → 2 clean
    retry-after  429 said wait 2.00 s; at half of it: lazy; after it: lazy
    replies      60: lazy 38 · empty 1 · dropped 1 · 429 20
```

How to read it:

| Line | What it says | Where it goes |
|---|---|---|
| `speed` | How long until the first word, and how fast it writes. | |
| `rate` | How many new requests in a second it takes without refusing. | `limits.max_rps` |
| `concurrency` | How many answers it writes at the same time. | `streams`, `limits.max_concurrency` |
| `retry-after` | Whether waiting as long as it says is enough. | |
| `replies` | What came back. "lazy" is an answer without a tool call. | |

Do this when nothing else uses the same account. `--phases speed` measures only the speed.

## Settings

A provider is a block in `/etc/andaime/andaime.toml`. The word after `providers.` is yours to choose. The key is never in
this file, only the name of the variable that holds it. The variable is in `/etc/andaime/providers.env`.

Addresses, model names, limits and prices below only show the form. Take the real ones from your provider's own pages.

### A public service

```toml
[providers.main]
base_url = "https://api.example.com/v1"   # what stands before /chat/completions
api_key_env = "MAIN_API_KEY"
model = "large-model"
fast_model = "small-model"                # for watchdogs; may be left out
context_window = 128000                   # tokens it reads at once
max_tokens = 8192                         # the longest answer
accepts_images = true
streams = 16                              # answers at the same time

[providers.main.limits]
max_rps = 2                               # new requests in a second
max_concurrency = 16

[providers.main.prices]                   # dollars for a million tokens
input_cache_hit = 0.10
input_cache_miss = 0.50
output = 2.00

[budget.main]
target_dollars_per_day = 20.0             # past this, the panel warns
cap_dollars_per_day = 40.0                # at this, no more requests until the next day
balance_floor = 0
```

The `base_url` of some well-known services, as we know them. We have not tested their models:

| Service | `base_url` |
|---|---|
| OpenAI | `https://api.openai.com/v1` |
| DeepSeek | `https://api.deepseek.com` |
| OpenRouter | `https://openrouter.ai/api/v1` |

### A server of your own

Programs such as vLLM, Ollama and the server of llama.cpp speak this API. Look up there how tool calls are switched on;
often that is a setting of its own.

```toml
[providers.local]
base_url = "http://127.0.0.1:8000/v1"
api_key_env = "LOCAL_API_KEY"             # any word, if your server asks for none
model = "the-name-your-server-shows"
context_window = 65536                    # not more than the server was started with
streams = 4                               # as many as your hardware writes at once

[providers.local.limits]
max_rps = 10
max_concurrency = 4
reserve_for_control = 1
```

A provider without `[budget]` has no daily limit.

### Which model does what

```toml
[roles]
overseer = { provider = "main", model = "large-model" }
master = { provider = "main", model = "large-model" }       # plans, and reviews every change
watchdog = { provider = "main", model = "small-model" }

[roles.worker]                                              # builders and researchers
provider = "local"
model = "the-name-your-server-shows"
```

- `worker` does most of the work, so its price matters most. `master` reviews what the others made, so its judgement
  matters most.
- If `worker` uses a provider with a budget, write `allow_budgeted = true` in it. That is a guard against spending by
  accident.
- `planner` and `audit` can be set apart from `master`, and `desk` apart from `overseer`.

## Several keys, several providers

**More keys of one service:**

```toml
[[providers.main.keys]]
id = "k1"
api_key_env = "MAIN_API_KEY"
streams = 16

[[providers.main.keys]]
id = "k2"
api_key_env = "MAIN_API_KEY_2"
streams = 16
```

Whether two keys give twice the speed depends on the service. If it counts each key by itself, leave it like this. If it
counts the whole account, set `rate_scope = "account"` in `[providers.main]`: then both share one limit. Read your
provider's terms before you use several accounts.

**More providers for one role:**

```toml
[roles.worker]
provider = "local"
model = "the-name-your-server-shows"
allow_budgeted = true
pool = [{ provider = "main", model = "large-model" }]
fallback = { provider = "main", model = "small-model" }
```

- `pool` lists others in order. One is used when those before it are full, blocked, or have failed. An agent goes back to
  an earlier one as soon as it can. When all are full, a request stands in the line of the first one, unless an answer is
  due 15 seconds sooner elsewhere; and it leaves the line for whichever has a place free first.
- `fallback` is used when a model says that its own limit is reached.
- `choices` are models that only a project gets which names them (`model` in its settings): for a second opinion, or a trial.
- **Several models at one account** wait in one queue when their entries have `rate_scope = "account"`, and their keys the same
  `billing_account` and the same `limits`. The weights of the projects then say who is next, whatever the model. With an
  account of its own for each model, a busy model fills the places and the others are refused.
- A request with a picture goes only to those with `accepts_images = true`, and a long one only to those whose
  `context_window` holds it.

## How the pace is kept

All requests of an account go through one place, for all projects together.

1. **It paces beginnings.** At most `max_rps` new requests begin in a second. How many run at once is only an upper limit.
2. **A 429 stops the account.** Nobody begins a request until the time is over that the provider named, or one second if it
   named none. Then the pace is one fifth lower.
3. **It climbs again** after three quiet seconds, step by step, back to `max_rps`. With `climb_rps` it goes on beyond that,
   slowly, while requests wait and nobody is refused.
4. **Some room is kept free.** `reserve_for_control` places belong to the overseer and to those who plan and review, so that
   a crowd of builders cannot lock them out.
5. **402 means no money.** That account is left alone for an hour.

If agents wait although your provider could do more, `max_rps` or `streams` is too low. If you see many 429s and little
work, they are too high. The page **Providers and limits** shows both.

All settings with their defaults are in [andaime.example.toml](../andaime.example.toml). How it is built:
[Several projects on one account](ARCHITECTURE.md#several-projects-on-one-account),
[Recovery ladder](ARCHITECTURE.md#recovery-ladder).
