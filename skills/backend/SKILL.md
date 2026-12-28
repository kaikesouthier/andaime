---
name: backend
description: Services, HTTP APIs, jobs and scripts. For any change to what a program checks, does, stores or answers.
metadata:
  for: "programs"
---

# Backend

Done means: the running program does what was asked and refuses what it must, and both can be seen from outside.

## Before you write

- Run the part you will change and keep one real answer of it. If it deletes, sends or pays, use a copy or a stand-in.
  If it cannot run here, say so in your result.
- Read both sides: who calls this, with which fields and types, and what they do with the answer. Names and status codes
  come from the written contract, then the code, never from memory. If the two disagree, say which one you followed.
- List the layers the action passes, from the entry (route, command, timer) to the store or other system and back.

## What comes back most

- **A failure that looks like success.** An error is caught and dropped, a failed call becomes an empty list, a missing
  setting skips the step, and the answer is still 200 or exit code 0. Catch only the error you can handle there. The
  rest reaches the log with its cause, and the caller as an error: 4xx for their mistake, 5xx for ours, a command's exit
  code other than 0. If a check cannot be made, refuse. If a required part does not load, stop the start. Only an extra
  that the result does not depend on, such as a metric, may fail with a log line alone.
  See it: make each inner step fail once and look at the answer, the log and what was stored.
- **Input is asked for but not checked.** Check type, format, range and order on the server before anything is stored or
  called. What costs memory, time or money (a count, size, duration) has an upper limit. The error names the field.
  See it: leave out each required field; send each field empty, of the wrong type and one step outside each limit, and an
  id that does not exist. Each is refused, and nothing is stored.
- **An input or setting without effect.** A parameter is accepted and ignored, or a variable is read that no start file
  or document sets.
  See it: two different values give two different results. Search the tree for each new name: one place sets it, one
  reads it, one explains it.
- **Invented values.** An address, amount, size, limit or name that the task left open is written into the code, or
  stands behind `||`, `or ""`, `get(key, default)`. Required and missing: stop with an error that names it, also when
  the guess would be `localhost`. Open in the task: make it a setting and name it in your result. A default is right
  where the contract gives one, or where a wrong value does no harm, such as a log level.
- **One layer is missing.** The page calls an address nobody serves, the handler still uses the fake store, the new
  function has no caller, or the old way is gone before the new one works.
  See it: start the whole program, do the action once through the address users have (the proxy too), then look in the
  store or at the outgoing request.
- **The two sides disagree.** Envelope or bare object, `state` or `status`, number or text, 200 or 202: the list stays
  empty and nobody sees an error.
  See it: compare one real answer key by key with what the caller reads: success, empty and error.
- **Rules loosened to get something through.** A required field became optional, or three spellings are accepted. Repair
  the sender instead. If it is not yours, keep the rule and report it.
- **The product knows it is being tested.** Test accounts, fixed records or a branch for tests stand in start or request
  code. They belong in the test setup. A seed command that a person starts is fine.
- **Twice, or two at once.** The same request comes again after a timeout or from a second worker. Decide what must
  happen, and let the store enforce it: a unique constraint, or a conditional update whose row count you read. A lock in
  memory or "look first, then write" does not hold. Reads need none of this.
  See it: send it twice in a row, then 20 at once, and count the records.
- **State in one process.** A pending step, ticket or counter in a module variable is gone after a restart and unknown
  to a second worker. Store it with an expiry time and use it up in one step. A cache may live there, and a rate limit while there is one process.
  See it: first step, restart, second step works, third try is refused. Not needed in a program for one user.

## Also

- Every call to something outside has a time limit. Work longer than the caller waits belongs in a job.
- An error tells the caller what to change. Inner paths, queries and traces stay in the log.
- Work over several rows: decide what happens when row 3 of 5 fails (all or nothing, or a report per row) and test it.
- Remove what your change makes useless, and your debug output.

## Before you finish

Use the running program once as its user would and once wrongly. Put both commands and answers in your result.

Next to this: `security` (a new route, a secret), `databases` (schema, SQL), `integrations` (services of others).

## More

- `references/http-api.md`: when you add or change a route: status codes, errors, names, pages, repeats, versions.
- `references/jobs.md`: for queues, workers, timers, retries, long connections, or state kept in files.
- `references/silent-defaults.md`: when you parse input or call another program: what Python, JavaScript, Go and shell let
  through without an error, and how to force a failure.
