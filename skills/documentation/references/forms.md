# Forms for whole pages

A form of the project wins: look for a template and take the headings of two finished neighbours. Leave out each heading
for which you have nothing true to say. A form filled with guesses is worse than a gap.

## README

````markdown
# parcel-rates

Answers one question over HTTP: what does a parcel of this size and weight cost with each carrier?
For web shops that send within Europe. It does not book parcels.

## Try it

You need Node 22 or newer. No account and no database: without a key it answers with sample prices.

```sh
npm ci
npm start
```

In a second terminal:

```sh
curl 'http://localhost:3000/rates?weight_g=1200&to=NL'
```

```json
[{"carrier": "sample", "cents": 695}]
```

## Real prices

Set `CARRIER_KEY` (from the carrier's page "API access") and start again. All settings: [docs/settings.md](docs/settings.md).

## Work on it

`npm test` runs everything in about 20 seconds and needs no network. The way of a request: `src/http.ts` reads it,
`src/rates.ts` asks the carriers, `src/cache.ts` keeps answers for an hour.
````

- The version stands in the manifest, the container file and the CI file. If they disagree, say so in your report; the
  one that the tests run with is the safe claim.
- A library: the first example is code that uses it, with the import line and the result. An app for the desktop or the
  phone: where to get it, then one picture. A folder inside a repository: what belongs in it, what does not, and who
  calls it, in ten lines. It gets no installation of its own unless it has one.
- No table of contents for a page of two screens.
- No licence in the project: do not choose one. That is the owner's decision; name it in your report.

## How-to

The title is the goal in the reader's words: "Move a shop to another account", not "Account migration service". Then:
what is needed, the steps in order, how to see that it worked, how to go back. One action per step, its result below it.
Reasons and rare cases go behind the steps or on another page. For emergencies see `operations`.

## Reference

For looking up, so the same order and the same columns for each entry, sorted as the reader searches. For a setting:
name, type, default, limits, what it changes, when it takes effect (at once, after a restart). Say what happens with a
wrong value; try it. No stories and no advice between the entries.

## Decision record

One decision per file, one or two pages. Take the next free number, and look again before you hand in: others may have
taken it meanwhile.

```markdown
# 12. Keep jobs in the main database

Status: accepted, 2026-12-20. Replaces [4](0004-redis-queue.md).

## Situation
What forced a decision, with the numbers that were known on that day and where they come from.

## Decision
"We keep jobs in …": what is done, in one or two sentences, and where it applies.

## Not chosen
Each other way with the one reason that decided against it.

## What follows
The good and the bad, what becomes harder, and the sign that would make us decide again.
```

- Write "proposed" until the person who decides has decided. You do not accept your own proposal.
- An accepted record is not rewritten when the decision changes. Write a new one, set the old one to "superseded by 12"
  with a link, and correct all other pages that still teach the old way. Spelling and dead links may be repaired.
- "Accepted" does not mean built. Say what exists today, or the next reader looks for code that is not there.
- An alternative you did not try is described with its source, not with a guess about its speed.

## Changelog

For people who use the product: what is different for them and what they have to do. Not a list of commits. Breaks come
first. An entry that needs the source code to be understood is not finished.

- Look first how entries come about. A folder `.changeset` or `newsfragments`: add a file there. Entries made from commit
  messages: write the message well and leave the file alone.
- By hand: one line under `Unreleased`, below `Added`, `Changed`, `Deprecated`, `Removed`, `Fixed` or `Security`. Create
  the heading if it is missing. Do not invent a version number or a date.
- A break comes with the old form, the new form and what to do: "`--out` is now `--output`. Change your scripts."
- Changes nobody outside notices (tests, moves inside the code) get no entry, unless the project does it otherwise.
- Lines of released versions stay as they are, even with old names.

## Measurement or check that was done

```markdown
Measured 2026-12-20 at commit 4f2c1aa, on 4 cores and 8 GB, Debian 13, PostgreSQL 18.1, 200,000 orders.
Command: `python bench/list.py --rounds 50` (raw output: `bench/2026-12-20.txt`)
| Query | median | slowest of 50 |
```

- Put what you ran into the project or on the page. Nobody can repeat a number from a script in your `/tmp`.
- Say what was not measured, and why. "Unknown" in a table is honest; an empty cell or 0 is not.
- Separate what you saw, what a source says, and what you conclude.

Sources (read 2026): keepachangelog.com/en/1.1.0, changesets.dev/guide/getting-started, towncrier.readthedocs.io,
cognitect.com/blog/2011/11/15/documenting-architecture-decisions
