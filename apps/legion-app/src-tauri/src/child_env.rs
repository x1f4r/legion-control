//! Sanitized environments for child processes the desktop app starts.
//!
//! A Linux AppImage runs with its own library paths and mount variables (`LD_LIBRARY_PATH`,
//! `APPDIR`, `APPIMAGE` and friends). A process the app starts inherits them unless they are
//! removed, and many programs break or load the wrong libraries when they do. The update
//! supervisor and the "Open in another app" launcher both start children from this one filter.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};

/// Fallback sanitized `PATH` passed to a child if the user had no safe entries.
const RELAUNCH_FALLBACK_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

/// Sanitized environment for a child the desktop app starts: the detached Unix swap supervisor,
/// the relaunched desktop app, or the launcher that opens a file in another app.
#[derive(Clone, Debug)]
pub struct SanitizedUnixEnv {
    /// Minimal safe session variables for the child (no `PATH`, no `LD_*`, no `APPDIR`).
    pub session_vars: BTreeMap<OsString, OsString>,
    /// Sanitized `PATH` for the child (the swap supervisor's own shell never uses it; it restores
    /// it only inside the relaunched app).
    pub relaunch_path: OsString,
}

/// Strips every AppImage mount variable, dynamic-linker override, shell-injection variable, and
/// `$APPDIR`/temporary-directory entry from `raw_env` so no child the app starts (swap supervisor,
/// relaunched desktop app, file opener) inherits hijacked paths or libraries.
pub fn build_sanitized_unix_env<I>(raw_env: I, explicit_appdir: Option<&Path>) -> SanitizedUnixEnv
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let raw_map: BTreeMap<OsString, OsString> = raw_env.into_iter().collect();

    let mut forbidden_prefixes: Vec<PathBuf> = vec![
        PathBuf::from("/tmp"),
        PathBuf::from("/var/tmp"),
        PathBuf::from("/dev/shm"),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/private/var/tmp"),
    ];
    let sys_tmp = std::env::temp_dir();
    forbidden_prefixes.push(sys_tmp.clone());
    if let Ok(c) = fs::canonicalize(&sys_tmp) {
        forbidden_prefixes.push(c);
    }
    if let Some(appdir) = explicit_appdir
        .map(Path::to_path_buf)
        .or_else(|| raw_map.get(OsStr::new("APPDIR")).map(PathBuf::from))
        && !appdir.as_os_str().is_empty()
    {
        forbidden_prefixes.push(appdir.clone());
        if let Ok(c) = fs::canonicalize(&appdir) {
            forbidden_prefixes.push(c);
        }
    }

    let is_forbidden_entry = |entry: &Path| -> bool {
        if !entry.is_absolute() {
            return true;
        }
        let s = entry.to_string_lossy();
        if s.contains("/.mount_") || s.contains("/appimage_extracted_") {
            return true;
        }
        forbidden_prefixes.iter().any(|p| entry.starts_with(p))
    };

    let filter_colon_list = |val: &OsStr| -> Option<OsString> {
        let kept: Vec<PathBuf> = std::env::split_paths(val)
            .filter(|p| !p.as_os_str().is_empty() && !is_forbidden_entry(p))
            .collect();
        if kept.is_empty() {
            None
        } else {
            std::env::join_paths(kept).ok()
        }
    };

    let relaunch_path = raw_map
        .get(OsStr::new("PATH"))
        .and_then(|v| filter_colon_list(v))
        .unwrap_or_else(|| OsString::from(RELAUNCH_FALLBACK_PATH));

    const ALLOWED_EXACT: &[&str] = &[
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "LANG",
        "LANGUAGE",
        "TERM",
        "COLORTERM",
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "XAUTHORITY",
        "XDG_RUNTIME_DIR",
        "XDG_CURRENT_DESKTOP",
        "XDG_SESSION_TYPE",
        "XDG_SESSION_CLASS",
        "XDG_SESSION_DESKTOP",
        "XDG_SEAT",
        "XDG_VTNR",
        "XDG_CACHE_HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "DBUS_SESSION_BUS_ADDRESS",
        "SSH_AUTH_SOCK",
        "TZ",
        "DESKTOP_SESSION",
        "GDMSESSION",
        "QT_QPA_PLATFORM",
        "MOZ_ENABLE_WAYLAND",
        "GTK_IM_MODULE",
        "QT_IM_MODULE",
        "QT4_IM_MODULE",
        "CLUTTER_IM_MODULE",
        "SDL_IM_MODULE",
        "GLFW_IM_MODULE",
        "XMODIFIERS",
        "INPUT_METHOD",
        "IMSETTINGS_MODULE",
        "QT_IM_MODULES",
        "IBUS_ADDRESS",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "all_proxy",
        "LEGION_HOME",
        #[cfg(debug_assertions)]
        "LEGION_APP_READY_FILE",
        #[cfg(debug_assertions)]
        "LEGION_APP_ALLOW_LOOPBACK_ENDPOINTS",
    ];
    const FILTERED_PATH_LISTS: &[&str] =
        &["XDG_DATA_DIRS", "XDG_CONFIG_DIRS", "MANPATH", "INFOPATH"];

    let mut session_vars = BTreeMap::new();
    for (k, v) in &raw_map {
        let Some(key) = k.to_str() else {
            continue;
        };
        if FILTERED_PATH_LISTS.contains(&key) {
            if let Some(filtered) = filter_colon_list(v) {
                session_vars.insert(k.clone(), filtered);
            }
            continue;
        }
        let allowed =
            ALLOWED_EXACT.contains(&key) || key.starts_with("LC_") || key.starts_with("WEBKIT_");
        if allowed {
            // Even for allowed single-path vars (e.g. XDG_DATA_HOME), drop if pointing inside APPDIR.
            if key.starts_with("XDG_") && key.ends_with("_HOME") && is_forbidden_entry(Path::new(v))
            {
                continue;
            }
            session_vars.insert(k.clone(), v.clone());
        } else if key == "APPIMAGE_EXTRACT_AND_RUN"
            && (v == OsStr::new("1") || v.to_string_lossy().eq_ignore_ascii_case("true"))
        {
            session_vars.insert(k.clone(), OsString::from("1"));
        }
    }

    SanitizedUnixEnv {
        session_vars,
        relaunch_path,
    }
}
