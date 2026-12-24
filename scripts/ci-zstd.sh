#!/bin/sh
# Has the cache action pack compiled crates at half the size, for the rest of the job.
#
# Every library holds its metadata a second time, next to the file that is only that, but farther
# back than zstd looks by default. The action offers no say in how it packs. It has tar run `zstdmt`,
# or `zstd` on Windows, from the PATH. 128 MB is as far back as zstd reads again without an option.
set -eu
dir=$RUNNER_TEMP/zstd
# Once is enough, and a second time would find itself. Without zstd the action uses gzip.
if [ -e "$dir" ] || ! real=$(command -v zstd); then exit 0; fi
mkdir -p "$dir"
printf '#!/bin/sh\nexec "%s" --long=27 "$@"\n' "$real" > "$dir/zstd"
printf '#!/bin/sh\nexec "%s" -T0 --long=27 "$@"\n' "$real" > "$dir/zstdmt"
chmod +x "$dir/zstd" "$dir/zstdmt"
echo "$dir" >> "$GITHUB_PATH"
