# Firewall, DNS, certificates, reverse proxies

## Firewall (nftables)

Form: `nft -c -f FILE` needs root, or `unshare -rn nft -c -f FILE` where the system allows it. Then the effect:

- **`accept` is not final, `drop` is.** `accept` ends only this chain; a later chain on the same hook can still drop the
  packet. Read `nft list ruleset`, not only your own table.
- **Load only your own table.** `flush ruleset` also removes the rules of Docker and others. A file loaded with
  `nft -f` is applied whole or not at all; begin it like this and it can be loaded any number of times:

  ```
  add table inet example
  delete table inet example
  table inet example { … }
  ```
- **`input` is what goes to the machine itself, `forward` what goes to containers and VMs behind it.** A published
  Docker port goes through `forward`, so `ufw` and your `input` rules never see it. Bind it to `127.0.0.1`, or filter in
  the chain `DOCKER-USER` with `-m conntrack --ctorigdstport` (the port was already rewritten). Docker's own nftables
  mode (29 and later, still experimental in 2026) has no `DOCKER-USER`: use a table of your own on `forward`.
- **`ip` sees only IPv4; use `inet`.** An `input` chain that drops by default needs `ct state established,related accept`,
  `iif lo accept` and `icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert, nd-router-advert } accept`, or IPv6 stops.
- **`iif` wants the card to exist when the rule is loaded.** For cards that come later (VPN, bridge, VM) use `iifname`.
- **Against forged senders** the rule names the card and all addresses it really has:

  ```
  chain out {
    type filter hook output priority filter; policy accept;
    oifname "eth0" ip  saddr != 192.0.2.10 counter drop
    oifname "eth0" ip6 saddr != { 2001:db8::10, fe80::/10, :: } counter drop
  }
  ```
  Without `fe80::/10` and `::` IPv6 stops. For a VM the rule stands on the host and matches the VM's card with `iifname`.
  If that card is in a bridge, use a table of the family `bridge`: normally `inet` does not see bridged packets. A VM
  that asks for its address by DHCP sends from `0.0.0.0`: allow that to UDP port 67.
- It must still be there after a reboot: which file, which enabled service loads it?

**Try it with two network namespaces**, with the card name and addresses that your rules name. As root in a throwaway
container or VM; without root, where the system allows it, inside `unshare -Urnm` after `mount -t tmpfs tmpfs /run`.

```sh
ip netns add fw; ip netns add peer
ip link add eth0 netns fw type veth peer eth0 netns peer
ip -n fw addr add 192.0.2.10/24 dev eth0;   ip -n fw link set eth0 up
ip -n fw addr add 192.0.2.99/32 dev eth0    # the forged sender, same network, so answers find the way back
ip -n peer addr add 192.0.2.20/24 dev eth0; ip -n peer link set eth0 up
try() { ip netns exec fw ping -c1 -W1 -I "$1" 192.0.2.20 >/dev/null && echo "$1 passes" || echo "$1 dropped"; }
try 192.0.2.10; try 192.0.2.99              # before the rules: both pass, or the test proves nothing
ip netns exec fw nft -f rules.nft
try 192.0.2.10; try 192.0.2.99              # now: passes, dropped
ip netns exec fw nft list ruleset           # and the counter of that rule went up
ip netns del fw; ip netns del peer
```

**Timed undo**, on a machine reached only over the network. It puts back your own table and leaves the others alone:

```sh
t='inet example'
{ echo "add table $t"; echo "delete table $t"; nft list table $t 2>/dev/null || :; } > /root/before.nft
systemd-run --unit=undo --on-active=120 /usr/sbin/nft -f /root/before.nft &&
  nft -f /root/new.nft                      # no undo waiting, no new rules
```

Now open a new ssh connection. Only when that works, as a step of its own: `systemctl stop undo.timer`, and copy the file to
where the boot loads it. Before that, a reboot would lock you out again. For ssh: `sshd -t`, reload, keep the old session
open until a new one works. For netplan: `netplan try` goes back by itself after 120 seconds.

## DNS

- Lower the TTL, wait one old TTL, then move. A name asked for before it existed stays "unknown" for the smaller of
  the SOA record's TTL and its last number: create it first, ask later.
- Ask each of the zone's own servers (`dig +norecurse @NS NAME A`), then a public one.
- Move `AAAA` with `A`. A forgotten one sends a part of the visitors to the old machine.
- A `CNAME` stands alone at its name, so never at the top of the zone. One SPF record per name; two are an error.
- In a zone file a name without the last dot gets the zone added. Raise the serial, run `named-checkzone`.
- With DNSSEC, moving to name servers with other keys: remove the DS record at the registrar and wait out its TTL first.

## Certificates

- They get shorter, down to 47 days in 2029 (dates: `operations`). Renew after two thirds of the lifetime or when the CA
  says so (ARI), never "every 60 days".
- A renewed file is not a served one: reload in a hook (`certbot renew --deploy-hook …`). See what is served:
  `openssl s_client -connect HOST:443 -servername HOST </dev/null 2>/dev/null | openssl x509 -noout -enddate -ext subjectAltName`
- Serve `fullchain.pem`, not `cert.pem`. Browsers often hide this fault; `curl -sSI https://HOST` shows it.
- Try with the CA's staging address. Let's Encrypt (2026): 5 failed checks per name and hour, 5 certificates for the
  same names in 7 days. A container that keeps its certificates in no volume runs into this.
- HTTP-01 needs port 80 from outside, also over IPv6 if the name has an `AAAA`, and gives no wildcards; those need DNS-01.
- Since 2026 Let's Encrypt certificates do not serve as client certificates.

## Reverse proxy

- nginx: `proxy_pass http://app;` passes the path on as it is, `proxy_pass http://app/;` cuts off the part that
  `location` matched. Try an address below the first level.
- nginx: one `add_header` or `proxy_set_header` in an inner block switches off all of the outer blocks. Look at the
  headers of each `location`; add `always` so that error answers have them too.
- nginx sends its own upstream name as `Host`: set `Host`, `X-Forwarded-For`, `X-Forwarded-Proto`. The first proxy
  overwrites `X-Forwarded-For` with `$remote_addr`; `$proxy_add_x_forwarded_for` keeps what a visitor made up.
- nginx looks up a container's name once, at the start. A container made again with a new address is a 502 until a
  reload, and with a name it cannot find nginx does not start. Way out: `resolver` with `server NAME resolve;` in an
  `upstream` that has a `zone` (free since 1.27.3).
- `nginx -t` opens the certificate files and looks up the names too: in a sandbox give it a throwaway certificate.
- WebSocket: `Upgrade` and `Connection` headers, `proxy_http_version 1.1` before 1.29.7, and a longer
  `proxy_read_timeout`: 60 silent seconds end it. Event streams: `proxy_buffering off`. An upload over 1 MB gets a 413
  until you set `client_max_body_size`.
- Apache: in `ProxyPass` both addresses end with `/`, or neither. Reload with `apachectl graceful`.
- Caddy: keep its data folder in a volume. Behind another proxy set `trusted_proxies`.

Sources (December 2026): manpages.debian.org (nft), wiki.nftables.org (Atomic rule replacement), docs.docker.com/engine/network, RFC 1034, 2308, 7208, nginx.org/en/docs,
httpd.apache.org/docs/2.4/mod/mod_proxy.html, netplan.readthedocs.io, letsencrypt.org/docs/rate-limits, caddyserver.com/docs
