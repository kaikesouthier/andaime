#!/usr/bin/env bash
# Sets Andaime up on this machine: the controller with its panel, and a first worker. Debian or
# Ubuntu with systemd. Run it as root from the folder with the source, after the build:
#
#   cargo build --release
#   sudo deploy/install.sh
#
# It asks which model provider to use, for its key, and for a limit in dollars a day. Then it writes
# /etc/andaime, starts the controller as a service, lets this machine in as a worker with Docker, and
# says how to sign in. It takes a minute or two; the worker then builds the image for the agents'
# containers by itself, which takes some more.
#
# Running it again is how to update: it installs the newer binary, keeps every setting, and restarts
# what changed.
#
# Give the worker a machine that holds nothing else of value: who may use Docker is as good as root
# there (docs/ARCHITECTURE.md, "Security model"). To have the workers elsewhere, use --no-worker and
# run deploy/install-worker.sh on them.
#
# To answer beforehand, as in a script:
#   --provider-url URL     where the provider's OpenAI-compatible API is, such as https://api.example.com/v1
#   --model NAME           the model every agent uses (more than one: see docs/GUIDE.md)
#   --key-file FILE        a file with the provider's key, or `-` for standard input; never on the
#                          command line, where every user of the machine could read it
#   --prices IN,CACHED,OUT dollars for a million tokens: read, read again from the cache, written
#   --daily-limit DOLLARS  at this much every request waits until the next day (UTC)
#   --at-once N            how many requests may run at the same time (8)
#   --context TOKENS       how much the model can read at once (131072)
# Other options:
#   --binary FILE          the program to install (target/release/andaime)
#   --no-worker            only the controller
#   --no-docker            the worker without Docker: agents' commands then run without a container
#   --worker-port ADDRESS  where workers dial in, host:port (127.0.0.1:7301: only from this machine)

set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
binary="$here/../target/release/andaime"
url="" model="" key_file="" prices="" limit="" at_once=8 context=131072
worker=true docker=true worker_listen=127.0.0.1:7301

readonly user=andaime-controller
readonly etc=/etc/andaime
readonly config=$etc/andaime.toml
readonly keys=$etc/providers.env
readonly installed=/usr/local/bin/andaime
readonly panel=127.0.0.1:7300

usage() {
  sed -n '2,/^$/s/^# \{0,1\}//p' "$0"
  exit 0
}
say() { printf '\n%s\n' "$*"; }
die() {
  echo "install: $*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-worker) worker=false; shift; continue ;;
    --no-docker) docker=false; shift; continue ;;
    -h | --help) usage ;;
  esac
  [[ $# -ge 2 ]] || die "$1: unknown, or without its value (see --help)"
  case "$1" in
    --provider-url) url="$2" ;;
    --model) model="$2" ;;
    --key-file) key_file="$2" ;;
    --prices) prices="$2" ;;
    --daily-limit) limit="$2" ;;
    --at-once) at_once="$2" ;;
    --context) context="$2" ;;
    --binary) binary="$2" ;;
    --worker-port) worker_listen="$2" ;;
    *) die "unknown argument: $1 (see --help)" ;;
  esac
  shift 2
done

[[ $EUID -eq 0 ]] || die "run it as root: sudo $0"
[[ -d /run/systemd/system ]] || die "this machine does not run systemd"
command -v apt-get >/dev/null || ! $worker || die "the worker needs Debian or Ubuntu (or use --no-worker)"
[[ -f "$binary" ]] || die "no program at $binary: build it first with \`cargo build --release\`, or name it with --binary"
"$binary" --version >/dev/null || die "$binary does not run on this machine"
binary="$(cd "$(dirname "$binary")" && pwd)/$(basename "$binary")"

# ---- The questions: only what was not said on the command line, and only the first time ----------

number='^[0-9]+(\.[0-9]+)?$'
whole='^[1-9][0-9]*$'
url_re='^https?://[A-Za-z0-9._:/@%~-]+$'
model_re='^[A-Za-z0-9._:/@+-]+$'
listen_re='^[][A-Za-z0-9.:-]+:[0-9]+$'

# ask <question> <default> <pattern> <what is wrong>: the answer in $answer.
ask() {
  while true; do
    read -r -p "$1${2:+ [$2]}: " answer </dev/tty || die "no answer"
    answer="${answer:-$2}"
    [[ "$answer" =~ $3 ]] && return
    echo "  $4"
  done
}

secret="" first=true
if [[ -f "$config" ]]; then
  first=false
  say "Andaime is set up here already: its settings in $etc stay as they are."
else
  if [[ -z "$url" || -z "$model" || -z "$key_file" || -z "$prices" || -z "$limit" ]]; then
    { : </dev/tty; } 2>/dev/null || die "no terminal to ask on: say everything on the command line (see --help)"
    cat <<'TEXT'

Which model provider shall the agents use? It must speak the OpenAI chat API, with streaming and tool
calls. docs/PROVIDERS.md says what a model has to be able to do.
TEXT
  fi
  [[ -n "$url" ]] || { ask "Address of its API, up to /v1" "" "$url_re" "That is no web address."; url="$answer"; }
  [[ -n "$model" ]] || { ask "Exact name of the model" "" "$model_re" "A name has no spaces or quotes."; model="$answer"; }
  if [[ -n "$key_file" ]]; then
    [[ "$key_file" == - || -f "$key_file" ]] || die "--key-file: no file at $key_file"
    IFS= read -r secret < <(if [[ "$key_file" == - ]]; then cat; else cat "$key_file"; fi) || true
  else
    read -r -s -p "Its key (it is not shown; empty if it needs none): " secret </dev/tty || die "no answer"
    echo
  fi
  secret="${secret%$'\r'}"
  [[ "$secret" != *[[:space:]\'\"]* ]] || die "the key has a space or a quote in it: that is not only the key"
  if [[ -z "$prices" ]]; then
    echo
    echo "What does it cost, in dollars for a million tokens? The daily limit counts with these. 0 if it is free."
    ask "Tokens it reads" "" "$number" "A number, such as 0.50."; prices="$answer"
    ask "Tokens it has read before (from its cache)" "$prices" "$number" "A number, such as 0.10."; prices="$prices,$answer"
    ask "Tokens it writes" "" "$number" "A number, such as 2.00."; prices="$prices,$answer"
  fi
  [[ -n "$limit" ]] || { ask "Most you want to spend in a day, in dollars" 10 "$number" "A number, such as 10."; limit="$answer"; }

  url="${url%/}"
  IFS=, read -r price_in price_cached price_out extra <<<"$prices"
  [[ "$url" =~ $url_re ]] || die "--provider-url: not a web address: $url"
  [[ "$model" =~ $model_re ]] || die "--model: not a model's name: $model"
  for price in "$price_in" "$price_cached" "$price_out"; do
    [[ "$price" =~ $number && -z "$extra" ]] || die "--prices: three numbers with commas, such as 0.50,0.10,2.00"
  done
  [[ "$limit" =~ $number ]] || die "--daily-limit: not a number: $limit"
  [[ "$at_once" =~ $whole ]] || die "--at-once: not a number: $at_once"
  [[ "$context" =~ $whole ]] || die "--context: not a number: $context"
  [[ "$worker_listen" =~ $listen_re ]] || die "--worker-port: not an address with a port: $worker_listen"
fi

# ---- The program, its user and its settings ------------------------------------------------------

for tool in git curl; do
  command -v "$tool" >/dev/null && continue
  say "Installing $tool…"
  { apt-get update -q && DEBIAN_FRONTEND=noninteractive apt-get install -y -q "$tool"; } </dev/null >/dev/null 2>&1 \
    || die "$tool is missing and could not be installed: apt-get install $tool says why"
done

if [[ -f "$config" ]]; then
  # What does not run with these settings must not take the place of what does.
  runuser -u "$user" -- true 2>/dev/null || die "$config is there, but not the user $user: finish or remove that first"
fi
if ! id "$user" >/dev/null 2>&1; then
  useradd --system --home-dir /var/lib/andaime --shell /usr/sbin/nologin "$user"
fi
install -d -m 0755 "$etc"
for file in "$etc/andaime.env" "$keys"; do
  [[ -e "$file" ]] || install -o root -g "$user" -m 0640 /dev/null "$file"
done

changed=false
if ! cmp -s "$binary" "$installed"; then
  install -m 0755 "$binary" "$installed.new"
  mv -f "$installed.new" "$installed"
  changed=true
fi
unit=/etc/systemd/system/andaime-controller.service
if ! cmp -s "$here/andaime-controller.service" "$unit"; then
  install -m 0644 "$here/andaime-controller.service" "$unit"
  systemctl daemon-reload
  changed=true
fi

if [[ ! -f "$config" ]]; then
  # The key goes into a file only root and the controller can read. Agents and workers never get it.
  printf 'MAIN_API_KEY=%s\n' "$secret" >>"$keys"
  auth=() key_line="# api_key_env = \"MAIN_API_KEY\"     # it needs no key"
  if [[ -n "$secret" ]]; then
    key_line="api_key_env = \"MAIN_API_KEY\"         # the key is in $keys"
  fi
  # The two limits: the panel warns at the first, at the second all requests wait for the next day.
  warn="$(awk -v cap="$limit" 'BEGIN { printf "%.2f", cap * 0.7 }')"
  budget="" may_pay=""
  if awk -v a="$price_in" -v b="$price_out" 'BEGIN { exit !(a + b > 0) }'; then
    may_pay=", allow_budgeted = true"
    budget="
[providers.main.prices]              # dollars for a million tokens
input_cache_hit = $price_cached
input_cache_miss = $price_in
output = $price_out

[budget.main]
target_dollars_per_day = $warn        # from here on, the panel warns
cap_dollars_per_day = $limit           # here every request waits until the next day (UTC)
balance_floor = 0                    # the provider is not asked for the balance
"
  fi
  new="$config.new"
  cat >"$new" <<TOML
# Andaime's settings on this machine, as deploy/install.sh wrote them. Everything that can stand here, with
# what it means: andaime.example.toml. After a change:
#   sudo -u $user andaime check-config --env-file $etc/andaime.env --env-file $keys
#   sudo systemctl restart andaime-controller

[controller]
panel_listen = "$panel"      # the panel, on this machine's own address only
panel_tls = false                    # so plain HTTP is fine
worker_listen = "$worker_listen"     # where workers dial in

[providers.main]
base_url = "$url"
$key_line
model = "$model"
context_window = $context              # tokens the model can read at once
streams = $at_once                          # answers it may write at the same time

[providers.main.limits]
max_rps = 2                          # new requests in a second
max_concurrency = $at_once
$budget
[roles]                              # which model does what
overseer = { provider = "main", model = "$model" }
master = { provider = "main", model = "$model" }
watchdog = { provider = "main", model = "$model" }
worker = { provider = "main", model = "$model"$may_pay }

[sandbox]                            # each agent in a container of its own
enabled = $docker
memory_mb = 4096
TOML
  chmod 0644 "$new"
  if ! said="$(runuser -u "$user" -- "$installed" check-config --config "$new" \
    --env-file "$etc/andaime.env" --env-file "$keys" 2>&1)"; then
    echo "$said" >&2
    die "Andaime does not accept these settings; they are in $new"
  fi
  mv -f "$new" "$config"
  changed=true

  # One short question to the model says more than any check of the settings.
  [[ -z "$secret" ]] || auth=(--header @-)
  say "Asking $model one short question…"
  if ! reply="$(printf 'Authorization: Bearer %s' "$secret" |
    curl --silent --show-error --fail-with-body --max-time 60 "${auth[@]}" --header 'Content-Type: application/json' \
      --data "{\"model\":\"$model\",\"messages\":[{\"role\":\"user\",\"content\":\"Say hello.\"}]}" \
      "$url/chat/completions" 2>&1)"; then
    echo "  It did not answer as it should: ${reply:0:400}"
    echo "  The setup goes on. Mend the address, the key or the name in $config and $keys, then restart the controller."
  else
    echo "  It answers."
  fi
fi
unset secret

# ---- The controller ------------------------------------------------------------------------------

systemctl enable --quiet andaime-controller
if $changed || ! systemctl is-active --quiet andaime-controller; then
  say "Starting the controller…"
  systemctl restart andaime-controller
fi
as_owner() { runuser -u "$user" -- "$installed" --config "$config" "$@"; }
for _ in $(seq 1 90); do
  up=false
  as_owner workers >/dev/null 2>&1 && up=true && break
  sleep 1
done
if ! $up; then
  journalctl -u andaime-controller -n 25 --no-pager -o cat >&2 || true
  die "the controller did not start within 90 s (its log is above)"
fi
echo "  The controller runs: $("$installed" --version)"

# ---- The first worker ----------------------------------------------------------------------------

if $worker; then
  # The settings know where workers dial in; an update keeps what is there.
  listen="$(sed -n 's/^worker_listen = "\([^"]*\)".*/\1/p' "$config" | head -1)"
  dial="${listen:-$worker_listen}"
  case "$dial" in 0.0.0.0:*) dial="127.0.0.1:${dial##*:}" ;; "[::]:"*) dial="[::1]:${dial##*:}" ;; esac
  options=(--controller "$dial" --binary "$binary" --unit "$here/andaime-worker.service")
  ! $docker || options+=(--docker)
  say "Setting up a worker on this machine…"
  if [[ -f /var/lib/andaime-worker/worker.id ]]; then
    "$here/install-worker.sh" "${options[@]}" </dev/null
  else
    as_owner token create --uses 1 --label "$(hostname)" 2>/dev/null | "$here/install-worker.sh" "${options[@]}"
  fi
fi

port="${panel##*:}"
address="$(hostname -I 2>/dev/null | cut -d' ' -f1)"
address="${address:-$(hostname)}"
cat <<TEXT

Andaime runs.

  1. Open the panel:  http://$panel
     From another computer, forward the port first, with the name or address you reach this one by:
       ssh -L $port:$panel ${SUDO_USER:-you}@$address
  2. Sign in with the owner token. This prints it; treat it like a password:
       sudo -u $user andaime owner-token
  3. Press "New project" and write what should exist.
TEXT
if $first && $worker && $docker; then
  cat <<TEXT

The worker now builds the image for the agents' containers. That takes some minutes, once. The page
"Fleet" says "agent sandboxes" when it is ready.
TEXT
fi
