# Installs Yarn 1, which mise does not have, into $MISE_DATA_DIR. Runs in a container of its own
# as: <version> <SHA-256>. Prints what install.sh prints.
set -u
archive=$MISE_DATA_DIR/yarn.tgz
curl --proto '=https' --tlsv1.2 --fail --silent --show-error --location --retry 3 --max-time 300 \
  --output "$archive" "https://registry.npmjs.org/yarn/-/yarn-$1.tgz" || exit 1
echo "$2  $archive" | sha256sum --check --quiet >&2 || exit 1
tar --extract --gzip --file "$archive" --directory "$MISE_DATA_DIR" --strip-components 1 --no-same-owner || exit 1
rm "$archive"
chmod 0755 "$MISE_DATA_DIR/bin/yarn" "$MISE_DATA_DIR/bin/yarnpkg"
printf 'bin\t%s\nenv\t{}\n' "$MISE_DATA_DIR/bin"
