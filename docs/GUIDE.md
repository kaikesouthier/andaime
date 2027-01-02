# Guide

The handbook for the owner of an Andaime controller. If you have not started one yet, begin with the
[quick start](QUICKSTART.md). This page answers "how do I…".

**The controller:** [install](#install-the-controller) · [workers](#workers) · [providers](#model-providers) ·
[daily limit](#a-daily-spending-limit) · [people](#people-and-their-rights) · [backups](#backups) ·
[updates](#updates) · [moving](#move-to-another-machine) · [where files are](#where-files-are)

**A project:** [the brief](#a-good-brief) · [how many agents](#how-many-agents) · [scripts](#from-a-script) · [goals](#goals) ·
[decisions](#decisions-that-wait-for-you) · [checks and the merge gate](#your-own-checks-and-the-merge-gate) ·
[tools](#the-tools-your-project-needs) · [websites](#what-agents-may-reach) ·
[hidden keys](#services-with-a-hidden-key) · [skills](#skills) · [taking the code](#take-the-code)

**When you look for something:** [the panel, page by page](#the-panel-page-by-page) ·
[troubleshooting](#troubleshooting)

## Install the controller

On Debian or Ubuntu with systemd, build Andaime and run its installer, as the [quick start](QUICKSTART.md#1-set-it-up)
shows:

```sh
cargo build --release
sudo deploy/install.sh
```

It sets up the controller and a first worker on this machine. With `--no-worker` it leaves the worker out, for a
controller whose workers are elsewhere. `--help` lists all options, also those that answer its questions beforehand, so
that a script can run it.

What you may want to change afterwards is in `/etc/andaime/andaime.toml`. The installer writes one provider and one model
for all roles. [andaime.example.toml](../andaime.example.toml) shows most other settings, each with a line that explains
it. A setting Andaime does not know is an error, so a typing mistake is found at once.

After each change, check first and restart then. A project that runs goes on by itself afterwards.

```sh
sudo -u andaime-controller andaime check-config \
  --env-file /etc/andaime/andaime.env --env-file /etc/andaime/providers.env
sudo systemctl restart andaime-controller      # takes up to a minute
```

Commands such as `andaime token create` read the owner token, so run them as the controller's user:
`sudo -u andaime-controller andaime …`. `andaime --help` lists them.

### Setting it up by hand

For another Linux with systemd, or if you want to know each step. The installer does the same.

1. The program, a user of its own, a folder for the settings, and two files for keys. Both files must exist, even if one
   stays empty. The controller also needs `git`:

   ```sh
   sudo install -m 0755 target/release/andaime /usr/local/bin/andaime
   sudo useradd --system --home-dir /var/lib/andaime --shell /usr/sbin/nologin andaime-controller
   sudo install -d -m 0755 /etc/andaime
   sudo install -o root -g andaime-controller -m 0640 /dev/null /etc/andaime/andaime.env
   sudo install -o root -g andaime-controller -m 0640 /dev/null /etc/andaime/providers.env
   ```

2. Your provider's key, as one line in `/etc/andaime/providers.env`: `MAIN_API_KEY=your-key`.

3. The settings, in `/etc/andaime/andaime.toml`. This is enough to begin with. Change the address, the model's name (it
   stands there five times), the prices and the two limits:

   ```toml
   [controller]
   panel_listen = "127.0.0.1:7300"      # the panel, on this machine's own address only
   panel_tls = false                    # so plain HTTP is fine
   worker_listen = "127.0.0.1:7301"     # where workers dial in

   [providers.main]
   base_url = "https://api.example.com/v1"
   api_key_env = "MAIN_API_KEY"
   model = "the-model"
   context_window = 131072              # tokens the model can read at once
   streams = 8                          # answers it may write at the same time

   [providers.main.limits]
   max_rps = 2                          # new requests in a second
   max_concurrency = 8

   [providers.main.prices]              # dollars for a million tokens
   input_cache_hit = 0.10
   input_cache_miss = 0.50
   output = 2.00

   [budget.main]
   target_dollars_per_day = 7.0         # from here on, the panel warns
   cap_dollars_per_day = 10.0           # here every request waits until the next day (UTC)
   balance_floor = 0                    # the provider is not asked for the balance

   [roles]                              # which model does what
   overseer = { provider = "main", model = "the-model" }
   master = { provider = "main", model = "the-model" }
   watchdog = { provider = "main", model = "the-model" }
   worker = { provider = "main", model = "the-model", allow_budgeted = true }

   [sandbox]                            # each agent in a container of its own
   enabled = true
   memory_mb = 4096
   ```

4. Run `check-config` as above. When it says `ok`, start the service:

   ```sh
   sudo install -m 0644 deploy/andaime-controller.service /etc/systemd/system/
   sudo systemctl daemon-reload
   sudo systemctl enable --now andaime-controller
   ```

5. A worker on the same machine. This makes a token and hands it to the script for workers, which is made for Debian and
   Ubuntu:

   ```sh
   sudo -v
   sudo -u andaime-controller andaime token create | sudo deploy/install-worker.sh \
     --controller 127.0.0.1:7301 --binary target/release/andaime \
     --unit deploy/andaime-worker.service --docker
   ```

### Open the panel to other computers

There are three ways, the safest first:

1. **Keep it closed.** `panel_listen = "127.0.0.1:7300"` and `panel_tls = false`. You reach it through
   `ssh -L 7300:127.0.0.1:7300 you@the-controller`, at `http://127.0.0.1:7300`.
2. **Behind your own web server**, such as Caddy or nginx, with a certificate for your name. The same two settings, and
   the web server passes requests on to `127.0.0.1:7300`. It must pass on WebSockets and the `Host` header as they are.
3. **With Andaime's own certificate.** `panel_listen = "0.0.0.0:7300"` and `panel_tls = true`, which are the defaults.
   The browser warns, because the certificate comes from the controller itself. Compare its SHA-256 fingerprint with the
   one in the log: `journalctl -u andaime-controller | grep cert_sha256`.

## Workers

A worker runs what agents type. It dials the controller, so it needs no open port. It must be Linux with systemd; the
install script is made for Debian and Ubuntu.

**A worker is trusted with your projects' code, and with `--docker` it is as good as root on its machine.** Give it a
machine that holds nothing else of value.

### Add one on another machine

1. Let workers in. In `/etc/andaime/andaime.toml` set `worker_listen = "0.0.0.0:7301"` and restart the controller. (On a
   new controller, `sudo deploy/install.sh --worker-port 0.0.0.0:7301` does it from the start.) Open port 7301 in your
   firewall for the workers' addresses only.
2. Copy four files to the new machine, into one folder: the program `target/release/andaime`, and from `deploy/`:
   `install-worker.sh`, `andaime-worker.service`, `andaime.slice`.
3. On the controller, make a token. It lets one worker in, within 24 hours:

   ```sh
   sudo -u andaime-controller andaime token create
   ```

4. On the new machine, in that folder, start the script, paste the token and press Enter:

   ```sh
   sudo ./install-worker.sh --controller controller.example:7301 --docker
   ```

It ends with "Enrolled as w-02." The worker then builds the image for agents' containers, which needs the internet and
takes some minutes. On the **Fleet** page it says **agent sandboxes** when it is ready. **Add a worker** on that page shows
a way to do steps 3 and 4 in one line over SSH, so that the token is never on a screen.

Without `--docker` there are no containers. Agents then run as the worker's user and can read the worker's own key. Use
that only for a try with code you trust.

### Look after them

- **Take one out for a while:** on **Fleet**, open the worker and choose **Drain**. It gets no new work, and its agents go
  on elsewhere. **End drain** brings it back.
- **See whether its folder is in order:** open it and choose **Check workspace**. The worker looks at the checkouts of its
  agents and says what is wrong with them.
- **Remove one for good:** drain it, then **Revoke**, or `andaime revoke w-02`. It can never connect again. On the
  machine, stop the service and delete its folders, as in
  [Stop it, start it, remove it](QUICKSTART.md#stop-it-start-it-remove-it).
- **A new key for one:** `andaime workers rekey w-02`. Nothing has to stop for it.
- **Certificates** last a year and renew themselves while the worker is connected. A worker that was off for longer has to
  be enrolled again.

## Model providers

A provider is a service that runs a model and speaks the OpenAI chat API. [Providers](PROVIDERS.md) says what it must be
able to do, has examples, and explains keys, limits and fallbacks. In short:

- `[providers.<name>]` in `andaime.toml` says where it is, which model it has and how fast you may ask it. The key itself
  is in `/etc/andaime/providers.env`; the settings only name the variable.
- `[roles]` says which model does what: `worker` for the many who build and research, `master` for those who plan and
  review, `overseer` for the one that looks after all, `watchdog` for the small ones that notice who goes in circles.
- A common choice is a cheap model with much room for `worker` and a stronger one for `master` and `overseer`.
- Several keys of one service go into `[[providers.<name>.keys]]`. A second provider for the same work goes into the
  role's `pool` or `fallback`.

The panel's **Providers and limits** page shows how each of them does now.

### A daily spending limit

Give every provider that costs money its prices and a budget:

```toml
[providers.main.prices]          # dollars for a million tokens
input_cache_hit = 0.10
input_cache_miss = 0.50
output = 2.00

[budget.main]
target_dollars_per_day = 5.0     # past this, the panel warns
cap_dollars_per_day = 10.0       # at this, no more requests until the next day
balance_floor = 0
```

- A day goes from midnight to midnight, UTC. All projects spend from the same budget.
- Andaime counts what each answer says it used, times your prices. Where an answer says nothing, it counts the most it
  can have cost. Wrong prices make a wrong limit.
- At the cap, requests are refused before they are sent. The last ones may pass it by a few cents.
- A role that does task work is kept off a provider with a budget unless you write `allow_budgeted = true` in it. So
  nobody spends your money by accident.
- If your provider tells the balance of an account, `balance_url` and `balance_floor` make the panel warn when it gets low.

Set a limit at the provider too, where it has one. That one holds even if Andaime is wrong.

## A good brief

The brief is what you write when you make a project. Everything else comes from it: the goals, their tests, the plan. Your
words are kept as the file `BRIEF.md` in the project, and no agent may change it.

What a brief needs:

- **What it is, and for whom**, in two sentences.
- **What a user can do**, one line each, from the user's side. "I see my appointments of the week" can be tested. "A modern
  calendar module" cannot.
- **What happens when something goes wrong**, where it matters.
- **What must be so**: a language, a database, a service it talks to, a style.
- **What you do not want.** This saves the most money.

One complete example:

```markdown
# Table booking

A website where guests of one small restaurant book a table, and where its two waiters see who comes.

## Guests

- I choose a day, a time and how many we are, and see at once whether there is a table.
- I give my name and phone number and get a booking with a code of six letters.
- With the code I can look at my booking and cancel it, without an account.
- If somebody takes the last table while I type, I am told and offered the two nearest free times.

## Waiters

- I sign in with a password and see today's bookings by time, with name, number of people and phone.
- I can add a booking for somebody who calls, and mark one as arrived or not come.
- I set the number of tables, their sizes, and the days we are closed.

## It must be so

- Python with SQLite, one program that starts with one command. No outside service.
- Pages work on a phone. Text is in Portuguese; dates as 27/12/2026.
- Bookings are still there after a restart.

## Not wanted

No payments, no e-mail, no app, no more than one restaurant.
```

What makes a brief bad:

- It describes a solution ("use microservices") and not what people do with it.
- It says "like the big ones" or "modern and scalable". Nobody can test that, so everybody reads something else in it.
- It leaves the important question open and does not say so. If you have not decided, write that: Andaime then asks you.
- It asks for ten products at once. Begin with the part that must work first, and add the rest later.

While you make the project, **Show me the list first** lets only the first goal be worked on until you agree to the
whole list. Use it the first few times. **Edit brief** on the **Project settings** page changes the brief later, also while
agents work. Only what rests on the changed parts is looked at again.

## How many agents

**New project** in the panel asks for a number of agents. There are two kinds of team:

- **Under 20: a small team.** Exactly so many agents work, and the team does not grow. About a sixth of them find things
  out, a sixth plan, at least one each, and the rest build. With 2 or 3 agents, one finds things out and the others build.
  Building starts from your brief at once. Take 4 to 8 for a small program.
- **From 20 on: a big one.** Ten agents find things out, ten plan, and at least ten build. It begins with a set of
  documents, up to 60: research, and one plan made of it. Then it grows to 128 agents while there is work. That is for a
  big product, and it costs accordingly.

If you leave the field empty, Andaime takes 30, or fewer where your workers or your provider cannot carry so many. In every
project, those who hand out the work, review it and look after the others come on top.

For another team, press **Team and internet** on the **Project settings** page. A project that runs stops for a moment and
goes on with the new team. [From the terminal](#from-a-script) you can set a little more:

```sh
owner --request PATCH --data '{"team": {"build": 6, "research": 1, "plan": 1}, "max_agents": 8}' \
  http://127.0.0.1:7300/api/projects/notes
```

| What you set | What it means |
|---|---|
| `team` | How many always build, research and plan. At least one must build. |
| `max_agents` | How far the team may grow while work waits, 256 at most. |
| `wave_tasks` | How many documents the research at the beginning may write: 0 for none, or 20 to 1000. |
| `weight` | This project's part of the models when several want them, counted by the time it is answered: 2 gets twice what 1 gets. |
| `model` | One of the models of `[roles.worker]`, or several with commas between them: all agents of this project work with these and no other. `""`: with all again. |
| `ai_only` | The only AI servers (names of `[providers]`, or of models) that get anything of this project, whoever asks: also what steers, plans and reviews. When they are full or away the project waits. `[]`: no such limit. |
| `fills_in` | For material that nobody should trust, such as the code of malware: the agents only read, and write nothing but answers, into the folders you name here. See "Only read, never run" below. `[]`: they work as usual. |
| `reviewer` | `false`: no agent reviews the work, your checks decide alone. Only where `fills_in` is set and the project has a check. |
| `critic` | `false`: once a goal works, nobody looks for more than it asks. No red team, no other type of agent, none of the critic's questions. For work whose goals are all you want, such as a collection of tables. |
| `as_written` | `true`: the tasks you hand in keep their title, text and test. The agents that steer may still change where such a task works and when it goes on, but not what it asks, and they put no other task in its place. When its test is wrong, only you can mend it: hand in a better one. |

If your project is described in `andaime.toml`, Andaime does not write your change into that file. It remembers it, and
goes by it until you change the same line in the file yourself.

More agents are not always quicker. They share your provider's speed, the workers' processors and the merge gate. If
agents wait, the Overview says for what.

### Only read, never run

Some material must not be run or followed, only looked into: malware, a stranger's code, texts that try to talk to an
AI. Make the project, and before you start it set `fills_in` to the folders of the answers, such as `["answers/"]`.
Then this holds for all of it:

- The agents can read files, search in them and write answers. They have no command line, no tests, no browser and no
  notes to each other. A file outside those folders cannot be written, handed in or merged.
- The agents and the checks have no network at all.
- The only commands that run are your own, from the project's settings: its checks. Anything else is held back before it
  reaches a worker, whoever asked for it.
- There are no goals with tests, because a test runs what was built. The planner, or you, gives out the pieces.
- An agent reviews every answer before it is merged. When your check already says what a good answer is, set `reviewer` to
  `false`: then it decides alone, and the model is asked less than half as often.

Your check is a script that only looks at the form of the answers. Let it read nothing but the answers, and name it under
`owned` so that no agent changes it. Lay the material in a folder of its own, because a few files at the top of a
repository, such as `mise.toml` and `Aptfile`, say what the workers install. The texts themselves still go to your AI
provider: `ai_only` says to which.

### From a script

What the panel does, you can also ask for from the terminal, on the controller. First a helper that sends something in your
name. Other sections of this guide use it as well:

```sh
owner() {
  sudo -u andaime-controller andaime owner-token | sed 's/^/Authorization: Bearer /' |
    curl --silent --show-error --header @- --header 'Content-Type: application/json' "$@"
  echo
}
```

Then a project from the file `brief.md`, with a team of six, and its start:

```sh
python3 -c 'import json; print(json.dumps({"id": "notes", "name": "Notes", "agents": 6,
  "brief": open("brief.md").read()}))' > project.json
owner --data @project.json http://127.0.0.1:7300/api/projects
owner --request POST http://127.0.0.1:7300/api/projects/notes/start
```

Each command answers with a line of JSON. An answer with `"error"` and a sentence says what is wrong.

### Who does what

| Role | What it does |
|---|---|
| Researcher | Finds things out, reads the web, writes documents and the tests of goals. |
| Planner | Plans, and splits work into tasks. |
| Builder | Writes the code of one task on a branch of its own. |
| Auditor | Reads every change before it lands, and every test before it counts. |
| Specialists | Look at the finished product for one thing each: a red team, a breaker, an inspector, a newcomer, a speed tester, a fact checker and a copy editor. `[critic] specialists` switches types off. |
| Overseer | Looks after all others and asks you what only you can decide. |
| Watchdogs | Small and cheap. They notice an agent that goes in circles and pause it. |

## Goals

A goal is one sentence about what a user can do, with a few steps, and a test that tries them on the running product. The
Overview lists them.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="art/screenshots/goals-light.png">
  <img src="art/screenshots/goals.png" alt="The goals of a project on the Overview: each is one sentence with a mark that says whether it works, and one segment for each of its steps" width="100%">
</picture>

| It says | What it means | What you can do |
|---|---|---|
| **Works** | Its test passed on the finished code. | Look at it yourself now and then. |
| **Not tried yet** | Nothing was built for it, or its test is not written. | Nothing. |
| **Does not work yet** | The test stops at a step. The line says which. | Nothing. Somebody is on it, or will be. |
| **Broke** | It worked before and does not now. | Nothing. This is repaired before other work. |
| **Stuck** | Several builders did not get further. | Read the last result. See below. |
| **Waits for you** | It needs a word or a look from you. | Answer the card. |

**A stuck goal** is tried again by itself, first after 30 minutes, then after longer and longer times, up to 8 hours. Its
card has **Try now** and **Leave it alone**. Before you press either, open the goal and read what the test saw. Often one of
these is true:

- The brief says something that cannot be, or two things that do not fit together. Change the brief.
- It needs something the workers do not have: a key, a program, a website that is closed. Give it, or say that it must do
  without.
- The goal is too big. Write it as two in the brief.
- The model is too weak for it. Give the workers a stronger one.

**A goal that asks for your eye**, such as "the pages look finished", comes as a card with pictures. **Looks good** makes it
work. **Change this** takes a sentence of yours and makes work of it.

## Decisions that wait for you

What only you can decide stands on the Overview under **Needs you**, and for all projects on **All work**. These are matters
of money, scope, approval, security, and machines. Nothing else is asked.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="art/screenshots/decision-light.png">
  <img src="art/screenshots/decision.png" alt="A decision card under Needs you: a short question, two or three answers with what follows from each, one of them recommended" width="100%">
</picture>

A card has a short question and two or three answers. One is recommended, and each says what follows from it. One click
answers. Most work goes on while a card waits; what does wait for it is named on the card.

## Your own checks and the merge gate

Every change goes through the merge gate before it lands on the branch `main`. The gate merges it in a fresh checkout,
runs your checks there, and has an auditor read it. [How it works](HOW_IT_WORKS.md#the-merge-gate) tells the whole way.

A check is any command that ends with 0 when all is well. A project made in the panel has one, called `ci`: it runs the
file `ci.sh` in the project's top folder, once there is one. The builders write that file, so you need not. **Project
settings** shows the checks.

To add one of your own, open the project's settings with
`sudo -u andaime-controller nano /var/lib/andaime/projects/notes/project.toml`, write it at the end, and restart the
controller:

```toml
[[project.checks]]
name = "style"
command = "python3 -m compileall -q ."
timeout_secs = 120
```

A good check:

- **Is quick.** Each change waits for it, and it runs again for each group that lands.
- **Gives the same answer each time.** A check that asks the internet fails when the internet does.
- **Needs only what the project declares.** It runs in a container of its own, with those tools.

**Files only you may change.** Name them when you make the project, or later. A change that touches one of them goes back:

```sh
owner --request PATCH --data '{"owned": ["ci.sh", "legal/"]}' http://127.0.0.1:7300/api/projects/notes
```

**What every change must meet**, such as how the product speaks or how money is counted. Who builds, who reviews and who plans
reads it, and a reviewer sends back what breaks it. The brief alone does not do that: a reviewer gets the task and the change.

```sh
owner --request PATCH --data '{"standards": "## Sources\n\nEvery number names the page it comes from."}' \
  http://127.0.0.1:7300/api/projects/notes
```

An empty text takes it away. If your project is described in `andaime.toml`, it is `[project] standards`
([andaime.example.toml](../andaime.example.toml) shows how).

## The tools your project needs

Agents and checks run in containers with git, Python, a C compiler and a browser. What else your project needs, it says in
a file in its top folder. Agents write these files too. The worker then installs the tools, once for everybody.

| File | What it declares |
|---|---|
| `mise.toml` or `.tool-versions` | Any tool that [mise](https://mise.jdx.dev) knows, with its version |
| `.nvmrc`, `.node-version`, `packageManager` in `package.json` | Node and its package manager |
| `.python-version`, `.ruby-version`, `.java-version`, `.go-version` | That language |
| `rust-toolchain.toml`, `go.mod` | Rust, Go |
| `Aptfile` | Debian packages, one on each line |

These installs reach the internet even when the project's agents may not.

## What agents may reach

By default agents reach **everything**: the internet, and also your local network and the controller's own ports. For a
first try that is simple. For anything with secrets nearby it is too much. A project can have less: **Internet** in the
form for a new project lets agents open everything, only the sites you name, or nothing. **Team and internet** on the
**Project settings** page changes it later. From the terminal:

```sh
# only these sites, and no web search
owner --request PATCH --data '{"sites": ["pypi.org", "files.pythonhosted.org", "docs.python.org"]}' \
  http://127.0.0.1:7300/api/projects/notes

# nothing at all
owner --request PATCH --data '{"network": "offline"}' http://127.0.0.1:7300/api/projects/notes
```

- `sites` takes names (`docs.python.org`), all names below one (`*.example.org`), and addresses, each with a port if it is
  not 80 or 443. A name must lead to a public address. To reach a private machine, give its address.
- Lists with names for several projects are `[network.profiles.<name>]` in `andaime.toml`.
- The **Network** page shows them and what was refused.
- The list says where a connection may go, not what it carries. What an agent can read, it can send to a site on the list.
- Limits need containers. Without `[sandbox] enabled = true` there are none.

**Web search** works without an account; it asks free services. With a SearXNG of your own, or a key for the Brave Search
API, it finds more. See [deploy/searxng](../deploy/searxng/README.md) and `[search]` in the example settings.

**Captchas** end an agent's visit unless a click on the checkbox is enough. Workers can use a paid solving service, but only
once you give them a key of one, and at most for a dollar a day unless you allow more. Mind the terms of the sites you
send agents to. [How to turn it on](ARCHITECTURE.md#browse).

## Services with a hidden key

Your product may have to talk to a real service: a payment provider's test mode, a data API, a cloud. You do not want
hundreds of agents to know that key. So the controller stands between: agents ask an address on it, it checks the request
against your rules, adds the key, and passes it on.

```toml
[services.census]
url = "https://census.example"
projects = ["fieldwork"]                 # who may use it
env = "CENSUS_URL"                       # agents find the address in this variable
about = "Counts of companies. Ask `$CENSUS_URL/api/v1/count?...`, and keep the answer."
header = "X-API-Key"
key_env = "CENSUS_API_KEY"               # its value is in /etc/andaime/andaime.env
allow = ["GET /api/v1/count"]            # nothing else passes
per_day = 2000
```

Give the service a key that can do no more than your tests need. Never allow a path that makes new keys: an agent could
make one and read it. [All settings and limits](ARCHITECTURE.md#services-with-a-hidden-key).

## Thousands of pages from a few sites

A project that reads very many pages should be a good guest: slow, with a name, and gone when it is asked to go. A limit in
`andaime.toml` sees to that, for several projects together:

```toml
[reading.tables]
projects = ["tables-a", "tables-b"]
user_agent = "TableBot/1.0 (+https://example.org/about-our-bot)"
every_secs = 1                           # one request a second to a site, one at a time
# pages_per_site = 20                    # no more than these of one site, ever
# web_pages_only = true                  # no PDF, picture, archive or other file
# refusals_are_final = true              # a site that said no is not asked again, whoever releases it
```

The controller then fetches every page itself, each one once, and keeps to the site's `robots.txt`. The agents and the checks have
no other way out. A site that says no (403, 429) is not asked again until you allow it:

```sh
owner http://127.0.0.1:7300/api/projects/tables-a/reading                       # what became of each site
owner --data '{"host": "docs.example.org", "every_secs": 5}' \
  http://127.0.0.1:7300/api/projects/tables-a/reading/release                   # it may be asked again, more slowly
```

Such a project must name the sites it may open. [All of it](ARCHITECTURE.md#reading-the-web-under-one-limit).

## Skills

A skill is a short text about how good work of one kind is done: databases, web pages, tests, money. Andaime has
[a set of them](../skills). A task comes with at most two that fit the files it changes, and an agent can open the others.

Your project can bring its own, in its repository:

```text
.agents/skills/invoices/SKILL.md
```

```markdown
---
name: invoices
description: How invoices are numbered, rounded and stored here. For any change to billing.
metadata:
  for: "billing/** *.sql"
---

# Invoices

- Amounts are whole cents. Round once, at the end, half up.
- A number is never used twice, also not after an error.
```

`for` says which tasks get it without asking: `pages`, `programs`, `research`, or file patterns in quotes. One with the name
of a skill of Andaime's takes its place. `SKILL.md` may have 5,500 bytes. Write down what was done wrong before, not what
everybody knows. [More on writing one](../skills/README.md).

The **Skills** page shows how many tasks had each skill and how many of those were sent back.

## Take the code

The finished code is on `main` of a git repository on the controller. Copy it out like this, any time:

```sh
sudo -u andaime-controller git -C /var/lib/andaime/repos/notes.git bundle create - main > notes.bundle
git clone --branch main notes.bundle notes
```

From there you can push it wherever you like. Andaime does not do that for you.

**To begin with code you have**, bring the repository to the controller first. The service cannot see folders below
`/home`, so put it where its user keeps its own files:

```sh
sudo -u andaime-controller git clone https://github.com/you/your-product /var/lib/andaime/import/your-product
```

Then choose **Import project** in the panel and give that path. Write into the brief what should become of the code. It is
copied into the project; you can delete the folder afterwards.

## The panel, page by page

The sidebar has the pages of one project, then those of the controller. You choose the project at the top. Add `?demo` to
the address to see every page with sample data.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="art/screenshots/agent-light.png">
  <img src="art/screenshots/agent.png" alt="One agent opened in the panel: its task, what it types and reads, and buttons to pause it or to send it a message" width="100%">
</picture>

| Page | What it is for |
|---|---|
| **All work** | Every project at once: what each is doing, what waits for you. |
| **Overview** | One project: what goes on now, its goals, what needs you, the newest pages it made. **Pause run** is here. |
| **Agents** | Who works on what. Open one to read along, send it a message, pause it or start it again. |
| **Tasks and merge gate** | All tasks, and the changes on their way to `main`. Open one to see its diff, its checks and the auditor's words, to raise its priority or to split it. |
| **Playbooks** | The texts that tell each part of the team how to work. |
| **Skills** | The skills, and how work with them went. |
| **Members** | Who may do what in this project. |
| **Project settings** | The goal and the checks, to read. Start, a new run, archive, [delete](#archive-and-delete). |
| **Fleet** | The workers: add, check, drain, update, revoke. |
| **Network** | What agents may reach, who has which list, and what was refused. You [set it](#what-agents-may-reach) elsewhere. |
| **Providers and limits** | How the models do, what they cost today, limits and keys at work. |
| **Settings and security** | Tokens for new workers. Also the budget, the models and web search, as `andaime.toml` sets them. |
| **People and access** | All people, their invitations, and what was done by whom. |

## Archive and delete

**Archive project** ends its work and makes it read-only. Everything stays, and **Unarchive project** brings it back.

An archived project has **Delete project** as well. It removes the project's code, its runs, and everything its agents did
and said, here and on the workers. You type the project's name to confirm, because it cannot be undone. [Take the code](#take-the-code)
first if you want to keep it. Two things stay: the record of who did what, and the [backups](#backups) you made before.

## People and their rights

You can work with others. On **Members** or **People and access** choose **Invite member**. You get a link that works once,
for seven days. Send it yourself: Andaime sends no mail. Who opens it chooses a name and a password of at least twelve
characters.

| In a project | May |
|---|---|
| **Viewer** | Look. |
| **Auditor** | Look, also at the record of who did what. |
| **Developer** | Also write to agents, and add and order tasks. |
| **Operator** | Also start, pause and set up the project, manage agents, and answer the cards. |
| **Owner** | All of it, also members, the archive and deleting. |

The owner token stands above all of these. Keep it for yourself, and for the day you forget your password.

## Backups

There is no backup command yet. Everything is in two folders, so stop the controller and copy them:

```sh
sudo systemctl stop andaime-controller
sudo tar --create --gzip --file andaime-backup.tar.gz --directory / var/lib/andaime etc/andaime
sudo systemctl start andaime-controller
```

The file holds your keys, the owner token and all code. Keep it where you would keep a password. Workers need no backup:
finished work is on the controller, and a lost worker is replaced by a new one. If you sign updates, keep that key in a
backup as well.

## Updates

**The controller, and the worker beside it:** read the [changes](../CHANGELOG.md) and make a backup. Then, in the folder
with the source:

```sh
git pull
ANDAIME_BUILD=$(date +%s) cargo build --release
sudo deploy/install.sh
```

The installer asks nothing this time. It keeps your settings, installs the new program and restarts what changed. Projects
that run go on by themselves. If you set the controller up with `--no-worker`, say so again. The variable writes the time
into the program, so that it can tell which of two is newer.

You need not build it: in place of the second line, put the
[finished program](https://github.com/kaikesouthier/andaime/releases) at `target/release/andaime`.

**Workers on other machines**, one by one: drain, run `install-worker.sh` again with the new program (it needs no token
now), end the drain. This is enough for two or three.

**Many workers from the panel.** Sign each new program with a key of yours, and the workers fetch it themselves:

1. Once, on your own computer: `andaime release keygen --out release.key`. It makes `release.key`, which is secret and
   stays there, and `release.key.pub`, which may be known. Copy the second one to the controller, as
   `/etc/andaime/release.pub`, and restart it.
2. Once, on each worker: run `install-worker.sh` with `--release-key release.key.pub`, with `andaime-update.service` and
   `andaime-update.path` from `deploy/` beside it.
3. For each new version, on your computer: build it as above, then
   `andaime release sign --key release.key --binary target/release/andaime --out release`. Copy the folder `release` to the
   controller, where its user can read it, such as `/tmp/release`.
4. On the controller: `sudo -u andaime-controller andaime release add /tmp/release`, then **Update all** on **Fleet**.

One worker goes first. If it does not come back well within three minutes, it returns to the version before and the update
stops. Then up to half of the workers go at a time. [Details](ARCHITECTURE.md#worker-updates).

## Move to another machine

1. Stop the controller and make a backup, as above.
2. On the new machine, do step 1 of [Setting it up by hand](#setting-it-up-by-hand) with the same program, and copy the
   service file of step 4, but do not start it. Unpack the backup and give the folder to its user:

   ```sh
   sudo tar --extract --gzip --file andaime-backup.tar.gz --directory /
   sudo chown -R andaime-controller: /var/lib/andaime
   sudo chgrp andaime-controller /etc/andaime/*.env
   ```

3. Start it. Never let the old one run at the same time.
4. If workers dial a name, let the name lead to the new machine. If they dial an address, run
   `sudo ./install-worker.sh --controller new-address:7301 …` again on each. They stay enrolled.

## Where files are

| On the controller | |
|---|---|
| `/etc/andaime/andaime.toml` | Settings |
| `/etc/andaime/andaime.env`, `providers.env` | Keys |
| `/var/lib/andaime/andaime.db` | Everything that happened, in SQLite (with two files beside it while it runs) |
| `/var/lib/andaime/repos/<project>.git` | The code |
| `/var/lib/andaime/projects/<project>/project.toml` | The settings of a project made in the panel |
| `/var/lib/andaime/pki/` | The controller's certificates |
| `/var/lib/andaime/owner.token` | The owner token |
| `/var/lib/andaime/pictures/` | Pictures of pages, for a week |

| On a worker | |
|---|---|
| `/etc/andaime/worker.env` | The controller's address |
| `/var/lib/andaime-worker/` | Its key and certificate, installed tools, a store of packages |
| `/var/lib/andaime-workspace/` | The checkouts agents work in |

Logs: `journalctl -u andaime-controller` and `journalctl -u andaime-worker`.

## Troubleshooting

| What you see | Why | What to do |
|---|---|---|
| The controller does not start | A setting is wrong, or one of the two `.env` files is missing. | Run `check-config` as above, and read `journalctl -u andaime-controller -n 30`. |
| "project … has no goal or roles" when you start one | `[roles]` is missing in `andaime.toml`. | Add it, restart, start again. |
| "the variable … is not set" | The key is not in the `.env` file, or under another name. | Put it in, restart. |
| A project runs and nothing happens | No worker is connected, or none is ready for containers. | Look at **Fleet**. A worker must be online and say **agent sandboxes**. |
| A worker says "no agent sandboxes" | The image is still being built, or Docker does not answer. | Open the worker: it says why. The first build takes some minutes and needs the internet. |
| Agents wait for a model | The provider says "too many requests", or `streams` is too small. | See **Providers and limits**. [Measure](PROVIDERS.md#measure-it-first) what it can really do. |
| Everything stopped in the afternoon | The day's limit is reached. | Raise `cap_dollars_per_day`, or wait for midnight UTC. |
| "402" from a provider | Your account there is empty. | Pay in. Andaime tries again within an hour. |
| Agents of a project from `andaime.toml` are paused from the start | Its repository was empty when they began. | Import a repository first, then resume them on **Agents**. |
| Every change comes back from the gate | Usually a check that fails for everybody. | Open one change, read the check's output, and run that command yourself. |
| The browser warns about the certificate | It is the controller's own. | See [Open the panel to other computers](#open-the-panel-to-other-computers). |
| A worker's disk is full | Checkouts, caches, tools, Docker build cache and old gate folders. | The worker sweeps stale checkouts (finished, replaced, old-run, moved or retired agents), orphaned git directories, unused Docker images/build cache and its npm/pip caches by itself every five minutes, and the controller removes the merge gate's checkouts that nothing needs any more. The worker refuses heavy calls before reaching zero, and gets no new work while short of disk (`df -i` shows the file count). Check `journalctl -u andaime-worker` for `worker disk hygiene`; `deploy/install-worker.sh` also caps the systemd journal at 1 GiB. Give it more room if it stays short. |
| You lost the owner token | It is in a file. | `sudo -u andaime-controller andaime owner-token` |

If this does not help, [write to us](https://github.com/kaikesouthier/andaime/issues/new?template=bug_report.yml).
