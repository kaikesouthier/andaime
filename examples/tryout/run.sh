#!/usr/bin/env bash
# A first try of Andaime on this computer. It costs nothing: a pretend model provider answers from
# script.toml. Needs git, python3 and a built `andaime` (cargo build --release).
#
#   bash examples/tryout/run.sh [folder]        # default: ~/andaime-try
#
# It starts the pretend provider, a controller and a worker as your user, all in that folder and on
# this computer's own address only, and stops them again with Ctrl-C.

set -euo pipefail
cd "$(dirname "$0")/../.."

andaime="${ANDAIME:-target/release/andaime}"
work="${1:-$HOME/andaime-try}"
settings=examples/tryout/andaime.toml

die() {
  echo "tryout: $*" >&2
  exit 1
}

command -v git >/dev/null || die "git is not installed"
command -v python3 >/dev/null || die "python3 is not installed"
[[ -x "$andaime" ]] || die "$andaime is not there: run \`cargo build --release\` first"
[[ ! -e "$work" ]] || die "$work is there already, from an earlier try? Delete it, or name another folder"
for port in 7300 7301 8099; do
  ! (exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null ||
    die "port $port is in use already, perhaps by an installed Andaime or an earlier try: \`sudo ss -ltnp\` shows by what"
done
mkdir -p "$work"
work="$(cd "$work" && pwd)"

provider="" controller="" worker=""
stop() {
  trap - EXIT
  trap '' INT TERM
  echo "Stopping. The agents end their turn first: this takes some seconds…"
  # The controller before the worker it uses, and that before the provider both of them wait for.
  for pid in $controller $worker $provider; do
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  done
  echo "Stopped. Everything it made is in $work: delete that folder to remove it."
}
trap stop EXIT
trap 'exit 130' INT TERM

export FAKE_KEY=any-word-will-do
"$andaime" fake-provider --script examples/tryout/script.toml >"$work/provider.log" 2>&1 &
provider=$!
"$andaime" --mode controller --config "$settings" --data-dir "$work/controller" >"$work/controller.log" 2>&1 &
controller=$!

# A command for the controller, asked over its panel's address with the owner token.
ask() { "$andaime" --config "$settings" --data-dir "$work/controller" "$@"; }

for _ in $(seq 1 30); do
  kill -0 "$controller" 2>/dev/null || die "the controller did not start: see $work/controller.log"
  ask workers >/dev/null 2>&1 && break
  sleep 1
done

# The project's repository begins with one commit of yours.
git init --quiet --initial-branch main "$work/seed"
echo "# linkshort" >"$work/seed/README.md"
git -C "$work/seed" add README.md
git -C "$work/seed" -c user.name=you -c user.email=you@localhost commit --quiet --message "First commit"
ask repo import "$work/seed"

# A worker shows a token once, to say that you let it in. Its own key and certificate come after that.
# It is kept off Docker: nothing here needs a sandbox, and it would build the image for one.
DOCKER_HOST=unix:///nonexistent ANDAIME_TOKEN="$(ask token create 2>/dev/null)" \
  "$andaime" --mode worker --controller 127.0.0.1 \
  --data-dir "$work/worker" --workspace "$work/workspace" >"$work/worker.log" 2>&1 &
worker=$!

cat <<TEXT

Andaime runs. Open  http://127.0.0.1:7300  and sign in with this owner token:

  $(ask owner-token)

What was built, once the Overview says "Done":

  git --git-dir $work/controller/repos/linkshort.git show main:codes.py

Ctrl-C stops it.
TEXT
wait -n "$provider" "$controller" "$worker" || true
for name in provider controller worker; do
  ! kill -0 "${!name}" 2>/dev/null || continue
  tail -n 3 "$work/$name.log" >&2
  die "the $name ended by itself; its last lines are above, the rest is in $work/$name.log"
done
