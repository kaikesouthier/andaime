# Installs one tool with mise into the folder $MISE_DATA_DIR, which nothing else uses. Runs in a
# container of its own as: <tool> <version> <Rust components> <Rust targets>, the last two
# separated by spaces. Prints, tab-separated, `bin <folder>` for each folder of commands and
# `env <JSON>`. On failure the reason is on stderr.
set -u
log=/tmp/log
tool=$1
version=$2

# Downloads go to the disk, not into memory.
work=$MISE_DATA_DIR/.work
mkdir -p "$work"
export MISE_CACHE_DIR="$work/cache" MISE_STATE_DIR="$work/state" MISE_CONFIG_DIR="$work/config" TMPDIR="$work"

fail() {
  tail -c 2000 "$log" >&2
  exit 1
}

install() { mise install "$tool@$version" >"$log" 2>&1 </dev/null; }
if ! install; then
  # Python builds from before their publisher attested them cannot be checked that way.
  if [ "$tool" = python ] && grep -q 'No GitHub artifact attestations found' "$log"; then
    MISE_PYTHON_GITHUB_ATTESTATIONS=false install || fail
  else
    fail
  fi
fi

if [ "$tool" = rust ]; then
  export RUSTUP_HOME="$MISE_RUSTUP_HOME" CARGO_HOME="$MISE_CARGO_HOME"
  for part in $3; do
    "$CARGO_HOME/bin/rustup" component add --toolchain "$version" -- "$part" >"$log" 2>&1 </dev/null || fail
  done
  for part in $4; do
    "$CARGO_HOME/bin/rustup" target add --toolchain "$version" -- "$part" >"$log" 2>&1 </dev/null || fail
  done
  # Half of its size, and nobody opens it here.
  rm -rf "$RUSTUP_HOME"/toolchains/*/share/doc
  rm -rf "$RUSTUP_HOME"/downloads/* "$RUSTUP_HOME"/tmp/*
fi

bins=$(mise bin-paths "$tool@$version" 2>"$log" </dev/null) || fail
env=$(mise env --json "$tool@$version" 2>"$log" </dev/null | tr -d '\n') || fail
printf '%s\n' "$bins" | while IFS= read -r bin; do printf 'bin\t%s\n' "$bin"; done
printf 'env\t%s\n' "$env"
rm -rf "$work" "$MISE_DATA_DIR/downloads" "$MISE_DATA_DIR/shims"
