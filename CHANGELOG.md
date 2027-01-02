# Changes

What changed for people who use Andaime, the newest first. Versions follow [Semantic Versioning](https://semver.org).
While the first number is 0, a new version may change settings; it says so here.

## 0.5.0

2 January 2027. **Going back to 0.4.0 needs the copy of the store made before the update:** 0.4.0 cannot read the packed
calls. **Update the workers too:** only a new worker names its old checkouts. No setting changes.

- A worker's disk no longer fills up with checkouts nobody needs. The controller asks each worker for its old ones every
  half hour, or every five minutes when it is short of room, and removes those no open work needs, also of paused and
  deleted projects. A change that waits to land gives its checkouts back. This needs the new worker.
- Worker and controller call a disk short by the same rule: under 20 GB and under a tenth free, or under 10 GB and under
  a fifth. The owner hears of it once it has stayed so for 20 minutes.
- Long commands and outputs are kept packed in the store, which grows about a third as fast. Calls from before stay as
  they are.
- Work that a goal waits for begins although many small improvements wait to land: it may pass `gate_wip_limit` by a
  quarter. Before, they could fill the limit and keep it waiting for days.
- On a project's Overview, the lines to the workers no longer run through the names of the teams, and the agents of a small
  team stand as far apart as on the page of all projects.

## 0.4.0

31 December 2026. The store moves to **schema V25** (the controller migrates it when it starts; keep a copy of the
old store for a rollback). Some settings are now refused instead of silently adjusted: a key's `streams` must not
exceed its `limits.max_concurrency`; keys billing one account under `rate_scope = "account"` must agree on `limits`
(their provider `streams` may differ); two enabled keys of one provider must not resolve to the same static endpoint
and `api_key_env`; and all enabled keys of a provider pool must agree on whether reasoning is sent back
(`send_reasoning = true` or matching endpoints). **Update the workers together with the controller:** disk hygiene,
headroom checks and the newer worker-side fixes run only on the new worker; on an existing worker run
`deploy/install-worker.sh` to add the journald cap.

In short: a full disk no longer quarantines workers or pauses the fleet, every provider key has its own health and
its own billing account, and the merge gate, workers, web tools and panel handle their edge cases more safely.

- A full disk no longer causes fleet-wide worker quarantine and paused agents. A disk-full failure
  (`fs_full`) holds the worker out of new sessions, checkouts, master reads and gate work at once,
  until a heartbeat reports room (at most five minutes), and counts as one fault episode per minute
  however many queued calls fail on it; so a full disk does not quarantine a worker by itself. Gate
  eligibility, worker room, autoscaling, pool moves and update "workers stay" counts treat a short
  or full worker as having no room; with every worker full, work waits and resumes by itself when a
  heartbeat shows room again. A verified repair or owner undrain now clears the worker's old fault
  ledger (and a quarantine that ended by time ignores faults reported while it lasted), so one new
  fault cannot re-quarantine the worker immediately. Duplicate reports of one failure stay one fault
  even across a steady stream, and finished-task cleanup is allowed on a quarantined worker so its
  disk can be freed. An evacuation or checkout hold with no healthy alternative now resumes or moves
  to a healthy worker (checkpointing first) by itself when any worker is repaired, undrained,
  connects or has room on its disk; a fresh checkout that failed for a full disk or quarantine goes
  back to the queue with the agent free instead of pausing it, and the owner warning is told once
  per worker and run in ten minutes instead of on every evacuation.
- A worker's disk can no longer fill overnight from forgotten checkouts and caches. The controller's
  tidy now covers every run of the project (not only the current one), checkouts left by agents
  that moved, were evacuated, retired or are gone, and old folders of unknown tasks, and it keeps
  asking a worker that is still short instead of resting it; draining and quarantined capable
  workers still give back finished tasks (including `clean_checkout`) and old gate checkouts. The
  worker removes untracked crash dumps before giving up on a clean checkout, cleans orphaned git
  directories (protecting live, claimed and `.andaime-held` checkouts), half-made git dirs, empty
  agent folders, unused stores, stopped containers of its labels, dangling images and unused Docker
  build cache, trims tools, package images and its own npm/pip caches every five minutes (and
  aggressively when short), compacts `execs.jsonl` to a smaller recent set under pressure (still
  never rerunning a finished call across a reconnect), and refuses heavy checkouts, sandboxes or
  commands with a typed non-fault `fs_full` after cleaning, before creating any folder, when the
  disk is below its 10 GiB/1.5M-file headroom (1 GiB/200k-file floor for small writes). Heartbeats
  report the tighter of the workspace and data directories. `deploy/install-worker.sh` caps the
  systemd journal at 1 GiB.
- Provider keys now have a unified per-key health state (ready, unpaid, refused, cooling) exposed
  through `KeyStatus` (`state`, `reason`, `since_ms`, `retry_at_ms`/`retry_in_ms`, `attempts`,
  `quarantined` kept for older panels). A 402 marks only that key unpaid: sibling keys keep serving
  at once, probes back off 1 m, 5 m, 15 m, 30 m and 60 m (a due probe preferred once), the owner gets
  one warning per episode with the provider, key, scrubbed server message and next check, failed
  probes are silent, and a successful answer announces recovery once. A 401/403 refuses only that
  key; a long quota 429 or model-scoped limit cools only that key and pool failover tries another
  eligible key before returning the model limit. Starting a run no longer resets refused or unpaid
  keys (`ModelHub::retry_unpaid_for_account` re-enables unpaid keys after a balance check; restart
  rebuilds health); when every key is unavailable the error names the provider and earliest retry
  and the breaker stays neutral. Role capacity and autoscaling now use the healthy keys' streams and
  include limiter queues as waiting, so one unhealthy key of a 64+64 pool lowers capacity to 64 and
  queueing shows as congestion. Legacy single-account providers get the same backoff/probe schedule
  and announcements, and a known-unpaid account no longer takes limiter tokens or waits.
- A provider key's `streams` may no longer exceed its effective `limits.max_concurrency`: instead of
  silently capping a key with `streams = 64` and `max_concurrency = 8` to 8 streams (two such keys
  gave 16 instead of 128), config validation now refuses it naming the key and both numbers. Under
  `rate_scope = "account"`, keys billing one account (also across providers) must agree on `limits`;
  their provider `streams` may differ and the shared limiter caps the sum. Disabled keys are ignored
  by both checks and no longer add billing accounts, budgets or limiters; two enabled keys of one
  provider may not resolve to the same static credential (same endpoint host and `api_key_env`;
  endpoints from `base_url_env` are deferred); all enabled keys of a provider pool must agree on
  whether reasoning is sent back (`send_reasoning = true` or matching endpoints); and a
  `[budget.<name>]` named after a provider whose keys bill several accounts now lists those accounts,
  while a budget naming only a disabled key's account says so. Configs that relied on silent stream
  capping must lower `streams` or raise `max_concurrency`.
- A provider's keys can bill different accounts: each request's usage is now charged to the billing
  account of the key that served it, for budgets (a capped account skips only its own keys) and in
  a new `usage_by_key` table (per day, provider, key, billing account, model, role and project).
  Providers without explicit keys keep their single account, and a restart rebuilds each account's
  spend for the day.
- A gate entry that fails five times in a row for something that is not its task's fault (a worker or
  environment fault, an audit that could not run, tests that fail with everybody's work) now waits for
  the overseer with the reason, and the task's send-back budget is untouched. When a project's check
  fails on main itself, the work keeps waiting on main, and after five tries the owner is told again
  that main needs repair.
- Cards on the owner's desk from a run that ended, paused, was replaced, or belongs to a paused,
  stopped or archived project now leave the desk with the reason and stay in history; a finished run
  keeps only the owner's look at an outcome, pausing a done run keeps it too, and answering such a
  card is refused with why instead of doing what it says. A card cleanup that fails after a pause
  is logged and leaves the pause committed and its state and event recorded.
- Revoking a worker now fails the calls it still has open in the same step, and a call asked for after
  that is refused; a call stored just before a revocation no longer stays open. A worker that stops
  reading its socket is dropped once a write stalls, instead of holding its session and connection
  slot for ever.
- Stored reasoning now counts in a request's size, its token estimate, the point where a conversation
  is compacted and what a call may be billed only on a route that sends it back (the setting on, with
  tools offered); on other routes it costs nothing. Replayed reasoning is never shortened: if all of
  it does not fit under a route's limit, the request does not fit that route.
- Web search no longer follows a redirect, so a backend's key never travels to another origin; one
  that answers a redirect fails with its status. `browse` now holds every request a page makes
  (sub-frames, scripts, images, XHR/fetch and workers) to the URL and address rules, not only the main
  document, and fails just the request it refuses. A `robots.txt` that answers 401, 403 or any other
  4xx is taken as allowing access, as RFC 9309 says, instead of refusing the site.
- Signing out from a browser now needs the panel's own request header and origin, like every other
  change made from a page; a cross-site logout is refused and clears no cookie, while a bearer or
  plain caller stays idempotent. A logout whose session row cannot be deleted now fails and leaves
  the cookie instead of reporting success while the session stays valid. The table of API routes
  and their permissions now matches every route the panel has, and a test keeps them in step.
- A worker using more than three quarters of its memory, or whose load is above twice its processors,
  now offers no free room to agents that build and is placed after workers without that pressure;
  agents that build nothing keep their light places.
- The Overview now goes by a person's role in the project as well as their global role, so a project
  viewer sees its agents' pictures and data. A project member's own attention list and limit banner
  no longer show machine-wide worker or provider health; the project's own issues and the merge gate
  stay.
- A worker now removes an agent's sandbox container after an hour from its last call's end (not
  its start), when no lock or pending cleanup holds it; the agent's folder stays, and its next call
  makes a new container. Gate checkouts and containers whose cleanup is not confirmed are left alone.
- The plan master's first message now fits the smallest model's reach: when it is too long, it
  shortens lease detail, drops the oldest open tasks (the newest stay), and cuts from the merged list
  and the brief until it fits. The critic, the test reviewer and the judge of a wrong test now get
  cards written for their own work instead of the merge gate's auditor card.
- A run that scales its pool now holds the shared placement lock from reading the free worker room
  through creating the extra agents, so another run cannot take the last place in between; a run due
  at the same time waits for its next turn. Evacuating a worker chooses and assigns its agents'
  workers under the same lock (checkpointing outside it, and rechecking the destination under it
  before each move), so an evacuation and another run's placement cannot take the same room.
- A research task that waits to land now has its changed files checked against its serial lease in
  the same write that ends it, so a narrowed lease or a release cannot let them land outside it. Work
  sent back goes first to its owner while that agent may still take it; an owner in another cluster
  or in `not_by` no longer takes it or keeps it waiting, so another agent of the cluster may take it
  after the usual wait.
- The Providers page now shows each key of a provider's pool: its variable, host, health, streams,
  weight, limiter and whether reasoning goes back; a provider's endpoint and API key names come from
  its keys instead of saying not set, and it is shown under every account its keys bill to. A
  Reasoning row says when reasoning goes back: by `send_reasoning`, automatically on DeepSeek's own
  API, for the DeepSeek keys alone, or off.
- The Providers and limits page and the overseer's account lines now add up a billing account's
  per-key limiters (streams in use and allowed, request rate, waiting calls, requests and 429s)
  and sum the key limiters' last 30 minutes into the account's rate chart and 429 count, instead
  of showing one key's limiter and an empty chart under the account's name. Account-scope and
  legacy limiters keep their own series.
- A `prove` build that did not end in time now counts as no answer: it is stored as timed out, hands
  out no product work, costs no run, and the same main is tried again after five minutes; the recipe
  says how to raise `build_secs`. A timeout stored before this change as a build that did not start
  is read the same way.
- The reading record now saves one snapshot at a time, from snapshot to write, so a slow older save
  cannot land after a stop or a release and undo it.
- Accepting an invitation never lowers what an account already has: a global or project role is only
  raised, and the built-in owner's role never changes. The worker's token is no longer shown in a
  debug log of its settings.
- When a worker update fails and the version before it cannot be put back, the update ends Failed
  and keeps its journal: the next runs retry the undo and leave a newly staged release alone, and
  after six tries the journal is set aside as `journal.abandoned.json` for a person. A worker not
  started by systemd is not offered updates, an offer with this worker's build number but another
  version, commit or target is refused, and a second binary cannot claim a stored version and build.
- A gate call now asks the worker it is about to use whether that worker runs gate commands in a
  sandbox, instead of remembering the answer from when the call was made, so a worker that
  reconnected with other capabilities or a call that goes to another worker gets the right sandbox.
- Failure lines are now read in any case (`1 failed`, `3 failures`, `Failed TestX`) and a panic counts
  as a failure, while `0 failed` and `FAILED: 0` name none and prose such as `request failed` is not
  taken for a runner's word. Paths with a hyphenated bracketed folder such as `app/[id-1]/route.ts`
  are kept whole in lease and glob rules instead of being read as a character range.
- A gate that checks in batches no longer looks full while its batch members are in flight: the
  automatic queue limit and the waiting time now count the batch size and the workers that can really
  check, so autoscale adds builders again while a batched gate has room.
- When only one tool is offered, a named `tool_choice` for it is sent as `required`, which means the
  same and is accepted by DeepSeek's thinking mode. A model whose thinking mode still refuses a
  forced `tool_choice` with a 400 is asked once more with `tool_choice` left out and remembered.
- `apply_patch` diffs now keep each line's own LF or CRLF ending, and the final newline follows the
  resulting last line when an unterminated one is deleted; its `write` refuses a read-only file as
  the `write` and `edit` tools do. A stray Python file no longer makes a project with a `package.json`
  test script run as a Python project, and only a `tests` or `test` folder at the root counts as the
  test folder.
- A project whose `ai_only` leaves out the worker model it names for itself is refused when its
  settings are read, instead of running its agents on another role's model while still reporting its
  own.
- An agent paused because its worker is being evacuated is no longer woken by the automatic retry
  when its cooldown ends; it waits for the supervisor's recovery, while other transient pauses still
  end on time. When the worker is back, only agents held because no healthy alternative worker could
  take them are resumed; one whose checkpoint failed stays paused for the owner.
- `scripts/publish.mjs` now refuses an `--out` folder that holds the repository or a folder above it,
  the private names list, a git checkout, or anything it did not make (it marks the folders it makes
  and does not commit the marker). Its scan looks for more kinds of keys and tokens, weighs made-up
  words against the matched token rather than the whole line, reports private IPv4 addresses outside
  test fixtures, and refuses an empty private-names list.
- The panel now knows a project that is starting or stopping, shows it in the switcher and no longer
  reports an error when the projects arrive during such a change. A whole Overview or a change that
  cannot be read no longer replaces the last good one, so later changes still arrive. "All work"
  numbers keep all their cards as a skeleton while loading, hide them only when an error leaves
  nothing to show, and keep the last numbers on a failed refresh.
- DeepSeek's thinking mode takes its earlier thoughts back with every request that offers tools, and no longer refuses
  about one turn in eight. A turn that another model answered in the same pool goes back with an empty thought. The setting
  `send_reasoning` turns this on for any provider that asks for it; DeepSeek's own API has it on without the setting, and
  most others refuse the field.
- An agent that waits for its turn at an AI account is shown as waiting, and no longer as thinking. An account that gives
  fewer answers at once than it is set to has nearly everybody in that line: of 115 agents that looked busy, 30 were
  answered. The overseer had told some of them to hurry up.
- A request that an AI account refused for its limit goes out again first, and waits for no second turn. Every fifth had
  stood in line twice.
- One part of a split piece of work that nobody gets on with no longer holds its goal: after 45 minutes the machine gives
  it up, and the goal gets its next piece of work.
- A new version of Andaime with the same sandbox image no longer builds it anew. The images with a project's packages hang on
  it, some gigabytes each: every worker made all of them again with each version, while its agents waited.
- More of what works is tried on a change before it lands. The quick goals come first, and where all of them take many
  minutes up to two other workers try those at the end of the line. A quarter of all changes had landed before everything
  was tried on them, and of 71 goals that broke 53 had not been tried on the last change.
- A repair of what an agent found in the finished product lands with the part that is mended, though the script of another
  fault still fails. Three builders in a row had closed the same security hole and given their work back. The next builder
  reads what the last one said, and what two builders do not believe is looked at anew. Where nothing helps, `prove` says
  which command starts the product: a project may hold two copies of the same program.
- A long try of a new test keeps what it found out when its writer has to leave their worker: one of an hour had begun
  from nothing twice within three minutes. And no try waits for a worker that takes no new work, where other places can do
  it.
- Agents leave a worker that gets a new version up to eight at once, and each goes on elsewhere right away. They had left
  one after another, 45 in 19 minutes, and all of them had stood still until the last was gone. The other workers' updates
  go on meanwhile.
- An agent in the middle of a merge hears after a restart which conflicts are still open, and no longer that the merge had
  failed.
- What a model thinks is read by the name `reasoning` too, as OpenRouter and those behind it call it. The panel showed nothing
  of it, and an answer looked as if it had not begun for minutes.
- When an answer ran for long and broke off, the model is asked for a short one: brief thoughts, a small step, a large file in
  parts. Asked the same again, it had run for 14 minutes again.
- Work that cannot be saved because it is in the middle of a conflict keeps the conflict open. Git had it as settled from then on,
  so no later merge worked, and nobody named the files.
- A worker's disk counts as nearly full when it takes few more files, too, not only when space runs out. One with 60,000 small
  files in every checkout could write nothing any more with a fifth of its space free.
- What is still missing goes first: in a project's line for an AI account the work on goals that do not work yet stands
  before all else that is urgent, and so does the last part of a piece that was split. The last six of 117 goals had waited
  as long for each answer as everything around them.
- When a step of a goal does not work, its builder reads what the product asked outside services meanwhile, and what these
  answered, or that it asked none of them. Builders never see the programs that play such services, and nobody had told
  them what those say: a game panel looked for a word that the mod shop never sends, and in two hours of guessing one
  agent took the test for wrong and another for right.
- Whoever writes the test of a goal that speaks of SFTP finds a working SFTP server for the pretend product the test is
  tried on, and so does the outsider who builds products to try a test with. One writer had tried its own nine times in
  an hour and a half, and it never answered.
- The same for a certificate authority: a real one in one file, with the protocol that Let's Encrypt speaks. A writer had made
  one with an address of its own invention. No honest product asks there, and eleven builders in a row were told that
  theirs only pretends. When all steps work although a service is switched off, `prove` now says what that service was
  asked while it was on.
- A finished test is no longer lost because one agent read it wrongly. In four days 74 tests that had noticed every wrong
  product were given back, often because a reader had said that the product does not have something yet, which is what a test
  is for. The reader knows that now, the writer can answer, and who mends the test next goes on from the finished one
  and not from the old one.
- The robot customer can say which of several like buttons it means, such as the "Remove" in one row of a list. A test had
  found the right one and then pressed the first, which removed another mod, and the product looked broken. When a step
  fails, its builder now reads that there were others.
- Up to two more workers help to try the goals on main, when they have room: they take those that need a minute or more. One
  worker alone took up to 48 minutes for 22 goals, so a goal that broke was often noticed only after an hour or two.
- A goal that fails on main as well while a change is tried is tried there again at once. A look at all goals of main comes
  to each of them after all the others: one that was seen broken was given to an agent 75 minutes later.
- What is changed in the panel for the project that stands in `andaime.toml` lasts over a restart. Until now the file counted
  again from then on. If the file itself changes later, that counts.
- An invitation makes the new account, its password and its rights in one step. When the store failed in between, an account
  without rights stayed behind and its name was taken.
- Projects share the places of an AI account by the time they hold them. They had taken turns, one answer each, so the one
  with the longest answers had most of the places: of two projects with the same `weight` one held 25 of 32 and the other
  five, and four more had two or three between them.
- A check that now and then stands still until its time is over gets repaired like a test that fails by chance: whoever
  repairs it hears what still ran, finds the test that waits in vain, and gives every test a limit of its own. One check
  in twelve of a project had stood still for a quarter of an hour, and nobody was asked to see to it.
- A fault of the run that comes and goes is told once: it is over when it has stayed away for ten minutes. The room on a
  worker's disk had moved around the limit, and each of six projects said eight times in an hour that it is nearly full.
- What the tasks of a finished project left on the workers is cleared away. It stayed for ever once the project was done.
- Whoever repairs what a change broke on purpose reads why the one who made it did so.
- What is told of a failed step says where an answer sent the visitor on, and the names of the cookies it set.
- A test can let days go by: "after 14 days the button is gone", "at the end of the month". The product, the stand-ins
  beside it and the test live that much later, and nothing in the product has to know of it.
- A test can have a program's time and memory measured by the robot customer, with all that the program starts. Writers
  had done it by hand, four times wrongly in one test: the last one looked after the program had ended, saw nothing, and
  every product passed. Whoever reads a new test is told, too, when two wrong products were noticed in the same words: then
  a second promise of the same step ("in 10 seconds and under 150 MB") may never have been looked at.
- `look` names the raw key of a text that a page shows, such as `schedules.time_unknown`: its text is missing.

## 0.3.0

29 December 2026. Settings stay as they are, and so does the database. **Update the workers together with the controller:**
an older worker refuses the new `sign_in` option of `look`.

In short: seven types of agents use the finished product and check what it says of itself, from a red team to a newcomer
who has never seen it. A goal's test counts only after somebody who never saw it has tried it on a right and on wrong
products. A change that stops several goals hears of all of them at once. Reviews and urgent work no longer wait behind
bigger projects. Agents sign in on the product's own form, and every program and page of Andaime itself is now cut into
small files with one job each.

### New

- **A check can read stored pages, and nothing else.** With `Cache-Control: only-if-cached` a page behind `PAGES_URL` comes from
  the store at once, or the answer is 504 with `not_in_the_store`. No request goes to the site.
- **A running project can be given rules of its own.** `standards` of `PATCH /api/projects/{project}` is read by who builds, who
  reviews and who plans; before, only a project written into `andaime.toml` could have them.
- **What you hand in can stay as you wrote it.** With `as_written` set to `true` (`PATCH /api/projects/{project}`) no agent changes
  the title, text or test of a task of yours, or puts another in its place.
- **A project can be left at its goals.** With `critic` set to `false` no type of agent and no critic looks for more than they
  ask: a red team has nothing to find in a collection of tables.
- **A project that only reads can do without a reviewer.** With `reviewer` set to `false` its answers are merged on your own
  check alone. It is refused for every other project, and for one that has no check.
- Two types of agents look at the whole product once its first goals work: a fact checker (is it true what it says about
  itself?) and a copy editor (does every text read right, in every language?). `[critic] specialists` switches types off.
  One of all the types may always be at work, also in a project whose builders are never without any.
- Five types of agents use the finished product in a copy without any network: a red team, a breaker, an inspector, a
  newcomer who has never seen it, and a speed tester who fills it with a hundred times the data. What they find becomes a task
  only after the machine has seen it happen twice in a fresh copy. Whoever mends it can have it tried on their branch with
  `prove`, and once it is on main the machine tries it again. They need `[sandbox]`. `GET /api/specialists` says what each
  type claimed, how much of it was seen, and how much of that is gone.
- Before a test counts, somebody who never saw it builds small products from the goal's words alone, one right and up to
  three wrong, and the test is tried on them. A test that asks for more than the goal says, or is content with less, goes
  back to its writer. `second_opinion = false` in `[project]` turns it off, and the next one too.
- When a step still fails after three pieces of work, no fourth builder is sent to guess. Somebody runs the product and
  the test, finds the cause and shows it with a command, and the next task is what follows from that: mend the product at
  that place, the test, or how the product is started.
- Whoever judges a test is told when the product it runs against seems to be a stand-in that somebody committed.

### Better

#### Goals and their tests

- What the owner says about a goal goes before what the machine found wrong with its test: a mend that follows from that
  ends. A goal that is stuck takes such a word too, not only one that waits for it.
- A change that stops several goals hears of all of them at once. It heard of one, was sent back, and came back an hour later
  for the next one; one change went round eight times that way.
- When one change makes the tests of several goals out of date, they are mended side by side. They waited for each other,
  though the mend of one test helps no other.
- A test that was found wrong is mended also while another goal that broke with it is repaired. The finding lay unread
  until that repair was through, for up to eight hours.
- Whoever is still at work on a goal hears at once that it works already.
- When a form is refused, the test says what was left empty because the page does not mark it as needed.
- A product that brings its own copy of an outside service is told so. With the test's stand-in switched off, Andaime asks
  whether something else answers at its address, and says that the copy has to go from the start.
- The mend of a test that was found wrong is not taken for a duplicate of a repair of the product any more. The overseer
  reads that the test is wrong and who mends it, and cannot retire that mend before an agent has it.
- When the writer who was to mend a wrong test gives that back and does not say that the test is right, somebody looks at
  it once more, with what the writer says. It counted as right from then on, and builders bent the product to please it.
- The reviewer of a test finds the recipe and each stand-in once, as the test has them. Those from before lay beside them, and
  reviewers asked again and again for what was mended already.
- When a new test changes how the product starts, all that works today is tried again on several workers at once. It went
  one after another in one checkout, for up to 68 minutes, while the workers had most of their processors free.
- A product that does not start without a network gets a task for that. The red team and the others who use it closed off could
  never begin there; now they wait for the task and then try again.

#### Reviews and merging

- An agent that hands in its work hears all that is wrong with it in one answer: every rule it breaks, a page it has not
  looked at, what does not fit main any more, and each quick check that fails. It heard of the first, came back an hour
  later and heard of the next.
- A file that names the checkout of the agent who wrote it works nowhere else. The agent hears so when it hands it in, and
  not from its reviewer.
- A reviewer hears what the overseer and the owner told the builder about the task. The overseer gives parts of the work to
  other tasks, and reviewers asked for those parts again and again.
- Reviewers and the agents that look at the whole product hear which files are the owner's. Nobody is sent back any more
  for what stands in the brief, which no agent can change.
- A review stays with its model when that is busy with work it goes before. It counted everybody in the line, went to the next
  model of its pool, and stood there for minutes, in front of the overseer and the planner.
- Reviews no longer wait behind the builders of bigger projects: what decides on finished work goes first at the provider's
  account too. A reviewer's time counts only while it works, not while it stands in line for a model.
- Work whose changes were all taken back again does not go to a reviewer. Where the test of its goal was found wrong, the
  task ends there.
- A change that takes back what others brought is noticed. A file copied whole from an older branch does that without any
  conflict. `finish` names the tasks and files and asks once whether it is meant, and the auditor gets the same list. In 400
  landed pieces of one project it had happened 12 times.
- More of what is left from the work is noticed before it is handed in: databases and process files, pictures of a page at the top,
  programs named after one task, and new files with nothing in them.
- What the machine lays into a checkout for its agent (`.andaime/`) is in no commit any more, and no reviewer hears of
  it. In one project it had come onto main: every piece of work met a conflict in it, and then went back for deleting it.
- A test that main itself fails always has somebody who repairs it. The overseer had thrown out three such repairs as
  duplicates of a fourth, which had other tests; the machine had used up its tries, and main stayed red. Now the only repair
  of such a test is kept, its task names the file as it is, and when the tries are used up the overseer hears of it.
- A project that is built and has no `ci.sh` after its first dozen pieces gets a task for one. Its check passed without
  trying anything until then, and nobody noticed.

#### Who works on what, and when

- Work that others wait for gets an agent of its own when everybody is busy, also while the line for the model is long,
  and where many agents sit on a worker while few commands run there.
  In one project it had waited over an hour for a free builder, and one piece in five more than five hours.
- Work in a cluster that has nobody left gets the next agent who is through elsewhere, where it comes before that agent's
  own next task. Agents moved only while they had nothing to do, so the mend of a test waited for a researcher for hours.
- A second builder is put beside one that gets nowhere only after an hour of its work, not of its waiting for answers.
- A paused task that a planner repaired goes back to work by itself. It stayed paused unless the planner asked for more, and
  about ten of them in a week were never worked on again. And one that you hand to any idle agent no longer waits for a planner.
- A small improvement that was sent back once goes beside ordinary work, so that it gets done.
- An agent at work goes on as urgent as its task is now. It kept the priority it began with, for hours.
- Priority counts also when the line for a model is minutes long. Repairs and goals waited there as long as small wishes.
- An agent that waits in line for its next answer is shown as waiting, not as thinking, and nobody takes it for one that
  stands still. The overseer had paused agents that waited half an hour because another project had the bigger share, and a
  pause cost them their place. The rule that flags 20 minutes without progress counts working time only.
- A pause of the overseer ends after its 45 minutes, also when the controller restarts meanwhile.
- The overseer knows which AI accounts stand behind its pools and how many answers each gives at once. Pools that share an
  account looked like free places to it, and it asked the owner again and again to use them.
- The overseer hears which tasks write a goal's test, and for which other piece one waits in the merge gate. It had taken
  a mend of a test for work that nobody was allowed to write, told its agent to stop, and put it behind everything else.
- The overseer and the watchdogs no longer read an agent's old report beside its new task. Builders were told to drop
  work they did not have.

#### What agents work with

- Agents are no longer told to sign in with a session that only another agent's copy of the product knew, and the machine's
  own tour of the finished pages does not count a sign-in page as the page behind it. In one project 24 pieces tried the
  same dead session, and three of four pictures of the tour showed the sign-in page.
- `look` can sign in once, on the project's own form, and then show every page behind it (`sign_in`). Until now it took a
  cookie, or actions for a single page: in 36 hours a third of the agents that looked at one panel's pages were turned
  away with a session that the server they had just started did not know. The answer now says how to get in. Update the
  workers together with the controller.
- `look` names a page that stands within its own frame, with the bar at the top twice. The "not found" page of a panel had
  looked like that for days.
- `look` names sliders, ticks and bars of progress that the browser draws in its own blue, and a text that begins with the
  words of the heading above it. An empty page said "No backups yet" twice, one below the other.
- `look` sees a menu button that stands beside the header and not in it. It had called such a menu missing in a narrow window.
- Who may not see a page (`403`) is told to sign in as somebody who may, and no longer just to sign in.
- When the product's start ends a stand-in that the machine had started, or puts a copy in its place, the failed
  step says so. Before, a step only found that something was missing.
- The pieces of an urgent task are all as urgent as it was: whoever waited for it waits for every one of them.
- What a goal's test starts is kept for its report however the command is given, as one text or as a path too.
- An error that a page logs comes with its line. The browser gives a number there, and only a text was looked for.
- What an agent is told to do about a file that is not its own, or left over, works in its sandbox: git's data is read-only
  there, and `git checkout` and `git rm` only cost it a call.
- A product keeps clear of addresses that are only there for tests. Whoever builds one that asks for such an address, or
  answers there, is asked once before it lands, and so is its reviewer: with a real mail server not one letter would have
  left, and a door for a test was open to everybody. What main had when the work began is not laid at its door.
- Code that is only there to please a test is asked about before it lands, once its builder and once its reviewer. It
  mostly says so itself, such as "so the test finds it": one product had run a script of its own under a game's name.
- Who judges whether a goal's test or the product is wrong, and calls the test wrong but names only faults of the product, is
  asked once which of the two is meant. A right test had been sent off to be mended.
- Who writes a test hears of a stand-in that answers one connection after the other: with it, a product that holds
  one open looks stuck.
- How a project's own tests run is no goal any more. Such a goal took thirteen pieces of work, and one of them gave the
  product an address that ran commands for its test.
- An agent that is asked to stop while it writes a summary of its long conversation stops at once, also when the
  server is out.
- The test of a goal searches the whole page, not only its first 160 characters. One goal had ten pieces of work for a
  line that the page showed further down.
- The tests of goals can upload files as a browser does. Until now each put its upload together by hand, without the hidden
  fields of the form, and a product that protects its forms was wrong in it.
- When an agent signed in on the form to see one page, the others and the machine's own tour now sign in the same way. Until
  now the machine left that out and took a picture of the sign-in page.
- An agent that is moved to another worker while it hands in its work has it handed in there. It was told that an id cannot
  name another worker, and had to hand in once more.
- Whoever makes a slow check faster is told that it must still say what failed.
- Every Python a project asks for comes with pytest.
- What a builder reads of a failed check has no advice of git's in it. A check that takes the commit out for each of its parts
  filled half of it with that, and the second failure was cut off.
- An answer is asked for again when its prompt came to clearly fewer tokens than the one before it in the same talk, and to fewer
  than such a text can have. Until now a provider could leave out up to half of a text of tables or code without anybody
  noticing. Tokens that came from its cache are counted once.

#### Running Andaime

- Whoever signs in to the panel with a wrong password gets the same answer whether or not there is such a user, and is
  slowed down the same way.
- Your answer to a card, a task you take out by force and a repair the overseer asked for are carried through to the end
  also where a record next to them cannot be read or written just then.
- A project clears its own old checkouts from the workers, and those of another only when they were left lying. All of them went
  for the same folders, and what was too new to go stood among the failures of projects it did not belong to.
- An update of the workers waits for a project that is just being stopped or started again. It had ended there, for all
  workers that were still to come.
- The agents of a paused project are at rest, and no warning says any more that they work without a sign of life.
- What a deleted project's agents read and wrote is in none of the store's files any more. Its rows were always overwritten,
  but the store's log (`andaime.db-wal`) never got shorter, and old text could stay behind its end. The log is emptied after a
  deletion now, and otherwise goes back to 64 MB by itself.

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
