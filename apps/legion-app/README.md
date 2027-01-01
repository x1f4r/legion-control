# Legion app (`apps/legion-app`)

`apps/legion-app` is the Tauri 2 native shell for Legion on Android, iOS, iPadOS, macOS, Windows
and Linux ([design](../../docs/legion/platforms.md)). It ships the static frontend from `apps/ui`
directly (no npm or bundler step) and connects to Legion nodes through `crates/legion-link` behind
an internal `Backend` trait.

## What the app does

- **Pairing and SSH transport:** On every platform, the app enrols with a node from a single-use
  `legion pair` invite (by camera, as an image on a desktop, or as pasted text), generates an Ed25519
  device key on first use, and keeps its configuration (`LinkConfig`, active node, and node
  metadata) in `legion-app.json` inside the platform app data directory.
- **Desktop local pipe:** On Linux, macOS and Windows, if a `legion` binary is present on an
  absolute `PATH` entry or in a standard user/system install location, the app resolves its
  canonical path, runs that exact executable over a local `legion rpc` pipe without pairing, and
  displays the resolved path under This device while still allowing additional SSH nodes to be
  paired.
- **Streaming, failover, and reconnect:** Tool calls stream live output over Tauri IPC channels
  with caller-scoped cancellation. Machine calls always name their target machine; only door-level
  discovery reads may omit `on` and fall back to another directly paired node when a request never
  left this device (`details.sent == false`), caching an expiring in-memory relay preference hint
  without persisting or changing any machine target. On mobile resume from background, Tauri's
  native `WindowEvent::Resumed` (`tauri://resumed`, plus `tauri://suspended` -> `tauri://focus` on
  iOS inactive returns) triggers loopback listener probing in Rust and session invalidation +
  refresh in the interface even when the web view never saw `visibilityState === 'hidden'`, with
  DOM `visibilitychange` kept as a second trigger. Rust also sets every pooled session aside at
  that moment, before the interface can ask for anything, so no request after a resume rides a
  connection opened before the suspend. The interface's invalidation that follows closes only the
  sessions nothing is using; reads already running finish on theirs, which are closed once idle.
- **State safety, revocation, and unpairing:** If `legion-app.json` is damaged or written by a
  newer schema version, the app enters repair mode, refuses writes, and offers an explicit repair
  action that moves the file aside to `legion-app.json.damaged-<timestamp>` without deleting it. If
  a node revokes the device (`legion device.remove`), the app shows a calm error with a direct path
  back to pairing. Unpairing forgets the node locally and prints the `legion device.remove` command
  to revoke the key on the node as well.

Its Rust crate (`apps/legion-app/src-tauri`) is its own Cargo workspace with its own `Cargo.lock`,
excluded from the root workspace so building the `legion` node binary never pulls in a web view.
The crate enforces `unsafe_code = "forbid"`.

## Prerequisites

- Rust `1.100.0` (matching the repository's `rust-toolchain.toml`)
- `tauri-cli` `2.12.6`:
  ```sh
  cargo install tauri-cli --version =2.12.6 --locked
  ```
- **Linux desktop builds:** `webkit2gtk-4.1`, `gtk3`, `libayatana-appindicator`, `librsvg`,
  `xdotool`, `patchelf`, `openssl`, `file`, `curl`, GStreamer base/good plugins (for WebKitGTK
  in-app WebM video decoding), and a C toolchain (plus `xvfb` and `dbus-x11` for headless smoke
  checks).
- **Android builds:** JDK 21 (`JAVA_HOME`), Android SDK (`ANDROID_HOME`) with `platform-tools`,
  `platforms;android-37.0`, `build-tools;37.0.0`, `ndk;30.0.16248370` (`NDK_HOME`), and the four
  Rust Android targets (`aarch64-linux-android`, `x86_64-linux-android`,
  `armv7-linux-androideabi`, `i686-linux-android`).
- **iOS and iPadOS builds:** macOS with Xcode (and an iOS Simulator runtime installed) and the Rust
  targets `aarch64-apple-ios` and `aarch64-apple-ios-sim`.
- **macOS desktop builds:** macOS with Xcode or Xcode Command Line Tools.
- **Windows desktop builds:** Windows with MSVC Build Tools ("Desktop development with C++") and
  the WebView2 runtime.

## Frontend staging and shell seams

### Staging `apps/ui`

`src-tauri/build.rs` copies everything in `apps/ui/` except `design/`, `test/`, and dotfiles into
`apps/legion-app/dist/` before Tauri embeds it. `apps/legion-app/dist/.gitkeep` is tracked in git
(and preserved by `build.rs`) so `tauri-cli` finds `frontendDist` (`../dist`) on a clean checkout
before `build.rs` runs. If `apps/ui/index.html` is not present yet, `build.rs` writes a minimal
placeholder page and emits a Cargo warning.

### Startup ready marker (`ready`)

Every platform registers a `ready` command. Once the interface has mounted and painted its first
frame, it calls `invoke("ready")`. The Rust side logs one fixed line — `legion-app: interface ready` —
to stdout (and Android logcat under tag `legion-app`). In debug builds only, when
`LEGION_APP_READY_FILE` is set in the environment, it also writes that line to the given file path.
Release builds ignore all debug/test environment switches and signal readiness solely through the
fixed log line.

### QR invite scanning (`scan_invite`)

`scan_invite` returns a tagged JSON object (`mode`):

- **Android:** `{ "mode": "scanned", "content": "<invite>" }`. The Rust command checks and
  requests camera permission, runs `tauri-plugin-barcode-scanner` natively, and returns the trimmed
  QR payload (or a structured `AppError` with `denied`, `cancelled`, `invalid_args`, or `failed`).
- **iOS and iPadOS:** the same answer, from Legion's own scanner (`ScannerController.swift`), which
  asks for the camera, has a Cancel button and keeps working beside another app on an iPad.
  `tauri-plugin-barcode-scanner` is not used there: it has no button to leave with.
- **Desktop:** With a camera, the interface shows its picture (`apps/ui/views/scan.js`) and hands
  grey frames to `scan_invite_frame`, which finds the code with `rqrr`. Nothing leaves the process.
  Without one, `scan_invite` opens a native PNG or JPEG file picker and returns
  `{ "mode": "scanned", "content": "<invite>" }`. Confirm the pairing target.
  You can also paste an invite or use the local `legion rpc` pipe.

### Platform behaviour notes

- **Android safe areas, bridge, and back navigation:** On Android 17, `MainActivity.kt` enables
  edge-to-edge layout and observes `WindowInsetsCompat` (`systemBars() | displayCutout()`) on
  `window.decorView` without replacing the WebView's own insets listener. Insets, device model, and
  the local-network runtime permission flow use an origin-restricted `WebViewCompat`
  `WebMessageListener` and document-start script scoped to `http://tauri.localhost` and
  `https://tauri.localhost`. Debug builds carry `.debug` as their `applicationIdSuffix` so they can
  coexist with a signed release install without sharing app data. System back walks the web view
  history before exiting.
- **Android theme, start and bars:** The splash screen and the first window draw the mark on the
  theme's own ground (`drawable/launch_background`, `values*/colors.xml`), and a cover with the same
  picture stays over the web view until the page calls `__LEGION_ANDROID__.ready()` and has drawn.
  The theme chosen in Appearance is kept by `AppTheme` and given to Android, so the next start is
  already in it. The bridge reports what the page draws under the status and navigation bars, and
  their icons follow that. A new text size or keyboard reaches the page where it is; a new display
  size starts the activity again. The page of an ended activity is destroyed with it.
- **Icons:** Android's icons are vector drawables in `gen/android/app/src/main/res`
  (`ic_launcher_foreground`, `ic_launcher_monochrome`, `ic_notification`, `ic_splash`).
  `node scripts/ios-icons.mjs` draws the iOS ones. Both follow `apps/ui/icons/legion.svg`.
- **iOS and iPadOS safe areas, theme and back gesture:** The web view loads with `viewport-fit=cover`
  so CSS `env(safe-area-inset-*)` clears the Dynamic Island/notch and home indicator on iPhone and
  status/home bars on iPad. `ImmersiveBridge.swift` gives the window the theme chosen in Appearance,
  so the keyboard, sheets and status bar follow it, and turns the status bar light over a picture on
  black. The launch screen can only follow the system. Both iPhone and
  iPad are supported (`TARGETED_DEVICE_FAMILY = "1,2"`, deployment target iOS 15.0, all four
  orientations on iPad). The page's text follows the text size in iOS's settings, from 80 % to
  200 %. The interface's own edge swipe goes back, so `wry`'s back gesture stays off.
- **Calls between Rust and Swift:** `src/ios_bridge.rs` sends JSON messages to
  `gen/apple/Sources/legion-app/NativeBridge.swift` and gets answers and events back: picking,
  sharing and showing files, files from other apps, notifications, background time, the network
  and the scanner. The `unsafe` C functions live in `crates/legion-os/src/ios_bridge.rs`. The web
  view has no access to this path. Run `xcodegen generate` in `gen/apple` after changing
  `project.yml` or adding a Swift file (create the ignored folders `Externals` and `assets` first).
- **Backup exclusion:** Android excludes all app data in `data_extraction_rules.xml` (`allowBackup=false`).
  On iOS and macOS, `AppStore` marks both the app data directory (on startup) and the state file
  (on every atomic save) with the `com.apple.metadata:com_apple_backup_excludeItem` extended
  attribute via `rustix::fs::setxattr` (safe Rust, no `unsafe`), which sets Apple Foundation's
  `NSURLIsExcludedFromBackupKey` to `true` so pairing keys stay out of iCloud, iTunes and Time
  Machine backups.
- **Desktop window and single instance:** Desktop builds default to `1080x740` (above the `820px`
  wide-layout breakpoint) with a `360x540` minimum and register `tauri-plugin-single-instance` so
  a second launch focuses the existing main window. `window.rs` remembers place, size, zoom and the
  theme for the frame in `window.json`, and keeps the window hidden until it has all of them, so it
  opens without a flash. On macOS the title bar lies over the page, and `menu.rs` fills the menu bar.
- **Files from the system:** files dropped on the window or the Dock icon, opened with Legion or
  passed as arguments go to the share screen that Android's share sheet uses
  (`transfers/desktop_share.rs`). `windows/send-to.nsh` adds the "Send to" entry on Windows.
- **WebView isolation and Content Security Policy:** `tauri.conf.json` enforces `default-src 'none'`,
  restricts scripts, styles and images to `'self'` plus `tauri:` (needed for Apple `WKWebView`
  custom-scheme assets), opens `img-src` and `media-src` only to `http://127.0.0.1:*` across all
  platforms (including `tauri.android.conf.json` on Android), sets `connect-src` to Tauri's IPC
  endpoints, and adds `form-action 'none'; base-uri 'none'; frame-ancestors 'none'`. `lib.rs`
  attaches `on_navigation` to allow only the bundled app origin and denies all `on_new_window`
  requests.
- **Content addresses (`content_url`), status (`content_status`), and revocation (`content_revoke`):**
  - All platforms (Linux, macOS, Windows, iOS/iPadOS, and Android) mount `legion-content` lazily on
    `http://127.0.0.1:<ephemeral-port>` (deciding liveness from both Legion's own accept-task state
    and a short loopback proof-of-ownership probe using a per-listener 256-bit secret that is never
    logged or placed in any URL — run on mobile resume and before minting once the last verified
    proof is older than 2 seconds, returning generic `404` without the secret, counting as
    unauthenticated under connection limits, and always binding a fresh OS-chosen port on failure;
    capped at 32 simultaneous connections with a 5-second header-read timeout, a 2-second header
    timeout for unauthenticated connections, `Connection: close` on `404` and guard rejections,
    eviction of the oldest unauthenticated connection before refusing a new one at the cap,
    exponential accept-error backoff, mobile resume recovery, and stopping 60 seconds after no live
    tickets or active streams remain), validate `Host` and `Origin` through `HostOriginGuard`
    (`tauri://localhost` on Linux/macOS/iOS; `http://tauri.localhost` and `https://tauri.localhost`
    on Windows and Android; never `null`), and set `Cross-Origin-Resource-Policy: cross-origin`.
  - On Android, `res/xml/network_security_config.xml` denies cleartext traffic globally
    (`cleartextTrafficPermitted="false"`) and permits cleartext strictly for `127.0.0.1`, so
    WebView streams and seeks arbitrarily large media with flat memory while keeping cleartext
    blocked for every other host. Because any Android app can connect to `127.0.0.1` and send any
    `Host` and `Origin`, `HostOriginGuard` protects against browsers only; against other apps the
    ticket is the only barrier, which is why it is 256 bits, hashed at rest, scoped to one holder,
    machine and path, and revoked via `content_revoke(url)` as soon as the viewer closes, switches
    files, or tears down a media element.
  - `content_status(url)` exposes redacted per-ticket HTTP status, response `Content-Type`,
    mid-stream failure state, and ticket liveness (recorded strictly after ticket lookup succeeds)
    so the viewer distinguishes transport, server, and permission errors from genuine codec
    failures.
  - Tickets also expire after 15 minutes idle / 6 hours max, and are revoked immediately on
    `unpair`, `repair_store`, `accept_identity_change`, and app exit.
- **Background transfer queue (`transfers/*`) and what survives what:**
  - Shared Rust queue (`concurrency = 2`, 64 KiB streaming buffers, serialized monotonic
    persistence in `<app_data_dir>/transfers/queue.json`, partial resume by byte offset, progress
    stall timeouts, BLAKE3 verification via `fs.hash` for downloads and `Link::open_put` with
    `fs.stat` non-overwrite naming for uploads, optional Wi-Fi-only rule for transfers >= 50 MB,
    default off). Downloads sanitize file names against Windows/POSIX/Unicode rules, place without
    overwriting, derive MIME on-device from pure ASCII-alphanumeric extensions, allow direct
    opening ONLY for an explicit data-type allow-list (raster pictures, audio, video, PDF, plain
    text, and macro-free documents — never HTML, SVG, XML, archives, scripts, shortcuts,
    installers, or unknown types; offering Show in folder instead), remove all partial, saved,
    MediaStore, and cache files on cancel, and write Mark-of-the-Web (`:Zone.Identifier`) on
    Windows and `com.apple.quarantine` on macOS.
    Uploads accept only session-scoped opaque handles minted by the native file picker; pre-selected
    local paths exist only behind the debug compile-time flag `test-upload-paths`.
  - **Android:** `TransferForegroundService` (`foregroundServiceType="dataSync"`,
    `stopWithTask="false"`, `exported="false"`) bridged to Rust over an owner-only (`0o600`,
    256-bit random token) Unix domain socket `<app_data_dir>/transfers/bridge.sock`. Survives app
    switching, screen lock, swiping Legion from Recents (re-binding native plugins when
    `MainActivity` recreates), and transient network outages; persists to disk and resumes from
    partial files on next launch after `force-stop`, OOM, or reboot. Detaches foreground state
    while paused to preserve Android 15+'s 6-hour rolling `dataSync` quota and handles `onTimeout`
    cleanly by pausing active jobs and posting a tap-to-resume notification. Downloads save to
    `Downloads/Legion` via `MediaStore.Downloads`; uploads use `ACTION_OPEN_DOCUMENT` with
    persistable read grants released on completion/failure/cancel/pruning; "Open in another app"
    stages into `cache/open-externally/` (pruned by count, age and size) behind a non-exported
    `FileProvider` and always launches through `Intent.createChooser`.
  - **Desktop (Linux, macOS, Windows):** downloads land in the user's Downloads folder, uploads use
    the native file dialog (`rfd`), "Open in another app" uses `open`. Closing the window while the
    queue is active hides the window, sends a system notification, and exits automatically once no
    active transfers remain. Ended transfers and jobs are announced while another window has
    focus; quitting outright asks for confirmation first.
  - **iOS and iPadOS:** keeps moving for as long as iOS lets an app run after it left the screen
    (`beginBackgroundTask`, about half a minute), then pauses, and resumes on return (also
    probing/recovering the loopback content listener). Notifications say what ended meanwhile.
    Downloads go to `Documents/Downloads` in Apple Files (`UIFileSharingEnabled` and
    `LSSupportsOpeningDocumentsInPlace`). Uploads come from the photo library or Files, and files
    other apps share come through `CFBundleDocumentTypes`; both are copied below `transfers/` in
    the app's data and deleted once sent, because iOS takes access to the original back. "Open in
    another app" opens the share sheet. `state().transfer_capabilities` reports
    `background: false`, `pauses_in_background: true` and every `can_*` as `true`.

## Building

### Rust checks (host)

```sh
cargo fmt --manifest-path apps/legion-app/src-tauri/Cargo.toml -- --check
cargo clippy --manifest-path apps/legion-app/src-tauri/Cargo.toml --all-targets --locked -- -D warnings
cargo test --manifest-path apps/legion-app/src-tauri/Cargo.toml --locked
```

### Linux desktop (`.deb`, `.AppImage`, and Arch `PKGBUILD`)

To build portable `.deb` and `.AppImage` bundles linked against Ubuntu 22.04's glibc 2.35 baseline
(matching CI so they run on Debian 12/13, Ubuntu 22.04/24.04/26.04, and Arch):

```sh
bash scripts/build-linux-app-bundles.sh
```

To build directly against the host libraries instead:

```sh
cd apps/legion-app
cargo tauri build --bundles deb,appimage
```

Bundles land in `apps/legion-app/src-tauri/target/release/bundle/`. The AppImage's static runtime
mounts it with the `fusermount3` program from the `fuse3` package (an older `fusermount` also
works), not with `libfuse2`; on systems without one (such as CI runners or server images), set
`APPIMAGE_EXTRACT_AND_RUN=1` or pass `--appimage-extract-and-run`. It brings GStreamer with the
plugins listed in `scripts/build-linux-app-bundles.sh`, because it cannot load those of the system:
a format that Legion should play needs its plugin in that list. It does not bundle the graphics
and font libraries (Mesa's EGL, GL and GBM, libdrm, X11 and xcb, Wayland, fontconfig, FreeType,
HarfBuzz, FriBidi, Expat), so a server image needs those installed before it starts. Verify a built `.deb` and `.AppImage` across clean
containers with `bash scripts/legion-app-distro-test.sh debian:12 <deb> <AppImage>`. On Arch Linux,
build a native `pacman` package with `packaging/arch/legion-app/PKGBUILD` (or
`bash packaging/arch/build-local.sh app target/packages`).

### macOS desktop (`.app` and `.dmg`)

```sh
cd apps/legion-app
cargo tauri build --bundles app,dmg
```

Produces an ad-hoc signed Apple Silicon `.app` and `.dmg` under
`apps/legion-app/src-tauri/target/release/bundle/`.

### Windows desktop (NSIS `.exe`)

```powershell
cd apps\legion-app
cargo tauri build --bundles nsis
```

Produces the NSIS installer under `apps\legion-app\src-tauri\target\release\bundle\nsis\`.

### iOS and iPadOS (simulator `.app` and unsigned device `.ipa`)

```sh
cd apps/legion-app
cargo tauri ios build --target aarch64-sim --no-sign --ci
cargo tauri ios build --target aarch64 --no-sign --ci
```

The simulator build writes `src-tauri/gen/apple/build/arm64-sim/Legion.app` for `xcrun simctl`.
The device build writes an unsigned `.ipa` under `src-tauri/gen/apple/build/arm64/`.

### Installing onto a real iPhone or iPad

Installing the native app on a real iPhone or iPad requires an Apple developer account and is not
supported for now. Use the browser door (`legion serve`, addable to the home screen) to reach
Legion from an iPhone or iPad.

### Known gaps on iOS

- **No physical device:** the camera, the Taptic Engine, cellular networks and the exact time iOS
  grants in the background have not been tested on a real iPhone or iPad.
- **Share sheet:** Legion is offered as "Open in Legion" for files. A target in the sheet's top row
  that also takes text and links needs a share extension, and that needs an App Group of an Apple
  developer account, which the unsigned build does not have.
- **Long transfers in the background:** iOS 26 can continue a task a person started
  (`BGContinuedProcessingTask`), with progress on the lock screen. It is not used yet, as it cannot
  run in a simulator.
- **Backup exclusion:** The app sets the Apple backup-exclusion extended attribute via
  `rustix::fs::setxattr` (checked via Foundation's `NSURLIsExcludedFromBackupKey` on the
  simulator) rather than a native `NSURL` call verified against a real iCloud backup.

### Android debug APK

```sh
cd apps/legion-app
cargo tauri android build --debug --apk --target aarch64 --target x86_64
```

### Android signed release APK

```sh
./apps/legion-app/build-android.sh             # arm64-v8a release APK
./apps/legion-app/build-android.sh --emulator  # arm64-v8a + x86_64 release APK
```

The script aligns the APK with `zipalign`, signs it with the release keystore outside the
repository (`~/.legion-control/legion-app-release.jks`, created on first run), verifies the
signature with `apksigner`, and prints the path, size and certificate SHA-256. See
[SIGNING.md](SIGNING.md) before losing or rotating the key.

## What CI verifies (`.github/workflows/legion-app.yml`)

A push to `main` that touches the app, its interface or the node runs all of this, but for the parts
of iOS named below. A pull request runs what its files can break: `scripts/ci-plan.mjs` says which
jobs those are, and `node scripts/ci-plan.mjs app` prints them for a merge commit. Both pack without
optimisation. Once a week, and when started by hand, everything runs and is packed as it ships.

- **App tests (Linux):** `cargo fmt --check`, `cargo clippy --all-targets --locked -- -D warnings`,
  and `cargo test --locked`, then launches the debug app under `xvfb-run` against a local node,
  waits for content-address PNG + WebM decoding and opens a file of this computer in place. Runs for
  every change to the app, its interface or the node.
- **Android:** builds the universal debug APK (`x86_64`, and `arm64-v8a` where a phone's build is at
  stake), boots an x86_64 Android
  emulator under KVM, installs and launches the APK against a throwaway loopback SSH node, waits for
  `legion-app: interface ready` and `legion-app: media check ok` (PNG + WebM decoded through the
  `legion-content` custom scheme) in `adb logcat`, captures dark and light screenshots, and uploads
  the APK and screenshots.
- **iOS and iPadOS:** builds the `aarch64-sim` `.app`, boots a current iPhone simulator (in pull
  requests), a current iPad simulator (on `main`, unless the pull request tried no iPhone) or both
  (weekly and for the Apple project), launches Legion against a throwaway loopback SSH node, waits for
  `legion-app: interface ready` and content-address PNG + WebM decoding, verifies Foundation reports
  `NSURLIsExcludedFromBackupKey == true` on the app data directory, and captures and uploads
  screenshots. The unsigned device `.ipa` (`Legion-ios-unsigned.ipa`) is built weekly and when the
  Apple project, the bundler or the app's dependencies change.
- **macOS desktop:** runs `cargo test --locked` (including the Apple backup-exclusion attribute
  test), builds the ad-hoc signed Apple Silicon `.app` and `.dmg`, launches the app against a local
  node, waits for `legion-app: interface ready` and content-address PNG + WebM decoding, confirms
  the app window exists, captures a screenshot when permitted, uploads the `.dmg`, and verifies
  end-to-end `.app` self-update from a local node with a throwaway preview key (uploading full
  diagnostics on failure).
- **Windows desktop:** builds the NSIS installer (`.exe`), runs a silent install into a temporary
  directory, launches the installed executable under WebView2 against a local node, waits for
  `legion-app: interface ready` and content-address PNG + WebM decoding, captures a screenshot when
  permitted, uploads the installer, and verifies end-to-end silent NSIS self-update from a local
  node with a throwaway preview key (uploading full diagnostics on failure).
- **Linux desktop:** builds `.deb` and `.AppImage` bundles, installs them on the Debian and Ubuntu
  releases they are for, launches the release app under `dbus-run-session` and `xvfb-run`, waits for
  `legion-app: interface ready`, uploads the bundles, and verifies end-to-end AppImage
  self-update from a local node with a throwaway preview key (uploading full diagnostics on
  failure).

## Headless Android emulator harness

`apps/legion-app/emulator.sh` drives a headless, loopback-only Android emulator for local testing
and screenshots. The default AVD is `legion-test`; pass `--avd legion-tablet` for the tablet AVD.

```sh
./apps/legion-app/emulator.sh start
./apps/legion-app/emulator.sh install path/to/app.apk
./apps/legion-app/emulator.sh launch
./apps/legion-app/emulator.sh theme dark
./apps/legion-app/emulator.sh shot /home/me/shots/phone-dark.png
./apps/legion-app/emulator.sh theme light
./apps/legion-app/emulator.sh shot /home/me/shots/phone-light.png
./apps/legion-app/emulator.sh tap 540 1200
./apps/legion-app/emulator.sh back
./apps/legion-app/emulator.sh text 'hello'
./apps/legion-app/emulator.sh logcat
./apps/legion-app/emulator.sh stop
```

## End-to-end Android test (`e2e-android.sh`)

`apps/legion-app/e2e-android.sh` proves the full Android path against a real throwaway Legion node
and loopback `sshd` (`127.0.0.1` on an ephemeral high port):

```sh
./apps/legion-app/e2e-android.sh
./apps/legion-app/e2e-android.sh --node-ref HEAD --shots-dir /home/me/shots/e2e
./apps/legion-app/e2e-android.sh --skip-tablet
```

The script builds a release `legion` binary from `--node-ref` (default `HEAD`) in a
cache checkout under `${XDG_CACHE_HOME:-$HOME/.cache}/legion-app/`, creates two throwaway
`LEGION_HOME` nodes (`tower` and `pi`) connected in a mutual loopback SSH fleet, builds a
WebView-debuggable `x86_64` debug APK (with `test-upload-paths`, used only by this test), installs
it on `legion-test`, and drives the real UI over `adb forward` + Chrome DevTools Protocol
(`playwright-core` from `apps/ui/test`). It verifies first-start pairing, a second machine (`pi`)
reached only through the fleet relay (opening a picture, ranged media read, download, and upload
through `tower`, plus plain `"Through tower"` vs Technical details rejection display), learning a
direct route to `pi` and switching streams and commands to direct, independent failover when either
node stops, inviting a second device with a chosen role, force-stop/relaunch persistence, and
revocation recovery, plus a wide paired screenshot on `legion-tablet`. It never touches `~/.ssh`,
the system `sshd`, `~/.config/legion`, or `/tmp`.

## End-to-end Android self-update test (`e2e-android-updates.sh`)

`apps/legion-app/e2e-android-updates.sh` verifies real release-signed Android self-updates in one
command on a local emulator (`legion-test`):

```sh
./apps/legion-app/e2e-android-updates.sh
./apps/legion-app/e2e-android-updates.sh --avd legion-test --shots-dir /home/me/shots/updates
```

It generates a throwaway preview signing keypair and throwaway release keystore under
`${XDG_CACHE_HOME:-$HOME/.cache}/legion-app/`, builds a preview-keyed `legion` binary and three
signed release APKs (`seq1 < seq2 < seq3`) via `build-android.sh --emulator`, packages `seq2` and
`seq3` through `scripts/make-update-set.mjs create` (checking embedded APK binary AXML
`versionCode`), pairs over loopback SSH (`10.0.2.2`), verifies `seq1 -> seq2` through Android's
unknown-sources grant and the quiet post-update notice row, and then verifies `seq2 -> seq3`
applies silently when Legion moves to the background (`KEYCODE_HOME`) without bringing Legion or an
installer prompt back to the foreground. It runs as a local script rather than inside GitHub's
existing `android` CI job because it requires building three signed release APKs and driving Android
17 silent-update timing (`SilentUpdatePolicy`) end-to-end.
