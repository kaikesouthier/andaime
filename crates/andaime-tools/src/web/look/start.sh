# Runs the agent's own server for `look` and says on a line of its own when something listens on
# its port, or that it stopped. It stays until it is killed: the browser is ended before it.
port=@PORT@
export PORT="$port"
/bin/bash -c @START@ </dev/null &
server=$!
stopped=
while :; do
  for host in 127.0.0.1 ::1; do
    if (exec 3<>"/dev/tcp/$host/$port") 2>/dev/null; then
      printf '\n%s up %s %s\n' '@MARK@' "$host" "$port"
      break 2
    fi
  done
  # A command that ended well may have left its server in the background: keep looking for it.
  if [ -z "$stopped" ] && ! kill -0 "$server" 2>/dev/null; then
    wait "$server"
    stopped=$?
    if [ "$stopped" -ne 0 ]; then break; fi
  fi
  sleep 0.2
done
if [ -z "$stopped" ]; then
  wait "$server"
  stopped=$?
fi
if [ "$stopped" -ne 0 ]; then printf '\n%s exit %s\n' '@MARK@' "$stopped"; fi
exec sleep infinity
