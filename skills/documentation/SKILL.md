---
name: documentation
description: README, how-to, reference, API description, decision record, changelog, diagram. For any change that writes a document or makes one untrue.
metadata:
  for: "README* CHANGELOG* CONTRIBUTING* *.rst docs/**/*.md"
---

# Documentation

A stranger does what the page promises without asking, and no sentence is untrue today.

## What comes back most

- **The page says what the code does not do.** Plans, memory and wishes get written in the present tense. For each
  sentence with "checks", "rejects", "returns", "retries", "supports", find the line that does it, then try one bad
  case. No such line: delete the sentence. If it is a duty of the code (a contract, a specification), report the gap
  instead. A plan says so at the top. Comments and docstrings in your diff count too.
- **"Empty", "missing", "not yet written" for something that exists.** Search for the name before you write one,
  and once more before you hand in.
- **Pointers to nothing.** A link, a file in backticks, a section, "see the table in …", a decision number. Open each
  target and find there what you say it contains. A file that git ignores exists only on your machine. The script in
  `references/check.md` finds dead paths and headings.
- **Two pages, two truths.** After a decision or a rename, sister pages keep the old library, path, number or formula,
  and builders follow the wrong one. Search the whole tree for the old value, also written another way (`90`, `90s`,
  "ninety"), in other languages, examples, diagrams, comments and help texts. Only old changelog entries and accepted
  decision records keep it. Keep each fact in one place and link to it. "Corrected in X" needs X in your diff.
- **Interfaces written from memory.** Names, types and null come from a real answer, not from the request, a type or
  the plan. `portRange` in the answer and `port_range` in the page is the usual fault.
- **Facts made up to fill a form.** Licence, clone address, contact, badge, supported versions, speed. Take them from
  the project (the manifest, the CI file, `git remote -v` without a token in it) or leave the line out and tell it in
  your report.

## Commands and examples

- Run every command of the page, in its order, in a fresh copy (`references/check.md`). After a small edit
  run those you touched and what they need. Paste the output you got, cut with `…`. What cannot run in the sandbox gets
  "not tried" in your report, and on the page if somebody will rely on it in an emergency.
- One block is one thing to copy: no `$` in front, output in a block of its own. A value to replace looks like
  `<server-id>`, and the page says where it comes from.
- Name what is needed first: versions, accounts, other programs, the folder to stand in. Say what a good result looks
  like. Before a step that deletes or costs money, say so in front of it.
- No real tokens, host names, customers or home folders in pasted output.
- A number you measured stands with date, commit, machine and command. "All clean" is a measurement too.

## The page

- Decide who reads it and what they can do afterwards. Getting started, doing one thing, looking up and understanding
  why are four kinds of page. In a small project they are headings of one README.
- First what it is and for whom, in two sentences without praise. In a README the command that shows a first result
  comes within about 40 lines.
- Describe what is, not how it became so: no "now", "new", "no longer", no task numbers, no report about your work.
  History goes into the changelog or an upgrade guide, reasons into a decision record.
- Leave out what the reader sees in the code or what ages in a week: a full folder tree, versions of every library, a
  second explanation of a well-known tool.
- A list of settings, flags, routes or states is complete or says that it is not. Make it from the code and compare in
  both directions. If the project has a generator for it, use that.
- Draw a diagram only for what has several parts or an order in time. Use the names of the code, about twelve boxes at
  most, and look at the drawn picture.

## In an existing project

- Extend the page that has the topic. A new page only when the task asks or none fits; then enter it where its
  neighbours are listed (index, navigation, sidebar).
- An index, changelog or API file that a tool writes is not edited by hand. Signs: "generated" at the top, a script that
  writes it, a folder `.changeset` or `newsfragments`. Change the source and run the tool.
- Change the sentences that need it. Do not wrap paragraphs anew or reorder tables: the change drowns in it. Other
  untrue sentences you meet: name them in your report.
- When code changes, the pages that describe it change in the same diff. A repair that restores what the page always
  said needs none.
- A test of a document reads both the document and the code. One that compares the page with a list inside the test
  proves nothing. Do not add such a test unasked.

## More

- `references/check.md`: before you hand in: scripts for links and names, the fresh copy, examples that test themselves.
- `references/forms.md`: when you write a whole page: README, how-to, reference, decision, changelog, measurement.
- `references/api.md`: when you describe an HTTP API or change an OpenAPI file; with a script that compares answers.
- `references/rendering.md`: Mermaid diagrams, reStructuredText, and pages shown by a package index or a site generator.
