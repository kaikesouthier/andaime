# VM images, cloud-init, Terraform, Ansible, NixOS

## Disk images

- An overlay names its base and the base's format: `qemu-img create -f qcow2 -b base.qcow2 -F qcow2 disk.qcow2`. After
  that the base never changes and never moves, or every overlay on it breaks: a version in its name, mode 0444.
- Never use `qemu-img` to change the disk of a running VM, and do not copy that disk as a file: take the snapshot
  through the hypervisor.
- Growing has three steps: the image, the partition (`growpart /dev/vda 1`), the file system (`resize2fs` or
  `xfs_growfs`). Cloud-init does the last two for the root disk at boot, but not on LVM. `df -h` in the guest tells, `lsblk` does not.
- An image that many VMs start from carries no identity. Before you save it: `cloud-init clean --logs --machine-id`,
  remove `/etc/ssh/ssh_host_*`, `/var/lib/systemd/random-seed`, keys in `authorized_keys`, shell history. Two VMs with
  the same machine ID can get the same DHCP address.
- Without cloud-init nothing may make new ssh host keys, and `sshd` then does not start: `ssh-keygen -A` at the first
  boot.
- Check the checksum of a downloaded image against the maker's list, and stop when it differs.

Proof: start two copies at the same time. Compare `/etc/machine-id`, `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub`
and the address: all three differ. Log in, reboot, log in again. For a try-out that writes nothing into the image:

```sh
qemu-system-x86_64 -m 1024 -nographic -snapshot -drive file=image.qcow2,if=virtio,format=qcow2 \
  -nic user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:2222-:22
```

Add `-enable-kvm` where `/dev/kvm` exists. Without it a boot takes minutes: give the test a longer limit, do not call it
broken.

## cloud-init

- The first line is exactly `#cloud-config`. Check with `cloud-init schema -c user-data.yaml`.
- Most of it runs once for each instance ID. Changed user data does nothing on a machine that is already set up: make a
  new machine, or on a test machine `cloud-init clean --reboot`. With NoCloud, a new `instance-id` in `meta-data`.
- `runcmd` goes on after a command that failed. Put steps that build on each other into one script with `set -eu`.
- The end: `cloud-init status --wait --long`. 0 is good, 1 is a crash, 2 is finished with errors on the way (since
  23.4). Read those errors; do not count 2 as success without a look.
- Programs on the machine can often read user data at the provider's metadata address. No lasting secrets in it: a token
  that works once, or a secret the machine fetches with its own identity.

## Terraform and OpenTofu

- Read the plan for `must be replaced`, `forces replacement` and `destroy`. For a disk, a database or an address that is
  data or a name lost. Put these lines into the report.
- A renamed resource is one destroyed and one made, unless a `moved` block says it is the same.
- `count` over a list: taking out the first entry moves all others. Use `for_each` with names that stay.
- `prevent_destroy = true` on what holds data. It does not help when the whole block is deleted: the rule goes with it.
- State and plan files hold passwords in plain text, also those marked `sensitive`: not in the repository, and with a lock
  where several people work. `.terraform.lock.hcl` does belong in the repository; if it was made on another system,
  `terraform providers lock -platform=linux_amd64 …`.
- Without access to the provider: `terraform fmt -check`, `terraform init -backend=false`, `terraform validate`. That is a
  form check. With access: `plan -out=FILE`, then apply that file. A plan right after it is empty
  (`-detailed-exitcode`: 0 nothing to do, 1 error, 2 changes). `apply` only when the task says so.

## Ansible

- A second run says `changed=0`. `command` and `shell` always say changed: give them `creates:` or `changed_when:`, or
  use the module for that job.
- **The lost restart.** Handlers run at the end. If a later task fails they do not run, and the next run sees no change
  and does not call them either: the service keeps its old settings. Use `force_handlers: true`, or
  `meta: flush_handlers` right after the settings.
- `mode: "0644"` in quotes. `mode: 644` sets other rights.
- `validate:` for files that can lock you out: `/usr/sbin/visudo -cf %s`, `/usr/sbin/sshd -t -f %s`.
- `--check --diff` skips `command` and `shell` without `creates:` or `removes:`, so tasks that need their result fail there or say something wrong.
- `no_log: true` on tasks with secrets, also because of `--diff`.

## NixOS

- In a flake inside a Git repository Nix sees only files Git knows. "No such file" for a file you just made: `git add` it.
- `nixos-rebuild build`, then `test` (active, but gone after a reboot), then `switch`. Back: `switch --rollback`. It brings
  back programs and settings, not data. In a sandbox: `nix flake check`, `nixos-rebuild build-vm`.
- Every text in the configuration lands in the store, which all local users can read. Give the path of a secret file
  that comes from outside the store, as a string and not as a Nix path: a Nix path copies the file in.
- `system.stateVersion` is the version the machine was first installed with. An upgrade does not raise it.

Sources (read in December 2026): qemu.org/docs/master/tools/qemu-img.html, systemd.io/BUILDING_IMAGES,
docs.cloud-init.io/en/latest, developer.hashicorp.com/terraform, docs.ansible.com, nixos.org/manual/nixos/stable
