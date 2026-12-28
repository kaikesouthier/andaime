# Joining several notes into one

The faults that come back here: two documents still say different things, the note says "corrected" about a file nobody changed, and builders find the old choice in a list further down.

## 1. Put the statements side by side

Go through every note and write one line for each matter that a builder needs: names, formats, limits, versions, exit codes, paths, order of steps, who owns what.

| Matter | Value | Where | Kind |
|---|---|---|---|
| Upload limit | 20 MB | `brief.md:31` | owner |
| Upload limit | 50 MB | `notes/uploads.md:18` | says it comes from the brief |
| Export format | CSV | `brief.md:40` | owner |
| Export format | XLSX | `notes/export.md:7` | conclusion |
| Job queue | library A | `notes/jobs.md:12` | conclusion, before the change of language |

Two values for one matter are a conflict, also when only the spelling differs. Keep this table outside the repository, or in the plan if the task asks to show how conflicts were settled.

Open the brief itself for each number that a note says comes from there. Notes quote wrongly, and the wrong number then travels from note to note.

## 2. Settle each conflict

What counts, from strong to weak:

1. What the owner decided, in the newest version of the brief or in a decision with a date.
2. What was measured in this project, with its output.
3. What a first-hand source says for the version in use.
4. What a note concluded.

- A measurement that shows that the wish of the owner cannot be met does not overrule it. Put it at the top of the plan as an open question, with the number and your proposal.
- For what exists already, the code decides, not a note about it. Look before you write "is there".
- Two conclusions without better support: choose, and give the reason in one sentence.
- Two notes that agree are one voice when one copied from the other. Follow both back to where they have it from.

## 3. One place for each definition

- A format, a formula, a list of codes or a name stands in full in one document. The others link to it and do not repeat it.
- Give one worked example with its result. "SHA-256 over `a|b|c`" and "SHA-256 over JSON with the keys sorted" both read well and give different results. Work the example out from each document that describes it: the results must be equal.
- A list has the same members in the same words everywhere. Five states here and six there is a conflict.

## 4. Correct the documents that lost

- Change the losing sentence in the same change, in its own file. If the task does not let you touch that file, write in the plan "replaces `notes/export.md:7`" and name it in the report.
- A note with measurements keeps them. Put one line at its top: what was decided instead, the day, and where it stands now. Do not rewrite its history.
- Write "corrected" only when the file is in `git diff --stat HEAD`. After a commit, put the commit you began from in place of `HEAD`.
- Then search for all that the old choice left behind, not only for its name. After a change of language, for example, the libraries, file endings, paths, commands and version numbers:

```sh
git grep --untracked -n -i -E 'library-a|old-tool |src/old/|\.oldext' -- '*.md'
```

Without `--untracked` it passes over files that are not yet added, such as your new plan. Each hit is changed, or it stands under a heading that says "not chosen" or "replaced". Do this for every conflict in your table, with the losing value as the search word, and also for numbers (`50 MB`, `50MB`, `50 megabytes`).

## 5. Write the plan

- First the decisions, each in one line with its reason and a link to the note that carries it. The long reasoning stays in the note.
- Then what a builder needs that no single note had: how the parts meet, what passes between them, which comes first.
- Then the open questions. Each question from the notes is either answered here, and closed in the note, or it stands in this list with your proposal. None is dropped without a word.
- What was in a note and is not going to be built gets one line, so that nobody takes it for forgotten.
- Do not add decisions that no note and no brief contains, unless a gap must be closed. Mark those as yours.

## 6. Check

1. Take the table from step 1. For each matter, `git grep --untracked` the losing value: no hit that still reads as valid.
2. Compare the list of files you call corrected with `git diff --stat HEAD`. Each of them is there.
3. Take three matters, for example a format, a limit and a path, and answer each from every document that mentions it. The answers are the same word for word.
4. Read each changed document once from the top. A document corrected in one paragraph often contradicts itself in the next.
