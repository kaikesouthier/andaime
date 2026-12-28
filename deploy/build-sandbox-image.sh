#!/usr/bin/env bash
# Builds the image agent sandboxes run in, andaime-sandbox:<version>-<hash of its files>, on this
# machine: a worker with Docker. A worker builds the same image by itself when it is missing, so
# this is only for having it there before the worker starts, or for looking into a build that
# fails. Run it as a user that can reach Docker (root, or a member of the docker group):
#
#   ./build-sandbox-image.sh [--version <version>] [--dir <folder with the Dockerfile>] [--check]
#
# The version defaults to that of the andaime binary next to this script, else the one on PATH:
# a worker looks for the image of its own version. The Dockerfile and chromium-policy.json
# default to those in ./sandbox/; a worker only takes the image when they are the ones its
# binary was built with.
# --check builds nothing: it says whether the image is there (exit 0) or not (exit 1).

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
version=""
dir="$here/sandbox"
check=false

usage() {
  sed -n '2,/^$/s/^# \{0,1\}//p' "$0" >&2
  exit 2
}

die() {
  echo "build-sandbox-image: $*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version) version="${2:-}"; shift 2 ;;
    --dir) dir="${2:-}"; shift 2 ;;
    --check) check=true; shift ;;
    -h | --help) usage ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
done

if [[ -z "$version" ]]; then
  for bin in "$here/andaime" "$(command -v andaime || true)"; do
    if [[ -n "$bin" && -x "$bin" ]]; then
      # `andaime --version` prints `andaime 0.1.0`.
      version="$("$bin" --version | awk '{print $2}')"
      break
    fi
  done
fi
version_re='^[0-9A-Za-z][0-9A-Za-z._-]*$'
[[ "$version" =~ $version_re ]] || die "no version: pass --version, or put the andaime binary next to this script"
command -v docker >/dev/null || die "docker is not installed"
docker version >/dev/null 2>&1 || die "Docker does not answer: run this as root or as a member of the docker group"
for file in Dockerfile chromium-policy.json; do
  [[ -f "$dir/$file" ]] || die "no $file in $dir"
done
hash="$(cd "$dir" && cat Dockerfile chromium-policy.json | sha256sum | cut -c1-12)"
image="andaime-sandbox:$version-$hash"

if $check; then
  if docker image inspect "$image" >/dev/null 2>&1; then
    echo "$image is present."
    exit 0
  fi
  echo "$image is missing: run $0 to build it." >&2
  exit 1
fi

echo "Building $image…"
# Named only once it is checked: a worker takes whatever has the name.
unchecked="$image-unchecked"
docker build --pull --tag "$unchecked" --label "andaime.sandbox.version=$version" "$dir"
trap 'docker rmi "$unchecked" >/dev/null 2>&1 || true' EXIT

# The image must work the way the worker runs it: read-only, as nobody, with nothing allowed.
docker run --rm --init --read-only --tmpfs /tmp --user 65534:65534 --cap-drop ALL \
  --security-opt no-new-privileges --network none "$unchecked" \
  sh -c 'git --version && python3 --version && python --version && python3 -c "import unittest" \
    && python3 -m pytest --version && cc --version && curl --version && socat -V && mise --version && touch /tmp/ok' >/dev/null \
  || die "$image was built but does not run commands"
# And the browser `browse` drives must start the same way, as the web tools' user (65533).
docker run --rm --init --read-only --tmpfs /tmp --user 65533:65533 --cap-drop ALL \
  --security-opt no-new-privileges --network none --env HOME=/tmp "$unchecked" \
  sh -c 'command -v Xvfb >/dev/null && timeout 60 chromium --headless=new --no-sandbox --disable-gpu \
    --user-data-dir=/tmp/check --dump-dom "data:text/html,<p>browser-ok</p>" 2>/dev/null | grep -q browser-ok' \
  || die "$image was built but its browser does not start"
docker tag "$unchecked" "$image"
echo "$image is ready."
