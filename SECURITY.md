# Security

Andaime runs commands that a model wrote, on machines of yours, with keys of yours nearby. So a way around its
limits is a security bug. For example:

- a command that gets out of its container, or sees another agent's folder
- a request that leaves although the project's network does not allow it
- a key that reaches an agent, a worker, a log or an answer
- a way into the panel, or to more rights in it, without permission
- a worker that can act as another one, or an update that installs without the right signature

What is known not to be protected is written down in the
[security model](docs/ARCHITECTURE.md#security-model). If you can show that one of those points is worse than it says
there, we want to know that too.

## Report it privately

On this repository, choose **Security › Report a vulnerability**. Please do not open a public issue.

Tell us:

- the version (`andaime --version`), and the system of the controller and the worker
- the steps, or a small example that shows it
- what you expected instead

Leave out real keys and other people's data. We answer as soon as we can; this is a small project. When a fix is out,
the report is published and names you, unless you do not want that.

## Versions

Andaime is at 0.x. Fixes go into the latest version only.

## If you run it

- Give workers machines that hold nothing else of value. A worker installed with `--docker` is as good as root there.
- Turn containers on: `[sandbox] enabled = true`.
- Give a project a [list of sites](docs/GUIDE.md#what-agents-may-reach) when there is something nearby that agents should
  not reach.
- Keep the panel on `127.0.0.1` or behind a web server with a certificate, and the worker port closed to all but your
  workers.
- Read what was built before you run it where it can do harm.
