#!/usr/bin/env bash
# Install Debian packages from the files an earlier run downloaded, and download what is missing.
# .github/actions/apt keeps the folder between runs.
set -euo pipefail
folder="${LEGION_APT_CACHE:-$HOME/.cache/legion-apt}"
mkdir -p "$folder"
shopt -s nullglob
files=("$folder"/*.deb)
install=(sudo env DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1 apt-get install -y -q --no-install-recommends)
installed() {
  local state
  state="$(dpkg-query -W -f '${db:Status-Status}\n' -- "$@")" && ! grep -qvx installed <<<"$state"
}
if ((${#files[@]})) && "${install[@]}" "${files[@]}" && installed "$@"; then
  exit 0
fi
retry="$(dirname -- "${BASH_SOURCE[0]}")/retry-fetch.sh"
sh "$retry" -- sudo apt-get update -q
sh "$retry" -- sudo apt-get install -y -q --no-install-recommends --download-only \
  -o Dir::Cache::archives="$folder" "$@"
sudo chown -R "$(id -u):$(id -g)" "$folder"
sudo rm -rf "$folder/partial" "$folder/lock"
"${install[@]}" -o Dir::Cache::archives="$folder" -o Debug::NoLocking=1 "$@"
sudo rm -rf "$folder/partial" "$folder/lock"
