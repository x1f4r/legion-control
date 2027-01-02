//! End-to-end integration tests for sealed relayed sessions (`op: "tunnel"` + `russh` inside
//! `legion stream` + per-node ratchet):
//!
//! 1. Real two-sshd sealed session over real node-to-node SSH: RPC, `tools_machine`, concurrent
//!    `open_content`, `open_put` (`if_exists_supported()`), concurrent relay RPC, single-tunnel
//!    reuse, transparent reconnect after target sshd restart, host-key MITM refusal without
//!    downgrade, and clean teardown with zero leftover processes.
//! 2. Dual-boot `systems` failover, 2-hop chained `via`, and non-`127.0.0.1` `ListenAddress`
//!    (`127.0.0.2`) advertised-address fallback.
//! 3. Ratchet & interoperability against older relays and targets (always tested via real binaries
//!    plus `LEGION_MAIN_BIN` built from a pre-sealed main commit for both directions without hanging; required
//!    whenever `LEGION_REQUIRE_REAL_BINARY` is set).
//! 4. Live relay revocation watchdog cutting a live sealed session, and OpenSSH `PerSourcePenalties`
//!    protection on loopback (tested without `PerSourcePenalties no`).
//! 5. Bulk traffic through one sealed tunnel, each under a hard time limit: an upload and a download
//!    at once with calls answered mid-transfer (one hop and two), six downloads with three uploads,
//!    and a relay that stops reading, which must close only that tunnel.
//! 6. A target that cannot reach its own sshd, before and after the ratchet.
//! 7. A content stream opened before the ratchet continuing sealed once it engages, whether it
//!    had parked or was still being read.
//! 8. Fleet-wide calls keeping ratcheted machines out of a relay's unsealed fan-out.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::env;
use std::fs;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::common::{
    PUSH_TIMEOUT, current_user, find_sshd, find_tool, real_legion_bin_with_sshd, strict_tempdir,
    toml_literal,
};
use legion_link::proto::ErrorCode;
use legion_link::{
    Link, LinkConfig, LinkOptions, PutIfExists, PutRequest, REASON_HOST_KEY_MISMATCH,
    REASON_OWN_SSHD_UNREACHABLE, REASON_SEAL_REQUIRED, Route, SshTimeouts,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

struct ManagedSshd {
    sshd_bin: PathBuf,
    config_path: PathBuf,
    log_path: PathBuf,
    host_key_pub: PathBuf,
    listen_addr: String,
    port: u16,
    user: String,
    child: Option<Child>,
}

impl ManagedSshd {
    fn new(
        dir: &Path,
        authorized_keys: &Path,
        home_dir: &Path,
        listen_addr: &str,
        disable_penalties: bool,
    ) -> Option<Self> {
        if !cfg!(unix) {
            return None;
        }
        let sshd_bin = find_sshd()?;
        let ssh_keygen_bin = find_tool("ssh-keygen")?;
        let user = current_user()?;

        fs::create_dir_all(dir).unwrap();
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        if let Some(parent) = authorized_keys.parent() {
            fs::create_dir_all(parent).unwrap();
            #[cfg(unix)]
            {
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        if !authorized_keys.exists() {
            fs::write(authorized_keys, b"").unwrap();
        }
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(authorized_keys, fs::Permissions::from_mode(0o600));
        }

        let host_key = dir.join("host_ed25519");
        let host_key_pub = dir.join("host_ed25519.pub");
        let keygen = Command::new(&ssh_keygen_bin)
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "legion-sealed-test"])
            .arg("-f")
            .arg(&host_key)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(keygen.status.success());
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(&host_key, fs::Permissions::from_mode(0o600));
        }

        let supports_no_penalties = disable_penalties
            && Command::new(&sshd_bin)
                .args(["-T", "-f", "/dev/null", "-o", "PerSourcePenalties=no", "-h"])
                .arg(&host_key)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());

        let listener = TcpListener::bind((listen_addr, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let ssh_bin = find_tool("ssh").unwrap_or_else(|| PathBuf::from("/usr/bin/ssh"));
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let ssh_shim = bin_dir.join("ssh");
        fs::write(
            &ssh_shim,
            format!(
                "#!/bin/sh\nif [ -n \"$HOME\" ] && [ -f \"$HOME/.ssh/config\" ]; then\n  exec \"{}\" -F \"$HOME/.ssh/config\" \"$@\"\nfi\nexec \"{}\" \"$@\"\n",
                ssh_bin.display(),
                ssh_bin.display(),
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(&ssh_shim, fs::Permissions::from_mode(0o755));
        }
        let existing_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
        let session_path = format!("{}:{existing_path}", bin_dir.display());

        let config_path = dir.join("sshd_config");
        let log_path = dir.join("sshd.log");
        let mut config = format!(
            "ListenAddress {listen_addr}\n\
             Port {port}\n\
             HostKey {host_key}\n\
             PidFile none\n\
             AuthorizedKeysFile {auth_keys}\n\
             AllowUsers {user}\n\
             StrictModes yes\n\
             PubkeyAuthentication yes\n\
             PasswordAuthentication no\n\
             KbdInteractiveAuthentication no\n\
             ChallengeResponseAuthentication no\n\
             PermitRootLogin no\n\
             UsePAM no\n\
             AllowAgentForwarding no\n\
             AllowTcpForwarding no\n\
             X11Forwarding no\n\
             PrintMotd no\n\
             LogLevel VERBOSE\n\
             SetEnv HOME={home} {PUSH_TIMEOUT} PATH={session_path}\n",
            host_key = host_key.display(),
            auth_keys = authorized_keys.display(),
            home = home_dir.display(),
        );
        if supports_no_penalties {
            config.push_str("PerSourcePenalties no\n");
        }
        fs::write(&config_path, &config).unwrap();

        let mut sshd = Self {
            sshd_bin,
            config_path,
            log_path,
            host_key_pub,
            listen_addr: listen_addr.to_owned(),
            port,
            user,
            child: None,
        };
        sshd.start();
        Some(sshd)
    }

    fn start(&mut self) {
        if self.child.is_some() {
            return;
        }
        let log_file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log_path)
            .unwrap();
        let mut child = Command::new(&self.sshd_bin)
            .args(["-D", "-e", "-f"])
            .arg(&self.config_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_file))
            .spawn()
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                panic!(
                    "sshd exited early:\n{}",
                    fs::read_to_string(&self.log_path).unwrap_or_default()
                );
            }
            if TcpStream::connect((self.listen_addr.as_str(), self.port)).is_ok() {
                self.child = Some(child);
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!(
            "sshd failed to listen on {}:{}",
            self.listen_addr, self.port
        );
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if TcpStream::connect((self.listen_addr.as_str(), self.port)).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn log_text(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }
}

impl Drop for ManagedSshd {
    fn drop(&mut self) {
        self.stop();
    }
}

struct NodeDirs {
    user_home: PathBuf,
    legion_home: PathBuf,
    auth_keys: PathBuf,
    sshd: ManagedSshd,
}

impl NodeDirs {
    fn new(
        root: &Path,
        label: &str,
        node_name: &str,
        listen_addr: &str,
        disable_penalties: bool,
    ) -> Option<Self> {
        let user_home = root.join(format!("home-{label}"));
        let legion_home = root.join(format!("legion-{label}"));
        let auth_keys = user_home.join(".ssh").join("authorized_keys");
        for dir in [
            legion_home.join("config"),
            user_home.join(".ssh"),
            user_home.join("files"),
        ] {
            fs::create_dir_all(&dir).unwrap();
        }
        #[cfg(unix)]
        for dir in [&user_home, &user_home.join(".ssh")] {
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        }
        let sshd = ManagedSshd::new(
            &root.join(format!("sshd-{label}")),
            &auth_keys,
            &user_home,
            listen_addr,
            disable_penalties,
        )?;
        fs::write(
            legion_home.join("config/node.toml"),
            format!(
                "name = {node_name:?}\n\n[devices]\nhosts = [{listen_addr:?}]\nport = {}\nuser = {:?}\nauthorized_keys = {}\nhost_keys = [{}]\n",
                sshd.port,
                sshd.user,
                toml_literal(&auth_keys),
                toml_literal(&sshd.host_key_pub),
            ),
        )
        .unwrap();
        fs::write(
            legion_home.join("config/policy.toml"),
            "default = \"owner\"\n",
        )
        .unwrap();
        Some(Self {
            user_home,
            legion_home,
            auth_keys,
            sshd,
        })
    }
}

fn run_legion(legion_bin: &Path, node: &NodeDirs, args: &[&str]) -> Value {
    let ssh_shim_dir = node.sshd.config_path.parent().unwrap().join("bin");
    let existing_path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let path_env = format!("{}:{existing_path}", ssh_shim_dir.display());
    let output = Command::new(legion_bin)
        .args(args)
        .arg("--json")
        .env("LEGION_HOME", &node.legion_home)
        .env("HOME", &node.user_home)
        .env("PATH", path_env)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "legion {args:?} failed ({:?}):\nstdout: {stdout}\nstderr: {stderr}",
        output.status.code()
    );
    serde_json::from_str(stdout.trim()).unwrap_or_else(|e| {
        panic!("legion {args:?} returned non-JSON ({e}):\nstdout: {stdout}\nstderr: {stderr}")
    })
}

fn write_node_wrapper(path: &Path, legion_bin: &Path, node: &NodeDirs) {
    let script = format!(
        "#!/bin/sh\nexport LEGION_HOME='{}'\nexport HOME='{}'\nunset XDG_CONFIG_HOME XDG_STATE_HOME\nexec '{}' \"$@\"\n",
        node.legion_home.display(),
        node.user_home.display(),
        legion_bin.display(),
    );
    fs::write(path, script).unwrap();
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
}

/// A port on which nothing listens, and which no other test can be given.
fn unused_loopback_port() -> u16 {
    1
}

fn break_direct_port(link: &Link, machine: &str) {
    let mut entry = link
        .config()
        .node(machine)
        .unwrap_or_else(|| panic!("missing node {machine}"))
        .clone();
    entry.target.as_mut().unwrap().port = unused_loopback_port();
    link.upsert_node(entry);
}

/// Pairs a fresh link with `relay`, and checks that the push this makes by itself reaches each of
/// `machines`. Only one that ran into `limit`, a time limit the test cannot raise, is tried again.
async fn pair_and_push(
    legion_bin: &Path,
    relay: &NodeDirs,
    device: &str,
    machines: &[&str],
    limit: Duration,
) -> Link {
    let mut tries = 0;
    loop {
        tries += 1;
        let device = format!("{device}-{tries}");
        let invite_out = run_legion(
            legion_bin,
            relay,
            &[
                "device.invite",
                &format!("name={device}"),
                "role=owner",
                "allow_owner=true",
            ],
        );
        let link = Link::with_options(LinkConfig::default(), loopback_options());
        let started = Instant::now();
        let enrolled = link
            .pair(invite_out["invite"].as_str().unwrap(), &device)
            .await
            .unwrap();
        let took = started.elapsed();
        let missed: Vec<_> = machines
            .iter()
            .map(|machine| enrolled.fleet.get(*machine).map(|o| o.status.as_str()))
            .filter(|status| *status != Some("synced"))
            .collect();
        if missed.is_empty() {
            return link;
        }
        assert!(
            tries < 5 && took >= limit && missed.iter().all(|s| *s == Some("not_reached")),
            "expected {device} synced to {machines:?}, pairing took {took:?}: {enrolled:?}"
        );
        link.close().await;
    }
}

fn blake3_of_file(legion_bin: &Path, node: &NodeDirs, path_in_home: &str) -> String {
    use std::io::Write;
    let mut child = Command::new(legion_bin)
        .arg("stream")
        .env("LEGION_HOME", &node.legion_home)
        .env("HOME", &node.user_home)
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_STATE_HOME")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        writeln!(
            stdin,
            "{}",
            json!({
                "protocol": 1,
                "op": "stat",
                "path": path_in_home,
                "checksum": true,
            })
        )
        .unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let reply_line = stdout.lines().nth(1).expect("greeting + stat reply");
    let reply: Value = serde_json::from_str(reply_line).unwrap();
    reply["hash"].as_str().unwrap().to_owned()
}

fn audit_entries(node: &NodeDirs) -> Vec<Value> {
    let path = node.legion_home.join("state/audit.jsonl");
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

/// Wires `from`'s `~/.ssh/config` and `known_hosts` so `ssh <alias>` connects over real OpenSSH
/// to `to`'s throwaway `sshd` using a generated key installed with `legion gate --as owner` on
/// `to` (setting `LEGION_HOME` and `HOME` on `to` via `--home` and `SetEnv`), a hardened key a
/// fleet machine may log in with.
fn wire_real_ssh_hop(
    root: &Path,
    from: &NodeDirs,
    alias: &str,
    to: &NodeDirs,
    to_legion_bin: &Path,
) {
    let forced = format!(
        "{} gate --as owner --home {}",
        to_legion_bin.display(),
        to.legion_home.display()
    );
    wire_real_ssh_hop_forced(root, from, alias, to, &forced);
}

/// Like [`wire_real_ssh_hop`], but `to` takes the key as the owner's own login, the way a fleet
/// machine usually reaches another: the remote command runs in a shell that finds `legion` on
/// `PATH` and reads `to`'s isolated `LEGION_HOME`, so `legion stream` pins no principal.
fn wire_real_owner_login_hop(
    root: &Path,
    from: &NodeDirs,
    alias: &str,
    to: &NodeDirs,
    to_legion_bin: &Path,
) {
    let login_dir = root.join(format!("owner-login-{alias}-{}", to.sshd.port));
    let bin_dir = login_dir.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let legion_link = bin_dir.join("legion");
    let shell = login_dir.join("login.sh");
    fs::write(
        &shell,
        format!(
            "#!/bin/sh\nexport LEGION_HOME='{}'\nexport HOME='{}'\nexport PATH='{}':\"$PATH\"\n\
             unset XDG_CONFIG_HOME XDG_STATE_HOME\nexec /bin/sh -c \"$SSH_ORIGINAL_COMMAND\"\n",
            to.legion_home.display(),
            to.user_home.display(),
            bin_dir.display(),
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        if !legion_link.exists() {
            std::os::unix::fs::symlink(to_legion_bin, &legion_link).unwrap();
        }
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o700)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = (to_legion_bin, legion_link);
    wire_real_ssh_hop_forced(root, from, alias, to, &shell.display().to_string());
}

fn wire_real_ssh_hop_forced(
    root: &Path,
    from: &NodeDirs,
    alias: &str,
    to: &NodeDirs,
    forced_command: &str,
) {
    let keygen = find_tool("ssh-keygen").unwrap();
    let key_path = root.join(format!("hop-key-{alias}-{}", from.sshd.port));
    if !key_path.exists() {
        let out = Command::new(&keygen)
            .args(["-q", "-t", "ed25519", "-N", "", "-C", "fleet-hop", "-f"])
            .arg(&key_path)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        #[cfg(unix)]
        {
            let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
        }
    }
    let pub_key = fs::read_to_string(key_path.with_extension("pub")).unwrap();
    let pub_key = pub_key.trim();
    // Authorize the relay key on `to` with `forced_command`, so `ssh <alias> legion rpc` and
    // `ssh <alias> legion stream` hit `to`'s isolated LEGION_HOME.
    let mut existing_auth = fs::read_to_string(&to.auth_keys).unwrap_or_default();
    let gate_line = format!("restrict,command=\"{forced_command}\" {pub_key}\n");
    if !existing_auth.contains(&gate_line) {
        existing_auth.push_str(&gate_line);
        fs::write(&to.auth_keys, existing_auth).unwrap();
    }

    let host_key_line = fs::read_to_string(&to.sshd.host_key_pub).unwrap();
    let known_hosts = from.user_home.join(".ssh/known_hosts");
    let mut kh = fs::read_to_string(&known_hosts).unwrap_or_default();
    kh.push_str(&format!(
        "[{}]:{} {}\n",
        to.sshd.listen_addr,
        to.sshd.port,
        host_key_line.trim()
    ));
    fs::write(&known_hosts, kh).unwrap();

    let ssh_config = from.user_home.join(".ssh/config");
    let mut cfg = fs::read_to_string(&ssh_config).unwrap_or_default();
    // Remove any prior block for this alias if re-wiring (e.g. MITM swap).
    let marker_start = format!("# BEGIN {alias}\n");
    let marker_end = format!("# END {alias}\n");
    if let (Some(s), Some(e)) = (cfg.find(&marker_start), cfg.find(&marker_end)) {
        cfg.replace_range(s..e + marker_end.len(), "");
    }
    cfg.push_str(&format!(
        "{marker_start}Host {alias}\n  HostName {}\n  Port {}\n  User {}\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  StrictHostKeyChecking yes\n{marker_end}",
        to.sshd.listen_addr,
        to.sshd.port,
        to.sshd.user,
        key_path.display(),
        known_hosts.display(),
    ));
    fs::write(&ssh_config, cfg).unwrap();
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(&ssh_config, fs::Permissions::from_mode(0o600));
        let _ = fs::set_permissions(&known_hosts, fs::Permissions::from_mode(0o600));
    }
}

/// Counts live processes on Linux whose `/proc/<pid>/cmdline` references `needle`.
#[cfg(target_os = "linux")]
fn count_processes_matching(needle: &str) -> usize {
    let Ok(entries) = fs::read_dir("/proc") else {
        return 0;
    };
    let mut count = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(raw) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let cmd = String::from_utf8_lossy(&raw).replace('\0', " ");
        if cmd.contains(needle) {
            count += 1;
        }
    }
    count
}

#[tokio::test]
async fn real_sealed_session_end_to_end_reuse_concurrency_reconnect_mitm_and_teardown() {
    let Some(legion_bin) = real_legion_bin_with_sshd(
        "sealed_sessions::real_sealed_session_end_to_end_reuse_concurrency_reconnect_mitm_and_teardown",
    ) else {
        return;
    };

    let root = strict_tempdir();
    let Some(tower) = NodeDirs::new(root.path(), "tower", "tower", "127.0.0.1", true) else {
        return;
    };
    let Some(mut studio) = NodeDirs::new(root.path(), "studio", "studio", "127.0.0.1", true) else {
        return;
    };
    let Some(imposter) = NodeDirs::new(root.path(), "imposter", "studio", "127.0.0.1", true) else {
        return;
    };

    // Wire tower -> studio over REAL OpenSSH (exercising `ssh = "studio"` in fleet.toml).
    wire_real_ssh_hop(root.path(), &tower, "studio", &studio, &legion_bin);
    fs::write(
        tower.legion_home.join("config/fleet.toml"),
        "[machines.tower]\nssh = \"127.0.0.1\"\n\n[machines.studio]\nssh = \"studio\"\n",
    )
    .unwrap();
    fs::write(
        studio.legion_home.join("config/fleet.toml"),
        "[machines.studio]\nssh = \"127.0.0.1\"\n",
    )
    .unwrap();

    // Seed sample file on studio and upload payload on tower.
    let sample_bytes: Vec<u8> = (0..512 * 1024usize)
        .map(|i| ((i * 31 + 7) % 251) as u8)
        .collect();
    fs::write(studio.user_home.join("files/blob.bin"), &sample_bytes).unwrap();
    let upload_bytes: Vec<u8> = (0..196 * 1024usize)
        .map(|i| ((i * 17 + 3) % 251) as u8)
        .collect();
    fs::write(tower.user_home.join("files/up.bin"), &upload_bytes).unwrap();
    let upload_hash = blake3_of_file(&legion_bin, &tower, "~/files/up.bin");

    // Pair with tower; enrolment pushes the device key to studio over real SSH.
    let invite_out = run_legion(
        &legion_bin,
        &tower,
        &[
            "device.invite",
            "name=handset",
            "role=owner",
            "allow_owner=true",
        ],
    );
    let invite_text = invite_out["invite"].as_str().unwrap();

    let link = Link::with_options(
        LinkConfig::default(),
        LinkOptions {
            allow_loopback_endpoints: true,
            ..LinkOptions::default()
        },
    );
    let config_changes = Arc::new(AtomicUsize::new(0));
    let changes_bg = Arc::clone(&config_changes);
    link.set_on_config_change(Arc::new(move |cfg| {
        if cfg.node("studio").is_some_and(|n| n.sealed) {
            changes_bg.fetch_add(1, Ordering::SeqCst);
        }
    }));

    let enrolled = link.pair(invite_text, "handset").await.unwrap();
    assert_eq!(
        enrolled.fleet.get("studio").map(|o| o.status.as_str()),
        Some("synced"),
        "expected studio synced: {enrolled:?}"
    );
    let learned = link.learn().await.unwrap();
    assert_eq!(learned.added, vec!["studio".to_owned()]);
    assert!(!link.config().node("studio").unwrap().sealed);

    // Force studio to be unreachable directly so traffic MUST relay through tower.
    break_direct_port(&link, "studio");

    // 1. Sealed RPC: studio must see the device's own SSH door and principal (never `door: rpc`).
    let whoami = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(
        whoami.route,
        Route::Relay {
            via: "tower".to_owned()
        }
    );
    assert_eq!(whoami.value["node"], json!("studio"));
    assert_eq!(whoami.value["door"], json!("ssh"), "{}", whoami.value);
    assert_eq!(
        whoami.value["principal"],
        json!("device:handset"),
        "{}",
        whoami.value
    );
    assert!(
        link.config().node("studio").unwrap().sealed,
        "ratchet must flip sealed=true after first sealed session"
    );
    assert_eq!(
        config_changes.load(Ordering::SeqCst),
        1,
        "config-change hook must fire once when sealed flips false->true"
    );

    // 2. Reuse the SINGLE sealed tunnel across tools_machine, 2 concurrent open_content reads,
    //    open_put (verifying `if_exists_supported() == true`), and a concurrent RPC to tower.
    let tools = link.tools_machine("studio").await.unwrap();
    assert_eq!(
        tools.route,
        Route::Relay {
            via: "tower".to_owned()
        }
    );
    assert!(
        tools.value["tools"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );

    let (r1, r2, tower_rpc) = tokio::join!(
        async {
            let mut s = link
                .open_content("studio", "~/files/blob.bin", 0, None)
                .await
                .unwrap();
            assert_eq!(
                s.route(),
                &Route::Relay {
                    via: "tower".to_owned()
                }
            );
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            buf
        },
        async {
            let mut s = link
                .open_content("studio", "~/files/blob.bin", 65_536, Some(128 * 1024))
                .await
                .unwrap();
            assert_eq!(
                s.route(),
                &Route::Relay {
                    via: "tower".to_owned()
                }
            );
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).await.unwrap();
            buf
        },
        async {
            link.call_machine("tower", "meta.whoami", json!({}), |_| {})
                .await
                .unwrap()
        }
    );
    assert_eq!(r1, sample_bytes);
    assert_eq!(r2, &sample_bytes[65_536..65_536 + 128 * 1024]);
    assert_eq!(tower_rpc.route, Route::Direct);
    assert_eq!(tower_rpc.value["node"], json!("tower"));

    let mut put = link
        .open_put(
            "studio",
            PutRequest {
                path: "~/files/uploaded-sealed.bin".to_owned(),
                size: upload_bytes.len() as u64,
                hash: upload_hash.clone(),
                mode: Some(0o644),
                mtime: None,
                if_exists: PutIfExists::Fail,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        put.route(),
        &Route::Relay {
            via: "tower".to_owned()
        }
    );
    assert!(
        put.if_exists_supported(),
        "sealed put receives target's own greeting so if_exists_supported must be true"
    );
    put.write_all(&upload_bytes).await.unwrap();
    let done = put.finish().await.unwrap();
    assert_eq!(done.hash, upload_hash);
    assert_eq!(
        fs::read(studio.user_home.join("files/uploaded-sealed.bin")).unwrap(),
        upload_bytes
    );

    // Count how many times studio's sshd accepted the device key (`handset`): all of the above
    // (RPC + tools + 2 concurrent content reads + put) must have reused ONE tunnel!
    let studio_log = studio.sshd.log_text();
    let device_accepts = studio_log
        .lines()
        .filter(|l| l.contains("Accepted publickey"))
        .count();
    // 1 accept from tower's fleet-hop during device sync + 1 during learn + 1 for the tunnel hop
    // + 1 for handset's inner sealed SSH session. Verify `handset` only had ONE ssh session by
    // checking studio's audit log for distinct door="ssh" calls and tower's audit log after close.
    assert!(device_accepts >= 2, "expected sshd accepts in {studio_log}");
    let studio_audit = audit_entries(&studio);
    assert!(
        studio_audit.iter().any(|e| {
            e["tool"] == json!("meta.whoami")
                && e["door"] == json!("ssh")
                && e["device"] == json!("handset")
        }),
        "studio audit must record handset over door=ssh: {studio_audit:?}"
    );

    // Close the link and verify tower logged exactly ONE `stream.tunnel` session for all of those
    // multiplexed operations, AND that zero legion stream / ssh child processes remain behind.
    link.close().await;
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut tunnel_audits = 0usize;
    while Instant::now() < deadline {
        tunnel_audits = audit_entries(&tower)
            .iter()
            .filter(|e| e["tool"] == json!("stream.tunnel") && e["target"] == json!("studio"))
            .count();
        if tunnel_audits >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        tunnel_audits, 1,
        "all multiplexed calls must have reused exactly one sealed tunnel"
    );

    #[cfg(target_os = "linux")]
    {
        let studio_marker = studio.legion_home.display().to_string();
        let tower_marker = tower.legion_home.display().to_string();
        let proc_deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < proc_deadline {
            if count_processes_matching(&studio_marker) == 0
                && count_processes_matching(&tower_marker) == 0
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            count_processes_matching(&studio_marker),
            0,
            "leftover studio legion processes after close"
        );
        assert_eq!(
            count_processes_matching(&tower_marker),
            0,
            "leftover tower legion processes after close"
        );
    }

    // 3. Reconnect after target sshd restarts while the sealed session is cached.
    let before_restart = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(before_restart.value["node"], json!("studio"));
    studio.sshd.stop();
    studio.sshd.start();
    let after_restart = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(
        after_restart.route,
        Route::Relay {
            via: "tower".to_owned()
        }
    );
    assert_eq!(after_restart.value["node"], json!("studio"));

    // 4. Compromised relay redirecting tunnel to an imposter sshd with a different host key:
    //    must fail with Denied + host_key_mismatch and NEVER fall back to unsealed relay.
    link.close().await;
    fs::copy(
        studio.legion_home.join("config/policy.toml"),
        imposter.legion_home.join("config/policy.toml"),
    )
    .unwrap();
    wire_real_ssh_hop(root.path(), &tower, "studio", &imposter, &legion_bin);
    let mitm_err = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap_err();
    assert_eq!(mitm_err.code, ErrorCode::Denied, "{mitm_err}");
    assert_eq!(
        mitm_err.details.as_ref().unwrap()["reason"],
        json!(REASON_HOST_KEY_MISMATCH),
        "{mitm_err}"
    );
    // The error names the relay whose tunnel led to the impostor.
    assert_eq!(
        mitm_err.details.as_ref().unwrap()["relay"],
        json!("tower"),
        "{mitm_err}"
    );

    link.close().await;
}

#[tokio::test]
async fn real_sealed_session_systems_chained_via_and_non_loopback_listen_address() {
    let Some(legion_bin) = real_legion_bin_with_sshd(
        "sealed_sessions::real_sealed_session_systems_chained_via_and_non_loopback_listen_address",
    ) else {
        return;
    };

    let root = strict_tempdir();
    let Some(hop1) = NodeDirs::new(root.path(), "hop1", "hop1", "127.0.0.1", true) else {
        return;
    };
    let Some(hop2) = NodeDirs::new(root.path(), "hop2", "hop2", "127.0.0.1", true) else {
        return;
    };
    // Studio listens ONLY on 127.0.0.2 (NOT 127.0.0.1!), testing advertised-address fallback.
    let Some(studio) = NodeDirs::new(root.path(), "studio", "studio", "127.0.0.2", true) else {
        return;
    };

    let hop2_exec = root.path().join("hop2-exec.sh");
    let studio_exec = root.path().join("studio-exec.sh");
    let dead_exec = root.path().join("dead-exec.sh");
    write_node_wrapper(&hop2_exec, &legion_bin, &hop2);
    write_node_wrapper(&studio_exec, &legion_bin, &studio);
    fs::write(&dead_exec, "#!/bin/sh\nexit 1\n").unwrap();
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(&dead_exec, fs::Permissions::from_mode(0o700));
    }

    // hop1 reaches hop2 via command and studio via `via = "hop2"`.
    // hop2 reaches studio via dual-boot `systems` where system 1 (`offline`) fails and system 2
    // (`linux`) succeeds — exercising BOTH chained `via` AND dual-boot `systems` AND `command`!
    fs::write(
        hop1.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.hop1]\nssh = \"127.0.0.1\"\n\n\
             [machines.hop2]\ncommand = [{}, \"rpc\"]\n\n\
             [machines.studio]\nvia = \"hop2\"\n",
            toml_literal(&hop2_exec),
        ),
    )
    .unwrap();
    fs::write(
        hop2.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.hop2]\nssh = \"127.0.0.1\"\n\n\
             [[machines.studio.systems]]\nname = \"offline\"\ncommand = [{}, \"rpc\"]\n\n\
             [[machines.studio.systems]]\nname = \"linux\"\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&dead_exec),
            toml_literal(&studio_exec),
        ),
    )
    .unwrap();
    fs::write(
        studio.legion_home.join("config/fleet.toml"),
        "[machines.studio]\nssh = \"127.0.0.2\"\n",
    )
    .unwrap();

    fs::write(
        studio.user_home.join("files/hello.txt"),
        b"chained-non-loopback-sealed",
    )
    .unwrap();

    // Pair with hop1; push device to hop2 and studio (via hop2). hop2 gives a machine with several
    // systems 4 s to answer.
    let limit = Duration::from_secs(4);
    let link = pair_and_push(&legion_bin, &hop1, "handset", &["studio"], limit).await;
    let mut tries = 0;
    loop {
        tries += 1;
        let started = Instant::now();
        let learned = link.learn().await.unwrap();
        if learned.added.contains(&"studio".to_owned()) {
            break;
        }
        assert!(tries < 5 && started.elapsed() >= limit, "{learned:?}");
    }

    // Break direct ports for BOTH hop2 and studio so studio MUST go through hop1 -> hop2 -> studio
    // (where studio's sshd only listens on 127.0.0.2!).
    break_direct_port(&link, "hop2");
    break_direct_port(&link, "studio");

    let mut tries = 0;
    let whoami = loop {
        tries += 1;
        let started = Instant::now();
        match link
            .call_machine("studio", "meta.whoami", json!({}), |_| {})
            .await
        {
            Ok(whoami) => break whoami,
            Err(err) => assert!(
                tries < 5 && started.elapsed() >= limit && err.code == ErrorCode::Unreachable,
                "{err}"
            ),
        }
    };
    assert_eq!(
        whoami.route,
        Route::Relay {
            via: "hop1".to_owned()
        }
    );
    assert_eq!(whoami.value["node"], json!("studio"));
    assert_eq!(whoami.value["door"], json!("ssh"));
    assert!(link.config().node("studio").unwrap().sealed);

    let mut content = link
        .open_content("studio", "~/files/hello.txt", 0, None)
        .await
        .unwrap();
    let mut bytes = Vec::new();
    content.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"chained-non-loopback-sealed");

    link.close().await;
}

/// Writes a wrapper script around `legion_bin` that acts like an older node lacking
/// `stream.relay.tunnel` (for old-relay tests) or lacking `stream.tunnel` (for old-target tests)
/// by stripping the specified capability from `legion stream`'s greeting line and rejecting
/// `op: "tunnel"` with `unsupported` — OR runs a real `origin/main` binary verbatim when given.
fn write_old_cap_wrapper(path: &Path, legion_bin: &Path, node: &NodeDirs, strip_cap: &str) {
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, subprocess, sys, threading
env = os.environ.copy()
env['LEGION_HOME'] = {legion_home:?}
env['HOME'] = {user_home:?}
env.pop('XDG_CONFIG_HOME', None)
env.pop('XDG_STATE_HOME', None)
args = sys.argv[1:]
if args and args[0] == 'stream':
    p = subprocess.Popen([{bin:?}] + args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=env)
    greet = p.stdout.readline()
    obj = json.loads(greet.decode())
    caps = [c for c in obj.get('capabilities', []) if c != {strip_cap:?}]
    obj['capabilities'] = caps
    sys.stdout.buffer.write((json.dumps(obj) + '\n').encode())
    sys.stdout.buffer.flush()
    def c_in():
        while True:
            b = sys.stdin.buffer.read1(65536)
            if not b:
                break
            p.stdin.write(b)
            p.stdin.flush()
        p.stdin.close()
    t = threading.Thread(target=c_in, daemon=True)
    t.start()
    while True:
        b = p.stdout.read1(65536)
        if not b:
            break
        sys.stdout.buffer.write(b)
        sys.stdout.buffer.flush()
    sys.exit(p.wait())
else:
    os.execve({bin:?}, [{bin:?}] + args, env)
"#,
        legion_home = node.legion_home.display().to_string(),
        user_home = node.user_home.display().to_string(),
        bin = legion_bin.display().to_string(),
        strip_cap = strip_cap,
    );
    fs::write(path, script).unwrap();
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
    }
}

/// Runs both interoperability directions (new app + old relay, new app + old target) plus the
/// ratchet (refusal to downgrade when sealed=true, failover to a second capable relay).
async fn run_old_peer_compat_and_ratchet(new_bin: &Path, old_bin_override: Option<&Path>) {
    let root = strict_tempdir();
    let Some(relay_old) = NodeDirs::new(root.path(), "relay-old", "relay-old", "127.0.0.1", true)
    else {
        return;
    };
    let Some(relay_new) = NodeDirs::new(root.path(), "relay-new", "relay-new", "127.0.0.1", true)
    else {
        return;
    };
    let Some(studio) = NodeDirs::new(root.path(), "studio", "studio", "127.0.0.1", true) else {
        return;
    };

    let studio_new_exec = root.path().join("studio-new.sh");
    let studio_old_exec = root.path().join("studio-old.sh");
    let relay_new_exec = root.path().join("relay-new.sh");
    write_node_wrapper(&studio_new_exec, new_bin, &studio);
    write_node_wrapper(&relay_new_exec, new_bin, &relay_new);
    if let Some(old_bin) = old_bin_override {
        write_node_wrapper(&studio_old_exec, old_bin, &studio);
    } else {
        write_old_cap_wrapper(&studio_old_exec, new_bin, &studio, "stream.tunnel");
    }

    // When testing without an external `origin/main` binary, simulate an older relay on the hop
    // `relay_old -> old_mid -> studio` (where `old_mid` omits `stream.relay.tunnel` so `relay_old`
    // returns `unsupported` with `reason: "relay_too_old"` without altering `authorized_keys`).
    let old_mid_exec = root.path().join("old-mid.sh");
    let old_mid = if old_bin_override.is_none() {
        let m = NodeDirs::new(root.path(), "old-mid", "old-mid", "127.0.0.1", true).unwrap();
        fs::write(
            m.legion_home.join("config/fleet.toml"),
            format!(
                "[machines.old-mid]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n",
                toml_literal(&studio_new_exec),
            ),
        )
        .unwrap();
        write_old_cap_wrapper(&old_mid_exec, new_bin, &m, "stream.relay.tunnel");
        Some(m)
    } else {
        None
    };

    if old_mid.is_some() {
        fs::write(
            relay_old.legion_home.join("config/fleet.toml"),
            format!(
                "[machines.relay-old]\nssh = \"127.0.0.1\"\n\n[machines.old-mid]\ncommand = [{}, \"rpc\"]\n\n[machines.studio]\nvia = \"old-mid\"\n\n[machines.relay-new]\ncommand = [{}, \"rpc\"]\n",
                toml_literal(&old_mid_exec),
                toml_literal(&relay_new_exec),
            ),
        )
        .unwrap();
    } else {
        fs::write(
            relay_old.legion_home.join("config/fleet.toml"),
            format!(
                "[machines.relay-old]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n\n[machines.relay-new]\ncommand = [{}, \"rpc\"]\n",
                toml_literal(&studio_new_exec),
                toml_literal(&relay_new_exec),
            ),
        )
        .unwrap();
    }
    fs::write(
        relay_new.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.relay-new]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&studio_new_exec),
        ),
    )
    .unwrap();
    fs::write(
        studio.legion_home.join("config/fleet.toml"),
        "[machines.studio]\nssh = \"127.0.0.1\"\n",
    )
    .unwrap();
    fs::write(studio.user_home.join("files/compat.txt"), b"compat-payload").unwrap();

    // Pair with relay_old (using old_bin if given, else new_bin fronting `old-mid` via `via`).
    // `relay_old` also pushes the device key to `relay_new` and `studio` (and `old_mid`).
    // An old binary knows no other limit for the push than its 5 s for each machine.
    let link = pair_and_push(
        old_bin_override.unwrap_or(new_bin),
        &relay_old,
        "handset-old",
        &["studio", "relay-new"],
        Duration::from_secs(5),
    )
    .await;
    link.learn().await.unwrap();
    // Save relay-new's learned NodeLink for Ratchet check C, and remove relay-new (and old-mid)
    // from `link` during checks 1 and B so `relay-old` is the ONLY available relay.
    let saved_relay_new = link.config().node("relay-new").unwrap().clone();
    link.forget("relay-new").await;
    if link.config().node("old-mid").is_some() {
        link.forget("old-mid").await;
    }
    assert!(!link.config().node("studio").unwrap().sealed);
    break_direct_port(&link, "studio");

    // Direction 1 (pre-ratchet): new app + old relay -> falls back cleanly to legacy relay, no hang.
    let res_old_relay = tokio::time::timeout(
        Duration::from_secs(10),
        link.call_machine("studio", "meta.whoami", json!({}), |_| {}),
    )
    .await
    .expect("old relay fallback must not hang")
    .unwrap();
    assert_eq!(
        res_old_relay.route,
        Route::Relay {
            via: "relay-old".to_owned()
        }
    );
    assert_eq!(res_old_relay.value["node"], json!("studio"));
    assert_eq!(res_old_relay.value["door"], json!("rpc"));
    assert!(
        !link.config().node("studio").unwrap().sealed,
        "legacy fallback must NOT flip sealed=true"
    );

    let mut content_old_relay = tokio::time::timeout(
        Duration::from_secs(10),
        link.open_content("studio", "~/files/compat.txt", 0, None),
    )
    .await
    .expect("old relay content fallback must not hang")
    .unwrap();
    let mut got = Vec::new();
    content_old_relay.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, b"compat-payload");

    // Direction 2 (pre-ratchet): new app + new relay + old target -> falls back cleanly, no hang.
    fs::write(
        relay_new.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.relay-new]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&studio_old_exec),
        ),
    )
    .unwrap();
    let invite_new = run_legion(
        new_bin,
        &relay_new,
        &[
            "device.invite",
            "name=handset-new",
            "role=owner",
            "allow_owner=true",
        ],
    );
    let link2 = Link::with_options(
        LinkConfig::default(),
        LinkOptions {
            allow_loopback_endpoints: true,
            ..LinkOptions::default()
        },
    );
    let enrolled_new = link2
        .pair(invite_new["invite"].as_str().unwrap(), "handset-new")
        .await
        .unwrap();
    assert_eq!(
        enrolled_new.fleet.get("studio").map(|o| o.status.as_str()),
        Some("synced"),
        "expected relay_new to sync handset-new to studio: {enrolled_new:?}"
    );
    link2.learn().await.unwrap();
    break_direct_port(&link2, "studio");

    let res_old_target = tokio::time::timeout(
        Duration::from_secs(10),
        link2.call_machine("studio", "meta.whoami", json!({}), |_| {}),
    )
    .await
    .expect("old target fallback must not hang")
    .unwrap();
    assert_eq!(
        res_old_target.route,
        Route::Relay {
            via: "relay-new".to_owned()
        }
    );
    assert_eq!(res_old_target.value["node"], json!("studio"));
    assert_eq!(res_old_target.value["door"], json!("rpc"));
    assert!(!link2.config().node("studio").unwrap().sealed);

    // Now upgrade studio behind relay_new to new_bin so studio completes ONE sealed session!
    fs::write(
        relay_new.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.relay-new]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&studio_new_exec),
        ),
    )
    .unwrap();
    let res_sealed = link2
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(res_sealed.value["door"], json!("ssh"));
    assert!(link2.config().node("studio").unwrap().sealed);
    link2.close().await;

    // Ratchet check A: studio is now downgraded to old target -> sealed=true MUST refuse fallback!
    fs::write(
        relay_new.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.relay-new]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&studio_old_exec),
        ),
    )
    .unwrap();
    let err_target_downgrade = tokio::time::timeout(
        Duration::from_secs(10),
        link2.call_machine("studio", "meta.whoami", json!({}), |_| {}),
    )
    .await
    .expect("ratchet refusal must not hang")
    .unwrap_err();
    assert_eq!(
        err_target_downgrade.code,
        ErrorCode::Unsupported,
        "{err_target_downgrade}"
    );
    assert_eq!(
        err_target_downgrade.details.as_ref().unwrap()["reason"],
        json!(REASON_SEAL_REQUIRED),
        "{err_target_downgrade}"
    );
    assert!(err_target_downgrade.hint.is_some());

    // Ratchet check B: studio has sealed=true, ONLY relay_old is available -> refuses downgrade for
    // call_machine, tools_machine, open_content, and open_put!
    let mut sealed_studio = link.config().node("studio").unwrap().clone();
    sealed_studio.sealed = true;
    link.upsert_node(sealed_studio);
    link.close().await;

    for (op, err) in [
        (
            "call_machine",
            link.call_machine("studio", "meta.whoami", json!({}), |_| {})
                .await
                .unwrap_err(),
        ),
        (
            "tools_machine",
            link.tools_machine("studio").await.unwrap_err(),
        ),
        (
            "open_content",
            link.open_content("studio", "~/files/compat.txt", 0, None)
                .await
                .err()
                .unwrap(),
        ),
        (
            "open_put",
            link.open_put(
                "studio",
                PutRequest {
                    path: "~/files/refused.bin".to_owned(),
                    size: 5,
                    hash: format!("blake3:{}", "0".repeat(64)),
                    mode: None,
                    mtime: None,
                    if_exists: PutIfExists::Replace,
                },
            )
            .await
            .err()
            .unwrap(),
        ),
    ] {
        assert_eq!(
            err.code,
            ErrorCode::Unsupported,
            "{op} must fail with Unsupported when ratchet engaged: {err}"
        );
        assert_eq!(
            err.details.as_ref().unwrap()["reason"],
            json!(REASON_SEAL_REQUIRED),
            "{op}: {err}"
        );
        assert!(err.hint.is_some(), "{op} must carry an actionable hint");
    }

    // Ratchet check C: add relay_new (backed by new studio, already synced with handset-old) as a
    // second relay on `link` while `relay_old` stays first in relay_candidates (introducer of
    // studio) -> app tries relay_old, refuses to downgrade, moves on to relay_new, and seals!
    fs::write(
        relay_new.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.relay-new]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&studio_new_exec),
        ),
    )
    .unwrap();
    link.upsert_node(saved_relay_new);
    let res_failover = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(
        res_failover.route,
        Route::Relay {
            via: "relay-new".to_owned()
        }
    );
    assert_eq!(res_failover.value["door"], json!("ssh"));
    drop(old_mid);

    link.close().await;
    link2.close().await;
}

#[tokio::test]
async fn real_sealed_ratchet_and_old_peer_compat() {
    let Some(legion_bin) =
        real_legion_bin_with_sshd("sealed_sessions::real_sealed_ratchet_and_old_peer_compat")
    else {
        return;
    };
    run_old_peer_compat_and_ratchet(&legion_bin, None).await;
}

#[tokio::test]
async fn real_sealed_origin_main_interop_both_directions() {
    let Some(legion_bin) = real_legion_bin_with_sshd(
        "sealed_sessions::real_sealed_origin_main_interop_both_directions",
    ) else {
        return;
    };
    let Some(main_bin) = env::var_os("LEGION_MAIN_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
    else {
        if crate::common::require_real_binary() {
            panic!(
                "sealed_sessions::real_sealed_origin_main_interop_both_directions: LEGION_MAIN_BIN is not set (required because {} is enabled; build a pre-tunnel `legion` binary and set LEGION_MAIN_BIN)",
                crate::common::REQUIRE_REAL_BINARY_ENV
            );
        }
        eprintln!(
            "[real-binary] sealed_sessions::real_sealed_origin_main_interop_both_directions: skipped (LEGION_MAIN_BIN not set)"
        );
        return;
    };
    assert!(
        main_bin.is_file(),
        "LEGION_MAIN_BIN={} does not exist",
        main_bin.display()
    );
    run_old_peer_compat_and_ratchet(&legion_bin, Some(&main_bin)).await;
}

#[tokio::test]
async fn real_sealed_relay_revocation_cuts_live_session_and_per_source_penalties() {
    let Some(legion_bin) = real_legion_bin_with_sshd(
        "sealed_sessions::real_sealed_relay_revocation_cuts_live_session_and_per_source_penalties",
    ) else {
        return;
    };

    let root = strict_tempdir();
    let Some(tower) = NodeDirs::new(root.path(), "tower", "tower", "127.0.0.1", true) else {
        return;
    };
    // Studio runs WITHOUT `PerSourcePenalties no` so OpenSSH's default loopback penalties are live!
    let Some(studio) = NodeDirs::new(root.path(), "studio", "studio", "127.0.0.1", false) else {
        return;
    };
    let studio_exec = root.path().join("studio-exec.sh");
    write_node_wrapper(&studio_exec, &legion_bin, &studio);
    fs::write(
        tower.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.tower]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&studio_exec),
        ),
    )
    .unwrap();
    fs::write(
        studio.legion_home.join("config/fleet.toml"),
        "[machines.studio]\nssh = \"127.0.0.1\"\n",
    )
    .unwrap();

    // Pair device 1 (`good`) and device 2 (`revoked`).
    let inv_good = run_legion(
        &legion_bin,
        &tower,
        &[
            "device.invite",
            "name=good",
            "role=owner",
            "allow_owner=true",
        ],
    );
    let inv_rev = run_legion(
        &legion_bin,
        &tower,
        &[
            "device.invite",
            "name=revoked",
            "role=owner",
            "allow_owner=true",
        ],
    );

    let link_good = Link::with_options(
        LinkConfig::default(),
        LinkOptions {
            allow_loopback_endpoints: true,
            ..LinkOptions::default()
        },
    );
    link_good
        .pair(inv_good["invite"].as_str().unwrap(), "good")
        .await
        .unwrap();
    link_good.learn().await.unwrap();
    break_direct_port(&link_good, "studio");

    let link_rev = Link::with_options(
        LinkConfig::default(),
        LinkOptions {
            allow_loopback_endpoints: true,
            ..LinkOptions::default()
        },
    );
    link_rev
        .pair(inv_rev["invite"].as_str().unwrap(), "revoked")
        .await
        .unwrap();
    link_rev.learn().await.unwrap();
    break_direct_port(&link_rev, "studio");

    // Establish live sealed session for `revoked`.
    let live_before = link_rev
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(live_before.value["door"], json!("ssh"));

    // Remove `revoked`'s pairing in tower's `devices.toml` (and policy) while leaving sshd running:
    // the relay revocation watchdog must cut the live tunnel. How soon follows from its constants,
    // which legion-net checks; here every call takes processes that a busy machine may delay.
    run_legion(&legion_bin, &tower, &["device.remove", "name=revoked"]);

    let cut_deadline = Instant::now() + Duration::from_secs(60);
    let mut cut = false;
    while Instant::now() < cut_deadline {
        if link_rev
            .call_machine("studio", "meta.whoami", json!({}), |_| {})
            .await
            .is_err()
        {
            cut = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(
        cut,
        "relay revocation watchdog must cut a live sealed tunnel"
    );

    // Repeated attempts by the revoked device must be blocked before touching studio's loopback
    // sshd so OpenSSH PerSourcePenalties on 127.0.0.1 are never triggered for valid devices.
    for _ in 0..6 {
        let _ = link_rev
            .call_machine("studio", "meta.whoami", json!({}), |_| {})
            .await;
    }

    // Valid device `good` must still seal cleanly to studio with zero PerSourcePenalties drops!
    let good_res = link_good
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(good_res.value["node"], json!("studio"));
    assert_eq!(good_res.value["door"], json!("ssh"));

    link_good.close().await;
    link_rev.close().await;
}

/// `size` bytes of a deterministic pattern for `seed`, built once up front so that sending and
/// checking them costs the test next to nothing and the tunnel, not the test, sets the pace.
fn pattern(size: usize, seed: u8) -> Vec<u8> {
    // It repeats after 251 bytes. Copying those takes a debug build 30 times less time.
    let period: Vec<u8> = (0..251)
        .map(|pos| ((pos * 31 + usize::from(seed)) % 251) as u8)
        .collect();
    let mut bytes = period.repeat(size.div_ceil(period.len()));
    bytes.truncate(size);
    bytes
}

/// Writes `data` to `rel_path` under `node`'s home and returns the BLAKE3 hash `legion` reports.
fn seed_bulk_file(legion_bin: &Path, node: &NodeDirs, rel_path: &str, data: &[u8]) -> String {
    let full = node.user_home.join(rel_path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&full, data).unwrap();
    blake3_of_file(legion_bin, node, &format!("~/{rel_path}"))
}

/// Uploads `data` to `remote_path` on `machine` in 64 KiB writes, adding each to `progress`.
async fn upload_bytes(
    link: &Link,
    machine: &str,
    remote_path: &str,
    data: &[u8],
    hash: &str,
    progress: &AtomicUsize,
) -> Result<legion_link::PutResult, legion_link::proto::ErrorBody> {
    let mut put = link
        .open_put(
            machine,
            PutRequest {
                path: remote_path.to_owned(),
                size: data.len() as u64,
                hash: hash.to_owned(),
                mode: Some(0o644),
                mtime: None,
                if_exists: PutIfExists::Replace,
            },
        )
        .await?;
    for chunk in data.chunks(64 * 1024) {
        put.write_all(chunk).await.map_err(|err| {
            legion_link::proto::ErrorBody::new(ErrorCode::Failed, err.to_string())
        })?;
        progress.fetch_add(chunk.len(), Ordering::SeqCst);
    }
    put.finish().await
}

/// Downloads `path` from `machine` in 64 KiB reads, checks it equals `expected`, and adds each
/// read to `progress`.
async fn download_and_compare(
    link: &Link,
    machine: &str,
    path: &str,
    expected: &[u8],
    progress: &AtomicUsize,
) -> Result<(), String> {
    let mut stream = link
        .open_content(machine, path, 0, None)
        .await
        .map_err(|err| format!("opening {path} failed: {err}"))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut total = 0usize;
    loop {
        let n = stream
            .read(&mut buf)
            .await
            .map_err(|err| format!("reading {path} failed after {total} bytes: {err}"))?;
        if n == 0 {
            break;
        }
        if expected.get(total..total + n) != Some(&buf[..n]) {
            return Err(format!(
                "{path} differs within bytes {total}..{}",
                total + n
            ));
        }
        total += n;
        progress.fetch_add(n, Ordering::SeqCst);
    }
    if total != expected.len() {
        return Err(format!(
            "{path} ended after {total} of {} bytes",
            expected.len()
        ));
    }
    Ok(())
}

/// Counts `stream.tunnel` audit records on `relay` for `target`, waiting up to a minute for them to
/// be written after the sessions closed.
async fn tunnel_audits(relay: &NodeDirs, target: &str) -> usize {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let count = audit_entries(relay)
            .iter()
            .filter(|e| e["tool"] == json!("stream.tunnel") && e["target"] == json!(target))
            .count();
        if count >= 1 || Instant::now() >= deadline {
            return count;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One upload and one download through the same sealed session to `machine`.
struct UpAndDown<'a> {
    machine: &'a str,
    down_path: &'a str,
    down_bytes: &'a [u8],
    up_path: &'a str,
    up_bytes: &'a [u8],
    up_hash: &'a str,
    /// Machines that must answer `meta.whoami` while both transfers are under way.
    probes: &'a [&'a str],
}

/// Runs the upload and the download at once. Once each has moved a third of its bytes, every
/// probe machine must answer `meta.whoami` within 10 s, before both transfers are done; then both
/// transfers must complete intact. Everything happens within `limit`, so a deadlock fails the test
/// instead of hanging it.
async fn run_up_and_down_at_once(link: &Link, run: UpAndDown<'_>, limit: Duration) {
    let up_progress = AtomicUsize::new(0);
    let down_progress = AtomicUsize::new(0);
    let both_done = tokio_util::sync::CancellationToken::new();
    let up_checkpoint = run.up_bytes.len() / 3;
    let down_checkpoint = run.down_bytes.len() / 3;

    let transfers = async {
        let (down, up) = tokio::join!(
            download_and_compare(
                link,
                run.machine,
                run.down_path,
                run.down_bytes,
                &down_progress
            ),
            upload_bytes(
                link,
                run.machine,
                run.up_path,
                run.up_bytes,
                run.up_hash,
                &up_progress,
            ),
        );
        both_done.cancel();
        (down, up)
    };
    let probes = async {
        while up_progress.load(Ordering::SeqCst) < up_checkpoint
            || down_progress.load(Ordering::SeqCst) < down_checkpoint
        {
            if both_done.is_cancelled() {
                panic!("the transfers ended before reaching the probe checkpoint");
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let mut answered = Vec::new();
        for machine in run.probes {
            let who = tokio::time::timeout(
                Duration::from_secs(10),
                link.call_machine(machine, "meta.whoami", json!({}), |_| {}),
            )
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "{machine} did not answer within 10 s while the transfers ran (up {} B, down {} B)",
                    up_progress.load(Ordering::SeqCst),
                    down_progress.load(Ordering::SeqCst)
                )
            })
            .unwrap_or_else(|err| panic!("{machine} failed while the transfers ran: {err}"));
            answered.push(who);
        }
        (answered, both_done.is_cancelled())
    };

    let ((down, up), (answered, finished_before_probes)) =
        tokio::time::timeout(limit, async { tokio::join!(transfers, probes) })
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "an upload and a download through one sealed tunnel did not finish within {limit:?} (up {} B, down {} B)",
                    up_progress.load(Ordering::SeqCst),
                    down_progress.load(Ordering::SeqCst)
                )
            });

    assert!(
        !finished_before_probes,
        "the probes must be answered while the transfers are still running"
    );
    down.unwrap();
    let up = up.unwrap();
    assert_eq!(up.size, run.up_bytes.len() as u64);
    assert_eq!(up.hash, run.up_hash);
    for (machine, who) in run.probes.iter().zip(&answered) {
        assert_eq!(who.value["node"], json!(machine), "{who:?}");
    }
}

/// Builds a relay `tower` and a target `studio` behind it, pairs a fresh `Link` with `tower`,
/// learns the fleet, and breaks the direct route to `studio` so it is reached sealed.
async fn tower_and_studio(
    root: &Path,
    legion_bin: &Path,
    options: LinkOptions,
) -> (NodeDirs, NodeDirs, Link) {
    let tower = NodeDirs::new(root, "tower", "tower", "127.0.0.1", true).expect("tower sshd");
    let studio = NodeDirs::new(root, "studio", "studio", "127.0.0.1", true).expect("studio sshd");
    wire_real_ssh_hop(root, &tower, "studio", &studio, legion_bin);
    fs::write(
        tower.legion_home.join("config/fleet.toml"),
        "[machines.tower]\nssh = \"127.0.0.1\"\n\n[machines.studio]\nssh = \"studio\"\n",
    )
    .unwrap();
    fs::write(
        studio.legion_home.join("config/fleet.toml"),
        "[machines.studio]\nssh = \"127.0.0.1\"\n",
    )
    .unwrap();
    let invite_out = run_legion(
        legion_bin,
        &tower,
        &[
            "device.invite",
            "name=handset",
            "role=owner",
            "allow_owner=true",
        ],
    );
    let link = Link::with_options(LinkConfig::default(), options);
    link.pair(invite_out["invite"].as_str().unwrap(), "handset")
        .await
        .unwrap();
    link.learn().await.unwrap();
    break_direct_port(&link, "studio");
    (tower, studio, link)
}

fn loopback_options() -> LinkOptions {
    LinkOptions {
        allow_loopback_endpoints: true,
        ..LinkOptions::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_sealed_upload_and_download_at_once_do_not_deadlock() {
    let Some(legion_bin) = real_legion_bin_with_sshd(
        "sealed_sessions::real_sealed_upload_and_download_at_once_do_not_deadlock",
    ) else {
        return;
    };
    let root = strict_tempdir();
    let (tower, studio, link) =
        tower_and_studio(root.path(), &legion_bin, loopback_options()).await;

    const SIZE: usize = 48 * 1024 * 1024;
    let down_bytes = pattern(SIZE, 11);
    let up_bytes = pattern(SIZE, 29);
    seed_bulk_file(&legion_bin, &studio, "files/down.bin", &down_bytes);
    let up_hash = seed_bulk_file(&legion_bin, &tower, "files/up-src.bin", &up_bytes);

    let warm = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(warm.value["door"], json!("ssh"));
    assert!(link.config().node("studio").unwrap().sealed);

    run_up_and_down_at_once(
        &link,
        UpAndDown {
            machine: "studio",
            down_path: "~/files/down.bin",
            down_bytes: &down_bytes,
            up_path: "~/files/up.bin",
            up_bytes: &up_bytes,
            up_hash: &up_hash,
            probes: &["studio", "tower"],
        },
        Duration::from_secs(120),
    )
    .await;

    link.close().await;
    assert_eq!(
        tunnel_audits(&tower, "studio").await,
        1,
        "the transfers and calls must share one tunnel"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_sealed_six_downloads_and_three_uploads_share_one_tunnel() {
    let Some(legion_bin) = real_legion_bin_with_sshd(
        "sealed_sessions::real_sealed_six_downloads_and_three_uploads_share_one_tunnel",
    ) else {
        return;
    };
    let root = strict_tempdir();
    // A session carries eight streams at once, so the ninth transfer waits for one of the others to
    // end. It may wait as long as connecting may take, which a busy machine needs more of.
    let options = LinkOptions {
        ssh_timeouts: SshTimeouts {
            connect: Duration::from_secs(60),
            ..SshTimeouts::default()
        },
        ..loopback_options()
    };
    let (tower, studio, link) = tower_and_studio(root.path(), &legion_bin, options).await;

    const SIZE: usize = 8 * 1024 * 1024;
    let mut downloads = Vec::new();
    for i in 0..6u8 {
        let bytes = Arc::new(pattern(SIZE, 10 + i));
        seed_bulk_file(&legion_bin, &studio, &format!("files/dl-{i}.bin"), &bytes);
        downloads.push(bytes);
    }
    let mut uploads = Vec::new();
    for i in 0..3u8 {
        let bytes = Arc::new(pattern(SIZE, 40 + i));
        let hash = seed_bulk_file(&legion_bin, &tower, &format!("files/ul-{i}.bin"), &bytes);
        uploads.push((bytes, hash));
    }

    let warm = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(warm.value["door"], json!("ssh"));

    tokio::time::timeout(Duration::from_secs(120), async {
        let mut set = tokio::task::JoinSet::new();
        for (i, expected) in downloads.into_iter().enumerate() {
            let link = link.clone();
            set.spawn(async move {
                let progress = AtomicUsize::new(0);
                download_and_compare(
                    &link,
                    "studio",
                    &format!("~/files/dl-{i}.bin"),
                    &expected,
                    &progress,
                )
                .await
                .unwrap_or_else(|err| panic!("download {i}: {err}"));
            });
        }
        for (i, (bytes, hash)) in uploads.into_iter().enumerate() {
            let link = link.clone();
            set.spawn(async move {
                let progress = AtomicUsize::new(0);
                let done = upload_bytes(
                    &link,
                    "studio",
                    &format!("~/files/uploaded-{i}.bin"),
                    &bytes,
                    &hash,
                    &progress,
                )
                .await
                .unwrap_or_else(|err| panic!("upload {i}: {err}"));
                assert_eq!(done.size, SIZE as u64);
                assert_eq!(done.hash, hash);
            });
        }
        while let Some(joined) = set.join_next().await {
            joined.unwrap();
        }
    })
    .await
    .expect("six downloads and three uploads through one tunnel must finish within 120 s");

    link.close().await;
    assert_eq!(
        tunnel_audits(&tower, "studio").await,
        1,
        "all nine transfers must share one tunnel"
    );
}

/// Forwards connections on a loopback port to `upstream` until `freeze` is cancelled, then stops
/// reading both sockets without closing them, like a peer that stopped reading entirely.
async fn spawn_freeze_proxy(
    upstream: std::net::SocketAddr,
    freeze: tokio_util::sync::CancellationToken,
    shutdown: tokio_util::sync::CancellationToken,
) -> u16 {
    async fn pump(
        mut from: tokio::net::tcp::OwnedReadHalf,
        mut to: tokio::net::tcp::OwnedWriteHalf,
        freeze: tokio_util::sync::CancellationToken,
        shutdown: tokio_util::sync::CancellationToken,
    ) {
        let mut buf = vec![0u8; 32 * 1024];
        loop {
            let read = tokio::select! {
                biased;
                () = shutdown.cancelled() => return,
                () = freeze.cancelled() => {
                    // Hold both sockets open, reading nothing, until the test ends.
                    shutdown.cancelled().await;
                    return;
                }
                res = from.read(&mut buf) => res,
            };
            match read {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if to.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            }
        }
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                biased;
                () = shutdown.cancelled() => return,
                res = listener.accept() => res,
            };
            let Ok((client, _)) = accepted else {
                return;
            };
            let Ok(server) = tokio::net::TcpStream::connect(upstream).await else {
                continue;
            };
            let (client_r, client_w) = client.into_split();
            let (server_r, server_w) = server.into_split();
            tokio::spawn(pump(client_r, server_w, freeze.clone(), shutdown.clone()));
            tokio::spawn(pump(server_r, client_w, freeze.clone(), shutdown.clone()));
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_sealed_stalled_peer_closes_its_tunnel_and_spares_the_relay_session() {
    let Some(legion_bin) = real_legion_bin_with_sshd(
        "sealed_sessions::real_sealed_stalled_peer_closes_its_tunnel_and_spares_the_relay_session",
    ) else {
        return;
    };

    let root = strict_tempdir();
    let tower = NodeDirs::new(root.path(), "tower", "tower", "127.0.0.1", true).unwrap();
    let studio1 = NodeDirs::new(root.path(), "studio1", "studio1", "127.0.0.1", true).unwrap();
    let studio2 = NodeDirs::new(root.path(), "studio2", "studio2", "127.0.0.1", true).unwrap();
    wire_real_ssh_hop(root.path(), &tower, "studio1", &studio1, &legion_bin);
    wire_real_ssh_hop(root.path(), &tower, "studio2", &studio2, &legion_bin);
    fs::write(
        tower.legion_home.join("config/fleet.toml"),
        "[machines.tower]\nssh = \"127.0.0.1\"\n\n[machines.studio1]\nssh = \"studio1\"\n\n[machines.studio2]\nssh = \"studio2\"\n",
    )
    .unwrap();
    for (node, name) in [(&studio1, "studio1"), (&studio2, "studio2")] {
        fs::write(
            node.legion_home.join("config/fleet.toml"),
            format!("[machines.{name}]\nssh = \"127.0.0.1\"\n"),
        )
        .unwrap();
    }

    // studio1's tunnels reach its sshd through a proxy the test can freeze.
    let freeze = tokio_util::sync::CancellationToken::new();
    let proxy_stop = tokio_util::sync::CancellationToken::new();
    let _stop_proxy = proxy_stop.clone().drop_guard();
    let upstream: std::net::SocketAddr =
        format!("127.0.0.1:{}", studio1.sshd.port).parse().unwrap();
    let proxy_port = spawn_freeze_proxy(upstream, freeze.clone(), proxy_stop.clone()).await;

    const UP_SIZE: usize = 64 * 1024 * 1024;
    let up_bytes = Arc::new(pattern(UP_SIZE, 77));
    let up_hash = seed_bulk_file(&legion_bin, &tower, "files/stall.bin", &up_bytes);

    let invite_out = run_legion(
        &legion_bin,
        &tower,
        &[
            "device.invite",
            "name=handset",
            "role=owner",
            "allow_owner=true",
        ],
    );
    // Short keepalives bound how long a stalled tunnel may hang: 2 s x (2 + 1) = 6 s. With less, a
    // pause of one process on the way also closes a session whose peer is only slow.
    let link = Link::with_options(
        LinkConfig::default(),
        LinkOptions {
            allow_loopback_endpoints: true,
            ssh_timeouts: SshTimeouts {
                keepalive_interval: Some(Duration::from_secs(2)),
                keepalive_max: 2,
                ..SshTimeouts::default()
            },
            ..LinkOptions::default()
        },
    );
    link.pair(invite_out["invite"].as_str().unwrap(), "handset")
        .await
        .unwrap();
    link.learn().await.unwrap();
    break_direct_port(&link, "studio1");
    break_direct_port(&link, "studio2");

    // Route studio1's own tunnel through the proxy now that pairing and learning are done.
    fs::write(
        studio1.legion_home.join("config/node.toml"),
        format!(
            "name = \"studio1\"\n\n[devices]\nhosts = [\"127.0.0.1\"]\nport = {proxy_port}\nuser = {:?}\nauthorized_keys = {}\nhost_keys = [{}]\n",
            studio1.sshd.user,
            toml_literal(&studio1.auth_keys),
            toml_literal(&studio1.sshd.host_key_pub),
        ),
    )
    .unwrap();

    let w1 = link
        .call_machine("studio1", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(w1.value["door"], json!("ssh"));
    let w2 = link
        .call_machine("studio2", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(w2.value["door"], json!("ssh"));

    let progress = Arc::new(AtomicUsize::new(0));
    let upload = {
        let link = link.clone();
        let up_hash = up_hash.clone();
        let up_bytes = Arc::clone(&up_bytes);
        let progress = Arc::clone(&progress);
        tokio::spawn(async move {
            upload_bytes(
                &link,
                "studio1",
                "~/files/stalled.bin",
                &up_bytes,
                &up_hash,
                &progress,
            )
            .await
        })
    };
    while progress.load(Ordering::SeqCst) < 4 * 1024 * 1024 {
        assert!(!upload.is_finished(), "the upload ended before the freeze");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    freeze.cancel();
    let frozen_at = Instant::now();

    // Less than the 60 s which the default keepalives give a silent peer.
    let limit = Duration::from_secs(45);

    // While studio1 reads nothing, the session to tower serves tower and studio2.
    let (tower_mid, studio2_mid) = tokio::time::timeout(limit, async {
        let t = link
            .call_machine("tower", "meta.whoami", json!({}), |_| {})
            .await
            .unwrap();
        let s2 = link
            .call_machine("studio2", "meta.whoami", json!({}), |_| {})
            .await
            .unwrap();
        (t, s2)
    })
    .await
    .expect("the session to tower must stay usable while studio1 reads nothing");
    assert_eq!(tower_mid.value["node"], json!("tower"));
    assert_eq!(studio2_mid.value["node"], json!("studio2"));
    assert_eq!(studio2_mid.value["door"], json!("ssh"));

    let stalled = tokio::time::timeout(limit, upload)
        .await
        .expect("the stalled upload must fail within 45 s of the freeze")
        .unwrap();
    let err = stalled.expect_err("an upload to a peer that reads nothing must fail");
    eprintln!(
        "stalled upload failed {:?} after the freeze with {err}",
        frozen_at.elapsed()
    );
    assert!(
        progress.load(Ordering::SeqCst) < UP_SIZE,
        "the upload must not have completed"
    );

    // The same session to tower still serves both machines afterwards.
    let tower_after = tokio::time::timeout(
        limit,
        link.call_machine("tower", "meta.whoami", json!({}), |_| {}),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(tower_after.value["node"], json!("tower"));
    let studio2_after = tokio::time::timeout(
        limit,
        link.call_machine("studio2", "meta.whoami", json!({}), |_| {}),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(studio2_after.value["node"], json!("studio2"));
    assert_eq!(studio2_after.value["door"], json!("ssh"));

    link.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_sealed_upload_and_download_at_once_through_two_hops() {
    let Some(legion_bin) = real_legion_bin_with_sshd(
        "sealed_sessions::real_sealed_upload_and_download_at_once_through_two_hops",
    ) else {
        return;
    };

    let root = strict_tempdir();
    let hop1 = NodeDirs::new(root.path(), "hop1", "hop1", "127.0.0.1", true).unwrap();
    let hop2 = NodeDirs::new(root.path(), "hop2", "hop2", "127.0.0.1", true).unwrap();
    let studio = NodeDirs::new(root.path(), "studio", "studio", "127.0.0.1", true).unwrap();
    // `hop2` relays in the middle of the chain, which only a plain login may do; `studio` ends it
    // and takes the hardened key.
    wire_real_owner_login_hop(root.path(), &hop1, "hop2", &hop2, &legion_bin);
    wire_real_ssh_hop(root.path(), &hop2, "studio", &studio, &legion_bin);
    fs::write(
        hop1.legion_home.join("config/fleet.toml"),
        "[machines.hop1]\nssh = \"127.0.0.1\"\n\n[machines.hop2]\nssh = \"hop2\"\n\n[machines.studio]\nvia = \"hop2\"\n",
    )
    .unwrap();
    fs::write(
        hop2.legion_home.join("config/fleet.toml"),
        "[machines.hop2]\nssh = \"127.0.0.1\"\n\n[machines.studio]\nssh = \"studio\"\n",
    )
    .unwrap();
    fs::write(
        studio.legion_home.join("config/fleet.toml"),
        "[machines.studio]\nssh = \"127.0.0.1\"\n",
    )
    .unwrap();

    const SIZE: usize = 48 * 1024 * 1024;
    let down_bytes = pattern(SIZE, 53);
    let up_bytes = pattern(SIZE, 71);
    seed_bulk_file(&legion_bin, &studio, "files/down.bin", &down_bytes);
    let up_hash = seed_bulk_file(&legion_bin, &hop1, "files/up-src.bin", &up_bytes);

    let invite_out = run_legion(
        &legion_bin,
        &hop1,
        &[
            "device.invite",
            "name=handset",
            "role=owner",
            "allow_owner=true",
        ],
    );
    let link = Link::with_options(LinkConfig::default(), loopback_options());
    let enrolled = link
        .pair(invite_out["invite"].as_str().unwrap(), "handset")
        .await
        .unwrap();
    assert_eq!(
        enrolled.fleet.get("studio").map(|o| o.status.as_str()),
        Some("synced"),
        "{enrolled:?}"
    );
    link.learn().await.unwrap();
    break_direct_port(&link, "hop2");
    break_direct_port(&link, "studio");

    let warm = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(warm.value["door"], json!("ssh"));
    assert_eq!(
        warm.route,
        Route::Relay {
            via: "hop1".to_owned()
        }
    );

    run_up_and_down_at_once(
        &link,
        UpAndDown {
            machine: "studio",
            down_path: "~/files/down.bin",
            down_bytes: &down_bytes,
            up_path: "~/files/up.bin",
            up_bytes: &up_bytes,
            up_hash: &up_hash,
            probes: &["studio", "hop1"],
        },
        Duration::from_secs(180),
    )
    .await;

    link.close().await;
}

/// What a pre-ratchet relayed content stream is doing while its machine's ratchet engages.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamDuringRatchet {
    /// Idle past the park timeout, so its channel is released and the next read reopens it.
    Parked,
    /// Read slowly the whole time, so it never parks and must switch at its next window.
    Live,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_sealed_pre_ratchet_content_stream_reopens_sealed_after_ratchet() {
    run_pre_ratchet_content_reopen(
        "sealed_sessions::real_sealed_pre_ratchet_content_stream_reopens_sealed_after_ratchet",
        StreamDuringRatchet::Parked,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_sealed_live_pre_ratchet_content_stream_switches_to_sealed_at_next_window() {
    run_pre_ratchet_content_reopen(
        "sealed_sessions::real_sealed_live_pre_ratchet_content_stream_switches_to_sealed_at_next_window",
        StreamDuringRatchet::Live,
    )
    .await;
}

/// Opens a content stream to studio over tower's legacy relay, makes studio ratchet while the
/// stream is `during`, then reads the rest: every later window must come over the sealed session
/// (a `stream.get` on studio with door `ssh`) and none over a new unsealed relay on tower.
async fn run_pre_ratchet_content_reopen(test_name: &str, during: StreamDuringRatchet) {
    let Some(legion_bin) = real_legion_bin_with_sshd(test_name) else {
        return;
    };

    let root = strict_tempdir();
    let Some(tower) = NodeDirs::new(root.path(), "tower", "tower", "127.0.0.1", true) else {
        return;
    };
    let Some(studio) = NodeDirs::new(root.path(), "studio", "studio", "127.0.0.1", true) else {
        return;
    };

    let studio_old_exec = root.path().join("studio-old.sh");
    let studio_new_exec = root.path().join("studio-new.sh");
    write_old_cap_wrapper(&studio_old_exec, &legion_bin, &studio, "stream.tunnel");
    write_node_wrapper(&studio_new_exec, &legion_bin, &studio);

    // Start with studio behind tower acting as a pre-tunnel target.
    fs::write(
        tower.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.tower]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&studio_old_exec),
        ),
    )
    .unwrap();
    fs::write(
        studio.legion_home.join("config/fleet.toml"),
        "[machines.studio]\nssh = \"127.0.0.1\"\n",
    )
    .unwrap();

    // Large enough that many windows remain after the ratchet, whatever was read ahead.
    const FILE_SIZE: usize = 8 * 1024 * 1024;
    let media = pattern(FILE_SIZE, 33);
    seed_bulk_file(&legion_bin, &studio, "files/media.bin", &media);

    let invite_out = run_legion(
        &legion_bin,
        &tower,
        &[
            "device.invite",
            "name=handset",
            "role=owner",
            "allow_owner=true",
        ],
    );
    let link = Link::with_options(
        LinkConfig::default(),
        LinkOptions {
            allow_loopback_endpoints: true,
            ..LinkOptions::default()
        },
    );
    link.pair(invite_out["invite"].as_str().unwrap(), "handset")
        .await
        .unwrap();
    link.learn().await.unwrap();
    break_direct_port(&link, "studio");

    let tower_legacy_gets = || {
        audit_entries(&tower)
            .iter()
            .filter(|e| e["tool"] == json!("stream.get") && e["target"] == json!("studio"))
            .count()
    };

    // 1. Open ContentStream BEFORE studio ratchets (falls back to legacy unsealed relay on tower).
    let opening = Instant::now();
    let mut stream = link
        .open_content("studio", "~/files/media.bin", 0, None)
        .await
        .unwrap();
    assert!(
        !link.config().node("studio").unwrap().sealed,
        "legacy relay open must not engage ratchet yet"
    );
    let mut got = vec![0u8; 64 * 1024];
    stream.read_exact(&mut got).await.unwrap();

    // The rest is read by a task that either waits (parked) or keeps reading 4 KiB every 50 ms
    // (live, well inside the 2 s park timeout) until the ratchet has engaged.
    let ratcheted = tokio_util::sync::CancellationToken::new();
    let tail_task = {
        let ratcheted = ratcheted.clone();
        tokio::spawn(async move {
            let mut tail = Vec::new();
            if during == StreamDuringRatchet::Live {
                let mut buf = vec![0u8; 4096];
                while !ratcheted.is_cancelled() {
                    let n = stream.read(&mut buf).await.unwrap();
                    assert!(n > 0, "the stream ended before the ratchet engaged");
                    tail.extend_from_slice(&buf[..n]);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            } else {
                ratcheted.cancelled().await;
            }
            stream.read_to_end(&mut tail).await.unwrap();
            tail
        })
    };
    if during == StreamDuringRatchet::Parked {
        // Wait past DEFAULT_IDLE_PARK_TIMEOUT (2 s) so the legacy channel parks and releases its
        // SSH slot. tower writes the stream's entry then, and for an open one after 60 s.
        while tower_legacy_gets() == 0 {
            assert!(
                opening.elapsed() < Duration::from_secs(40),
                "the idle legacy stream did not park"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    // 2. Upgrade studio behind tower to new_bin and complete one sealed RPC so studio ratchets.
    fs::write(
        tower.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.tower]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&studio_new_exec),
        ),
    )
    .unwrap();
    let sealed_who = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(sealed_who.value["door"], json!("ssh"));
    assert!(link.config().node("studio").unwrap().sealed);

    // Record tower's legacy `stream.get` audit count BEFORE the stream goes on.
    let tower_legacy_gets_before = tower_legacy_gets();

    // 3. Read the remaining bytes from the SAME ContentStream: it MUST continue transparently
    //    through the sealed session (door == "ssh" on studio) and NEVER open a new unsealed
    //    `op: "relay"` `stream.get` on tower.
    ratcheted.cancel();
    let tail = tokio::time::timeout(Duration::from_secs(60), tail_task)
        .await
        .expect("the rest of the stream must arrive within 60 s")
        .unwrap();
    got.extend_from_slice(&tail);
    assert!(
        got == media,
        "the reopened stream must deliver the file intact"
    );

    link.close().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // A live legacy stream writes its own coalesced audit entry on tower when the switch closes
    // it; a parked one already wrote it when it parked. Neither may add a new relayed stream.
    let legacy_entry_still_open = usize::from(during == StreamDuringRatchet::Live);
    let tower_legacy_gets_after = tower_legacy_gets();
    assert!(
        tower_legacy_gets_after <= tower_legacy_gets_before + legacy_entry_still_open,
        "the stream must not send new unsealed legacy `stream.get` calls through tower \
         ({tower_legacy_gets_before} before, {tower_legacy_gets_after} after)"
    );
    let studio_sealed_gets = audit_entries(&studio)
        .iter()
        .filter(|e| e["tool"] == json!("stream.get") && e["door"] == json!("ssh"))
        .count();
    assert!(
        studio_sealed_gets >= 1,
        "studio audit must record the rest of the stream as a stream.get over door=ssh (sealed)"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_sealed_own_sshd_unreachable_pre_ratchet_falls_back_post_ratchet_fails() {
    let Some(legion_bin) = real_legion_bin_with_sshd(
        "sealed_sessions::real_sealed_own_sshd_unreachable_pre_ratchet_falls_back_post_ratchet_fails",
    ) else {
        return;
    };

    let root = strict_tempdir();
    let Some(tower) = NodeDirs::new(root.path(), "tower", "tower", "127.0.0.1", true) else {
        return;
    };
    let Some(studio) = NodeDirs::new(root.path(), "studio", "studio", "127.0.0.1", true) else {
        return;
    };
    let studio_exec = root.path().join("studio-exec.sh");
    write_node_wrapper(&studio_exec, &legion_bin, &studio);
    fs::write(
        tower.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.tower]\nssh = \"127.0.0.1\"\n\n[machines.studio]\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&studio_exec),
        ),
    )
    .unwrap();
    fs::write(
        studio.legion_home.join("config/fleet.toml"),
        "[machines.studio]\nssh = \"127.0.0.1\"\n",
    )
    .unwrap();
    let payload = b"own-sshd-fallback-bytes";
    fs::write(studio.user_home.join("files/note.txt"), payload).unwrap();

    let invite_out = run_legion(
        &legion_bin,
        &tower,
        &[
            "device.invite",
            "name=handset",
            "role=owner",
            "allow_owner=true",
        ],
    );
    let link = Link::with_options(
        LinkConfig::default(),
        LinkOptions {
            allow_loopback_endpoints: true,
            ..LinkOptions::default()
        },
    );
    link.pair(invite_out["invite"].as_str().unwrap(), "handset")
        .await
        .unwrap();
    link.learn().await.unwrap();
    break_direct_port(&link, "studio");

    let real_studio_port = studio.sshd.port;
    let dead_port = unused_loopback_port();
    let write_studio_port = |port: u16| {
        fs::write(
            studio.legion_home.join("config/node.toml"),
            format!(
                "name = \"studio\"\n\n[devices]\nhosts = [\"127.0.0.1\"]\nport = {port}\nuser = {:?}\nauthorized_keys = {}\nhost_keys = [{}]\n",
                studio.sshd.user,
                toml_literal(&studio.auth_keys),
                toml_literal(&studio.sshd.host_key_pub),
            ),
        )
        .unwrap();
    };

    // 1. Pre-ratchet: studio cannot reach its own sshd -> returns `own_sshd_unreachable`, and
    //    legion-link falls back to the legacy unsealed relay path on `tower`.
    write_studio_port(dead_port);
    let pre_who = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(pre_who.value["node"], json!("studio"));
    assert_eq!(pre_who.value["door"], json!("rpc"));
    assert!(!link.config().node("studio").unwrap().sealed);

    let mut pre_content = link
        .open_content("studio", "~/files/note.txt", 0, None)
        .await
        .unwrap();
    let mut got = Vec::new();
    pre_content.read_to_end(&mut got).await.unwrap();
    assert_eq!(got, payload);

    // 2. Restore studio's own sshd port and complete one sealed session -> ratchet engages.
    write_studio_port(real_studio_port);
    let sealed_who = link
        .call_machine("studio", "meta.whoami", json!({}), |_| {})
        .await
        .unwrap();
    assert_eq!(sealed_who.value["door"], json!("ssh"));
    assert!(link.config().node("studio").unwrap().sealed);
    link.close().await;

    // 3. Post-ratchet: break studio's own sshd port again -> no route may fall back to the legacy
    //    relay; each fails with Unreachable + details.reason == "own_sshd_unreachable".
    write_studio_port(dead_port);
    for (op, err) in [
        (
            "call_machine",
            link.call_machine("studio", "meta.whoami", json!({}), |_| {})
                .await
                .unwrap_err(),
        ),
        (
            "tools_machine",
            link.tools_machine("studio").await.unwrap_err(),
        ),
        (
            "open_content",
            link.open_content("studio", "~/files/note.txt", 0, None)
                .await
                .err()
                .unwrap(),
        ),
        (
            "open_put",
            link.open_put(
                "studio",
                PutRequest {
                    path: "~/files/refused.bin".to_owned(),
                    size: 5,
                    hash: format!("blake3:{}", "0".repeat(64)),
                    mode: None,
                    mtime: None,
                    if_exists: PutIfExists::Replace,
                },
            )
            .await
            .err()
            .unwrap(),
        ),
    ] {
        assert_eq!(err.code, ErrorCode::Unreachable, "{op}: {err}");
        assert_eq!(
            err.details.as_ref().and_then(|d| d.get("reason")),
            Some(&json!(REASON_OWN_SSHD_UNREACHABLE)),
            "{op}: {err}"
        );
    }

    link.close().await;
}

/// Rewrites `node`'s `node.toml` so it advertises `port` as its own sshd, which lets a test make
/// a target unable to reach its own sshd (and so unable to open a sealed tunnel) while it stays
/// reachable through its relay.
fn advertise_own_sshd_port(node: &NodeDirs, name: &str, port: u16) {
    fs::write(
        node.legion_home.join("config/node.toml"),
        format!(
            "name = {name:?}\n\n[devices]\nhosts = [\"127.0.0.1\"]\nport = {port}\nuser = {:?}\nauthorized_keys = {}\nhost_keys = [{}]\n",
            node.sshd.user,
            toml_literal(&node.auth_keys),
            toml_literal(&node.sshd.host_key_pub),
        ),
    )
    .unwrap();
}

fn whoami_calls(node: &NodeDirs) -> usize {
    audit_entries(node)
        .iter()
        .filter(|e| e["tool"] == json!("meta.whoami"))
        .count()
}

/// A fleet-wide call once some machines have an engaged ratchet: `tower` relays `studio` and `nas`
/// (both ratcheted), `pi` (learned but never sealed) and `laptop` (unreachable). Ratcheted machines
/// must be answered over their own sealed sessions, `nas`, which cannot open one, must get its own
/// error entry without ever being relayed unsealed, the rest must go through `tower`'s fan-out as
/// before, and everything must merge into the usual `results` shape, for `all` and for a list.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_sealed_fan_out_splits_ratcheted_machines_from_the_relay() {
    let Some(legion_bin) = real_legion_bin_with_sshd(
        "sealed_sessions::real_sealed_fan_out_splits_ratcheted_machines_from_the_relay",
    ) else {
        return;
    };
    let root = strict_tempdir();
    let root = root.path();
    let tower = NodeDirs::new(root, "tower", "tower", "127.0.0.1", true).expect("tower sshd");
    let studio = NodeDirs::new(root, "studio", "studio", "127.0.0.1", true).expect("studio sshd");
    let pi = NodeDirs::new(root, "pi", "pi", "127.0.0.1", true).expect("pi sshd");
    let nas = NodeDirs::new(root, "nas", "nas", "127.0.0.1", true).expect("nas sshd");
    wire_real_ssh_hop(root, &tower, "studio", &studio, &legion_bin);
    wire_real_ssh_hop(root, &tower, "nas", &nas, &legion_bin);
    let pi_exec = root.join("pi-exec.sh");
    write_node_wrapper(&pi_exec, &legion_bin, &pi);
    fs::write(
        tower.legion_home.join("config/fleet.toml"),
        format!(
            "[machines.tower]\nssh = \"127.0.0.1\"\n\n[machines.studio]\nssh = \"studio\"\n\n[machines.nas]\nssh = \"nas\"\n\n[machines.pi]\ncommand = [{}, \"rpc\"]\n\n[machines.laptop]\ncommand = [{}, \"rpc\"]\n",
            toml_literal(&pi_exec),
            toml_literal(&root.join("laptop-is-gone")),
        ),
    )
    .unwrap();
    for (node, name) in [(&studio, "studio"), (&nas, "nas"), (&pi, "pi")] {
        fs::write(
            node.legion_home.join("config/fleet.toml"),
            format!("[machines.{name}]\nssh = \"127.0.0.1\"\n"),
        )
        .unwrap();
    }
    let invite_out = run_legion(
        &legion_bin,
        &tower,
        &[
            "device.invite",
            "name=handset",
            "role=owner",
            "allow_owner=true",
        ],
    );
    let link = Link::with_options(LinkConfig::default(), loopback_options());
    link.pair(invite_out["invite"].as_str().unwrap(), "handset")
        .await
        .unwrap();
    link.learn().await.unwrap();
    for machine in ["studio", "nas", "pi"] {
        break_direct_port(&link, machine);
    }

    // Engage the ratchet on studio and nas only; pi stays learned but unsealed.
    for machine in ["studio", "nas"] {
        let who = link
            .call_machine(machine, "meta.whoami", json!({}), |_| {})
            .await
            .unwrap();
        assert_eq!(who.value["door"], json!("ssh"), "{machine}: {who:?}");
        assert!(link.config().node(machine).unwrap().sealed, "{machine}");
    }
    assert!(!link.config().node("pi").unwrap().sealed);
    link.close().await;

    // nas can no longer reach its own sshd, but tower can still reach nas over ssh, so an
    // unsealed fan-out through tower would answer for it.
    advertise_own_sshd_port(&nas, "nas", unused_loopback_port());
    let nas_whoami_before = whoami_calls(&nas);

    let mut events = Vec::new();
    let (answering, all) = tokio::time::timeout(
        Duration::from_secs(60),
        link.call_any_with_id(
            None,
            Some("tower"),
            "exec.run",
            json!({"argv": ["echo", "fan-out"]}),
            Some(json!("all")),
            |event| events.push(event),
        ),
    )
    .await
    .expect("the split fan-out must finish within 60 s")
    .unwrap();
    assert_eq!(answering, "tower");
    let results = all["results"]
        .as_object()
        .unwrap_or_else(|| panic!("{all}"));
    let mut names: Vec<&str> = results.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(names, ["laptop", "nas", "pi", "studio", "tower"], "{all}");
    for machine in ["tower", "studio", "pi"] {
        assert_eq!(
            results[machine]["ok"]["exit_code"],
            json!(0),
            "{machine}: {all}"
        );
    }
    // Every machine's output arrives as an event. A session stamps its events with its own
    // machine, so studio's come from its sealed session and the fan-out's from tower.
    let stdout_from = |machine: &str| {
        events
            .iter()
            .filter(|e| {
                e["machine"] == json!(machine)
                    && e["kind"] == json!("stdout")
                    && e["data"].as_str().is_some_and(|d| d.contains("fan-out"))
            })
            .count()
    };
    assert_eq!(stdout_from("studio"), 1, "{events:?}");
    assert_eq!(stdout_from("tower"), 2, "tower's own and pi's: {events:?}");
    let nas_err = &results["nas"]["error"];
    assert_eq!(nas_err["code"], json!("unreachable"), "{all}");
    assert_eq!(
        nas_err["details"]["reason"],
        json!(REASON_OWN_SSHD_UNREACHABLE),
        "{all}"
    );
    assert_eq!(nas_err["machine"], json!("nas"), "{all}");
    assert!(results["laptop"]["error"].is_object(), "{all}");
    assert_eq!(
        whoami_calls(&nas),
        nas_whoami_before,
        "nas must not be reached through tower's unsealed fan-out"
    );

    // Who answered which machine: studio over its sealed session, pi through tower's fan-out.
    let (_, who) = link
        .call_any_with_id(
            None,
            Some("tower"),
            "meta.whoami",
            json!({}),
            Some(json!(["studio", "pi", "nas"])),
            |_| {},
        )
        .await
        .unwrap();
    let results = who["results"]
        .as_object()
        .unwrap_or_else(|| panic!("{who}"));
    assert_eq!(results.len(), 3, "{who}");
    assert_eq!(results["studio"]["ok"]["node"], json!("studio"), "{who}");
    assert_eq!(results["studio"]["ok"]["door"], json!("ssh"), "{who}");
    assert_eq!(results["pi"]["ok"]["node"], json!("pi"), "{who}");
    assert_eq!(results["pi"]["ok"]["door"], json!("rpc"), "{who}");
    assert_eq!(
        results["nas"]["error"]["code"],
        json!("unreachable"),
        "{who}"
    );
    assert_eq!(
        results["nas"]["error"]["details"]["reason"],
        json!(REASON_OWN_SSHD_UNREACHABLE),
        "nas's own refusal must survive the later relay candidates' plain failures: {who}"
    );
    assert!(!link.config().node("pi").unwrap().sealed);
    assert_eq!(whoami_calls(&nas), nas_whoami_before);

    // A one-machine list keeps today's shape: the bare result, not a fan-out.
    let (_, single) = link
        .call_any_with_id(
            None,
            Some("tower"),
            "meta.whoami",
            json!({}),
            Some(json!(["studio"])),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(single["node"], json!("studio"), "{single}");
    assert_eq!(single["door"], json!("ssh"), "{single}");

    link.close().await;
}
