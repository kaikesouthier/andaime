#!/bin/bash
# A search service of Andaime's own: SearXNG on the controller's machine, for the agents' `web_search`.
# It answers on this machine only (127.0.0.1:8888) and keeps nothing. Run it as root; run it again to
# update. Then set `searxng_url = "http://127.0.0.1:8888"` under `[search]` and restart the controller.
#
# SearXNG (AGPL-3.0) is taken as it is from https://github.com/searxng/searxng, as a program beside Andaime.
set -euo pipefail
[ "$(id -u)" = 0 ] || { echo "run it as root" >&2; exit 1; }
HOME_DIR=/opt/searxng; SRC=$HOME_DIR/src; ETC=/etc/searxng; PORT=${PORT:-8888}
id searxng >/dev/null 2>&1 || useradd --system --home-dir $HOME_DIR --shell /usr/sbin/nologin searxng
install -d -o searxng -g searxng $HOME_DIR; install -d $ETC
missing=(); for p in git python3-venv python3-dev; do dpkg -s $p >/dev/null 2>&1 || missing+=($p); done
[ ${#missing[@]} = 0 ] || { apt-get -qq update; apt-get -qq install -y --no-install-recommends "${missing[@]}" >/dev/null; }
as() { runuser -u searxng -- env HOME=$HOME_DIR "$@"; }
if [ -d $SRC/.git ]; then as git -C $SRC pull -q --ff-only; else as git clone -q --depth 1 https://github.com/searxng/searxng $SRC; fi
[ -x $HOME_DIR/venv/bin/python ] || as python3 -m venv $HOME_DIR/venv
as $HOME_DIR/venv/bin/pip install -q --no-cache-dir -U pip setuptools wheel pyyaml msgspec typing_extensions
as bash -c "cd $SRC && $HOME_DIR/venv/bin/pip install -q --no-cache-dir --use-pep517 --no-build-isolation -e ."
if [ ! -f $ETC/settings.yml ]; then
  umask 027
  cat > $ETC/settings.yml <<Y
use_default_settings: true
general: { instance_name: search, debug: false, enable_metrics: false }
search: { safe_search: 0, formats: [html, json], default_lang: auto }
server: { bind_address: "127.0.0.1", port: $PORT, secret_key: "$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')", limiter: false, image_proxy: false, public_instance: false }
outgoing: { request_timeout: 5.0, max_request_timeout: 10.0 }
engines:
  - { name: mojeek, disabled: false }
  - { name: brave, disabled: false }
  - { name: startpage, disabled: false }
  - { name: github, disabled: false }
Y
  chgrp searxng $ETC/settings.yml
fi
cat > /etc/systemd/system/searxng.service <<U
[Unit]
Description=SearXNG, the search service of Andaime's agents
After=network-online.target
Wants=network-online.target
[Service]
User=searxng
Environment=SEARXNG_SETTINGS_PATH=$ETC/settings.yml
WorkingDirectory=$SRC
ExecStart=$HOME_DIR/venv/bin/python searx/webapp.py
Restart=always
RestartSec=5
MemoryMax=600M
CPUWeight=40
NoNewPrivileges=yes
ProtectSystem=strict
ProtectHome=yes
PrivateTmp=yes
PrivateDevices=yes
ReadWritePaths=$HOME_DIR
[Install]
WantedBy=multi-user.target
U
systemctl daemon-reload; systemctl enable -q searxng; systemctl restart searxng
for _ in $(seq 40); do curl -fsS -m 2 -o /dev/null "http://127.0.0.1:$PORT/healthz" 2>/dev/null && { echo "searxng answers on 127.0.0.1:$PORT"; exit 0; }; sleep 0.5; done
journalctl -u searxng -n 15 --no-pager >&2; exit 1
