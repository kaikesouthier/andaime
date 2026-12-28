# Third-party notices

Andaime itself is [MIT](LICENSE). It contains, or is built with, the work of others.

## In this repository

**Codado**, MIT, © 2026 Kaike Southier. Some code began there; [docs/PROVENANCE.md](docs/PROVENANCE.md) lists each file.
It is by the same author and under the same licence as Andaime.

**Fonts of the panel**, under the SIL Open Font License 1.1. The files are in `panel/dist/fonts` with their licences, and
they are part of the built program.

| Font | Copyright | Licence |
|---|---|---|
| JetBrains Mono | Copyright 2020 The JetBrains Mono Project Authors (https://github.com/JetBrains/JetBrainsMono) | [OFL 1.1](panel/dist/fonts/jetbrains-mono-OFL.txt) |
| Schibsted Grotesk | Copyright 2023 The Schibsted-Grotesk Project Authors (https://github.com/schibsted/schibsted-grotesk) | [OFL 1.1](panel/dist/fonts/schibsted-grotesk-OFL.txt) |

The panel has no other code of others in it. The packages in `panel/package.json` only build and test it.

## In the built program

`cargo build` compiles about 250 Rust packages into the program. `Cargo.lock` names each with its version. All have
licences that let you pass the program on: MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, Unicode-3.0 and
others like them. [deny.toml](deny.toml) has the full list of what is allowed, and `cargo deny check` refuses anything
else. `cargo deny list` prints the licence of every package.

Two of them bring a large C library along:

- `libsqlite3-sys` brings **SQLite**, which is in the public domain.
- `aws-lc-sys` brings **AWS-LC**, cryptography under ISC, Apache-2.0, MIT and BSD-3-Clause terms, with parts that go back
  to OpenSSL and BoringSSL.

**If you pass on a built program**, pass on the licence texts of these packages with it. They are in the source of each
package, which `cargo vendor` copies into a folder.

## Fetched later, on your machine

These are not part of Andaime. A worker fetches them from their makers when it needs them, each under its own licence:

- the image for containers: Debian packages, among them Chromium, git and Python, and [mise](https://mise.jdx.dev)
- the tools a project declares, and the packages its builders install
