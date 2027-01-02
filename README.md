<div align="center">

<p><img src="docs/art/hero.png" alt="Andaime: many AI agents build one product together, on machines of your own" width="100%"></p>

<p>
  <a href="https://github.com/kaikesouthier/andaime/releases/latest"><img src="https://img.shields.io/github/v/release/kaikesouthier/andaime?label=release&color=1F9D6B" alt="The newest release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-1F9D6B" alt="MIT license"></a>
  <a href="docs/QUICKSTART.md"><img src="https://img.shields.io/badge/runs%20on-Linux-1F9D6B" alt="Runs on Linux"></a>
  <a href="https://github.com/kaikesouthier/andaime/actions/workflows/ci.yml"><img src="https://github.com/kaikesouthier/andaime/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
</p>

[Quick start](docs/QUICKSTART.md) · [Guide](docs/GUIDE.md) · [How it works](docs/HOW_IT_WORKS.md) · [Questions](docs/FAQ.md) · [Changes](CHANGELOG.md)

</div>

**Andaime is a machine in which many AI agents build one product together.** You write down what you want in
plain words. Andaime makes a list of goals from it, lets some agents plan, some build and others test, and
merges only what passed. You watch it in the browser and answer the few questions that are yours to decide.
It runs on Linux machines of your own, with model providers of your choice. *Andaime* is Portuguese for
scaffolding.

> [!NOTE]
> Andaime is young. It runs models that cost money, it makes mistakes, and what it builds needs a
> person's eye before anybody relies on it.

<p>
<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/art/screenshots/overview-light.png">
  <img src="docs/art/screenshots/overview.png" alt="The Overview of a project in the panel: which goals work, what waits for the owner, and the agents at work on the machines" width="100%">
</picture>
</p>

## What you get

<table>
<tr>
<td width="50%" valign="top">

<img src="docs/art/icons/goals.svg" width="28" height="28" alt=""><br>
**Goals instead of tickets**

Your text becomes a list of goals: what a user of the finished product can do, step by step. The panel shows
which of them work now, not how busy the agents are.

</td>
<td width="50%" valign="top">

<img src="docs/art/icons/outside-test.svg" width="28" height="28" alt=""><br>
**Tested from outside**

Each goal has a test that uses the running product as a user would. The agent who builds a goal does not
write its test and does not see it, only the step that failed and why.

</td>
</tr>
<tr>
<td valign="top">

<img src="docs/art/icons/team.svg" width="28" height="28" alt=""><br>
**A team, not one long chat**

Some agents find things out, some plan, some build, some review. Each has a task, a checkout and a container
of its own. A team can have from 2 to 256 agents.

</td>
<td valign="top">

<img src="docs/art/icons/gate.svg" width="28" height="28" alt=""><br>
**A merge gate**

Every change is merged in a fresh checkout, tested there and read by a second agent before it lands. What
fails goes back to its builder with the output.

</td>
</tr>
<tr>
<td valign="top">

<img src="docs/art/icons/eyes.svg" width="28" height="28" alt=""><br>
**They look at their pages**

An agent that changes a page opens it in a real browser, wide and on a phone, before it may finish. The
reviewer looks too.

</td>
<td valign="top">

<img src="docs/art/icons/overseer.svg" width="28" height="28" alt=""><br>
**An overseer**

One agent looks after the others: it notices who is stuck, splits tasks that are too big, and asks you only
about money, scope, approvals, security and machines.

</td>
</tr>
<tr>
<td valign="top">

<img src="docs/art/icons/panel.svg" width="28" height="28" alt=""><br>
**A panel to watch and steer**

Follow each agent live, read what it does, pause it, send it a message, answer a decision with one button.
Invite others with rights of their own.

</td>
<td valign="top">

<img src="docs/art/icons/machines.svg" width="28" height="28" alt=""><br>
**Your machines, one binary**

One controller, and as many workers as you like. Workers dial out, so they need no open port. When one goes
away, others take over its work.

</td>
</tr>
<tr>
<td valign="top">

<img src="docs/art/icons/research.svg" width="28" height="28" alt=""><br>
**Research with sources**

Agents search and read the web within limits you set: everything, a list of sites, or nothing.

</td>
<td valign="top">

<img src="docs/art/icons/skills.svg" width="28" height="28" alt=""><br>
**Skills**

Short texts say how good work of a kind is done, from databases to accessibility. A task gets the ones that fit.
[Your project can add its own.](docs/GUIDE.md#skills)

</td>
</tr>
</table>

## How a project comes to be

<p>
<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/art/journey-light.png">
  <img src="docs/art/journey-dark.png" alt="Eight steps: the brief, goals in plain words, a test from outside for each goal, builders side by side, the merge gate, the product used again as a customer would, a critic who looks at it, and you, who decide" width="100%">
</picture>
</p>

You write a **brief**: what the product is, who uses it, what they can do. Agents first find things out and
plan, then list the **goals** and write a **test** for each. Builders work on what does not pass yet. A goal
that worked once must keep working. When all goals work and nothing is left to do, the run is done.

## Nothing lands unseen

<p>
<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/art/gate-light.png">
  <img src="docs/art/gate-dark.png" alt="Four finished changes are checked as one. Three land. The fourth broke a goal that worked: it goes back to its agent with the reason, and comes again in the next round" width="100%">
</picture>
</p>

The checks are yours: any command that ends with 0 when all is well. Changes that passed land in groups, after
one more run of the checks on all of them together. If that run fails, the gate finds the change at fault and
lands the others. [How it works](docs/HOW_IT_WORKS.md#the-merge-gate) tells the rest.

<img src="docs/art/demo.webp" alt="A short film of the panel: the owner answers a question with one click, changes land, and one more goal works" width="100%">

## Seven agents look for what no test asks

Tests show that the goals work. These agents take the finished product and look for the rest:

<p>
<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/art/looks-light.png">
  <img src="docs/art/looks-dark.png" alt="Seven agents around the finished product. Red team: can I get at what is not mine? Breaker: what if it stops in the middle of a write? Inspector: does what it says it did really happen? Newcomer: I have never seen this, do I get through? Speed tester: still quick with a hundred times the data? Fact checker: is it true what it says about itself? Copy editor: does every text read right, in every language? What was tried must happen twice in a fresh copy. Then it becomes a task, and afterwards the same thing is tried again" width="100%">
</picture>
</p>

Red team, breaker, inspector, newcomer and speed tester each use a copy of their own that has no network, so they never touch
a live site. [How it works](docs/HOW_IT_WORKS.md#looking-at-pages) tells more.

## One controller, any number of machines

<p>
<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/art/machines-light.png">
  <img src="docs/art/machines-dark.png" alt="The controller in the middle holds the queue, the database and the model keys. It asks the model providers, you open its panel in your browser, and workers on any number of machines dial in to it" width="100%">
</picture>
</p>

The controller holds the projects, the keys and the panel. The workers run commands. For a first project one
machine can be both.

## It goes on when something breaks

A project can take days, and in days something always breaks.

| What happens | What Andaime does |
|---|---|
| **A machine goes away** | Its agents go on with the others, from what they pushed last. |
| **The controller stops** | It reads in its database what was going on, and continues. No command runs twice. |
| **A model provider refuses or fails** | Requests wait as long as the provider said. If it keeps failing, the next model in your list takes over. |
| **A disk fills up** | That worker gets no new work, clears away what nobody needs, and goes on. |
| **The money for today is spent** | No more requests until tomorrow, at the limit you set. |

[When a machine dies](docs/HOW_IT_WORKS.md#when-a-machine-dies) and [models that fail](docs/HOW_IT_WORKS.md#models-that-fail)
say how.

## Several projects at once

<p>
<picture>
  <source media="(prefers-color-scheme: light)" srcset="docs/art/screenshots/all-light.png">
  <img src="docs/art/screenshots/all.png" alt="The page of all projects: how many agents are at work, how many tokens they read and write, the live mesh of five projects and seven machines, and what landed last in each" width="100%">
</picture>
</p>

All projects share the machines and the model providers. Each has a team, a budget and goals of its own, and a
weight says how much of the models it gets when there is not enough for everybody.

## Try it in a few minutes, without paying

This runs on one Linux machine (a virtual one will do) as your own user, with a pretend model provider that
answers from a script. It needs git, Python 3, a C compiler, CMake and [Rust](https://rustup.rs) 1.89 or newer.
The build takes most of the time.

```sh
git clone https://github.com/kaikesouthier/andaime
cd andaime
cargo build --release
bash examples/tryout/run.sh
```

**Without building it:** each [release](https://github.com/kaikesouthier/andaime/releases) has the finished program for Linux on
x86-64 (Debian 12, Ubuntu 24.04 or newer). Then no Rust, C compiler or CMake is needed. In place of `cargo build --release`:

```sh
mkdir -p target/release
curl -fL https://github.com/kaikesouthier/andaime/releases/latest/download/andaime-x86_64-linux.tar.gz | tar -xz -C target/release
```

Open the address it prints, sign in with the token it prints, and watch two builders and an auditor make two
small Python files. Ctrl-C stops everything. It lives in `~/andaime-try`: delete that folder and it is gone.

## Set it up with a real model

On Debian or Ubuntu with systemd, on a machine that holds nothing else of value:

```sh
cargo build --release
sudo deploy/install.sh
```

The installer asks for your model provider, its key, its prices and the most you want to spend in a day. It sets up
the controller and a first worker with Docker, and says how to sign in. Then press **New project**, write what should
exist, and say how many agents: 6 are enough for something small. The [quick start](docs/QUICKSTART.md) goes through
all of it with an example.

## What it needs, and what it costs

- **Machines:** Linux with systemd, and Docker on the workers. The installer is made for Debian and Ubuntu. How much
  memory an agent's container may use is yours to set; the installer gives each 4 GB at most.
- **A model provider** that speaks the OpenAI chat API, with streaming and tool calls. It can be a public service
  or a server of your own. [Providers](docs/PROVIDERS.md) says what it must be able to do.
- **Money:** Andaime is free. The models are not. Many agents read and write a lot, all day if you let them.
  The installer asks for a [limit in dollars a day](docs/GUIDE.md#a-daily-spending-limit).
- **Your attention:** a good brief, an answer now and then, and a look at what comes out.

## What it is not good at yet

- **Small jobs.** For one change in one file, a coding agent in your terminal is quicker and cheaper. A small
  program is fine with [a small team](docs/GUIDE.md#how-many-agents).
- **Taking the result with you.** Finished code is in a git repository on the controller. You fetch it from there;
  nothing pushes it to GitHub for you.
- **Existing code from afar.** You can import a repository, but only from a folder on the controller.
- **Windows and macOS.** They are for the browser. The controller and the workers belong on Linux.
- **Packages.** There is one finished program, for Linux on x86-64, and no package for `apt` or the like. For other machines you
  compile it once.

## Security in four bullets

- **Agents run code they wrote.** With `[sandbox]` on, each has a Docker container without privileges that sees only
  its own folder. It is off until it is turned on; the installer does.
- **The network is open unless you close it.** By default an agent reaches the internet and your local network. Give a
  project a list of sites, or none.
- **Keys stay on the controller.** Agents and workers never get your providers' keys. A key for a service your
  product uses can [stay hidden too](docs/GUIDE.md#services-with-a-hidden-key).
- **A worker with Docker is as good as root on its machine.** Use machines that hold nothing else of value.

What is not protected yet is written down in the [security model](docs/ARCHITECTURE.md#security-model). To report a
hole, see [SECURITY.md](SECURITY.md).

## Found something broken?

[Report a bug](https://github.com/kaikesouthier/andaime/issues/new?template=bug_report.yml) ·
[Say what felt rough](https://github.com/kaikesouthier/andaime/issues/new?template=feedback.yml) ·
[Suggest an idea](https://github.com/kaikesouthier/andaime/issues/new?template=feature_request.yml)

## More

- [Providers](docs/PROVIDERS.md): what a model must be able to do, and how to measure one
- [Architecture](docs/ARCHITECTURE.md): all of it, for those who change the code
- [Contributing](CONTRIBUTING.md) · [Where code came from](docs/PROVENANCE.md) · [Third-party notices](THIRD_PARTY_NOTICES.md)

[MIT](LICENSE) © 2026 Kaike Southier, who also makes [Codado](https://github.com/kaikesouthier/codado), a coding agent
for your own computer.
