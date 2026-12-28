---
name: results
description: How a project shows its owner what it counts and what it finds, in `docs/progress.json` and `docs/findings/*.jsonl`. For any project measured by its own results; cases, tests, sources, documents, speed, faults found.
metadata:
  for: docs/progress.json docs/findings/**
---

# Results on the owner's page

The owner's page shows two things that only the project itself can know: its few numbers, and what it found and
confirmed. Both are files on main. Without them the page shows neither, and nothing is missing.

- **A command writes them, never a hand.** The project has one command that runs or reads what was measured and writes
  the file. A number that nobody measured is worse than none.
- Every change that alters a result runs the command and commits the file with the change.
- The two are not made from one another. Each says what it says.
- All of it is shown as plain text: no HTML, no Markdown. `finish` refuses a file that cannot be read and says why.

## `docs/progress.json`: the numbers

```json
{
  "version": 1,
  "title": "How well the checker judges",
  "measured": "2026-12-26T14:05:00Z",
  "numbers": [
    { "label": "Cases ready", "value": 412, "of": 500, "target": 500 },
    { "label": "Judged right", "value": 94.2, "unit": "%", "target": 97 },
    { "label": "Time for one case", "value": 1.8, "unit": "s" }
  ],
  "bars": [
    { "label": "Routers", "good": 188, "bad": 9, "open": 4 },
    { "label": "Cameras", "good": 96, "bad": 2, "open": 11 }
  ],
  "note": "Cameras are behind: their newest cases are not looked at twice yet."
}
```

- `version` is 1. `title` has at most 80 characters. `measured` is when the numbers were measured, not when the file
  was written: a day, or a moment with its time zone.
- `numbers`: at most 4, those the owner would ask for first. `value` is a number, not a text. `of` is the whole it is a
  part of, `unit` at most 12 characters, `target` where it should get to.
- `bars`: at most 12, one for each kind of case. `good`, `bad` and `open` are how many are right, wrong, and not decided;
  one that is left out is 0.
- `note`: at most 300 characters, and only what the numbers do not say. It may be left out.
- At least one number or bar. The file holds at most 32 KB. A field that is not here is refused.
- Keep the labels: the page draws how each number went from landing to landing, and finds it by its label.

## `docs/findings/*.jsonl`: what was found and confirmed

One finding a line, in as many files as you like. Give each source or each part of the work its own file, so that
several agents can add findings without a conflict.

```json
{"id":"router-1.4/LEAK-7","title":"LEAK-7 in Router 1.4","group":"Routers","result":"present","state":"confirmed","how":["two judges agreed without seeing each other","the mended code is missing"],"proof":"resolver 2.80, package release 16.1; the mend came with 16.2","links":["https://advisories.example.org/LEAK-7"],"at":"2026-12-26","seen":{"count":12300,"of":"model","noun":"devices","query":"title:\"Router 1.4\" -tag:trap","at":"2026-12-26","link":"https://search.example.org/?q=router"}}
```

- `id`: at most 200 characters, and always the same for the same finding. An id that is there twice is a fault.
- `title`: at most 200 characters. `at`: the day or the moment it got its state.
- `state`:
  - `found`: one witness says so.
  - `confirmed`: it was looked at again, and `how` says in what way. Without `how` it is shown as found.
  - `disputed`: two who looked do not agree.
  - `withdrawn`: it was wrong. Keep the line; the owner may have seen it.
- `how`: at most 8 entries of 300 characters. A second look by the same means is not another witness.
- `group` (60 characters) and `result` (40) are your own short words. Use few different ones: the owner filters by them.
- `proof`: at most 2,000 characters, what someone needs to see it for themselves: versions, output, places.
- `links`: at most 5, only http and https.
- `seen`: how many of its kind a public search counted. `of` says what was counted (`version`, `model`, `maker`), `noun`
  what they are (`devices`), `query` the question as it was asked, at most 500 characters. It is how many there are to
  see, **not how many have the fault**; never call it that anywhere.
- When the state changes, change the line where it is. Do not add a second one.
- A file holds at most 1 MB, all together 20,000 lines. A line that cannot be read is left out and named on the page.
