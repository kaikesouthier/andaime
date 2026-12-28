---
name: debugging
description: Something fails, hangs, leaks or answers wrongly and the cause is not proven. Open it before changing code, also when a repair was sent back.
---

# Debugging

A repair is done when you can say in one sentence why it failed, and when the failing step passes with your change and
fails again without it.

If the error names the line and the reason is plain there (a typo, a missing import), mend it and run the failing
command again. The rest is for all other cases.

## 1. See it fail

- Before you change code, do the exact steps of the report: same address, same input, same user. Keep the command and
  its output. If a review named a symptom, start from that one, and show it gone at the same address in the end.
- On a system that people use, only look. Try things out on a copy.
- Make it one command that ends with 0 when all is well and with 1 when this fault is there.
- Check that the code you edit is the code that runs. Put an odd word into its output and see it arrive. If it does
  not, an old process, build or cache is answering.
- You cannot make it fail? Look for what differs: data, user, version, settings, load, time of day. Still nothing: add
  the log line that would decide it next time and report the cause as open. A guess is not handed in as a repair.

## 2. Find the first wrong value

- Write down the chain, for example click, request, handler, query, row. Look at the value in the middle: if it is
  right, the fault comes after it, if it is wrong, before it. Go on until one step gets the right input and gives the
  wrong output. Mend that step, not the later one where the error shows.
- Read the log from the moment of your request on: the first error there, not the last, and all of its text. In a chain
  of exceptions Python prints the original one at the top, Java at the last `Caused by:`.
- The wrong step is inside a library? Read the source of the installed version, and search for the exact message together
  with that version. Upgrade it, or go around it in one place. The next install overwrites a mend in its files.
- A probe that prints nothing proves nothing until you have seen it print in a good case.
- One change, one run. A change that did not help is taken back before the next one.
- Write the cause: "When A, `file:line` does B, so C is seen." It must also explain why the other cases work. If it
  does not, keep looking.

## 3. The code or its surroundings?

- It fails after a change? Run the same command without that change. If it still fails, the fault is older or lies in
  the setup, so do not bend the change to get around it.
- If the test setup is at fault (a missing variable, a service not started, an expired login), mend the setup. The
  product gets no built-in login, open route, faked answer or switch for it. Ask of each product line in the diff:
  would a real user miss it?

## 4. Change that place only

- These hide a fault: a sleep, a retry, a longer timeout, a `catch` that carries on, an empty list as a fallback, a
  second lookup under another key, a second address, a mocked answer. A retry is right only if you have shown that the
  cause lies outside (a remote service that fails now and then), repeating does no harm, and it ends. Waiting until a
  service is ready belongs in the start-up, never in a page or a request.
- Search the code for the same mistake elsewhere. Mend what the task covers and name the rest in the report.
- Data that was written wrong stays wrong after the repair. Say which rows or files, and mend them only if the task
  covers it.

## 5. Prove it

Rebuild and restart before each run, or you test the old code. From the root of the repository:

```sh
git add -N <new files>     # else the patch lacks them
git diff HEAD -- <product files> > /tmp/fix-17.patch   # already committed: the parent commit instead of HEAD
git apply -R /tmp/fix-17.patch    # the steps from 1 must fail again
git apply /tmp/fix-17.patch       # and now pass
```

- Not with `git stash`: all worktrees of a repository share one list, and you may get the work of somebody else.
- It also passes without your change? Then your change is not the repair. Take it out and go back to 2.
- Still the same symptom with your change: compare the message and the step. A new message further along is a second
  cause, go on from there. The same message means that the old code still runs or that the cause was wrong.
- If undoing destroys data, use a copy.
- Keep the failing case as a test (open `tests`). Give all probes one odd word, such as `ZZPROBE`, and search for it
  before you hand in.

The report has the sentence from 2, the command, and its output before and after.

## When to stop

After three wrong causes, or two runs that taught you nothing, stop changing code. Check what you took for granted: the
host, the version, the database, the user. If that gives nothing, or the cause lies where you may not change things,
take your trials out and report: the steps, what you saw, what is ruled out and by which run, and the one look that
would decide.

## More

- `references/requests.md`: a page or a request gives an error status, an empty list or the wrong content.
- `references/compare.md`: it worked before, or it works on another machine. Bisecting, and signs of a broken setup.
- `references/races.md`: it fails only sometimes, or only together with other tests.
- `references/leaks.md`: memory, files or connections grow, a program hangs, or it is killed.
