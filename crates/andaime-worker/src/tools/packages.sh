# Installs the Debian packages named as arguments into this container, which an image is then made
# of. Ends with 0, or, with the reason on stderr:
#   3  a package does not exist: `missing <name> <names like it>` for each, on stdout
#   4  the lists or packages could not be downloaded
#   5  they were downloaded and could not be installed together
set -u
export DEBIAN_FRONTEND=noninteractive HOME=/root LC_ALL=C.UTF-8
log=/var/tmp/andaime-install.log
names=/var/tmp/andaime-names

fail() {
  tail -c 2000 "$log" >&2
  exit "$1"
}

apt-get update --error-on=any -o Acquire::Retries=3 >"$log" 2>&1 || fail 4
apt-cache pkgnames >"$names" 2>"$log" || fail 4
missing=false
for package in "$@"; do
  if ! grep -Fxq -- "$package" "$names"; then
    missing=true
    printf 'missing %s %s\n' "$package" "$(grep -F -- "$package" "$names" | sort | head -n 6 | tr '\n' ' ')"
  fi
done
if $missing; then exit 3; fi

apt-get install --download-only --yes --no-install-recommends --no-remove -o Acquire::Retries=3 -- "$@" \
  >"$log" 2>&1 || {
  # What cannot be installed together is found out before anything is downloaded.
  grep -q 'unmet dependencies\|Unable to correct problems\|need to be removed' "$log" && fail 5
  fail 4
}
apt-get install --yes --no-install-recommends --no-remove -- "$@" >"$log" 2>&1 || fail 5
apt-get clean
rm -rf /var/lib/apt/lists/* "$log" "$names"
