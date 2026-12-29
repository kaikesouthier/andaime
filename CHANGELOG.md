# Changes

What changed for people who use Andaime, the newest first. Versions follow [Semantic Versioning](https://semver.org).
While the first number is 0, a new version may change settings; it says so here.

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
