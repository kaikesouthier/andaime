# Pins, installs, downloads, caches

## Install without changing the lock file

| Tool | Command for checks and releases | To know |
| --- | --- | --- |
| npm | `npm ci` | fails when lock file and `package.json` differ; deletes `node_modules` first, so cache `~/.npm`, not `node_modules` |
| pnpm | `pnpm install --frozen-lockfile` | default on CI services when a lock file is there |
| Yarn 2 and later | `yarn install --immutable` | default on CI services |
| Cargo | `cargo build --locked` | also for `test`, `clippy`, `install` |
| uv | `uv sync --locked` | `--frozen` takes the lock file without checking that it fits |
| pip | `pip install --require-hashes -r requirements.txt` | every package, also the indirect ones, needs `==` and a hash |
| Go | `go build` refuses to change `go.mod` by itself | `go mod tidy -diff` ends with an error when something is missing (Go 1.23) |

- A lock file changes only through its tool, and only when the task adds or raises a dependency. A lock file that
  changed by itself in your diff usually means another version of the tool: put it back and use the pinned version.
- Pin the runtime in one file (`.nvmrc`, `rust-toolchain.toml`, `.python-version`, `toolchain` in `go.mod`) and let the
  service read that file, for example `node-version-file: .nvmrc`. A second number in the workflow drifts away.

## Install scripts of packages (2026)

- npm 12 (July 2026) no longer runs `preinstall`, `install` and `postinstall` of dependencies, nor builds with
  `node-gyp`. It only warns. The install is green, and later a native module or a downloaded program is missing. List
  them with `npm approve-scripts --allow-scripts-pending`, read what the script does, allow the single package with
  `npm approve-scripts <package>` (never `--all`) and commit `package.json`. The entry names the version, so an update
  asks again. `strict-allow-scripts=true` in `.npmrc` turns the warning into an error.
- npm 12 also refuses dependencies from git and from web addresses, unless `allow-git` or `allow-remote` permits them.
- pnpm 11 stops at a build script that is not allowed. Allow it in `pnpm-workspace.yaml` under `allowBuilds`
  (`esbuild: true`). It no longer reads the `pnpm` part of `package.json`, so old settings there do nothing.
- pnpm 11 prefers versions older than one day (`minimumReleaseAge: 1440`, in minutes), so an update may bring an older
  version than the newest. It takes a younger one only when nothing else fits; if the project sets the value itself, the
  install fails instead. npm has `min-release-age` in days, off by default. Such a refusal is no fault: take the older
  version, do not switch the rule off.
- Node 25 and later come without `corepack`, so `corepack enable` fails in newer images. Install the package manager in
  the version that `packageManager` in `package.json` names.

## Download a tool

```bash
version=1.2.3; base=https://example.org/tool/v$version
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64)  file=tool-linux-amd64.tar.gz;  sum=<sha256> ;;
  Linux-aarch64) file=tool-linux-arm64.tar.gz;  sum=<sha256> ;;
  Darwin-arm64)  file=tool-darwin-arm64.tar.gz; sum=<sha256> ;;
  *) echo "no pinned build for $(uname -sm)" >&2; exit 1 ;;
esac
dest=.tools/tool-$version
if [ ! -x "$dest/tool" ]; then
  mkdir -p .tools; tmp=$(mktemp -d .tools/tmp.XXXXXX); trap 'rm -rf "$tmp"' EXIT
  curl -fsSL --retry 3 --max-time 300 -o "$tmp/$file" "$base/$file"
  echo "$sum  $tmp/$file" | sha256sum -c - >&2          # macOS: shasum -a 256 -c -
  mkdir "$tmp/out"; tar -xzf "$tmp/$file" -C "$tmp/out"  # all in one folder inside? add --strip-components=1
  rm -rf "$dest"; mv "$tmp/out" "$dest"
fi
```

- Without `-f` curl saves the error page and ends with 0.
- The sum stands in the project, taken once from the maker's release. A sum fetched together with the file only shows
  that the download is complete.
- The version is in the folder name, so a raised version is not hidden by the old tool.
- Try five cases with `base` set to a local folder (`file://…`): right file; one byte added (ends with an error, nothing
  left in `.tools`); no source; second run (loads nothing); unknown system. Fill in only sums that you read or
  computed. Leave a system out rather than guess: it then stops with the message.
- Add `.tools/` to the ignore file.

## Cache keys

```yaml
- uses: actions/cache@<commit> # v6
  with:
    path: ~/.npm
    key: v1-npm-${{ runner.os }}-${{ runner.arch }}-${{ hashFiles('.nvmrc', '**/package-lock.json') }}
    restore-keys: v1-npm-${{ runner.os }}-${{ runner.arch }}-
```

- Good to keep: download folders whose content the installer checks again, and compiler caches that look files up by
  content. Bad to keep: the finished output, test results, anything a check is about.
- `restore-keys` brings in an older cache. That is right for downloads and wrong for built files.
- On GitHub a stored cache never changes under its key. A spoiled one stays until the key changes: raise `v1`.
- It is stored only when the job succeeds. A cache made in a pull request serves only that pull request, so fill it on
  the main branch. Unused for 7 days, it goes.
- Cargo decides by file times. A fresh checkout has new times, so your own crates are built again and only the
  dependencies are saved. Do not store the whole `target` folder for them.
- No keys or passwords in a cached folder: everyone who can open a pull request can read it.
- A release build uses no cache, or only downloads that the lock file checks.
- Measure: loading and unpacking a cache of a gigabyte can take longer than the work it saves.

## Docker layers

- Copy lock files and install first, then copy the sources. Otherwise each edit installs everything again.
- `RUN` is found again by its text alone. `apt-get update` in a line of its own stays old for months: write
  `apt-get update && apt-get install -y …` in one `RUN`. A `RUN curl …/latest` never becomes newer either; put the version
  into the line.
- A pipe in `RUN` hides failures. Write the steps into a script, or use
  `SHELL ["/bin/bash", "-eo", "pipefail", "-c"]` where the image has bash.
- `.dockerignore` names `.git`, `node_modules`, the output folder and `.env*`. Without it the folders of your machine
  overwrite those of the image.
- A base image pinned by digest gets no repairs by itself. Pin it only when something renews it (Dependabot, Renovate).
- See the truth with `docker build --pull --no-cache .` once before you hand in.

Sources: docs.npmjs.com/cli/v12, blog.github.com/changelog/2026-06-09-upcoming-breaking-changes-for-npm-v12,
pnpm.io/blog/releases/11.0, pnpm.io/settings/dependency-resolution, nodejs.org/api/corepack.html (version 25),
yarnpkg.com/cli/install, doc.rust-lang.org/cargo, docs.astral.sh/uv, pip.pypa.io, go.dev/ref/mod, docs.github.com
(dependency caching), docs.docker.com/build. Read in December 2026.
