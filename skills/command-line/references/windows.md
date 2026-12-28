# When the tool also runs on Windows

What stands here without a source was tried on Windows 11 with Python 3.14, Node 24 and Rust 1.98 in December 2026.

## Text in and out

- **Characters**: Python up to 3.14 writes into a file or pipe with the old code page of the system. One arrow or tick then
  ends the program with `UnicodeEncodeError` and code 1, only in the pipe, not on the screen. At the start, for stdout and
  stderr: `sys.stdout.reconfigure(encoding="utf-8")`. Since 3.15 UTF-8 is the default. You can see it on Linux too:
  `PYTHONIOENCODING=cp1252 tool list | cat`.
- **Closed pipe**: in Python it can come as `OSError` 22 instead of `BrokenPipeError`.
- **Line ends**: Python prints `\r\n` there. Where bytes count (checksums, files for Unix) add `newline="\n"` to the call
  above. When reading, take `\r\n` and `\n`.
- **Marks at the start**: files made with Windows PowerShell 5.1 begin with a byte order mark, and then
  `JSON.parse` and `json.load` fail at the first character. Read with `utf-8-sig` in Python, cut a leading `\ufeff` in
  Node. `>` in that PowerShell writes UTF-16, whatever your tool sends. So offer `--output FILE` where people need the
  file, and answer a UTF-16 file with "is UTF-16, save it as UTF-8". PowerShell 7.4 and later passes the bytes on.
- **Colour**: the console shows colour codes only when `ENABLE_VIRTUAL_TERMINAL_PROCESSING` is on for the handle. Use a
  library that does this, or leave colour off when the call fails.

## Arguments

- `*.txt` arrives as it was typed: PowerShell and `cmd` do not replace it, nor do Go, Rust, Node and Python. If your tool
  takes several files, expand it yourself on Windows when no file has that name. On Unix the shell has done it: do not
  expand again, a file may be called `a[1].txt`.
- PowerShell 5.1 drops the double quotes inside an argument: `'{"a": 1}'` arrives as `{a: 1}`. Offer `--data-file FILE` or
  `-` beside every option that takes JSON.
- `cmd` does not know single quotes. Examples in the help use double quotes and stand on one line, without `\` at the end.
- A path contains `:` and lists of paths are joined with `;`. Never split on `:` yourself, use the path functions.

## Files

- Not allowed in names: `< > : " / \ | ? *`, a dot or space at the end, and `CON`, `PRN`, `AUX`, `NUL`, `COM1` to `COM9`,
  `LPT1` to `LPT9`. A time such as `10:00` in a name fails, or worse: `rep:b.txt` makes an empty file `rep` and hides the
  content, without an error. Use `2026-12-26T10-00-00` on all systems.
- `Readme` and `README` are the same file. Before you write many files, look for names that differ only in case.
- An open file cannot be replaced or deleted. Close it before the rename, also the handle that you read it with.
- A running program cannot be overwritten, but it can be renamed. For an update: rename `tool.exe` to `tool.old.exe`, put
  the new one in place, delete the old one at the next start.
- Paths over 260 characters fail unless both the program and the system allow them. Keep folders that you make short.

## Places

| | Linux | macOS | Windows |
|---|---|---|---|
| settings | `$XDG_CONFIG_HOME`, else `~/.config` | `~/Library/Application Support` | `%APPDATA%` |
| cache | `$XDG_CACHE_HOME`, else `~/.cache` | `~/Library/Caches` | `%LOCALAPPDATA%` |

- These are the places of `os.UserConfigDir` and `os.UserCacheDir` in Go. On Linux history and logs go to
  `$XDG_STATE_HOME`, else `~/.local/state`. Many tools use `~/.config` on macOS too. Follow
  what the tool did before: when the place changes, still read the old one. A relative path in an `XDG_` variable is
  ignored.
- `HOME` is often not set. Use the function of the language for the home folder. `/tmp` does not exist either.

## Other programs and signals

- `npm`, `npx` and many others are `.cmd` files. In Node `spawn('npm')` gives `ENOENT` and `spawn('npm.cmd')` gives
  `EINVAL`. Use `exec` with a fixed text and never put values from outside into it. In Python start the path that
  `shutil.which("npm")` returns.
- `python3`, `sh`, `grep` and `sed` may be missing. Do the work in the language of the tool.
- There is no SIGTERM. Ending a process from outside stops it at once, `finally` does not run. Ctrl-C works. So cleaning up
  what an earlier run left behind is the only cleaning you can count on.
- The code is in `$LASTEXITCODE` (PowerShell) and `%ERRORLEVEL%` (`cmd`, where `if errorlevel 1` means 1 or more). All 32
  bits arrive there, on Unix only 8: stay below 126.
- `&&` does not exist in PowerShell 5.1. Do not use it in an install guide for Windows.

## Without a Windows machine

Do these, and write "not run on Windows" into the report:

```sh
GOOS=windows go vet ./... && GOOS=windows go build -o /tmp/tool.exe ./cmd/tool    # Go
PYTHONIOENCODING=cp1252 tool list | cat                                          # Python
grep -rnE "'/tmp|\"/tmp|split\(.:.\)|SIGTERM|SIGHUP|os\.(fork|getuid)|%H:%M" src/  # look at each hit
```

Sources: learn.microsoft.com (Naming files; Maximum path length; about_Character_Encoding; about_Redirection; if; Console
virtual terminal sequences), docs.python.org/3/library/sys.html and /os.html, nodejs.org/api/child_process.html,
pkg.go.dev/os, specifications.freedesktop.org/basedir/latest
