#!/usr/bin/env bash
# Installs or updates an Andaime worker on this machine (Debian or Ubuntu with systemd). Run it
# as root, next to the `andaime` binary and `andaime-worker.service`:
#
#   sudo ./install-worker.sh --controller <host>[:port] [--binary ./andaime]
#                            [--unit ./andaime-worker.service] [--docker]
#                            [--release-key ./release.pub]
#
# The first run enrolls the worker. The enrollment token comes on standard input, never as an
# argument (`ps` would show it to every user). From an admin machine that can reach both hosts:
#
#   ssh <controller> sudo -u andaime-controller andaime --config /etc/andaime/andaime.toml \
#       token create --uses 1 --label <worker> \
#     | ssh <worker> sudo ./install-worker.sh --controller <controller>:7301
#
# The token is written to /etc/andaime/worker.env (root only) for the first start and removed as
# soon as the worker has enrolled, or has failed to. Running the script again on an enrolled
# worker needs no token: it puts right what differs and restarts the worker only then. A restart
# gives running calls 10 s, so drain the worker first (Fleet page). An installed binary that is
# newer than --binary, as after an update from the controller, stays.
#
# --docker sets the worker up for sandboxes: it installs Docker and adds the worker's user to the
# docker group. The worker then builds the sandbox image by itself, which takes some minutes the
# first time; the Fleet page says when it is done. The docker group is root on this machine: give
# it only to a worker on a machine that runs nothing else of value. Agents' commands and the merge
# gate's checks then run in containers; the worker's own process is what holds that power
# (docs/ARCHITECTURE.md, "Security model").
#
# --release-key lets the controller bring later versions to this worker, so that this script is not
# needed for them. The file is the public half of the key `andaime release keygen` made. Root then
# installs what is signed with that key and nothing else (andaime-update.path and
# andaime-update.service, next to --unit). With --docker that protects only this one way in: the
# worker's user is as good as root there by other means.

set -euo pipefail

controller=""
binary="./andaime"
unit="./andaime-worker.service"
docker=false
release_key=""

usage() {
  sed -n '2,/^$/s/^# \{0,1\}//p' "$0" >&2
  exit 2
}

die() {
  echo "install-worker: $*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --controller) controller="${2:-}"; shift 2 ;;
    --binary) binary="${2:-}"; shift 2 ;;
    --unit) unit="${2:-}"; shift 2 ;;
    --docker) docker=true; shift ;;
    --release-key) release_key="${2:-}"; [[ -n "$release_key" ]] || die "--release-key needs a file"; shift 2 ;;
    -h | --help) usage ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
done

[[ $EUID -eq 0 ]] || die "run as root (sudo)"
[[ -n "$controller" ]] || die "--controller <host>[:port] is required"
# A host name or address, an optional port, IPv6 in brackets: `]` first and `-` last in the set.
host_re='^[][A-Za-z0-9.:-]+$'
[[ "$controller" =~ $host_re ]] || die "--controller: not a host or host:port: $controller"
[[ -f "$binary" ]] || die "--binary: no file at $binary"
[[ -f "$unit" ]] || die "--unit: no file at $unit"
"$binary" --version >/dev/null || die "--binary: $binary does not run on this machine"

readonly user=andaime-worker
readonly data_dir=/var/lib/andaime-worker
readonly env_file=/etc/andaime/worker.env
readonly installed=/usr/local/bin/andaime
readonly updater=/usr/local/lib/andaime/updater
readonly key_file=/etc/andaime/release.pub
readonly update_journal=/var/lib/andaime-update/journal.json
units="$(cd "$(dirname "$unit")" && pwd)"
readonly units
# There from the first change until the worker was restarted with all of them, so that a run that
# was cut short is finished by the next one.
readonly unfinished=/etc/andaime/.install-unfinished

if [[ -n "$release_key" ]]; then
  [[ -f "$release_key" ]] || die "--release-key: no file at $release_key"
  key_re='^andaime-release-public-1:[0-9a-f]{64}$'
  [[ "$(tr -d '\r' <"$release_key")" =~ $key_re ]] \
    || die "--release-key: $release_key is not a release public key (the .pub file of \`andaime release keygen\`)"
  for file in andaime-update.service andaime-update.path; do
    [[ -f "$units/$file" ]] || die "--release-key: no $file next to $unit"
  done
  "$binary" apply-update --help >/dev/null 2>&1 || die "--release-key: $binary is too old to install updates"
fi

# apt <what for> <arguments>: apt-get without its many lines, which are shown only if it fails.
apt() {
  echo "Installing $1…"
  local log
  log="$(mktemp)"
  shift
  if ! { DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1 apt-get update -q \
    && DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1 apt-get "$@"; } </dev/null >"$log" 2>&1; then
    tail -n 25 "$log" >&2
    rm -f "$log"
    return 1
  fi
  rm -f "$log"
}

# When a binary was built, in unix seconds; 0 if it does not say, or does not run.
build_of() {
  local build
  build="$("$1" --version 2>/dev/null | sed -n 's/.*(build \([0-9][0-9]*\),.*/\1/p' || true)"
  echo "${build:-0}"
}

# place <mode> <source> <target>: puts a file of root's in place, or leaves one that is right
# already. By renaming, so nobody sees half a file and a running worker keeps its old binary.
place() {
  if [[ -f "$3" && ! -L "$3" && "$(stat -c '%a %u %g' "$3")" == "$1 0 0" ]] && cmp -s "$2" "$3"; then
    return
  fi
  local new
  new="$(dirname "$3")/.$(basename "$3").new"
  touch "$unfinished"
  install -o root -g root -m "0$1" "$2" "$new"
  mv -f "$new" "$3"
}

if [[ -x "$installed" ]] && (($(build_of "$installed") > $(build_of "$binary"))); then
  echo "Keeping the installed $("$installed" --version): $binary is older, $("$binary" --version)."
  echo "To go back to that one, delete $installed and run this again."
  binary="$installed"
fi

# Base runtime contract for worker hosts (without --docker, the gate's checks run here):
# git, Python 3, a `python` alias for `python3`, the stdlib `unittest` runner and `pytest`.
# A project may add more in its own bootstrap, but these are the platform's declared minimum so a
# task never fails merely because a worker lacked a command.
toolchain_missing=false
for cmd in git python3 python pytest; do
  command -v "$cmd" >/dev/null || toolchain_missing=true
done
if $toolchain_missing; then
  apt "git, Python and pytest" install -y -q git python3 python3-pytest python-is-python3 \
    || apt "git, Python and pytest, without the alias \`python\`" install -y -q git python3 python3-pytest
fi
# Distributions without `python-is-python3` still get the conventional alias outside /usr.
if ! command -v python >/dev/null && command -v python3 >/dev/null; then
  ln -sf "$(command -v python3)" /usr/local/bin/python
fi
missing=()
command -v git >/dev/null || missing+=(git)
command -v python3 >/dev/null || missing+=(python3)
command -v python >/dev/null || missing+=(python)
python3 -c 'import unittest' >/dev/null 2>&1 || missing+=("python3-unittest")
python3 -m pytest --version >/dev/null 2>&1 || missing+=(pytest)
python3 --version >/dev/null 2>&1 || missing+=("python3-run")
python --version >/dev/null 2>&1 || missing+=("python-alias-run")
[[ ${#missing[@]} -eq 0 ]] || die "the worker environment is missing: ${missing[*]} (install them or reprovision the host)"

if $docker && ! command -v docker >/dev/null; then
  apt Docker install -y -q docker.io || die "Docker could not be installed (the reason is above)"
fi
docker_came=false
if $docker && ! docker version >/dev/null 2>&1; then
  docker_came=true
  # Its socket first: the service takes what comes in from there. One that failed too often before is asked again.
  systemctl reset-failed docker.service docker.socket 2>/dev/null || true
  systemctl stop docker.service docker.socket 2>/dev/null || true
  systemctl enable --quiet docker.socket docker.service 2>/dev/null || true
  systemctl start docker.socket 2>/dev/null || true
  systemctl start docker.service 2>/dev/null || true
  for _ in $(seq 1 20); do
    docker version >/dev/null 2>&1 && break
    sleep 1
  done
  if ! docker version >/dev/null 2>&1; then
    journalctl -u docker -n 12 --no-pager -o cat >&2 || true
    die "Docker is installed but does not run (its log is above). Mend it, then run this again"
  fi
fi

install -d -m 0755 /etc/andaime
# A worker that runs already has not seen it.
if $docker_came; then touch "$unfinished"; fi
if ! id "$user" >/dev/null 2>&1; then
  useradd --system --home-dir "$data_dir" --shell /usr/sbin/nologin "$user"
fi

if $docker; then
  # The worker starts sandboxes through the Docker socket. The group takes effect when the worker
  # restarts, below.
  if ! id -nG "$user" | tr ' ' '\n' | grep -qx docker; then
    touch "$unfinished"
    usermod --append --groups docker "$user"
  fi
  # The `/tmp` of a sandbox is in memory. What tests leave there fills it up, unless it can move to the disk.
  if (($(wc -l </proc/swaps) < 2)) && [[ ! -e /swapfile ]]; then
    if (($(df --output=avail --block-size=G / | tail -1 | tr -dc 0-9) < 60)); then
      echo "No swap was made: the disk has less than 60 GB free."
    elif (umask 077 && fallocate -l 16G /swapfile) && mkswap /swapfile >/dev/null && swapon /swapfile; then
      echo '/swapfile none swap sw 0 0' >>/etc/fstab
    else
      echo "No swap was made: the file system of / does not hold a swap file."
      rm -f /swapfile
    fi
  fi
fi

if ! cmp -s "$binary" "$installed"; then
  # An update under way, or cut short, would put a version of its own back over this one.
  systemctl stop andaime-update.path andaime-update.service 2>/dev/null || true
  rm -f "$update_journal"
fi
place 755 "$binary" "$installed"
place 644 "$unit" /etc/systemd/system/andaime-worker.service
# All sandboxes together leave the machine enough memory to answer.
slice="$(dirname "$unit")/andaime.slice"
[[ ! -f "$slice" ]] || place 644 "$slice" /etc/systemd/system/andaime.slice

if [[ -n "$release_key" ]]; then
  if [[ -f "$key_file" ]] && ! cmp -s "$release_key" "$key_file"; then
    echo "Replacing the release key this worker trusts."
  fi
  place 644 "$release_key" "$key_file"
  install -d -m 0755 "$(dirname "$updater")"
  # While an update waits for its new version to prove itself, the updater is what can undo it.
  [[ -f "$update_journal" ]] || place 755 "$binary" "$updater"
  "$updater" apply-update --self-test >/dev/null || die "this machine cannot install updates (the reason is above)"
  for file in andaime-update.service andaime-update.path; do
    place 644 "$units/$file" "/etc/systemd/system/$file"
  done
fi
systemctl daemon-reload

# Keep the worker's journal bounded: a busy worker's calls and Docker warnings can fill the disk
# that checkouts share. The drop-in is rewritten only when it differs, and journald restarted then.
journald_dir=/etc/systemd/journald.conf.d
journald_conf="$journald_dir/andaime-worker.conf"
journald_settings='[Journal]
SystemMaxUse=1G
RuntimeMaxUse=256M
'
if [[ "$(cat "$journald_conf" 2>/dev/null || true)" != "$journald_settings" ]]; then
  install -d -m 0755 "$journald_dir"
  printf '%s' "$journald_settings" >"$journald_conf.new"
  chmod 644 "$journald_conf.new"
  mv -f "$journald_conf.new" "$journald_conf"
  systemctl restart systemd-journald 2>/dev/null || true
fi

# The controller's address first, then what else the owner has put there. Never an old token.
settings="$(
  printf 'ANDAIME_CONTROLLER=%s\n' "$controller"
  grep -v '^ANDAIME_\(CONTROLLER\|TOKEN\)=' "$env_file" 2>/dev/null || true
)"
if [[ "$(cat "$env_file" 2>/dev/null)" != "$settings" ]]; then
  touch "$unfinished"
  (umask 077 && printf '%s\n' "$settings" >"$env_file.new")
  mv -f "$env_file.new" "$env_file"
fi

if [[ -n "$release_key" ]] || systemctl is-enabled --quiet andaime-update.path 2>/dev/null; then
  # Systemd starts neither again by itself after too many failures.
  systemctl reset-failed andaime-update.service andaime-update.path 2>/dev/null || true
  systemctl enable --now andaime-update.path 2>/dev/null || die "andaime-update.path does not start: systemctl status andaime-update.path"
fi

if [[ -f "$data_dir/worker.id" ]]; then
  systemctl enable andaime-worker >/dev/null 2>&1
  if [[ -e "$unfinished" ]] || ! systemctl is-active --quiet andaime-worker; then
    echo "Already enrolled as $(cat "$data_dir/worker.id"): updating and restarting."
    systemctl restart andaime-worker
  else
    echo "Already enrolled as $(cat "$data_dir/worker.id"), and nothing has changed."
  fi
else
  token=""
  IFS= read -r token || true
  [[ "$token" == andaime1.* ]] || die "no enrollment token on standard input (see --help)"
  # Whatever happens next, the token leaves the env file.
  trap 'sed -i "/^ANDAIME_TOKEN=/d" "$env_file"' EXIT
  printf 'ANDAIME_TOKEN=%s\n' "$token" >>"$env_file"
  unset token
  systemctl enable andaime-worker >/dev/null 2>&1
  systemctl restart andaime-worker
  for _ in $(seq 1 60); do
    [[ -f "$data_dir/worker.id" ]] && break
    sleep 1
  done
  if [[ ! -f "$data_dir/worker.id" ]]; then
    journalctl -u andaime-worker -n 20 --no-pager -o cat >&2 || true
    die "the worker did not enroll within 60 s (its log is above)"
  fi
  echo "Enrolled as $(cat "$data_dir/worker.id")."
  # The running worker still has the token in its environment, where its tool calls could read
  # it: drop the token from the file now and restart, so no process keeps it.
  sed -i "/^ANDAIME_TOKEN=/d" "$env_file"
  systemctl restart andaime-worker
fi

systemctl is-active --quiet andaime-worker || die "andaime-worker is not running: journalctl -u andaime-worker"
rm -f "$unfinished"
echo "andaime-worker is running and dials $controller."
