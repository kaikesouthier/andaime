# Checking a document against the project

If the project has its own check of documents (a link checker, a strict build), run that first and add only what it does
not see. Keep the files below outside the repository, for example in `/tmp`. They are tools, not part of your change.

## Dead links, headings and paths

Run from the root of the repository: `python3 /tmp/links.py`, or with the names of the files you changed. It knows only
files that git would take, so it also finds wrong upper case and files that git ignores.

```python
import os, re, subprocess, sys
from posixpath import dirname, join, normpath
from urllib.parse import unquote
out = subprocess.run(["git", "ls-files", "-co", "--exclude-standard", "-z"], capture_output=True, check=True).stdout
files = {f for f in out.decode().split("\0") if f and os.path.exists(f)}
known = files | {"."}
for f in files:
    while f := dirname(f):
        known.add(f)

def read(f):  # without code blocks
    return re.sub(r"^ *(```+|~~~+).*?^ *\1 *$", "", open(f, encoding="utf-8").read(), flags=re.S | re.M)

def anchors(f):  # as GitHub makes them
    seen, text = {}, read(f)
    found = set(re.findall(r'(?:id|name)="([^"]+)"', text))
    for h in re.findall(r"^ {0,3}#{1,6} +(.+?)[ #]*$", text, re.M):
        h = re.sub(r"\[([^]]*)\]\([^)]*\)", r"\1", h).lower()
        slug = re.sub(r"[^\w\- ]|(?<!\w)_(?!_)|(?<!_)_(?!\w)", "", h).replace(" ", "-")
        n = seen[slug] = seen.get(slug, -1) + 1
        found.add(f"{slug}-{n}" if n else slug)
    return found

for f in sys.argv[1:] or sorted(x for x in files if x.endswith(".md")):
    text = read(f)
    plain = re.sub(r"`[^`\n]*`", "", text)
    for link in re.findall(r"\]\((?:<([^>\n]+)>|([^)\s]+))|^ {0,3}\[[^]]+\]: *(\S+)|(?:src|href)=\"([^\"]+)", plain, re.M):
        path, _, part = unquote("".join(link)).partition("#")
        if re.match(r"[a-z]+:|//", path):
            continue
        goal = normpath(path[1:] if path[:1] == "/" else join(dirname(f), path)) if path else f
        if goal not in known:
            print(f"{f}: no file {path}")
        elif part and goal.endswith(".md") and part not in anchors(goal):
            print(f"{f}: no heading #{part} in {goal}")
    for name in sorted(set(re.findall(r"`([\w.@-]+/[\w./@-]*)`", text))):
        goal = normpath(join(dirname(f), name))
        if goal not in known and not any(("/" + k).endswith("/" + normpath(name)) for k in known):
            print(f"{f}: is `{name}` a path? It is not there")
```

- The last kind of line is a question: `application/json` is no path, `src/old.py` is one.
- It reads headings with `#`, not underlined ones. Site generators make some anchors differently: use their build.
- Web links: open each one you added and see that the page says what you cite it for. A 200 alone proves little.

## The commands, in a fresh copy

This takes what git would take, with your new files, and leaves out ignored ones such as `.env` and installed packages.

```sh
rm -rf /tmp/fresh; mkdir /tmp/fresh
git ls-files -co --exclude-standard -z | tar --null --ignore-failed-read -T - -cf - | tar -xf - -C /tmp/fresh
cd /tmp/fresh
awk '/^ *```(sh|bash|shell)/{f=1;next} /^ *```/{f=0} f' README.md > /tmp/steps.sh
```

Read `/tmp/steps.sh` and take out what makes no sense here: the clone, anything that publishes, deletes elsewhere or
costs money. Then run it with an empty home folder and none of your variables.

```sh
env -i PATH="$PATH" HOME="$(mktemp -d)" bash -ex /tmp/steps.sh
```

- Behind a proxy hand on `https_proxy`, `http_proxy` and `no_proxy` as well.
- A tool that keeps its own data in the home folder fails here, such as `cargo` from rustup ("no default is configured").
  That is no fault of the page: run again with `HOME="$HOME"`.
- A step that starts a server does not come back. Run it in the background, wait for its port, do the next steps, stop it.
- A step that works only because of something on your machine (a global program, a running database, a login) is missing
  a line under "You need".

## Lists against the code

Settings, both directions. Left column: read by the code, not in the page. Right column: only in the page.

```sh
grep -rhoE "([Ee]nv|ENV)[A-Za-z_:.]*[\[(.]+[\"']?[A-Z][A-Z0-9_]+" src | grep -oE '[A-Z][A-Z0-9_]+$' | sort -u > /tmp/in-code
grep -ohE '`[A-Z][A-Z0-9_]+`' docs/settings.md | tr -d '`' | sort -u > /tmp/in-page
comm -3 /tmp/in-code /tmp/in-page
```

- It misses settings that a class or a schema reads, and `const { PORT } = process.env`. Is there one file that loads all
  settings? Then read that file instead.
- Defaults: take them from the line that sets them. Look for a second default in the start script or container file.
- Options: run the program with `--help` and compare. Routes: list them from the router or the folder of handlers.
- After a rename: `git grep --untracked -n -i -F 'old-name'` over everything, not only over `docs/`.

## Examples that test themselves

Worth it when the project already tests this way or the task asks for it.

- Python: `python3 -m doctest README.md` runs the `>>>` lines of any text file. The expected output ends at an empty
  line, so leave one before the closing fence. Without it the fence counts as output and the example fails.
- Rust: this runs the Rust blocks of the README with `cargo test`. Mark other blocks (`text`, `sh`), because a block
  without a word counts as Rust.

  ```rust
  #[doc = include_str!("../README.md")]
  #[cfg(doctest)]
  pub struct ReadmeDoctests;
  ```

- Go: an `Example…` function is only compiled, not run, unless it ends with an `// Output:` comment.

Sources (read 2026): docs.python.org/3/library/doctest.html, pkg.go.dev/testing,
doc.rust-lang.org/rustdoc/write-documentation/documentation-tests.html
