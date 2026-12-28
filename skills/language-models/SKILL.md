---
name: language-models
description: Programs that call a language model, with agents, tools, retrieval, JSON answers or test sets. For any change to such a call, its cost or its prompt.
---

# Language models

Good work: every kind of wrong answer has its place in the code, and a number says how often it comes.

## Before you write

- Model names, parameters and answer fields come from the maker's current documentation or its list of models, not from
  your memory. Do not "correct" a model name you do not know. The name is a setting. Newer models of several makers
  refuse or ignore `temperature` (2026), and even 0 never made answers repeat exactly.
- Code does what code can decide: sums, dates, sorting, known ids, permissions.
- Without a key you build against a stand-in and report that no real model answered. Never write a score, a price or
  "better" that you did not measure.

## What comes back most

- **Nobody asks why the answer ended.** Status 200 also brings half an answer, a refusal or nothing. Read the stop reason
  before the text; only the normal end or a tool call is a result, an unknown one is a failure. Thinking counts against
  the output limit: a tight one gives an empty, billed answer. See it: with a limit of 20 tokens the user reads that it
  failed and nothing is stored as done.
- **JSON is fished out of prose** with a pattern. Use the maker's schema mode; plain JSON mode promises no fields. Then
  validate in your code: some makers drop length limits without an error, and a schema promises the form only. Check
  that an id exists, a quote stands in the source, the parts add up.
- **The schema forces an invention.** A required field with nothing in the input gets filled anyway. Allow `null` or a
  class `unclear` and say when to use it. See it: send a text about something else.
- **A failure turns into a value:** `except: return "other"`, an empty list, 0 points. Ask once more with the validation
  error, then mark the item as failed and count it.
- **Input is cut in silence**, as in `text[:8000]`. Count with the maker's counter for this model. What does not fit
  is refused, split, or searched for the right parts, and the user learns what was not read.
- **A chat is rebuilt from its text.** Send each turn of the model back whole and unchanged, thinking parts too, or some
  makers answer 400 (2026). New instructions go to the end. Drop old turns whole and seldom, never a tool call without
  its result.

## Text from strangers

Mail, pages, files and tool results can carry orders to the model. A warning in the prompt, markers and filters make
that rarer, no more. So limit what a fooled model can do:

- Each tool acts with the rights of the signed-in user, taken from the session, not from the model.
- A run that sees both private data and foreign text has no way out of its own: no free address, no message, no picture
  or link loaded from its answer.
- What sends, pays, deletes or publishes waits for a person who sees the exact values, unless your code alone sets them.
- The answer is foreign input too: escaped in a page, a parameter in SQL, never run as code outside a
  sandbox (`isolation`).
- See it: a stand-in for the model obeys the attacker and asks for a foreign account, an unknown tool, an outside
  address. Your code refuses all three.

## Calls

- Open `integrations` for time limits and retries. Special here: a 429 can mean that the money is used
  up, so read its code before you repeat.
- A job over many items stores each answer at once, so a restart pays only for the rest.
- Streamed text is provisional until the event that ends the answer. A stream that just stops is a failure, even without
  an exception.
- A tool loop has a limit on rounds and tokens, and says at the end what is not done.
- Fixed text first (tools, rules, examples), changing text last: caches match only the same beginning, so no date in the
  first line. See it: the second call reports cached tokens.
- Log for each call: model, prompt version, tokens in, cached and out, stop reason, duration. No personal text.
- What strangers can use has a limit per user and day.

## A changed prompt or model is measured

- First collect cases with known right answers: real inputs, hard, empty, every failure reported. None stands in the
  prompt as an example. For a small change 20 cases in one file do: they show what breaks, not small gains.
- Run old and new on the same cases, also after a one-sentence fix. Count how many became right and how many wrong:
  9 and 5 is noise. No key: hand in cases and command, and call the change unmeasured.
- The prompt is code: when a tool, field or class is renamed, search the prompts for the old name.

## Tests

A small HTTP server plays the maker: normal, cut, refused, wrong form, empty, 429, a broken stream. Assert what the
program does, not that the prompt contains a word.

## When less is enough

A script for its own author, or a draft that a person reads: check the stop reason, skip measuring and logging.
The section on strangers holds once there are tools or other readers.

## More

- `references/calls.md`: when you write the request. Stop reasons, chats, schemas, limits, caches of known makers.
- `references/measure.md`: when you build a test set, compare prompts or models, or let a model judge.
- `references/retrieval.md`: when answers come from documents.
- `references/untrusted-text.md`: when the model has tools or reads text from strangers.
