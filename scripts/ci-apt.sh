#!/usr/bin/env bash
# Install Debian packages from the files an earlier run downloaded, and download what is missing.
# .github/actions/apt keeps the folder between runs.
set -euo pipefail
folder="${LEGION_APT_CACHE:-$HOME/.cache/legion-apt}"
mirrors_file="${LEGION_APT_MIRRORS:-/etc/apt/apt-mirrors.txt}"
mkdir -p "$folder"
shopt -s nullglob
files=("$folder"/*.deb)
install=(sudo env DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1 apt-get install -y -q --no-install-recommends)
into_folder=(-o "Dir::Cache::archives=$folder" -o Debug::NoLocking=1)
installed() {
  local state
  state="$(dpkg-query -W -f '${db:Status-Status}\n' -- "$@")" && ! grep -qvx installed <<<"$state"
}
# Only root may read these, so that the cache could not be saved.
trap 'sudo rm -rf "$folder/partial" "$folder/lock"' EXIT
# A newer image can lack packages that the older one had. Apt would fetch those one by one and put
# them elsewhere, so that the folder never became complete.
if ((${#files[@]})) && "${install[@]}" --no-download "${into_folder[@]}" "${files[@]}" && installed "$@"; then
  exit 0
fi
retry="$(dirname -- "${BASH_SOURCE[0]}")/retry-fetch.sh"
sh "$retry" -- sudo apt-get update -q
# Versions that the archive no longer has.
sudo apt-get autoclean -q "${into_folder[@]}"

# Download many at a time, each from the next mirror when one is slow: the first of the runners at
# times gives 15 KB/s. What fails here is left to apt, which also checks every file.
fetch() {
  local uri="$1" name="$2" base bases=()
  if [[ "$uri" == mirror+file:* ]]; then
    mapfile -t bases < <(sed -E 's/[[:space:]].*//; s#/*$#/#; /^(#|\/$)/d' "$MIRRORS_FILE")
    uri="${uri#mirror+file:"$MIRRORS_FILE"/}"
  else
    bases=("")
  fi
  for base in "${bases[@]}"; do
    curl -fsSL --connect-timeout 5 --speed-limit 200000 --speed-time 4 -o "$FOLDER/$name.new" "$base$uri" &&
      mv "$FOLDER/$name.new" "$FOLDER/$name" && return
  done
  rm -f "$FOLDER/$name.new"
}
export -f fetch
sudo chown -R "$(id -u):$(id -g)" "$folder"
apt-get install --print-uris -y -qq --no-install-recommends "${into_folder[@]}" "$@" |
  sed -nE "s/^'([^']+)' ([^ ]+\.deb) .*/\1 \2/p" |
  FOLDER="$folder" MIRRORS_FILE="$mirrors_file" xargs -r -n 2 -P 16 bash -c 'fetch "$@"' fetch

sh "$retry" -- sudo apt-get install -y -q --no-install-recommends --download-only "${into_folder[@]}" "$@"
sudo chown -R "$(id -u):$(id -g)" "$folder"
"${install[@]}" "${into_folder[@]}" "$@"
