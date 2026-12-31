#!/usr/bin/env bash
# Every check a change must pass before it is committed: formatting, lints, tests, licenses
# and advisories, and the panel's own checks. Run from the repository root.
set -euo pipefail
cd "$(dirname "$0")/.."

step() { printf '\n== %s\n' "$*"; }

step "rustfmt"
cargo fmt --all --check

step "clippy (warnings are errors)"
cargo clippy --workspace --all-targets --locked -- -D warnings

step "tests (nextest)"
cargo nextest run --workspace --locked --profile "${NEXTEST_PROFILE:-ci}"

step "doc tests"
cargo test --workspace --doc --locked

step "cargo-deny: licenses, advisories, bans, sources"
cargo deny check

if command -v shellcheck >/dev/null 2>&1; then
  step "shellcheck: scripts, deploy and examples"
  shellcheck -x scripts/*.sh deploy/*.sh examples/*/*.sh
else
  printf '\n(skipped shellcheck: it is not installed)\n'
fi

if [ -f scripts/publish.test.mjs ]; then
  if command -v node >/dev/null 2>&1; then
    step "publish script: node tests"
    node --test scripts/publish.test.mjs
  else
    printf '\n(skipped the publish script tests: node is not installed)\n'
  fi
fi

if command -v npm >/dev/null 2>&1; then
  step "panel: typecheck, lint, unit tests, verify"
  (cd panel && npm ci --no-audit --no-fund && npm run check)
else
  printf '\n(skipped the panel checks: npm is not installed)\n'
fi

printf '\nAll checks passed.\n'
