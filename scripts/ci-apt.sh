#!/usr/bin/env bash
# Install Debian packages from the files an earlier run downloaded, and download what is missing.
# .github/actions/apt keeps the folder between runs. A container downloads everything, and needs only
# curl for that.
set -euo pipefail
root=(sudo)
((EUID)) || root=()
folder="${LEGION_APT_CACHE:-$HOME/.cache/legion-apt}"
mirrors_file="${LEGION_APT_MIRRORS:-/etc/apt/apt-mirrors.txt}"
mkdir -p "$folder"
shopt -s nullglob
files=("$folder"/*.deb)
install=("${root[@]}" env DEBIAN_FRONTEND=noninteractive NEEDRESTART_SUSPEND=1 apt-get install -y -q --no-install-recommends)
into_folder=(-o "Dir::Cache::archives=$folder" -o Debug::NoLocking=1)
installed() {
  local state
  state="$(dpkg-query -W -f '${db:Status-Status}\n' -- "$@")" && ! grep -qvx installed <<<"$state"
}
# Only root may read these, so that the cache could not be saved.
trap '"${root[@]}" rm -rf "$folder/partial" "$folder/lock"' EXIT
# A newer image can lack packages that the older one had. Apt would fetch those one by one and put
# them elsewhere, so that the folder never became complete.
if ((${#files[@]})) && "${install[@]}" --no-download "${into_folder[@]}" "${files[@]}" && installed "$@"; then
  exit 0
fi
retry="$(dirname -- "${BASH_SOURCE[0]}")/retry-fetch.sh"
sh "$retry" -- "${root[@]}" apt-get update -q
# Versions that the archive no longer has.
"${root[@]}" apt-get autoclean -q "${into_folder[@]}"

# Download many at a time, each from the next mirror when one is slow: the first of the runners at
# times gives 15 KB/s. What fails here is left to apt, which also checks every file.
fetch() {
  local uri="$1" name="$2" base bases=()
  if [[ "$uri" == mirror+file:* ]]; then
    mapfile -t bases < <(sed -E 's/[[:space:]].*//; s#/*$#/#; /^(#|\/$)/d' "$MIRRORS_FILE")
    uri="${uri#mirror+file:"$MIRRORS_FILE"/}"
  elif [[ "$uri" =~ ^(http://(archive|security)\.ubuntu\.com/)(.*) ]]; then
    # The copy next to the runners has both, which a container's list of sources does not name.
    bases=(http://azure.archive.ubuntu.com/ "${BASH_REMATCH[1]}")
    uri="${BASH_REMATCH[3]}"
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
"${root[@]}" chown -R "$(id -u):$(id -g)" "$folder"
apt-get install --print-uris -y -qq --no-install-recommends "${into_folder[@]}" "$@" |
  sed -nE "s/^'([^']+)' ([^ ]+\.deb) .*/\1 \2/p" |
  FOLDER="$folder" MIRRORS_FILE="$mirrors_file" xargs -r -n 2 -P 16 bash -c 'fetch "$@"' fetch

sh "$retry" -- "${root[@]}" apt-get install -y -q --no-install-recommends --download-only "${into_folder[@]}" "$@"
"${root[@]}" chown -R "$(id -u):$(id -g)" "$folder"
"${install[@]}" "${into_folder[@]}" "$@"
