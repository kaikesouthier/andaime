# How it works

The ideas behind Andaime, for somebody who is curious or wants to change it. It takes about ten minutes. The full
detail is in [ARCHITECTURE.md](ARCHITECTURE.md); each part here links to its place there.

**On this page:** [the problem](#the-problem) · [goals, tested from outside](#goals-tested-from-outside) ·
[from a brief to work](#from-a-brief-to-work) · [the merge gate](#the-merge-gate) · [by chance or
real](#by-chance-or-real) · [looking at pages](#looking-at-pages) · [the overseer](#the-overseer) ·
[agents apart](#what-keeps-agents-apart) · [when a machine dies](#when-a-machine-dies) · [skills](#skills) ·
[models that fail](#models-that-fail)

## The problem

One agent can write a function. Give fifty agents one product, and other things go wrong:

- Each says "done", and the product does not start.
- An agent that writes both the code and its test makes the two agree with each other, not with what you wanted.
- Two changes are right alone and wrong together.
- One agent goes in circles for hours, and nobody notices.
- A machine restarts, and nobody knows what was half finished.

So Andaime trusts no agent's word. What counts is what a program can see: a test that passed, a commit, a page that was
opened. The controller is ordinary code. It decides who works on what, what lands, and what runs again. Models do the
work in between.

## Goals, tested from outside

A project is not measured by its tasks but by its **goals** (the code calls them *outcomes*). A goal is one sentence
about what a user can do, with a few steps:

> I keep a note, close the terminal, and find the note again.

Each goal has a **test** that uses the running product from outside: it opens pages, fills in forms, starts commands, and
prints one line for each step. Three rules make such a test worth something.

**Who builds a goal never writes its test.** If the same agent does both, it tests what it built. The builder does not
see the test either. It is told which step failed, what the test saw, and how the product was started. It may try its
own branch against the test a limited number of times.

**A test counts only after it was seen failing.** The one who writes it also makes a small pretend product with faults
put in on purpose. The test must pass on the good one, and at each fault the right step must say so. A test that is
always green is found here. Then an auditor compares it with your words.

**What worked must keep working.** The machine tries the goals again as `main` moves, and also before a group of
changes lands. A goal that breaks is mended before anything new is built.

When a goal gets no further after three tasks, the next builder is told to try another way. After three more it is
*stuck*: it rests for a while, others are worked on, and it is tried again later. A test can be wrong too. When a builder
says so, or when work brings no new step, the auditor compares the test with the product, and somebody mends the one that
is at fault.

In depth: [Outcomes](ARCHITECTURE.md#outcomes-what-the-finished-product-must-do).

## From a brief to work

<picture>
  <source media="(prefers-color-scheme: light)" srcset="art/journey-light.png">
  <img src="art/journey-dark.png" alt="A project from left to right: your brief, research and plans, a list of goals, a test for each goal, building, the merge gate, a product that works" width="100%">
</picture>

1. You write a **brief** in plain words. It becomes the first commit, and no agent may change it.
2. One agent makes the list of goals from it. Code checks the list: every goal quotes your words, and every part of the
   brief is covered by a goal or set aside with a reason. What you left open becomes a question to you, with an answer
   that holds until you say otherwise.
3. In a big project, research comes first: ten agents find things out, ten plan, and one plan is made of it.
4. Agents write the tests. Builders begin with what does not work yet, in the order the goals need each other.
5. When everything works on one and the same commit and no task is open, the run is done.

In depth: [the brief](ARCHITECTURE.md#the-brief-what-the-owner-wrote),
[the first wave](ARCHITECTURE.md#the-first-wave-find-out-and-plan-before-building).

## The merge gate

<picture>
  <source media="(prefers-color-scheme: light)" srcset="art/gate-light.png">
  <img src="art/gate-dark.png" alt="The merge gate: a change is merged in a fresh checkout, checked, tested, read by an auditor, and lands with others as a group; what fails goes back to its builder" width="100%">
</picture>

Each builder works on a branch of its own. The only way to `main` is the gate:

1. The change is merged with `main` in a **fresh checkout**, so nothing left over from the builder's folder can help it.
2. Your **checks** run there, then the task's own test.
3. An **auditor**, another agent, reads the difference. If a page changed, it must have looked at the page.
4. What fails goes back to its builder with the reason. After three times the overseer decides what becomes of it.

Checks can take minutes, and many changes are ready at the same time. If each landed alone, every landing would make all
others start over. So changes that passed land in **groups of up to eight**: they are merged onto each other, the checks
run once for all of them, and `main` moves once.

If a group fails, somebody in it is at fault. The gate parts it: in halves, or at once by the files that the error names.
Both parts are checked side by side, until the one at fault is alone. Only that one goes back. The others land.

In depth: [Merge gate](ARCHITECTURE.md#merge-gate).

## By chance or real

Some tests fail now and then for no good reason. If every such failure sent work back, agents would hunt faults that are
not theirs. If failures were ignored, real ones would land. So before a change is blamed, the gate asks:

- **Does `main` fail the same check?** Then the change is not at fault. It waits, or goes on if it fails nothing else.
- **Did this test fail lately for others whose work has nothing to do with it?** Then it runs once more.
- **Does it pass on the same files right after?** Then it failed by chance. That is written down.

A test that fails by chance becomes a task of its own: somebody mends the test. Nothing is just run until it is green. A
check that ran out of time is measured against `main` on the same worker, because the worker may be what is slow; that
worker then rests for a while.

## Looking at pages

A model that only reads code cannot see that a button lies on top of a text. So there is a tool, `look`. It opens the
changed page in a real browser, wide and as on a phone, returns pictures, and measures what can be measured: text that is
cut off, weak contrast, a missing label, a layout that jumps. A change to a page cannot be finished or merged by somebody
who did not look at it.

Later, when `main` has moved, the machine opens finished pages again by itself, and what it finds becomes work. When
builders have nothing to do, a critic takes one page or one goal at a time and asks what a demanding person would send
back. Beside it stand types of agents that each look at the whole product for one thing: a fact checker for what the product
says about itself, a copy editor for every text. Five more use the product, each in a copy of its own without any network: a
red team that wants what is not its own, a breaker that gives it one bad day after the other, an inspector that asks
whether what it does really happens, a newcomer who has never seen it, and a speed tester who fills it to the brim. What
they find is a script, and nobody hears of it before the machine has seen it happen twice in a fresh copy. Once it is
mended, the machine runs the same script again and sees for itself.

In depth: [Pages](ARCHITECTURE.md#pages-someone-has-to-look), [`look`](ARCHITECTURE.md#look).

## The overseer

Three layers keep the work on course, the cheapest first:

1. **Rules in code** see every turn: the same error three times, no file changed and no new test passed for a long time,
   the same edit undone again and again.
2. When a rule is met, two or three **watchdogs** are asked. They are small, cheap models, and each looks from another
   side. If two say so, the agent is paused.
3. The **overseer** is one agent on a strong model. It hears of every pause and looks over the whole project every fifteen
   minutes if something changed. It can write to agents, split or drop tasks, and ask for a new plan. It never writes code.

It asks you only what is yours: money, scope, approval, security, machines. When it tries to ask something else, the
answer it gets is "decide it yourself".

In depth: [Oversight](ARCHITECTURE.md#oversight), [the owner's desk](ARCHITECTURE.md#the-owners-desk).

## What keeps agents apart

<picture>
  <source media="(prefers-color-scheme: light)" srcset="art/machines-light.png">
  <img src="art/machines-dark.png" alt="You open the panel on the controller. The controller asks the model providers, and workers on any number of machines dial in to it and run the agents' commands" width="100%">
</picture>

The model runs at the provider. The controller holds the conversation and the keys. Only the commands an agent asks for go
to a worker, and there they run in the agent's own container:

- It sees one folder, its own. It has no privileges, and limits on processors, memory and processes.
- The worker's git does the commits and the pushes, outside the container. The agent can read its git folder, not write it.
- The network is what the project allows: everything, a list of sites, or nothing. A list is kept by a go-between on the
  worker. The container itself has no other way out.
- Keys of services your product needs stay on the controller. It adds them to requests your rules allow.

This is strong, not perfect. Containers share the machine's kernel. A project with open network reaches your local network
too. And the worker program itself may use Docker, which makes it as good as root on its machine.
[The security model](ARCHITECTURE.md#security-model) lists what is protected and what is not.

Containers are off unless `[sandbox] enabled = true` is set.

## When a machine dies

Every step is written down before it is taken.

- **The controller** keeps everything in one SQLite database. When it stops in the middle, it reads there what was going on
  and continues: agents, checks, groups in the gate.
- **A worker** writes down each command's number before it runs it. If the controller asks again after a break, the worker
  gives the answer it has and never runs the command twice. A command that was cut off is reported as cut off, because it
  may have changed something.
- **A worker that is silent** for 35 seconds counts as gone. Checks wait a few minutes for it, then run elsewhere. Its
  agents go on with other workers from what they pushed last.

In depth: [Idempotency and crash safety](ARCHITECTURE.md#idempotency-and-crash-safety).

## Skills

Models know a lot in general and forget the same things each time. A skill is a short text that says what was sent back
most often for one kind of work. A task gets at most two, chosen by the files it changes, because each line costs every
task that carries it. An agent can open the others by name. A project can bring its own.

Each version of a skill is counted: how many tasks had it, how many came back. That proves little, since hard work comes
back more often, and the panel says so.

In depth: [Skills](ARCHITECTURE.md#skills), [how to write one](../skills/README.md).

## Models that fail

Providers answer "too many requests", cut an answer in half, or return nothing. Models say "I will now do it" and do
nothing. Andaime expects that. A bad answer is thrown away and asked for again; the conversation only ever holds good
ones, and half a command is never run. After a "too many requests", every request to that account waits as long as the
provider said, then the pace climbs again. If one route keeps failing, the next one in the role's list takes over.

In depth: [Recovery ladder](ARCHITECTURE.md#recovery-ladder), [Providers](PROVIDERS.md).
