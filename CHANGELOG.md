# Changes

What changed for people who use Andaime, the newest first. Versions follow [Semantic Versioning](https://semver.org).
While the first number is 0, a new version may change settings; it says so here.

## Not released yet

Nothing so far.

## 0.1.0

The first public version.

**What it does**

- One controller and any number of workers build one or more products with many AI agents.
- From a brief in plain words it makes a list of goals, a test for each from outside, and tasks for what does not work yet.
- A merge gate checks every change in a fresh checkout, has it read by an auditor, and lands changes in groups.
- Agents work in Docker containers of their own, with the network you allow.
- A web panel shows all of it, asks you what only you can decide, and lets you invite others.
- Providers with the OpenAI chat API: several keys, fallbacks, pacing, and a limit in dollars a day.
- A page is opened in a real browser at several widths, and what is cut off, overlaps or cannot be read is measured and named.
- What works is judged once more: how a page looks, who gets at what, what happens when something fails, how it does with many.
- A project can be tied to the AI servers you name, share a limit for reading websites with others, or be one whose agents only read.
- Skills for common kinds of work, and your own.
- Signed updates of workers from the panel.
- One command sets up the controller and a first worker on Debian or Ubuntu: `sudo deploy/install.sh`. Run again, it updates.
- A pretend provider for trying it out without paying.

**What to know**

- It is young. So far it has built the author's own projects.
- There are no ready-made packages: you build it from the source.
- Workers need Linux. Containers are off by default; the installer turns them on.
- There is no command for backups, and none that sends the finished code to another git server.
