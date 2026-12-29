# Provenance

Some of Andaime's code started from **[Codado](https://github.com/kaikesouthier/codado) 0.6.2** (commit
`55c8c00`, MIT, same author). It was cut down to what Andaime needs and rewritten to Andaime's rules: typed
errors, no `unwrap`, bounded buffers, tests for every behavior. Andaime does not depend on Codado; `deny.toml`
bans the Codado crates so it never will.

Paths on the left are under `crates/`; paths on the right are under Codado's `crates/`.
Anything not listed was written for Andaime.

## `andaime-core`

| File | Source |
|---|---|
| `chat.rs` | `codado-core/src/chat.rs` (`ChatMessage`, `ChatRequest`, `ContentPart`, `StreamEvent`) and `model.rs` (`FinishReason`, `Usage`), cut to what the provider client and the worker protocol use. `ToolCall` is new. |
| `tool.rs` | `codado-core/src/chat.rs` (`ToolSpec`) and `model.rs` (`ToolOutput`). |
| `lib.rs` | New. |

## `andaime-provider`

| File | Source |
|---|---|
| `lib.rs` | `codado-provider/src/lib.rs`: the `Provider` trait, trimmed. The docs and the doc example are new. |
| `redact.rs` | `codado-provider/src/redact.rs`, adapted. |
| `error.rs` | `codado-provider/src/error.rs`, plus `retry.rs` (reading `Retry-After` and HTTP dates) and `openai.rs` (turning an error response into an error). New: the `ModelLimited` and `EmptyReply` kinds, reducing an HTML error page to its title, and saturating absurd `Retry-After` values. |
| `sse.rs` | `codado-provider/src/sse.rs`, adapted. New: the line and event caps, `[DONE]` as a frame, byte-order-mark handling. |
| `wire.rs` | `codado-provider/src/request.rs` (messages, user content, tools) and `translate.rs` (chunk types, usage, finish reasons, error helpers). `error_code` is new. |
| `assemble.rs` | `codado-provider/src/translate.rs` (`StreamTranslator`: tool-call assembly and finish rules), without think-tags and other extras. New: the caps, remapping parallel calls that share an index, `EmptyReply`. |
| `openai.rs` | `codado-provider/src/openai.rs` (config validation, the stream pump, reading error bodies, draining, the loopback check). Retries and model discovery were removed; the fused stream is new. |
| `limiter.rs`, `limited.rs` | Written for Andaime, then reworked for the measured provider limits: account scope, start pacing, ×0.8 AIMD, exact `Retry-After` pauses, the model-limit path. |
| `limiter/proptests.rs`, `tests/it/*`, `tests/fixtures/*` | New. Only the idea of the mock server's open-body guard comes from Codado's `tests/it/common`. |

## `andaime-tools`

| File | Source |
|---|---|
| `guard.rs` | `codado-tools/src/access.rs`, adapted. |
| `text.rs` | `codado-tools/src/text.rs`. |
| `capture.rs` | `codado-tools/src/text.rs` (`Utf8Decoder`, `truncate_middle`). |
| `fsutil.rs` | `codado-tools/src/fsutil.rs`, plus the atomic write from `write.rs`. |
| `walk.rs` | `codado-tools/src/walk.rs`. |
| `read.rs`, `write.rs`, `edit.rs`, `process.rs`, `shell.rs`, `grep.rs`, `glob.rs`, `list.rs` | The files of the same name in `codado-tools/src/`. `process.rs` and `shell.rs` now run each command in its own process group with an environment allowlist. |
| `lib.rs`, `ctx.rs`, `error.rs`, `input.rs`, `registry.rs`, `testutil.rs` | New. |

## `andaime-agent`

| File | Source |
|---|---|
| `args.rs` | `codado-tools/src/args.rs` (repairing tool arguments: code fences, JSON inside a string, trailing text) and `parse_arguments` in Codado's turn loop. The messages written for the model are new. |
| `compact.rs` | The idea of Codado's compaction (summarize older turns, keep the newest verbatim, land the cut on an assistant message). The prompt, the shrinking keep window, the transcript caps and the fallback digest are new. |
| `session.rs`, `reply.rs` | The shape of Codado's turn loop (stream, collect, run calls, store). Lazy-turn detection, the path rules, the recovery ladder, model fallback and rescue, resuming with the same exec ids, and the journal are new. |
| everything else | New. |

## Written for Andaime

- `andaime-proto`, `andaime-pki`, `andaime-store`, `andaime-controller`, `andaime-worker` and
  `andaime` (the binary).
- `andaime-web` and the web tools (`andaime-tools/src/web`), except for what follows. The choice of free
  search backends (DuckDuckGo's HTML page, Wikipedia, GitHub, Stack Exchange, Hacker News, Marginalia)
  follows Codado's research tooling; the code is new. The parts of `andaime-web` that find and press things
  in a page (`browse.rs` and the modules it uses for that), and the browser's launch in
  `andaime-tools/src/web/browse/launch.rs`, are adapted from `crates/codado-tools/src/browser/` of Codado 0.6.2
  (MIT, same author).
- The panel (`panel/`), built from the Andaime design mockup.
- `deploy/`, `scripts/`, the workspace configuration and the docs.

## Third-party assets

- **Fonts:** Schibsted Grotesk and JetBrains Mono, from the `@fontsource` packages, under the SIL
  Open Font License 1.1. The license texts ship next to the fonts in `panel/dist/fonts/`.
  [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md) has the notices.
- Rust and npm dependencies are listed in `Cargo.lock` and `panel/package-lock.json`;
  `cargo deny check` enforces the allowed licenses.
