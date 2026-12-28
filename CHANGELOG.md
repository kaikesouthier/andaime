# Changes

What changed for people who use Andaime, the newest first. Versions follow [Semantic Versioning](https://semver.org).
While the first number is 0, a new version may change settings; it says so here.

## 0.2.0

28 December 2026. Settings stay as they were.

- An AI server that disappears is out within about a minute, also when it closes no connection, and all that waited for it
  go to the next one at once. It is back as soon as a trial answer works.
- The page check names boxes, fields and buttons that touch, words at an edge, a card from edge to edge of a phone, texts nobody
  translated, and an error that stands where the page should be.
- Products with pages begin with their palette and shared parts, made by one agent and shown on one page. What several pages
  have wrong in the same way is mended in the shared part.
- When you change a file of yours on main, a piece of work that began before it gets the new one before it may say that it
  cannot be done.
- The finished program for Linux is on the release page: no need to build it.
- With hundreds of open tasks the controller compares them much faster; that was half of its processor time.
- "All work" begins with the numbers of all projects together: agents at work, tokens per second and per minute, all tokens so
  far, and what was finished today.
- `[roles.worker] choices` names models that only a project which asks for them works with, for a second opinion or a trial.
- Products stay in files of a readable length: a builder is told which files of its task are too long already, and is stopped once
  when its change makes one longer or leaves things behind, such as copies made to compare, `.diff` files or `node_modules`.
- After a restart, projects no longer say that workers keep dropping because of what happened days ago.
- Agents work on while the workers are updated to another version one after another.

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
