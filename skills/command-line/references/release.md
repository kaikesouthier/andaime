# Releases, completion, and changing what users rely on

## One file to download

It is one file when it runs alone, in an empty folder, without your settings:

```sh
d=$(mktemp -d); cp dist/tool "$d"; cd "$d"
env -i HOME="$d" PATH=/usr/bin:/bin ./tool init; echo $?    # instead of init: a command that needs its data files
```

What is missing there is mostly templates, schemas or default settings that were read from the source folder. Put them
into the program (`//go:embed`, `include_str!`, package data).

| Built with | How | What to know |
|---|---|---|
| Go | `CGO_ENABLED=0 go build -trimpath ./cmd/tool` | Without the variable, a build for your own system may link the C library of the build machine. |
| Rust | `cargo build --release --target x86_64-unknown-linux-musl` | The `-gnu` target may need a C library as new as that of the build machine. |
| Python | PyInstaller `--onefile` | Unpacks itself at each start, so it starts slowly and fails where the temporary folder forbids programs. Builds only for the system it runs on: build on the oldest Linux you support. |
| Node | `node --build-sea sea-config.json` | From Node 25.5, still in development (2026). Bundle to one script first; on macOS sign afterwards. |

- On Linux see what the file asks for: `ldd tool`. The oldest C library it runs with is the highest number of
  `objdump -T tool | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1`.
- Apple silicon does not start unsigned programs. The linker signs by itself; a step that changes the file afterwards needs
  `codesign --force --sign - tool`. When replacing an installed one, delete it first, do not write over it.

## Version and names

- `tool --version` prints one line on stdout, `tool 1.4.0`, taken from the tag at build time, not typed into a second
  place. See it: the built file and the tag say the same. Go 1.24 and later puts the tag into
  `debug.ReadBuildInfo().Main.Version`. A build from a copy without tags cannot know it, `+dirty` means changes that were
  not committed.
- File names carry system and processor, `tool_linux_amd64`, and stay the same from release to release: install scripts of
  users hold them. The GitHub address `/releases/latest/download/<file>` works only when the version is not in the name.

## Checksums and install script

- Make the list inside the folder, so that it holds no paths: `cd dist && sha256sum tool_* > SHA256SUMS`. Check one file with
  `grep '[ *]tool_linux_amd64$' SHA256SUMS | sha256sum -c -`, on macOS `| shasum -a 256 -c -`. Both also fail when the name
  is not in the list.
- A list from the same server finds a broken download, not a swapped one. Do not claim more in the text.
- The script: `set -eu`; all of it in a function that the last line calls, so that half a script does nothing;
  `curl -fsSL` (without `-f` the error page is saved as the program and the code is 0); download to a temporary folder,
  compare, then move. It never calls `sudo` by itself, and says where the file is and whether that folder is in `PATH`.
- See it, three runs: a good file; one changed byte (non-zero, no program at the target, the old one still works); an
  unknown processor (the message names those that exist).

## Completion

- The tool prints the script itself: `tool completion bash|zsh|fish|powershell`. Go cobra has this command already. Python
  click: `_TOOL_COMPLETE=bash_source tool` (only when installed as a command). Rust: the crate `clap_complete`.
- All that goes to stdout becomes a suggestion. If names cannot be fetched, suggest nothing and stay silent. Give a network
  call half a second at most, and never do the action of the command.
- See it without a shell: cobra `tool __complete show ""`; click
  `_TOOL_COMPLETE=bash_complete COMP_WORDS="tool show " COMP_CWORD=2 tool`.
- Packages put the bash file as `tool.bash` where `pkg-config --variable=completionsdir bash-completion` points; users have
  `~/.local/share/bash-completion/completions/`, and fish users `~/.config/fish/completions/tool.fish`.

## Renaming or retiring something

1. Add the new form. The old one runs the same code and gives the same result and exit code.
2. Hide the old one from the help, and print one line on stderr when it is used: what replaces it and when it goes. In
   cobra `MarkDeprecated` does both, but the line lands on stdout if `SetOut(os.Stdout)` was called.
3. Both forms given with different values: end with 2.
4. A test calls the old form. The change log names it.
5. After it is gone, the old name ends with 2 and names the new one.

- A changed default is a break too. So is a changed order, another date format, or a column in the middle.
- In JSON adding a field is allowed. Renaming, removing, another type, or `null` where there was a value is a break:
  offer the new form behind an option or a version number.
- See it: run the same list of commands with the last release and with your build, and compare all three. Two folders, one
  name, because messages often begin with the name. Commands that write start from the same state each time:

```sh
while read -r args; do for d in old new; do
  $d/tool $args </dev/null >$d/out 2>$d/err; echo $? >$d/code; done
  for x in code out err; do cmp -s old/$x new/$x || echo "$x differs: $args"; done
done < cases.txt
```

Sources: pkg.go.dev/cmd/cgo, go.dev/doc/go1.24, doc.rust-lang.org/rustc/platform-support.html, pyinstaller.org (operating
mode, usage), nodejs.org/api/single-executable-applications.html, developer.apple.com/forums/thread/732767,
docs.github.com (linking to releases), github.com/spf13/cobra, click.palletsprojects.com, github.com/scop/bash-completion
