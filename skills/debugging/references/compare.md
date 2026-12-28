# It worked before, or it works elsewhere

You have a good case and a bad case. Make them more alike, one difference at a time, until the fault moves.

## It worked before

First run the old good version here and now. If it fails today as well, the history of the code will not tell you: a
dependency, the data, a certificate, the date or the machine has changed. Go to "It works there and not here".

On a running service look first for the time of the first failure in the log, and lay it beside the releases, changed
settings, jobs and certificates of that hour.

If the old version is good, let git find the commit:

```sh
git rev-parse --is-shallow-repository    # "true": the history is cut off and may not reach the good commit
git worktree add --detach /tmp/bisect HEAD && cd /tmp/bisect    # your own files stay as they are
git bisect start <bad commit> <good commit>    # add `-- <folder>`: only commits that touch it, in a long history
git bisect run sh /tmp/check.sh
git bisect log
git bisect reset
```

Afterwards leave the folder and run `git worktree remove --force /tmp/bisect`.

`/tmp/check.sh` lies outside the repository, because the files inside change at each step. Here for npm; `repro.sh` is
your command that shows the fault:

```sh
npm ci >/dev/null 2>&1 && npm run build >/dev/null 2>&1 || exit 125   # does not build: skip this commit
timeout 60 sh /tmp/repro.sh >/tmp/out.txt 2>&1 && exit 0              # works: good
grep -q 'exact text of this fault' /tmp/out.txt && exit 1             # this fault: bad
exit 125                                                              # fails in another way: skip
```

- Run the script by hand on the good and on the bad commit first. It must give 0 and 1. Codes 126 and 127 (not
  executable, not found) count as bad. Codes of 128 and more stop the search.
- Give each run a fresh database. One that a newer commit has migrated does not fit the older ones.
- If the fault comes only sometimes, the script must repeat the step often enough (`races.md`), or it calls bad commits
  good.
- `git bisect start --first-parent …` stays on the main line when merged branches hold commits that do not build.
- The commit found is a place to look, not the cause. Read its diff, name the line and write the sentence. If it only
  changed the lock file, compare the versions in it and try the packages one by one.

Halving works on other things too: half of the input file, half of the settings, half of the tests that ran before.

## It works there and not here

Compare in this order, from quick to slow:

1. The code: the commit and the time of the build of what is really running. `ls -l /proc/<pid>/exe /proc/<pid>/cwd`
   shows program and folder. `(deleted)` behind the program means that the file was replaced and the old one still runs.
2. The versions of the language, the system packages and the locked dependencies.
3. The settings. Compare the names first, so that no secret lands in a log:
   `tr '\0' '\n' < /proc/<pid>/environ | cut -d= -f1 | sort`. This shows what the process got when it started, not what
   the settings file says now.
4. The data: an empty database here, old rows with empty fields there.
5. The user and the rights, the working folder, the time zone and the language of the system.
6. The file system: `Button.tsx` and `button.tsx` are one file on most Macs and Windows machines and two on Linux.
7. Limits: memory, processor, open files, network access.

Change one difference on the bad side until it works. Then set only that one back: the fault must return.

## Signs that the setup is at fault

| Sign | Check |
|---|---|
| Exit 127, `not found`, `Cannot find module` | Were the dependencies installed in this checkout? `ls node_modules/.bin`, `python -m pip list` |
| `No such file or directory` for a program that is there | Its interpreter is missing: a first line that ends in `\r`, or a program built for another C library. `file <program>` names both: `CRLF line terminators`, or the interpreter it wants |
| `Address already in use` | An old process has the port: `ss -ltnp`. Stop it only if you started it |
| `No space left` although `df -h` shows room | `df -i` (no inodes left). From a file watcher: the limit in `/proc/sys/fs/inotify/max_user_watches` |
| Refused at `localhost`, works at `127.0.0.1` | `localhost` became `::1` and the server listens on IPv4 only. Some clients try just the first address, such as Node.js 17, 18 before 18.18, and 19 |
| Refused inside a container, works outside | There `localhost` is the container itself. A name of another container works on a network you created, not on the default bridge. A server that listens only on `127.0.0.1` answers only inside its own container |
| A new value of a setting changes nothing | The process was not restarted, or the value was built in: `NEXT_PUBLIC_…` and `VITE_…` are fixed when the project is built |
| The browser crashes in a container | `/dev/shm` has 64 MB unless set. Give more with `--shm-size`, or start with `--ipc=host` |
| A file watcher misses changes | Changes made by another machine on a network drive send no events. The watcher has to poll |
| Every outside address fails | The sandbox has no way out. Try one address that surely works before you blame the service |

A fault of the setup is mended in the setup. If you may not change it, report the sign, the check and its output, and
leave the product as it is. It becomes a fault of the product when real users will meet the same surroundings: then the
product should say clearly what is missing, or cope with it.

## Sources (read in December 2026)

- https://git-scm.com/docs/git-bisect and https://git-scm.com/docs/git-worktree
- https://nodejs.org/api/dns.html and https://nodejs.org/api/net.html (which address is tried)
- https://docs.docker.com/engine/containers/run/ and https://docs.docker.com/engine/network/
- https://man7.org/linux/man-pages/man7/inotify.7.html, `proc_pid_environ(5)`, `proc_pid_exe(5)`, `execve(2)`
- https://nextjs.org/docs/app/guides/environment-variables and https://vite.dev/guide/env-and-mode
