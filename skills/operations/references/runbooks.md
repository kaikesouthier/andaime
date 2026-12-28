# Runbooks, incidents, status messages

## Before you write

If the project has a template, take its sections by name and in its order, and put the new page into the index the others
are in. Search the project for a check of runbooks and run it. The form below is for projects without one.

The reader is tired, has never seen this system, and copies commands. So:

- Begin with what the alert or the user says, in the same words, so that a search finds the page.
- One action per step: the command, what a good answer looks like, and what to do with the other answer.
- Look first, change afterwards. Mark each step that changes or deletes something, and say how to undo it, or that it
  cannot be undone.
- Commands work from the place you name (which machine, which user, which folder). Placeholders look like
  `<server-name>`, and the page says where the value comes from.
- No passwords and no real customer data. Say where the secret is kept.
- Run every command against a system you broke on purpose. What could not be run gets the words "not tried" and the
  reason. A command with a wrong flag costs more than a missing one.
- Say when to stop and whom to call: after how many minutes, or at which sign.
- Links and names of files, sections, panels and alerts exist. Check: open each one, search for each name.

## Form

```markdown
# Orders are not being processed

Alert: OrdersOldestWaiting. Users see: "Payment received", but no confirmation mail.
Harm: nothing is lost, orders wait in the table `jobs`. Hurry: within an hour.
You need: shell on the worker machine as `deploy`; read access to the database.
Last tried: 2026-12-20, by stopping the worker in the test system.

## 1. Is the worker running?
    systemctl status orders-worker
Good: "active (running)" since longer than the alert. Then go to 2.
"failed": keep the reason, then start it. This changes something; undo with `systemctl stop`.
    journalctl -u orders-worker --since "-1 hour" > /tmp/orders-worker.log
    systemctl reset-failed orders-worker && systemctl start orders-worker
Fails again within a minute: go to 3.

## 2. Is it stuck on one order?
…

## Is it over?
    psql -c "select count(*), min(created_at) from jobs where state = 'waiting'"
The number falls within five minutes, and the alert ends by itself.

## Not over after 30 minutes
Call <on-call for payments>. Tell them the outputs of 1 and 2.
```

`systemctl reset-failed` is in there because systemd gives up after 5 starts within 10 seconds (default) and may then
refuse a start by hand too. A page for a restart loop has to say so.

## During an incident

1. Write down the time in UTC and what users see. Go on writing: one line for each finding and each change.
2. Stop the harm before you look for the cause: go back to the last version, switch the feature off, take the bad machine
   out. Going back is right when it began with a release, and wrong when that release changed the database so that the
   old version cannot work with it.
3. Keep the evidence before a restart: the log of the last hour, open connections (`ss -tanp`), memory, a stack dump if
   the program can give one. After the restart it is gone.
4. One change at a time, and look at the same number before and after it. Two at once teach nothing.
5. It is over when what users do works again, not when the process runs. Then see what waits: queues, missed jobs,
   messages sent twice.

## Report afterwards

Short, with facts from logs, not from memory:

- What users could not do, how many, from when to when.
- Times: began, noticed, harm stopped, over. The gap between began and noticed is often the best thing to improve.
- Cause, with the log line or the change that proves it. Not proven: write "probably" and what would prove it.
- Why no check, test or alert stopped it before.
- What will be done: each item with an owner and a way to see it done. "Be more careful" is not an item.
- Decisions as they looked with what was known then. No blame for a person.

Use the severity levels the project has. If it has none, do not refer to any: describe the harm.

## Status message to users

Say what does not work and what still does, since when with the time zone, what they can do meanwhile, and when the next
message comes. No guess about the cause, no internal names, no promise of an end. Keep the time you named, also when there
is nothing new.

A status page shows only states that something measures. A list of services with a green mark that no check stands behind
is a false statement. When the measurements are old, it says so.

## Sources (read in December 2026)

- https://www.freedesktop.org/software/systemd/man/latest/systemd-system.conf.html (start limits)
- https://www.freedesktop.org/software/systemd/man/latest/systemd.unit.html (`reset-failed`)
