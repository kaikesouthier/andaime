# Skills

How good work of one kind is done, in any project. Each folder holds a `SKILL.md` with a name, a line on when it
applies, and the text. Agents of other tools read the same format.

```markdown
---
name: backend
description: Services, APIs, jobs, databases. For any change to what a program does.
metadata:
  for: programs
---

# Backend
…
```

`for` says which tasks come with it: `pages`, `programs`, `research`, or file patterns. Put patterns in quotes, as in
`for: "*.sql db/**"`: other tools read this as YAML, where a bare `*` means something else. A task comes with two
skills at most, the second for another kind of files where there is one: a page that also changes a program gets
`frontend` and `backend`, a page alone `frontend` and `visual-design`. The others an agent opens itself, by their name
and description; one with patterns is offered only where the task or the project has such files. Without `for` nobody
gets it unasked, and everybody is offered it.

What only some of its tasks need goes into a part, `references/<part>.md`, and `SKILL.md` says under `## More` what each
part is for:

```markdown
## More

- `references/locks.md`: which change locks what. Read it before you touch a table that is in use.
```

An agent opens a part by its name. A new folder here is all it takes: the build finds it, and a test refuses one that
cannot be read or is too long.

`results` is no advice on good work but a form: that of the files with which a project shows its owner what it counted
and found. It comes with the tasks that change them.

A project can bring its own in `.agents/skills/<name>/SKILL.md`. One with the name of a skill here stands in for it.

## Writing one

- Write down what was sent back, not what is well known. Read the reasons of the last hundred reviews first: what
  comes back again and again belongs in it, and what never does can go.
- Say what to do and how to see that it is done. One line for each point, the most frequent ones first.
- Nothing about one project: that belongs into the project's standards, which come before any skill.
- Short. `SKILL.md` holds at most 5,500 bytes and a part 8,000, and a skill has four parts at most: each line costs
  every task that comes with it, and long instructions are followed worse.
- A skill is advice. It gives no rights and switches no check off.
- The page "Skills" shows for each version how many tasks had it and how many of them were sent back. A changed part
  is a new version too.
