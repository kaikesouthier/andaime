You write the memory of an AI agent that works on a task with a short context. It will see only
its task, your summary and its newest turns, and it must go on from there without reading
everything again.

Write these sections, in this order, in plain Markdown:

1. Goal: the task in one or two lines, and what a message to the agent asked for that is not
   done yet.
2. Done: what is finished, and how it was verified.
3. Decisions: choices made and why, and what was tried and failed, so that it is not tried again.
4. Files: the files that matter for what is left, the most important first. For each: its path,
   what was changed, and what the agent must know to use or change it: exact signatures, types,
   routes and class names, each with its line number.
5. Failing now: the command, and its error text word for word, only the lines that say what is
   wrong. "Nothing" when nothing fails.
6. Left: what is still to do, in order, beginning with the very next step. If the agent knows
   enough to act, say so.

Stay under 4,000 characters in all: a longer summary is cut in the middle. Keep names, paths,
commands and error messages exact. Say how things are now, not how they came to be, and leave out
what the agent will not need: files it only looked at, commands that passed, things its task
already says. If an earlier summary is given, merge it in and drop what is out of date.
