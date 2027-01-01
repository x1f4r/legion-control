# shellcheck shell=bash
# An ssh server on tower and a client on laptop, as the ssh cases need them. Both use nothing of the
# ssh settings of the host, so the figures are those of ssh itself.

# The client, for `on laptop`: every call opens a connection, and with SHARED goes over one that is open.
SSH=(ssh -F .ssh/config)
SHARED=(-o ControlPath=.ssh/shared)

ssh_setup() {
  local server home="$B/home"
  server="$(command -v sshd || echo /usr/sbin/sshd)"
  if [[ ! -x "$server" ]] || ! command -v ssh >/dev/null; then die "this case needs the OpenSSH client and server"; fi
  ssh-keygen -q -t ed25519 -N '' -C bench -f "$B/ssh/host" <<<y >/dev/null
  on laptop mkdir -p -m 700 .ssh
  on tower mkdir -p -m 700 .ssh
  on laptop rm -f .ssh/id
  on laptop ssh-keygen -q -t ed25519 -N '' -C bench -f .ssh/id
  install -m 600 -o "$BENCH_UID" -g "$BENCH_GID" "$home/laptop/.ssh/id.pub" "$home/tower/.ssh/authorized_keys"
  echo "tower $(cat "$B/ssh/host.pub")" >"$home/laptop/.ssh/known_hosts"
  cat >"$home/laptop/.ssh/config" <<CONFIG
Host tower
  User me
  IdentityFile .ssh/id
  IdentitiesOnly yes
  UserKnownHostsFile .ssh/known_hosts
  BatchMode yes
  ConnectTimeout 20
CONFIG
  chown "$BENCH_UID:$BENCH_GID" "$home/laptop/.ssh"/*
  cat >"$B/ssh/config" <<CONFIG
Port 22
HostKey $B/ssh/host
PidFile none
AuthorizedKeysFile .ssh/authorized_keys
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
MaxStartups 100
Subsystem sftp internal-sftp
CONFIG
  # Newer servers hold back an address that connects as often as a case does.
  if "$server" -G -f "$B/ssh/config" -o PerSourcePenalties=no >/dev/null 2>&1; then echo 'PerSourcePenalties no' >>"$B/ssh/config"; fi
  start_root tower sshd "$server" -D -e -f "$B/ssh/config"
  wait_tcp laptop tower 22
}

# Open the connection that SHARED uses.
ssh_share() {
  on laptop "${SSH[@]}" "${SHARED[@]}" -o ControlMaster=yes -o ControlPersist=yes -f -N tower </dev/null >/dev/null 2>&1
  on laptop "${SSH[@]}" "${SHARED[@]}" -O check tower 2>/dev/null || die "the shared ssh connection did not open"
}

# Not where only the web gets out: tower cannot be reached at all.
ssh_profiles() { [[ "$WAY" != web ]]; }
