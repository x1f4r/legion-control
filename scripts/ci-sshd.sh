#!/bin/sh
# Make sure a Linux CI runner has an sshd that tests can start for themselves. The package would
# start its own on every interface; policy-rc.d keeps that one down.
set -eu
if [ -x /usr/sbin/sshd ] || command -v sshd >/dev/null 2>&1; then exit 0; fi
cd "$(dirname -- "$0")/.."
printf '#!/bin/sh\nexit 101\n' | sudo tee /usr/sbin/policy-rc.d >/dev/null
sudo chmod 755 /usr/sbin/policy-rc.d
sh scripts/retry-fetch.sh -- sudo apt-get update -q
sh scripts/retry-fetch.sh -- sudo apt-get install -y -q --no-install-recommends openssh-server
sudo rm -f /usr/sbin/policy-rc.d
