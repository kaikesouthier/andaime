# Measuring: numbers that others can check

For "is it fast enough" and load on a finished program open `performance`. This page is about measuring to answer a question or to choose.

## Before the first run

1. Write the table with its headings: the cases down, the measures across, with units. Each noun of the question is in it. "Three image libraries, on photos, drawings and scans, time and memory" is nine rows and two columns.
2. Say for each measure how you get it. A measure without a way is the first problem to solve, not the last line of the note.
3. Choose the check that tells you that the measurement itself works: one case whose answer you know. A search that finds nothing means nothing until the same command has found something that is certainly there.
4. Do one small case from start to end, including the line in the table. Only then the large ones.

## Keep the proof

```sh
set -o pipefail                       # bash; without it "| tee" hides a failure
{ date -u +%FT%TZ; uname -srm; nproc; cat /sys/fs/cgroup/cpu.max 2>/dev/null
  df -T . | tail -1; git rev-parse HEAD; sometool --version; } > run.log 2>&1
./measure.sh 2>&1 | tee -a run.log; echo "exit $?" >> run.log
```

- Put `measure.sh` and `run.log` beside the note. Paths in the script start at its own folder: `cd "$(dirname "$0")"`. Programs and test files it needs are fetched by the script or named with version and address at its top.
- Never edit the log. A new run writes a new one, and the numbers in the note move with it.
- No keys, no names of customers and no private addresses in the log. Raw output of many megabytes stays out of the repository: keep the summary, the command and the checksum of the input.
- Let the script print the finished table rows. Numbers copied by hand are where the note and the log part ways.
- In the note each row says where it comes from: `| library A | photos | 8.1 s (7.9 to 8.6, 5 runs) | run.log:14 |`.

## What the sandbox changes

- `df -T .` says `tmpfs`: the files lie in memory. Times for reading and writing say nothing about a disk.
- `nproc` before coreutils 9.8 (September 2025) does not see the limit of a container. `cpu.max` with `200000 100000` means two processors, `max` means no limit.
- Others may work on the same machine. Run the options in turns (A, B, A, B), not all of A and then all of B, and give middle, lowest and highest.
- The second run may find the files in memory. Either warm up every option in the same way, or say that the first run is meant.
- So compare options with each other here, and be careful with "it takes 8 s on a server".

## Cost for others while a job runs

The time of the job does not answer how much its neighbours feel. Ask the neighbour all the time, once in quiet and once during the job:

```sh
URL=http://127.0.0.1:8080/
probe() { while :; do curl -s -o /dev/null -m 10 -w '%{http_code} %{time_total}\n' "$URL"; sleep 0.1; done; }
probe > quiet.txt & p=$!; sleep 60; kill $p
probe > during.txt & p=$!; ./job.sh > job.log 2>&1; echo "job exit $?"; kill $p
for f in quiet during; do
  LC_ALL=C sort -n -k2 $f.txt | awk -v f=$f '{t[NR]=$2; if ($1 != 200) bad++}
    END {printf "%s: %d requests, %d not 200, median %.3f s, p95 %.3f s, longest %.3f s\n",
         f, NR, bad, t[int((NR+1)/2)], t[int(NR*.95+.5)], t[NR]}'
done
```

Under 100 requests the p95 says little: take a longer job. The page you ask must touch what the job uses (the same disk, the same database), or you measure that a file from memory stays fast. Ask a copy of your own, never a site that is in use. Do it for each kind of data the question names.

## Counting in many files

- Print how many files were found, read, and failed to parse: found = read + failed. The groups must add up to the number read.
- Look at three raw files before you write the counting. A field may hold JSON as a string inside JSON, and then a count of its keys gives 0 without an error.
- Take one file, count by hand, and compare it with what the script says for that file.
- "All files have the field" needs a run over all of them that prints the exceptions, not a look at five.

## How often a tool is wrong

- Wrong hits: take 30 or more at random with a fixed seed (`random.Random(1).sample(hits, 30)`; fewer hits: take all), decide each by hand at the source, and keep the list with your verdict and the reason. Report "7 of 30 wrong", not only "23%".
- None wrong among n (n above 30) means, with 95% certainty, at most about 3/n wrong: 0 of 100 leaves room for 3%.
- Missed ones: put a few known cases in, or compare with a list that somebody else made, and count how many the tool finds.
- Same input for every tool. If one needs an unpacked file and another does not, unpack once and give all the same folder.

## The tool does not install or run

Read the first error, then in this order:

1. What the project or the machine has already, then the maker's own release file with its checksum.
2. Without adding it to the project: `uvx <tool>`, `npx --yes <package>@<version>`, or a virtual environment outside the repository. A Debian package without root: `apt-get download <package> && dpkg -x <package>_*.deb ./unpacked`, then start it from there.
3. "No space left on device" while the disk has room: `/tmp` is often small. See `df -h /tmp "$HOME"`, then `mkdir -p "$HOME/tmp" && export TMPDIR="$HOME/tmp"`.
4. It wants a container and there is none: look into its Dockerfile. The steps in it often run in the shell too.
5. It fails to load its own data (rules, a database): the run does not count, also if it ends with 0. Fetch the data by its documented offline way, or leave the tool out of the ranking.
6. Another tool that gives the same number, or a smaller case of the same kind, named as such.

A firewall, a login or a limit of the sandbox is a finding for the note, not something to get around.

When it stays impossible, the cell says "not measured: <reason>", numbers of the maker stand in a column of their own with their source, and the choice does not rest on that cell. If it has to, the first lines of the note say so, with the exact run that would settle it.
