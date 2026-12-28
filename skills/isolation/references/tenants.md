# Several customers on one host

## Small VMs
- Start Firecracker through its `jailer`: one user number, one network namespace and one cgroup per VM. Without it, a hole in the VM program lands in an account that can reach the other VMs.
- Firecracker filters no network traffic. That is your job on the host, see below.
- The guest writes as much as it likes to its serial console, and that ends in a file or in memory of the host. Send it to a file with a fixed maximum or to `/dev/null`. The boot argument that switches it off does not help: the guest can switch it on again.
- Never mount a guest's disk on the host, not even read-only: the file system in it was built by a stranger, and the host's kernel would parse it. Look into it from a throwaway VM (`guestfish --ro -a disk.img`).
- A snapshot that is started twice gives both VMs the same random numbers, keys and ids. Take it before any secret exists. After the start renew host keys, machine-id and hostname, and give the guest fresh randomness (VMGenID).
- If tenants who do not know each other run code on one host, check: `/sys/devices/system/cpu/smt/active` is 0, `/sys/kernel/mm/ksm/run` is 0 or 2, `/proc/swaps` lists no plain disk. If the hosts are not part of the task, change nothing and name the state in the report.

## Network rules
Three things that are missed most:
1. Traffic to the host itself runs through `input`, not through `forward`. Rules in `forward` alone leave ssh, the control panel and databases of the host open to every guest.
2. Two guests on one bridge talk below the IP layer, where rules in `ip`, `ip6` and `inet` tables do not see them (unless `br_netfilter` is loaded, and do not count on that). Give each tenant its own bridge or namespace, or set `bridge link set dev tap7 isolated on`.
3. IPv6. A guest has a link-local address without any setup. Write each rule for both families, or switch IPv6 off for the guest and prove it.

```
table inet guests {
  set closed4 { type ipv4_addr; flags interval; elements = {
    0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16,
    172.16.0.0/12, 192.168.0.0/16, 198.18.0.0/15, 224.0.0.0/3 } }
  set closed6 { type ipv6_addr; flags interval; elements = {
    ::1/128, 64:ff9b::/96, fc00::/7, fe80::/10, ff00::/8 } }
  chain to_host {
    type filter hook input priority filter; policy accept;
    iifname "tap*" ct state established,related accept
    iifname "tap*" icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert } accept
    iifname "tap*" counter drop
  }
  chain through {
    type filter hook forward priority filter; policy accept;
    iifname "tap7" ip saddr != 10.7.0.2 counter drop    # one per guest, also for ip6: no false sender
    iifname "tap*" oifname "tap*" counter drop
    iifname "tap*" ip daddr @closed4 counter drop
    iifname "tap*" ip6 daddr @closed6 counter drop
  }
}
```
- `tap*` fits guests that are routed one by one. If the taps hang on a bridge, these chains see the name of the bridge, so write that one.
- Add your own public addresses to the sets: panel, storage, hypervisors, backup. Private ranges alone do not cover them.
- If the host serves DHCP or DNS to guests, accept exactly those ports before the drop.
- `drop` is final in nftables; `accept` is not, a later chain can still drop. So these drops hold beside other tables. Load with `nft -c -f file` first, then look at the counters while the probe runs: a drop rule with 0 packets was never tested.
- An allow list by name belongs in a proxy: it looks the name up, checks the address against the sets, connects to that same address, and does it again for each redirect. An open DNS server is an exit too, since a question can carry data.
- Limit new connections and bandwidth per guest, or one guest fills the line for all.

## Disks
- A new disk must read as zeros. LVM clears only the first 4 KiB of a normal new volume; a thin pool clears blocks when its `zero` flag is on (`lvs -o lv_name,zero`). Switching it on later does not clear blocks given out before.
- `blkdiscard` alone does not promise zeros. `blkdiscard -z` writes them.
- Overwriting a file does not reach snapshots, backups or the spare area of an SSD. What works: every tenant's disk is encrypted with its own key from the first byte, and wiping means destroying every copy of that key. Data that once lay there unencrypted is not covered (NIST SP 800-88 Rev. 2, 2025).

## Deleting a tenant
Order: stop the guest, check that no process with its user number runs, take away network and names, destroy key and volume, and only then free the numbers.
- Each step may run twice without an error, because the first run can break off in the middle. Test it: kill the deletion after each step and start it again.
- Numbers come back. The next tenant with the old user number owns every file that was left (`find / -xdev -uid 20017`). The next one with the old IP address gets the traffic of DNS names that still point there and every firewall exception made for it.
- Backups, snapshots and logs live longer. Write down for how long, and say the same to the customer.

## Proof with two tenants
On a test host, never beside customers: some tries fill the machine. Create A and B through the product itself, not by hand. In B start listeners (TCP and UDP) and write a marker to the disk. As root in A:

| Try | Control |
|---|---|
| B's address, IPv4 and IPv6, link-local too (`ping ff02::1%eth0`) | a machine that may reach B gets an answer |
| every address of the host, ports 22 and those of the panel | the port answers from the admin network |
| 169.254.169.254 and `fd00:ec2::254` | the host itself gets an answer, if it is a cloud machine |
| send with B's address as sender, watch `tcpdump` in B | with A's own address the packet leaves A |
| delete B, create C, on C: `grep -c MARKER /dev/vda /dev/vdb` | the same command finds it in B before |
| fill CPU, disk and line in A, measure B's answer time | B's time while A is idle |

Sources: github.com/firecracker-microvm/firecracker/tree/main/docs (prod-host-setup, snapshotting), libguestfs.org/guestfs-security.1.html, netfilter.org/projects/nftables/manpage.html, docs.kernel.org/networking/bridge.html, man7.org (bridge, lvmthin, lvcreate, blkdiscard), csrc.nist.gov/pubs/sp/800/88/r2/final.
