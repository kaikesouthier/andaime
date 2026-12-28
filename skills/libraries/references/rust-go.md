# A Rust crate or a Go module

## Rust: the surface

- Decide at the first release, because adding it later is a break: `#[non_exhaustive]` on public enums that may grow,
  above all on the error enum, and private fields with a constructor instead of all fields public. An enum that is complete
  by nature (north, east, south, west) stays open to a full `match`.
- A trait that others only call and do not implement: seal it (a private supertrait), and you can add methods later. Say so
  in its documentation.
- Error types implement `std::error::Error`, `Send` and `Sync`, and return the inner error from `source()`. No
  `anyhow::Error` in public signatures: the caller cannot `match` on it.
- No `unwrap`, `expect` or index that input from outside can make fail. Where a panic is meant, a section `# Panics` in the
  doc comment says when, and `# Errors` says which error comes when.
- A type of another crate in your signature: that crate is public. The user needs the same major version, or the
  compiler reports two different types with the same name. Export it again (`pub use x;`) and treat its next major version
  as your own break.

## Rust: features

- All features of all users are added up in one build. A feature may only add. Not `no_std`, but `std`, which is on by default.
- Check: `cargo check --no-default-features`, `cargo check --all-features`, and each feature alone if there are few.
- Moving existing code behind a new feature that is off by default is a break.

## Rust: package

- crates.io wants `description` and `license` (or `license-file`). A `path` dependency needs a `version` beside it. The
  archive may have 10 MB (2026).
- `rust-version` is the lowest compiler you tested. Cargo can then pick an older version of your crate for an older compiler.
- `cargo package --list` shows what is shipped. `cargo package` packs it and builds it from the archive, so it finds a file
  that `include_str!` needs and `include` forgot.
- Examples: `cargo test --doc` runs the code blocks in doc comments. For the README put
  `#![doc = include_str!("../README.md")]` into `lib.rs`. A block without a language counts as Rust and fails if it is
  shell: write `sh` or `text` behind the fence. `no_run` still compiles. `ignore` checks nothing.
- Compare with the last release: `cargo semver-checks --baseline-rev <tag>`.

## Go: the surface

- What others must not use lies under `internal/`. The compiler refuses the import from outside the folder that
  contains it.
- Take interfaces, return concrete types. A concrete type can get new methods, an interface others implement cannot.
- Options in a struct whose zero value means the usual behaviour. A new field whose zero value changes the result is a break.
- `context.Context` is the first parameter of everything that waits. A goroutine you start has a way to stop, and the
  documentation names it.
- No work in `init()`, no `log.Fatal`, no `os.Exit`, no panic that leaves the package.
- Errors: exported values (`ErrNotFound`) or types, tested with `errors.Is` and `errors.As`. `%w` makes the inner error part of
  your surface: callers will test for it. Use `%v` for an error of a database or library you may replace one day.

## Go: versions

- From version 2 on the module path ends in `/v2`: in `go.mod`, in all imports inside the module and in the examples. A tag
  `v2.0.0` without it does not work as version 2 of a module.
- Tags have the form `v1.2.3`. For a module in a subfolder the folder stands before it: `sub/v1.2.3`.
- A tag never moves. The public module mirror keeps what it has seen, also when the tag or the repository is gone. A bad
  version is marked with `retract` in the `go.mod` of a newer one.
- `replace` and `exclude` count only in the main module. If your tests pass only through a `replace`, the user's build fails.
- The `go` line is a hard minimum since Go 1.21: an older toolchain refuses the module or fetches a newer one. Every
  module that uses yours must have the same line or a higher one. A tool may have raised it to your own version: set the
  lowest one you tested.

## Go: examples and trial

- `func ExampleParse()` in a `_test.go` file is shown in the documentation. Only with a last comment `// Output: ...` does
  `go test` run it. Without one it is only compiled.
- Trial from outside, without publishing. For a path that ends in `/v2` write `@v2.0.0` instead of `@v0.0.0`:

```sh
M=example.com/you/mod; SRC=$PWD; T=$(mktemp -d); cd "$T"
go mod init try && go mod edit -replace=$M=$SRC -require=$M@v0.0.0
# write main.go here: package main with the first example of the README
go mod tidy && go run .
```

- `go doc -all <package>` prints the whole public surface. Read it once as a stranger.
- `go mod tidy -diff` prints nothing (Go 1.23 or later). Without a licence file it recognises, pkg.go.dev shows only a part
  of the information.

Sources (read in December 2026): https://doc.rust-lang.org/cargo/reference/publishing.html,
https://doc.rust-lang.org/cargo/reference/features.html, https://rust-lang.github.io/api-guidelines/checklist.html,
https://go.dev/ref/mod, https://go.dev/blog/module-compatibility, https://go.dev/blog/go1.13-errors
