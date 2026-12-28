# Finds out which versions a repository's tools come to. Runs in a container of its own, with
# <tool> <version> pairs as its arguments, and prints one line per pair, tab-separated:
#
#   ok <tool> <version>              the version to install
#   unknown <tool> <names>           no such tool: every name there is
#   unsupported <tool>               only installers that run other people's scripts have it
#   missing <tool> <versions>        no such version: the ones there are, the newest last
#   failed <tool> <what mise said>   it could not be found out
set -u
said=/tmp/said

line() { printf '%s\t%s\t%s\n' "$1" "$2" "$3"; }

while [ $# -ge 2 ]; do
  tool=$1
  want=$2
  shift 2
  found=$(mise latest "$tool@$want" 2>"$said" </dev/null | head -n 1)
  if [ -n "$found" ]; then
    line ok "$tool" "$found"
  elif grep -q 'not found in mise tool registry' "$said"; then
    line unknown "$tool" "$(mise registry 2>/dev/null </dev/null | cut -d ' ' -f 1 | tr '\n' ' ')"
  elif grep -q 'none of its backends' "$said"; then
    line unsupported "$tool" ''
  elif [ "$(MISE_MINIMUM_RELEASE_AGE=0s mise latest "$tool@$want" 2>/dev/null </dev/null | head -n 1)" = "$want" ]; then
    # Released so lately that mise passes over it, but named in full.
    line ok "$tool" "$want"
  elif grep -q 'ERROR\|cannot be fetched' "$said"; then
    line failed "$tool" "$(tail -c 600 "$said" | tr '\n\t' '  ')"
  else
    versions=$(mise ls-remote "$tool" 2>"$said" </dev/null | tail -n 500 | tr '\n' ' ')
    if [ -n "$versions" ] && ! grep -q 'ERROR\|cannot be fetched' "$said"; then
      line missing "$tool" "$versions"
    else
      line failed "$tool" "$(tail -c 600 "$said" | tr '\n\t' '  ')"
    fi
  fi
done
