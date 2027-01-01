#!/usr/bin/env bash
#
# End-to-end Android emulator test for Share to Legion, over real SSH and two loopback nodes.
#
#   ./apps/legion-app/e2e-android-share.sh
#   ./apps/legion-app/e2e-android-share.sh --node-ref HEAD
#   ./apps/legion-app/e2e-android-share.sh --shots-dir ./shots
#   ./apps/legion-app/e2e-android-share.sh --skip-tablet
#   ./apps/legion-app/e2e-android-share.sh --keep-running
#
# The same harness as e2e-android.sh: a release `legion` built from `--node-ref` (default `HEAD`)
# in a cache checkout, two throwaway loopback nodes (`tower` and `pi`) in a mutual SSH fleet, and a
# WebView-debuggable x86_64 build on the headless `legion-test` image, driven over `adb forward` and
# the Chrome DevTools Protocol. Shares arrive the way they do from other apps: `am start` at the
# share target for text, links and a single MediaStore file, and the debug-only ShareTestActivity
# for several files, a streamed source and a withdrawn grant.
#
# Each node runs with its own `HOME` inside the run directory, so `~/Downloads` on the "machines" is
# a throwaway folder; the script checks that before anything is sent. Never touches ~/.ssh, the
# system sshd, ~/.legion, ~/.config/legion, the real ~/Downloads, or /tmp.
#
set -euo pipefail

HERE="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd -- "$HERE/../.." && pwd -P)"
CACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/legion-app"

NODE_REF="${LEGION_E2E_NODE_REF:-HEAD}"
SHOTS_DIR="${LEGION_E2E_SHOTS_DIR:-$CACHE_DIR/e2e-share-shots}"
PHONE_AVD="${LEGION_E2E_PHONE_AVD:-legion-test}"
TABLET_AVD="${LEGION_E2E_TABLET_AVD:-legion-tablet}"
SKIP_TABLET=0
KEEP_RUNNING=0

APP_ID="com.x1f4r.legion.debug"
export LEGION_APP_ID="$APP_ID"

die() { printf '\nERROR: %s\n' "$1" >&2; exit 1; }
say() { printf '%s\n' "$1"; }

while [[ $# -gt 0 ]]; do
	case "$1" in
		--node-ref)
			[ $# -ge 2 ] || die "--node-ref requires a value."
			NODE_REF="$2"
			shift 2
			;;
		--node-ref=*)
			NODE_REF="${1#--node-ref=}"
			shift
			;;
		--shots-dir)
			[ $# -ge 2 ] || die "--shots-dir requires a value."
			SHOTS_DIR="$2"
			shift 2
			;;
		--shots-dir=*)
			SHOTS_DIR="${1#--shots-dir=}"
			shift
			;;
		--skip-tablet)
			SKIP_TABLET=1
			shift
			;;
		--keep-running)
			KEEP_RUNNING=1
			shift
			;;
		-h|--help)
			awk 'NR>1 && /^#/ { sub(/^# ?/, ""); print; next } NR>1 { exit }' "${BASH_SOURCE[0]}"
			exit 0
			;;
		*)
			die "unknown option: $1"
			;;
	esac
done

# ---------------------------------------------------------------------------
# Toolchain
# ---------------------------------------------------------------------------

for _tool in cargo git node npm ssh ssh-keygen; do
	command -v "$_tool" >/dev/null 2>&1 || die "$_tool is not on PATH."
done
cargo tauri --version >/dev/null 2>&1 || die "cargo-tauri is not installed or not on PATH."

SSHD_BIN=""
for _cand in /usr/sbin/sshd /usr/bin/sshd /sbin/sshd; do
	if [ -x "$_cand" ]; then
		SSHD_BIN="$_cand"
		break
	fi
done
[ -n "$SSHD_BIN" ] || SSHD_BIN="$(command -v sshd || true)"
[ -n "$SSHD_BIN" ] || die "sshd not found. Install OpenSSH server to run the loopback SSH test."

if [ -z "${JAVA_HOME:-}" ]; then
	if [ -d "/usr/lib/jvm/java-21-openjdk" ]; then
		export JAVA_HOME="/usr/lib/jvm/java-21-openjdk"
	elif [ -d "/Library/Java/JavaVirtualMachines/temurin-21.jdk/Contents/Home" ]; then
		export JAVA_HOME="/Library/Java/JavaVirtualMachines/temurin-21.jdk/Contents/Home"
	fi
fi
[ -n "${JAVA_HOME:-}" ] && [ -x "$JAVA_HOME/bin/java" ] || die "JAVA_HOME must point to JDK 21."

SDK_DIR="${ANDROID_SDK_ROOT:-${ANDROID_HOME:-}}"
if [ -z "$SDK_DIR" ] && [ -d "$HOME/Android/Sdk" ]; then
	SDK_DIR="$HOME/Android/Sdk"
fi
[ -n "$SDK_DIR" ] && [ -d "$SDK_DIR" ] || die "Android SDK not found. Set ANDROID_HOME or ANDROID_SDK_ROOT."
export ANDROID_HOME="$SDK_DIR"
export ANDROID_SDK_ROOT="$SDK_DIR"

if [ -z "${NDK_HOME:-}" ] && [ -z "${ANDROID_NDK_HOME:-}" ]; then
	NDK_LATEST="$(find "$SDK_DIR/ndk" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | sort -V | tail -n 1 || true)"
	[ -n "$NDK_LATEST" ] || die "Android NDK not found under $SDK_DIR/ndk."
	export NDK_HOME="$NDK_LATEST"
	export ANDROID_NDK_HOME="$NDK_LATEST"
else
	export NDK_HOME="${NDK_HOME:-$ANDROID_NDK_HOME}"
	export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$NDK_HOME}"
fi

for _dir in "$JAVA_HOME/bin" "$SDK_DIR/platform-tools" "$SDK_DIR/emulator"; do
	case ":$PATH:" in
		*":$_dir:"*) ;;
		*) [ -d "$_dir" ] && export PATH="$_dir:$PATH" ;;
	esac
done
unset _dir _cand _tool

# ---------------------------------------------------------------------------
# Cleanup
# ---------------------------------------------------------------------------

RUN_DIR=""
SSHD_A_PIDFILE=""
SSHD_B_PIDFILE=""
STARTED_PHONE=0
STARTED_TABLET=0

stop_pidfile() {
	local pidfile="$1"
	if [ -n "$pidfile" ] && [ -f "$pidfile" ]; then
		local pid
		pid="$(tr -d '[:space:]' < "$pidfile" || true)"
		if [ -n "$pid" ]; then
			pkill -KILL -P "$pid" 2>/dev/null || true
			kill -TERM "$pid" 2>/dev/null || true
			wait "$pid" 2>/dev/null || true
		fi
		rm -f "$pidfile"
	fi
}

cleanup() {
	local rc=$?
	stop_pidfile "$SSHD_A_PIDFILE"
	stop_pidfile "$SSHD_B_PIDFILE"
	if [ "$KEEP_RUNNING" -eq 0 ]; then
		if [ "$STARTED_TABLET" -eq 1 ]; then
			"$HERE/emulator.sh" --avd "$TABLET_AVD" stop >/dev/null 2>&1 || true
		fi
		if [ "$STARTED_PHONE" -eq 1 ]; then
			"$HERE/emulator.sh" --avd "$PHONE_AVD" stop >/dev/null 2>&1 || true
		fi
	fi
	if [ -n "$RUN_DIR" ] && [ -d "$RUN_DIR" ]; then
		rm -rf "$RUN_DIR"
	fi
	exit "$rc"
}
trap cleanup EXIT INT TERM

# ---------------------------------------------------------------------------
# Release legion binary from NODE_REF in ~/.cache, playwright-core, debug x86_64 APK
# ---------------------------------------------------------------------------

# Legion refuses to put a binary that others can change, or whose folder they can change, into a
# forced command, and Ubuntu makes new files and folders writable for the group.
umask 022
mkdir -p "$CACHE_DIR" "$SHOTS_DIR"
NODE_SRC="$CACHE_DIR/e2e-node-src"
NODE_TARGET="$CACHE_DIR/e2e-node-target"

say "Preparing legion node binary from $NODE_REF"
if [ ! -d "$NODE_SRC/.git" ]; then
	git clone --no-checkout "$REPO_ROOT" "$NODE_SRC" >/dev/null
fi
git -C "$NODE_SRC" fetch --force "$REPO_ROOT" "$NODE_REF" >/dev/null
git -C "$NODE_SRC" checkout --detach --force FETCH_HEAD >/dev/null
CARGO_TARGET_DIR="$NODE_TARGET" cargo build \
	--manifest-path "$NODE_SRC/Cargo.toml" \
	--release \
	-p legion-cli \
	--locked
LEGION_BIN="$NODE_TARGET/release/legion"
[ -x "$LEGION_BIN" ] || die "expected built legion binary at $LEGION_BIN"

if [ ! -d "$REPO_ROOT/apps/ui/test/node_modules/playwright-core" ]; then
	say "Installing playwright-core in apps/ui/test"
	( cd "$REPO_ROOT/apps/ui/test" && npm ci --no-audit --no-fund )
fi

say "Building WebView-debuggable x86_64 APK (with the debug-only share helper)"
( cd "$HERE" && cargo tauri android build --debug --apk --target x86_64 --features test-upload-paths )
DEBUG_APK="$HERE/src-tauri/gen/android/app/build/outputs/apk/universal/debug/app-universal-debug.apk"
if [ ! -f "$DEBUG_APK" ]; then
	DEBUG_APK="$(find "$HERE/src-tauri/gen/android/app/build/outputs/apk" -path '*/debug/*.apk' -type f | sort | head -n 1 || true)"
fi
[ -n "$DEBUG_APK" ] && [ -f "$DEBUG_APK" ] || die "no debug APK found after cargo tauri android build --debug"

# ---------------------------------------------------------------------------
# Two throwaway nodes (tower + pi), each with its own HOME, in a mutual SSH fleet on 127.0.0.1
# ---------------------------------------------------------------------------

RUN_DIR="$(mktemp -d "$CACHE_DIR/e2e-share-run-XXXXXX")"
chmod 700 "$RUN_DIR"

NODE_A_HOME="$RUN_DIR/node-a"
NODE_B_HOME="$RUN_DIR/node-b"
USER_A_HOME="$RUN_DIR/home-a"
USER_B_HOME="$RUN_DIR/home-b"
AUTH_KEYS_A="$RUN_DIR/authorized_keys_a"
AUTH_KEYS_B="$RUN_DIR/authorized_keys_b"
FLEET_AUTH_KEYS_A="$RUN_DIR/fleet_authorized_keys_a"
FLEET_AUTH_KEYS_B="$RUN_DIR/fleet_authorized_keys_b"
HOST_KEY_A="$RUN_DIR/host_a_ed25519"
HOST_KEY_B="$RUN_DIR/host_b_ed25519"
FLEET_KEY="$RUN_DIR/fleet_ed25519"
PROBE_KEY="$RUN_DIR/probe_ed25519"
FLEET_KNOWN_HOSTS="$RUN_DIR/fleet_known_hosts"
FLEET_SSH_CFG="$RUN_DIR/fleet_ssh_config"
SSHD_A_CFG="$RUN_DIR/sshd_a_config"
SSHD_B_CFG="$RUN_DIR/sshd_b_config"
SSHD_A_LOG="$RUN_DIR/sshd_a.log"
SSHD_B_LOG="$RUN_DIR/sshd_b.log"
SSHD_A_PIDFILE="$RUN_DIR/sshd_a.pid"
SSHD_B_PIDFILE="$RUN_DIR/sshd_b.pid"

# No Downloads folder yet: the first share must create it.
mkdir -p "$NODE_A_HOME" "$NODE_B_HOME" "$USER_A_HOME/projects" "$USER_A_HOME/Videos" "$USER_B_HOME/projects"
printf 'home of tower\n' > "$USER_A_HOME/.legion-e2e-home"
printf 'home of pi\n' > "$USER_B_HOME/.legion-e2e-home"

ssh-keygen -q -t ed25519 -N '' -C 'legion-e2e-host-a' -f "$HOST_KEY_A"
ssh-keygen -q -t ed25519 -N '' -C 'legion-e2e-host-b' -f "$HOST_KEY_B"
ssh-keygen -q -t ed25519 -N '' -C 'legion-e2e-fleet' -f "$FLEET_KEY"
ssh-keygen -q -t ed25519 -N '' -C 'legion-e2e-probe' -f "$PROBE_KEY"

: > "$AUTH_KEYS_A"
: > "$AUTH_KEYS_B"
chmod 600 "$AUTH_KEYS_A" "$AUTH_KEYS_B"

FLEET_PUB="$(cat "$FLEET_KEY.pub")"
PROBE_PUB="$(cat "$PROBE_KEY.pub")"
write_fleet_auth_key() {
	local out="$1"
	local node_home="$2"
	local user_home="$3"
	local dispatch
	dispatch="$RUN_DIR/fleet-dispatch-$(basename "$node_home").sh"
	cat > "$dispatch" <<EOF
#!/usr/bin/env sh
set -eu
export LEGION_HOME="$node_home"
export HOME="$user_home"
case "\${SSH_ORIGINAL_COMMAND:-}" in
	"legion rpc") exec "$LEGION_BIN" rpc ;;
	"legion stream") exec "$LEGION_BIN" stream ;;
	*) printf 'unexpected fleet command: %s\n' "\${SSH_ORIGINAL_COMMAND:-}" >&2; exit 2 ;;
esac
EOF
	chmod 700 "$dispatch"
	{
		printf 'command="%s",restrict %s\n' "$dispatch" "$FLEET_PUB"
		# Prints the HOME a session gets, so the run can prove `~` is the throwaway folder.
		printf 'command="printenv HOME",restrict %s\n' "$PROBE_PUB"
	} > "$out"
	chmod 600 "$out"
}
write_fleet_auth_key "$FLEET_AUTH_KEYS_A" "$NODE_A_HOME" "$USER_A_HOME"
write_fleet_auth_key "$FLEET_AUTH_KEYS_B" "$NODE_B_HOME" "$USER_B_HOME"

read -r PORT_A PORT_B <<< "$(node -e '
const net = require("node:net");
const s1 = net.createServer();
const s2 = net.createServer();
s1.listen(0, "127.0.0.1", () => {
  s2.listen(0, "127.0.0.1", () => {
    console.log(s1.address().port, s2.address().port);
    s2.close(() => s1.close());
  });
});
')"

CURRENT_USER="$(id -un)"

{
	printf '[127.0.0.1]:%s %s\n' "$PORT_A" "$(cat "$HOST_KEY_A.pub")"
	printf '[127.0.0.1]:%s %s\n' "$PORT_B" "$(cat "$HOST_KEY_B.pub")"
} > "$FLEET_KNOWN_HOSTS"
chmod 600 "$FLEET_KNOWN_HOSTS"

write_ssh_host() {
	local name="$1"
	local port="$2"
	cat <<EOF
Host $name
  HostName 127.0.0.1
  Port $port
  User $CURRENT_USER
  IdentityFile $FLEET_KEY
  IdentitiesOnly yes
  UserKnownHostsFile $FLEET_KNOWN_HOSTS
  StrictHostKeyChecking yes
  BatchMode yes
  ConnectTimeout 3

EOF
}
{
	write_ssh_host tower "$PORT_A"
	write_ssh_host pi "$PORT_B"
} > "$FLEET_SSH_CFG"
chmod 600 "$FLEET_SSH_CFG"

HOME="$USER_A_HOME" LEGION_HOME="$NODE_A_HOME" "$LEGION_BIN" init --name tower >/dev/null
HOME="$USER_B_HOME" LEGION_HOME="$NODE_B_HOME" "$LEGION_BIN" init --name pi >/dev/null

# `editor` is confined to ~/projects, for the "defaults inside its folder" and P2 checks.
write_policy() {
	local home="$1"
	cat > "$home/config/policy.toml" <<'EOF'
[roles.observer]
allow = ["effect:read"]

[roles.editor]
allow = ["effect:read", "effect:write"]
paths = ["~/projects/**"]
EOF
}
write_policy "$NODE_A_HOME"
write_policy "$NODE_B_HOME"

write_devices() {
	local home="$1"
	local port="$2"
	local auth_keys="$3"
	local host_key="$4"
	cat >> "$home/config/node.toml" <<EOF

[devices]
hosts = ["127.0.0.1", "10.0.2.2"]
port = $port
user = "$CURRENT_USER"
authorized_keys = "$auth_keys"
host_keys = ["$host_key.pub"]
EOF
}
write_devices "$NODE_A_HOME" "$PORT_A" "$AUTH_KEYS_A" "$HOST_KEY_A"
write_devices "$NODE_B_HOME" "$PORT_B" "$AUTH_KEYS_B" "$HOST_KEY_B"

cat > "$NODE_A_HOME/config/fleet.toml" <<EOF
[machines.pi]
[[machines.pi.systems]]
name = "linux"
command = ["ssh", "-F", "$FLEET_SSH_CFG", "pi", "legion", "rpc"]
EOF

cat > "$NODE_B_HOME/config/fleet.toml" <<EOF
[machines.tower]
[[machines.tower.systems]]
name = "linux"
command = ["ssh", "-F", "$FLEET_SSH_CFG", "tower", "legion", "rpc"]
EOF

PENALTIES_LINE=""
if "$SSHD_BIN" -T -f /dev/null -o PerSourcePenalties=no -h "$HOST_KEY_A" >/dev/null 2>&1; then
	PENALTIES_LINE="PerSourcePenalties no"
fi

write_sshd_cfg() {
	local cfg="$1"
	local port="$2"
	local host_key="$3"
	local auth_keys="$4"
	local fleet_auth_keys="$5"
	local node_home="$6"
	local user_home="$7"
	cat > "$cfg" <<EOF
ListenAddress 127.0.0.1
Port $port
HostKey "$host_key"
AuthorizedKeysFile $auth_keys $fleet_auth_keys
PidFile none
UsePAM no
StrictModes no
PubkeyAuthentication yes
PasswordAuthentication no
KbdInteractiveAuthentication no
$PENALTIES_LINE
AllowUsers "$CURRENT_USER"
SetEnv "LEGION_HOME=$node_home" "HOME=$user_home"
LogLevel VERBOSE
EOF
}
write_sshd_cfg "$SSHD_A_CFG" "$PORT_A" "$HOST_KEY_A" "$AUTH_KEYS_A" "$FLEET_AUTH_KEYS_A" "$NODE_A_HOME" "$USER_A_HOME"
write_sshd_cfg "$SSHD_B_CFG" "$PORT_B" "$HOST_KEY_B" "$AUTH_KEYS_B" "$FLEET_AUTH_KEYS_B" "$NODE_B_HOME" "$USER_B_HOME"

start_sshd() {
	local name="$1"
	local cfg="$2"
	local log="$3"
	local port="$4"
	local pidfile="$5"
	say "Starting throwaway sshd for $name on 127.0.0.1:$port"
	"$SSHD_BIN" -D -e -f "$cfg" -E "$log" </dev/null >/dev/null 2>&1 &
	local pid=$!
	printf '%s\n' "$pid" > "$pidfile"
	for _i in $(seq 1 50); do
		kill -0 "$pid" 2>/dev/null || { cat "$log" >&2 || true; die "throwaway sshd for $name exited early"; }
		if node -e '
const net = require("node:net");
const s = net.connect(Number(process.argv[1]), "127.0.0.1");
s.on("connect", () => { s.destroy(); process.exit(0); });
s.on("error", () => process.exit(1));
' "$port" 2>/dev/null; then
			return 0
		fi
		sleep 0.1
	done
	die "timed out waiting for throwaway sshd ($name) on 127.0.0.1:$port"
}

start_sshd tower "$SSHD_A_CFG" "$SSHD_A_LOG" "$PORT_A" "$SSHD_A_PIDFILE"
start_sshd pi "$SSHD_B_CFG" "$SSHD_B_LOG" "$PORT_B" "$SSHD_B_PIDFILE"

# Every session must see the throwaway HOME, or a share to ~/Downloads would land in the real one.
check_session_home() {
	local name="$1"
	local want="$2"
	local got
	got="$(ssh -F "$FLEET_SSH_CFG" -i "$PROBE_KEY" "$name" 2>/dev/null | tr -d '\r' || true)"
	[ "$got" = "$want" ] || die "sessions on $name see HOME='$got', expected '$want'; refusing to send anything"
}
check_session_home tower "$USER_A_HOME"
check_session_home pi "$USER_B_HOME"

verify_fleet_ping() {
	local from_name="$1"
	local from_home="$2"
	local from_user_home="$3"
	local peer_name="$4"
	local out
	out="$(HOME="$from_user_home" LEGION_HOME="$from_home" "$LEGION_BIN" fleet.ping --json 2>&1 || true)"
	if ! printf '%s' "$out" | node -e '
const fs = require("node:fs");
const data = JSON.parse(fs.readFileSync(0, "utf8"));
const ok = Array.isArray(data.results) && data.results.some((r) => r.machine === process.argv[1] && r.reachable === true);
process.exit(ok ? 0 : 1);
' "$peer_name" 2>/dev/null; then
		printf 'fleet.ping from %s output:\n%s\n' "$from_name" "$out" >&2
		die "$from_name failed to ping $peer_name over the loopback SSH fleet"
	fi
}
verify_fleet_ping tower "$NODE_A_HOME" "$USER_A_HOME" pi
verify_fleet_ping pi "$NODE_B_HOME" "$USER_B_HOME" tower
say "Verified the loopback fleet between tower ($PORT_A) and pi ($PORT_B); both see their throwaway HOME"

# A short video on tower for the "share while a video plays" and picture-in-picture checks.
if command -v ffmpeg >/dev/null 2>&1; then
	ffmpeg -loglevel error -f lavfi -i "testsrc=size=320x240:rate=15" -t 30 -pix_fmt yuv420p \
		-c:v libx264 -movflags +faststart "$USER_A_HOME/Videos/clip.mp4" 2>/dev/null \
		|| ffmpeg -loglevel error -f lavfi -i "testsrc=size=320x240:rate=15" -t 30 \
			-c:v mpeg4 "$USER_A_HOME/Videos/clip.mp4" \
		|| say "Could not make a test video; the video checks will be skipped"
fi

# ---------------------------------------------------------------------------
# Run on an emulator image
# ---------------------------------------------------------------------------

serial_for_avd() {
	local avd="$1"
	local serial name
	while IFS= read -r serial; do
		[ -n "$serial" ] || continue
		name="$(adb -s "$serial" emu avd name 2>/dev/null | tr -d '\r' | head -n 1 || true)"
		if [ "$name" = "$avd" ]; then
			printf '%s\n' "$serial"
			return 0
		fi
	done < <(adb devices | awk 'NR>1 && $1 ~ /^emulator-/ && $2 == "device" { print $1 }')
	return 1
}

run_on_avd() {
	local avd="$1"
	local mode="$2"
	local serial

	say "Booting emulator '$avd' for the $mode share suite"
	"$HERE/emulator.sh" --avd "$avd" start
	serial="$(serial_for_avd "$avd")"
	[ -n "$serial" ] || die "could not find adb serial for AVD '$avd'"

	adb -s "$serial" uninstall "$APP_ID" >/dev/null 2>&1 || true
	"$HERE/emulator.sh" --avd "$avd" install "$DEBUG_APK"
	adb -s "$serial" shell pm clear "$APP_ID" >/dev/null
	adb -s "$serial" shell "run-as '$APP_ID' touch allow-loopback-endpoints"
	adb -s "$serial" shell pm grant "$APP_ID" android.permission.ACCESS_LOCAL_NETWORK >/dev/null 2>&1 || true
	adb -s "$serial" shell pm grant "$APP_ID" android.permission.POST_NOTIFICATIONS >/dev/null 2>&1 || true
	# Shares are pressed on screen, so the screen must stay on and unlocked for the whole run.
	adb -s "$serial" shell svc power stayon true >/dev/null 2>&1 || true
	adb -s "$serial" shell settings put system screen_off_timeout 1800000 >/dev/null 2>&1 || true
	adb -s "$serial" shell locksettings set-disabled true >/dev/null 2>&1 || true
	adb -s "$serial" shell input keyevent KEYCODE_WAKEUP >/dev/null 2>&1 || true
	adb -s "$serial" shell input keyevent KEYCODE_MENU >/dev/null 2>&1 || true
	adb -s "$serial" shell wm dismiss-keyguard >/dev/null 2>&1 || true
	adb -s "$serial" shell settings put system font_scale 1.0 >/dev/null 2>&1 || true
	adb -s "$serial" shell cmd uimode night no >/dev/null 2>&1 || true
	"$HERE/emulator.sh" --avd "$avd" launch

	E2E_ADB_SERIAL="$serial" \
	E2E_SHOTS_DIR="$SHOTS_DIR" \
	E2E_RUN_DIR="$RUN_DIR" \
	E2E_LEGION_BIN="$LEGION_BIN" \
	E2E_SSHD_BIN="$SSHD_BIN" \
	E2E_NODE_A_HOME="$NODE_A_HOME" \
	E2E_USER_A_HOME="$USER_A_HOME" \
	E2E_PORT_A="$PORT_A" \
	E2E_SSHD_A_CFG="$SSHD_A_CFG" \
	E2E_SSHD_A_LOG="$SSHD_A_LOG" \
	E2E_SSHD_A_PIDFILE="$SSHD_A_PIDFILE" \
	E2E_NODE_B_HOME="$NODE_B_HOME" \
	E2E_USER_B_HOME="$USER_B_HOME" \
	E2E_PORT_B="$PORT_B" \
	E2E_SSHD_B_CFG="$SSHD_B_CFG" \
	E2E_SSHD_B_LOG="$SSHD_B_LOG" \
	E2E_SSHD_B_PIDFILE="$SSHD_B_PIDFILE" \
	E2E_MODE="$mode" \
	node "$HERE/e2e-android-share-driver.mjs"
}

STARTED_PHONE=1
run_on_avd "$PHONE_AVD" phone
if [ "$KEEP_RUNNING" -eq 0 ]; then
	"$HERE/emulator.sh" --avd "$PHONE_AVD" stop
	STARTED_PHONE=0
fi

if [ "$SKIP_TABLET" -eq 0 ]; then
	STARTED_TABLET=1
	run_on_avd "$TABLET_AVD" tablet
	if [ "$KEEP_RUNNING" -eq 0 ]; then
		"$HERE/emulator.sh" --avd "$TABLET_AVD" stop
		STARTED_TABLET=0
	fi
fi

say ""
say "Share to Legion emulator suite passed. Screenshots saved in: $SHOTS_DIR"
