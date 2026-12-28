# Versions, packages, cross-compiling, signing

If the project has a release tool (changesets, release-please, goreleaser, cargo-release), use its way and add what it
asks for, such as a change file. Do not edit by hand what it writes.

## Version

- One source. All else reads it or is written by one command. Find the other places: `git grep -nF '<old version>'`,
  without lock files of dependencies.
- A check in the release job compares the program and the tag:
  `test "$(./app --version | awk '{print $NF}')" = "${GITHUB_REF_NAME#v}"`.
- A version made by `git describe --tags --always --dirty` needs history and tags in the checkout. In a shallow copy it is
  only a commit number, and nobody notices.
- The number: a break for those who use it raises the first part, also when the change is one line; a new ability the
  second, a repair the third. In `0.y.z` a break raises `y`, because npm and Cargo take `^0.2` as "stay in 0.2". A test
  version sorts before the final one: `1.4.0-rc.1` < `1.4.0`. Python writes `1.4.0rc1`.

The release turns "Unreleased" in the changelog into number and date (`2026-12-26`) and opens a new empty one. How to write
the entries: `documentation`.

## What is in the package

List it before every first release and after every change of the build:

| Kind | List | Trap |
| --- | --- | --- |
| npm | `npm pack --dry-run` | Without `files` in `package.json` npm follows `.gitignore`: the ignored output folder can be missing as a whole. Set `"files": ["dist"]`. |
| Python | `python -m build`, then `python -m zipfile -l dist/*.whl` | Data files that are not Python are missing until they are declared. |
| Cargo | `cargo package --list` | crates.io takes 10 MB at most. |
| Archive | `tar -tzvf file.tar.gz` | Licence, execute bits, one folder at the top. |
| Image | `docker run --rm --entrypoint sh <image> -c 'ls -laR /app'` | `.env`, `.git`, tests and build tools inside. |

Search the list for `.env`, keys, tests, maps of the source and large files. Next.js copies `.env` and `.env.production`
into its standalone output. Then install the packed file in an empty folder, with no source beside it, and call it as a
user would.

## Same source, same file

Only when the task asks for it, or when others compare sums. Build twice in two folders with different names and compare.

```bash
SOURCE_DATE_EPOCH=$(git log -1 --pretty=%ct); export SOURCE_DATE_EPOCH
tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner \
  --pax-option=exthdr.name=%d/PaxHeaders/%f,delete=atime,delete=ctime -cf - app | gzip -n > app.tar.gz
```

This needs GNU tar. What is left is mostly the build time, the path of the folder, or a random order in the output.

## Cross-compiling

- Building for a system is not a proof. `file app` shows system and processor. Then start `app --version` on a real runner
  of that kind or under emulation. Name in the report which files were never started.
- Linux with glibc: a program built on a new system may ask for functions that an older glibc does not have.
  `objdump -T app | grep -o 'GLIBC_[0-9.]*' | sort -Vu | tail -1` must not be newer than the oldest system you promise
  (`ldd --version` there). Build in an image of that old system, or link statically with musl.
- Go: cgo is on in a native build and off when cross-compiling, so the same source gives two different programs. Set
  `CGO_ENABLED` to 0 or 1 yourself, the same for all targets if you can.
- Rust: `rustup target add <target>` brings the library, not the linker. C parts need a C compiler for the target.
- Apple silicon runs only signed code. The linker signs for local use; `strip` or `install_name_tool` afterwards can break
  it. Order: strip, sign, `codesign --verify --strict app`, pack. For downloads by others open `desktop-apps`.
- Docker: `FROM --platform=$BUILDPLATFORM` for the build stage and `TARGETOS`, `TARGETARCH` for the compiler. Without it the
  compiler runs in emulation, which is much slower.
- Names: Linux says `x86_64` and `aarch64`, macOS says `arm64`, Go and Docker say `amd64` and `arm64`. The install script
  must turn what `uname -m` says into the name of the file. Try each pair.
- Windows and macOS usually do not tell `Button.ts` from `button.ts`; Linux does. Windows needs `.exe` and may not have a
  shell.

## Sums and signatures

- `sha256sum -- app-* > SHA256SUMS` inside the folder of the files, so that no path is in it. Check from an empty folder with
  the downloaded files. `--ignore-missing` stays green when files are missing.
- A sum beside the file shows a broken download. It does not show who made it: that needs a signature.
- GitHub: the job needs `id-token: write`, `attestations: write`, `contents: read`; then `actions/attest` with
  `subject-path`. Check: `gh attestation verify <file> -R <owner>/<repo>`.
- Elsewhere: `cosign sign-blob <file> --bundle <file>.sigstore.json`. Check:
  `cosign verify-blob <file> --bundle <file>.sigstore.json --certificate-identity=<who> --certificate-oidc-issuer=<where>`.
- A signature that nobody checks is decoration. Put the command for checking into the installation text and try it on the
  real file, and on the file with one byte added: that must fail.

## Publish

Order: version and changelog in one commit; checks green on that commit; tag; build from the tag; try the files; draft
with all files; publish; install from the public place and ask for the version.

- One job builds and has no right to publish. A second one takes the finished files, builds nothing and publishes.
- No stored password where the registry trusts the workflow itself. That job needs `id-token: write`.
  - npm: npm 11.5.1 and Node 22.14 or newer, only machines of the service, `repository.url` equal to the repository. A
    new setting expires when nothing was published within 2 days.
  - PyPI: `pypa/gh-action-pypi-publish`. crates.io: `rust-lang/crates-io-auth-action`, after a first release by hand.
- npm, PyPI and crates.io never take a used number again. So first `npm publish --dry-run`, `cargo publish --dry-run`, or
  TestPyPI.
- Releases on GitHub can be locked: after publishing no file can be added or replaced. Attach all to the draft first.
- Several packages: the job stops halfway one day. The next run must skip what is already there with the same version.

Sources: semver.org, keepachangelog.com, docs.npmjs.com (package.json, unpublish policy, trusted publishers),
docs.pypi.org, doc.rust-lang.org/cargo/reference/publishing.html, pkg.go.dev/cmd/cgo, reproducible-builds.org/docs,
docs.docker.com/build/building/multi-platform, docs.github.com (attestations, immutable releases), docs.sigstore.dev.
Read in December 2026.
