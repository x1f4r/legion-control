#!/usr/bin/env bash
# Run scripts/legion-e2e.mjs on Linux or macOS against a far node behind a real sshd.
#
#   scripts/legion-e2e-unix.sh <legion binary> [arguments of legion-e2e.mjs]
#
# For machines that are thrown away afterwards, such as those of GitHub: it starts an sshd with
# sudo, adds to ~/.ssh/config, and fleet.install puts legion in ~/.local/bin.
#
# The sshd is a second one of the system's own, on a loopback port with a configuration, host key
# and authorized_keys made here, so nothing about the machine's own ssh setup matters and nothing
# listens beyond 127.0.0.1. The far node is this same account: a second user would need a home, a
# shell and, on macOS, directory services and SSH group membership set up first, while what makes a
# node a node is its LEGION_HOME, which sshd's SetEnv gives every session, the gated key's included.
# Its `~` is the account's real home, so fleet.install lands in ~/.local/bin as it would anywhere
# else; the near node lives under the work directory and is told its LEGION_HOME by the driver.
set -euo pipefail
[[ $# -ge 1 ]] || { echo "Usage: $0 <legion binary> [arguments of legion-e2e.mjs]" >&2; exit 2; }
[[ ${GITHUB_ACTIONS:-} == true || ${LEGION_E2E_THROWAWAY:-} == 1 ]] || {
  echo 'This changes the machine it runs on. Set LEGION_E2E_THROWAWAY=1 where nobody minds.' >&2
  exit 1
}
binary=$1
shift
cd "$(dirname -- "${BASH_SOURCE[0]}")/.."
# legion refuses to be started through a directory that others may write to.
umask 022
e2e="${E2E_DIR:-${RUNNER_TEMP:-/tmp}/legion-e2e}"
keys="$e2e/ssh"
far_home="$e2e/far"
far_bin="$HOME/.local/bin/legion"
mkdir -p "$keys" "$far_home"
chmod 700 "$e2e" "$keys"

# What there is to read when it fails: both audit logs, the doctor's answers, every call the driver
# made, and sshd's log. None of it is key material, and the check below makes sure.
gather() {
  local -r status=$?
  [[ $status -ne 0 ]] || return 0
  local -r out="$e2e/work/artifacts"
  mkdir -p "$out"
  sudo cat "$e2e/sshd.log" | cat > "$out/sshd.log" || true
  if grep -rIl -e 'PRIVATE KEY' "$out"; then
    echo 'A private key ended up among what the failure left, so none of it is kept.' >&2
    rm -rf "$out"
  fi
}
trap gather EXIT

sh scripts/ci-sshd.sh
for key in host far gate; do
  ssh-keygen -q -t ed25519 -N '' -C "legion-e2e-$key" -f "$keys/$key"
done
# The gated key may only ever start `legion gate`, with the binary where fleet.install will put it;
# the driver checks that fleet.install agrees. `--home` is explicit because `legion gate` ignores
# the LEGION_HOME of the session's environment.
{
  cat "$keys/far.pub"
  printf "command=\"'%s' gate --as e2e:gate --home '%s'\",restrict %s\n" "$far_bin" "$far_home" "$(cat "$keys/gate.pub")"
} > "$keys/authorized_keys"
chmod 600 "$keys/authorized_keys"
cat > "$keys/sshd_config" <<EOF
ListenAddress 127.0.0.1
Port 2222
HostKey $keys/host
PidFile $keys/sshd.pid
AuthorizedKeysFile $keys/authorized_keys
AllowUsers $(id -un)
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin no
UsePAM yes
SetEnv LEGION_HOME=$far_home
Subsystem sftp internal-sftp
LogLevel VERBOSE
EOF
if sudo /usr/sbin/sshd -G -f /dev/null -o PerSourcePenalties=no >/dev/null 2>&1; then
  echo 'PerSourcePenalties no' >> "$keys/sshd_config"
fi
if [[ $(uname) == Linux ]]; then sudo mkdir -p /run/sshd; fi
sudo /usr/sbin/sshd -t -f "$keys/sshd_config"
sudo /usr/sbin/sshd -f "$keys/sshd_config" -E "$e2e/sshd.log"
printf '[127.0.0.1]:2222 %s\n' "$(cut -d' ' -f1,2 "$keys/host.pub")" > "$keys/known_hosts"
mkdir -p ~/.ssh
chmod 700 ~/.ssh
cat >> ~/.ssh/config <<EOF
Host legion-e2e-far legion-e2e-gate
  HostName 127.0.0.1
  Port 2222
  User $(id -un)
  IdentitiesOnly yes
  UserKnownHostsFile $keys/known_hosts
  StrictHostKeyChecking yes
Host legion-e2e-far
  IdentityFile $keys/far
Host legion-e2e-gate
  IdentityFile $keys/gate
EOF
chmod 600 ~/.ssh/config
# shellcheck disable=SC2016 # The far side's shell expands it.
ssh -T -o BatchMode=yes legion-e2e-far 'printf "far session: LEGION_HOME=%s\n" "$LEGION_HOME"'

node scripts/legion-e2e.mjs \
  --bin "$binary" \
  --work "$e2e/work" \
  --far legion-e2e-far \
  --gate legion-e2e-gate \
  --far-home "$far_home" \
  --far-bin "$far_bin" \
  --far-auth-keys "$keys/authorized_keys" \
  --far-host-key "$keys/host.pub" \
  --far-port 2222 \
  "$@"
