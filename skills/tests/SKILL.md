---
name: tests
description: Tests that go red when the feature breaks. For every change that adds or edits tests or fixtures, and for a repair that needs proof.
metadata:
  for: "**/tests/** **/test/** **/__tests__/** *_test.* *.test.* *.spec.* test_* **/e2e/** conftest.py"
---

# Tests

A test is worth something only if it goes red when the feature breaks. The reviewer will break it and look.

## Prove every new test

1. **See it red.** For a repair, run it on the old code: it must fail there, for the reason you wrote it. For a new
   feature, break the line under test (return nothing, drop the condition, rename a sent field), run, put it back. One
   break may prove several tests. Still green? Make sure the broken code is what ran, then rewrite the test.
2. **See it run,** also with the command the project itself uses for its checks. In the last lines the number of tests
   grew by what you added. "4 skipped" and "0 tests" prove nothing, yet many runners call that success.
3. **Run the old tests too.** One that no longer fits gets the new behaviour at the same strength. One that goes away is
   named in your report with the reason.

## What comes back most

- **The product was opened up for the test:** a built-in login or password, an `if` for tests, a fake store in shipped
  code. Take yours out, report one that was there. The test makes its account and comes in as a user does.
- **It searches text and runs nothing.** Looking for a field name or `<form` in a source file or in HTML is green with
  the feature dead. Call the function, send the request, click in a browser. Assert the answer, the stored state, what
  is shown. Text search is right only for rules about text (a forbidden import).
- **It cannot fail.** A loop over an empty list, asserts behind `if x is not None`, a caught exception, a warning in
  place of a failure, only `isinstance` or "no error was raised", both sides written in the test or its stand-in, a word
  the broken page shows as well. Assert the exact value, unlike every default. Assert the length before you loop.
- **It skips when something is missing.** Declare the tool where the project declares its tools; without it the test
  fails. Skip only for a reason outside the project (another system, no root or KVM, a paid account) and report it.
- **The expected value is copied from the output.** Then a fault becomes the rule. Take it from the task or contract.
  Only when behaviour must stay the same is the recorded output of the old version right.
- **It is softer than the rule.** An excused file, an `or` in the assertion, "not 500" where the task says 403. If the
  product breaks the rule and mending that is not your task, mark this one case as a known fault
  (`references/runners.md`) and report it.
- **Refusals are missing.** For each rule (format, length, owner, expiry) one value that looks right and is wrong:
  another account's record, a used token, one character too short. For each failure the task names (the other side
  refuses, a step breaks halfway) one test. Check the answer and that nothing was changed.

## Real parts before stand-ins

- One test goes in where the user goes in (route, page, command) and reads the promised result at the far end: the
  message that arrived, the row read back, the setting after a restart. It is red when the new part is not connected.
- Replace only what you cannot run here or must not call: another company's service, payment, the clock. Let the real
  client talk to a small local server and assert the exact request that arrives. The stand-in refuses what the real
  part refuses, or it hides the fault.
- Make sample data through the product's own functions or API. Rows written by hand can have a state the product never
  makes; they are right only for what an older version left behind. A failed preparation stops the test.

## Side by side

Other tests, builds and copies of the project run at the same moment.

- The program under test binds port 0 and reports its port. A free port looked up first may be taken before you use it.
- Write only in a fresh temporary folder, delete only what this test made. `git status` is the same after the run.
- Set environment variables and folder names in the setup, not at import; undo them in the cleanup.
- Wait for the very state you assert, with an upper limit. A fixed sleep is too short under load.
- If it starts a process, waits or shares anything: run this test 20 times, and two copies at once. A retry that makes
  it green is not a repair.

## How much is enough

One test for the way that works, one per refusal, one per named failure, one for "the same request twice" if it changes
something. Then read your diff: each new branch has a test that goes red without it. Stop there. No tests for the
framework, for getters, or for a change of wording or style: look at that and say what you saw. Use the project's
runner; if it has none, the one that comes with the language. No downloads in a test, and one build shared by all.

A checker you write (links, forbidden words, rules for files) is proven with planted faults: `builds` says how.

## More

- `references/runners.md`: run old code, count, repeat; what each runner calls success.
- `references/side-by-side.md`: start a server, databases, clocks, time zones; a test that is red now and then.
- `references/browser.md`: a test drives a page.
- `references/properties.md`: parsers, money, dates, input with too many forms to list.
