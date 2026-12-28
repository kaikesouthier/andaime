#!/bin/sh
# Tidies up a place on a Proxmox VE: stops and removes the guests whose id is in PLACE_IDS, and
# nothing else. It is the `release` program of a `[services.<name>]` whose places have `ids`
# (see "Services with a hidden key" in docs/ARCHITECTURE.md):
#
#   [[services.proxmox.places]]
#   ids = "9100-9119"                       # also "9100,9105-9107"
#   [services.proxmox.release]
#   command = "/etc/andaime/services/proxmox-release.sh"
#   timeout_secs = 300
#
# The controller runs it as its own user when the call that had the place has ended, and gives the
# place out again only after it ended with 0. Until then it runs it again and again, so running it
# twice does no harm. It needs curl, sed and, for a certificate of the Proxmox's own, openssl.
#
# It is given: SERVICE_URL, SERVICE_HEADER_FILE (one line, `Authorization: PVEAPIToken=…`; the key
# is never an argument, which every user of the machine could read), SERVICE_CERT_SHA256 when the
# certificate is pinned, and PLACE_IDS. The token needs VM.Audit, VM.PowerMgmt and VM.Allocate on
# these guests, and Datastore.AllocateSpace where their disks are.

set -eu

die() {
  echo "proxmox-release: $*" >&2
  exit 1
}

: "${SERVICE_URL:?}" "${SERVICE_HEADER_FILE:?}" "${PLACE_IDS:?the place has no ids}"
api="${SERVICE_URL%/}/api2/json"

# Trusts the pinned certificate alone. curl cannot pin a certificate, only its public key: so the
# certificate is fetched and held against the pin, and curl is then given the key in it.
trust=""
if [ -n "${SERVICE_CERT_SHA256:-}" ]; then
  at="${SERVICE_URL#https://}"
  at="${at%%/*}"
  case "$at" in
    *\]:* | *[!:]:[0-9]*) ;;
    *) at="$at:443" ;;
  esac
  pem="$(openssl s_client -connect "$at" </dev/null 2>/dev/null | openssl x509 2>/dev/null)" ||
    die "$at showed no certificate"
  shown="$(printf '%s\n' "$pem" | openssl x509 -noout -fingerprint -sha256 | sed 's/.*=//; s/://g' | tr 'A-F' 'a-f')"
  [ "$shown" = "$SERVICE_CERT_SHA256" ] || die "the certificate of $at is $shown, not the pinned one"
  key="$(printf '%s\n' "$pem" | openssl x509 -noout -pubkey | openssl pkey -pubin -outform der |
    openssl dgst -sha256 -binary | openssl base64 -A)"
  trust="sha256//$key"
fi

# call <method> <path>: the answer's body; fails on any status but 2xx.
call() {
  if [ -n "$trust" ]; then set -- "$@" --insecure --pinnedpubkey "$trust"; fi
  method="$1"
  path="$2"
  shift 2
  case "$method" in
    GET) ;;
    *) set -- "$@" --data "" ;;
  esac
  curl --silent --show-error --fail --noproxy '*' --max-time 60 "$@" \
    --request "$method" --header @"$SERVICE_HEADER_FILE" "$api$path"
}

# in_place <id>: whether the id is one of PLACE_IDS.
in_place() {
  old="$IFS"
  IFS=", "
  for part in $PLACE_IDS; do
    first="${part%-*}"
    last="${part#*-}"
    if [ "$1" -ge "$first" ] && [ "$1" -le "$last" ]; then
      IFS="$old"
      return 0
    fi
  done
  IFS="$old"
  return 1
}

for part in $(printf '%s' "$PLACE_IDS" | tr ',' ' '); do
  case "$part" in
    *[!0-9-]* | -* | *- | *-*-*) die "PLACE_IDS has \`$part\`, which is no id and no range of ids" ;;
  esac
done

# guests: `<node> <qemu or lxc> <id>` for each guest of the place, one a line. A guest's name
# cannot pass for one of the fields: a quote in it is written as \".
guests() {
  all="$(call GET "/cluster/resources?type=vm")" || return 1
  case "$all" in *'"data"'*) ;; *) echo "the list of guests is none: $all" >&2; return 1 ;; esac
  printf '%s\n' "$all" | sed 's/},{/}\n{/g' | while IFS= read -r one; do
    id="$(printf '%s\n' "$one" | sed -n 's/.*"vmid":"\{0,1\}\([0-9]\{1,\}\).*/\1/p')"
    [ -n "$id" ] && in_place "$id" || continue
    node="$(printf '%s\n' "$one" | sed -n 's/.*"node":"\([A-Za-z0-9.-]\{1,\}\)".*/\1/p')"
    kind="$(printf '%s\n' "$one" | sed -n 's/.*"type":"\(qemu\|lxc\)".*/\1/p')"
    # An unreadable one is left standing and said, not guessed at.
    echo "${node:-?} ${kind:-?} $id"
  done
}

left="$(guests)" || die "the guests cannot be listed"
[ -n "$left" ] || exit 0

printf '%s\n' "$left" | while read -r node kind id; do
  case "$node $kind" in *\?*) die "guest $id is listed without its node or its type" ;; esac
  guest="/nodes/$node/$kind/$id"
  # One that is stopped already, or being removed by an earlier try, refuses: what counts is below.
  call POST "$guest/status/stop" >/dev/null || true
  tries=0
  until call GET "$guest/status/current" | grep -q '"status":"stopped"'; do
    tries=$((tries + 1))
    [ "$tries" -lt 60 ] || die "guest $id does not stop"
    sleep 1
  done
  call DELETE "$guest?purge=1&destroy-unreferenced-disks=1" >/dev/null || die "guest $id cannot be removed"
  echo "removing guest $id on $node"
done

# Proxmox removes them in tasks of its own: the place is tidy once none is listed any more.
tries=0
while left="$(guests)" || die "the guests cannot be listed"; [ -n "$left" ]; do
  tries=$((tries + 1))
  [ "$tries" -lt 120 ] || die "still there: $left"
  sleep 1
done
