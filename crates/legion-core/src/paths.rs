//! Where Legion keeps its configuration and its state.
//!
//! This is the only place in the workspace that decides those directories, so a test that sets
//! `LEGION_HOME` can be sure nothing it runs reads or writes the real ones.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use legion_proto::{ErrorBody, ErrorCode};

/// The directories a node reads and writes, and the home directory `~` stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    config: PathBuf,
    state: PathBuf,
    home: Option<PathBuf>,
    explicit_home: Option<PathBuf>,
    /// The legion program this node runs, when a test names one; otherwise the running executable.
    program: Option<PathBuf>,
    /// Where the system keeps applications' data for this account, when the environment moves it
    /// from the default: what the Legion app keeps there is protected. It only ever adds a place
    /// to protect, so it is read even where Legion's own directories ignore the environment.
    app_data: Vec<PathBuf>,
}

impl Paths {
    /// The directories for this process, from its environment:
    ///
    /// | | Unix | Windows |
    /// | --- | --- | --- |
    /// | configuration | `$XDG_CONFIG_HOME/legion` or `~/.config/legion` | `%APPDATA%\legion` |
    /// | state | `$XDG_STATE_HOME/legion` or `~/.local/state/legion` | `%LOCALAPPDATA%\legion` |
    ///
    /// `LEGION_HOME`, when set, replaces both with `$LEGION_HOME/config` and `$LEGION_HOME/state`.
    /// It does not change what `~` means.
    pub fn from_env() -> Result<Paths, ErrorBody> {
        let var = |name: &str| std::env::var_os(name);
        let home = env_home(&var);
        resolve(&var, home, cfg!(windows))
    }

    /// Builds [`Paths`] pinned to an explicit absolute `LEGION_HOME` root (such as from
    /// `legion gate --home <path>`), reading only the OS user home directory from the environment
    /// so `~` still expands normally.
    pub fn from_explicit_home(root: impl Into<PathBuf>) -> Result<Paths, ErrorBody> {
        let root = root.into();
        if !root.is_absolute() {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("--home {} must be an absolute path.", root.display()),
            )
            .with_hint("Pass an absolute directory path to --home."));
        }
        let var = |name: &str| std::env::var_os(name);
        let mut paths = Paths::under(root);
        paths.home = env_home(&var);
        paths.app_data = moved_app_data(&var, paths.home.as_deref(), cfg!(windows));
        Ok(paths)
    }

    /// Builds [`Paths`] pinned to explicit absolute configuration and state directories (such as
    /// from `legion gate --config-dir <cfg> --state-dir <state>`), ignoring `LEGION_HOME`,
    /// `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `APPDATA`, and `LOCALAPPDATA`.
    pub fn from_explicit_dirs(
        config: impl Into<PathBuf>,
        state: impl Into<PathBuf>,
    ) -> Result<Paths, ErrorBody> {
        let config = config.into();
        let state = state.into();
        if !config.is_absolute() {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!(
                    "--config-dir {} must be an absolute path.",
                    config.display()
                ),
            )
            .with_hint("Pass an absolute directory path to --config-dir."));
        }
        if !state.is_absolute() {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!("--state-dir {} must be an absolute path.", state.display()),
            )
            .with_hint("Pass an absolute directory path to --state-dir."));
        }
        let var = |name: &str| std::env::var_os(name);
        let home = env_home(&var);
        Ok(Paths {
            config,
            state,
            app_data: moved_app_data(&var, home.as_deref(), cfg!(windows)),
            home,
            explicit_home: None,
            program: None,
        })
    }

    /// Builds the default [`Paths`] for `legion gate` when no `--home` or
    /// `--config-dir`/`--state-dir` flags were given, completely ignoring `LEGION_HOME`,
    /// `XDG_CONFIG_HOME`, and `XDG_STATE_HOME` so an SSH client cannot redirect policy lookup via
    /// `AcceptEnv`/`SendEnv`.
    pub fn from_gate_default() -> Result<Paths, ErrorBody> {
        let var = |name: &str| std::env::var_os(name);
        let home = env_home(&var);
        resolve_gate_default(&var, home, cfg!(windows))
    }

    /// The directories `LEGION_HOME=<root>` would give, without reading the environment. A test
    /// uses this to run a node inside its own temporary directory.
    pub fn under(root: impl Into<PathBuf>) -> Paths {
        let root = root.into();
        Paths {
            config: root.join("config"),
            state: root.join("state"),
            home: None,
            explicit_home: Some(root),
            program: None,
            app_data: Vec::new(),
        }
    }

    /// The explicit `LEGION_HOME` root when Legion is running from a non-default home, or `None`
    /// when using the account's standard config/state directories.
    pub fn explicit_home(&self) -> Option<&Path> {
        self.explicit_home.as_deref()
    }

    /// The same directories, with `~` standing for `home`.
    #[must_use]
    pub fn with_home(mut self, home: impl Into<PathBuf>) -> Paths {
        self.home = Some(home.into());
        self
    }

    /// The same directories, with `program` standing for the path recorded for the legion
    /// executable this node runs, as a test names it instead of its own test binary.
    #[must_use]
    pub fn with_program(mut self, program: impl Into<PathBuf>) -> Paths {
        self.program = Some(program.into());
        self
    }

    /// The legion executable this node runs, and that every forced `legion gate` command names:
    /// the one [`Paths::with_program`] gave, or the running executable as recorded at startup.
    /// It is that path whether or not a file is there now, as while an update replaces it.
    pub fn program(&self) -> Option<PathBuf> {
        let recorded = match &self.program {
            Some(program) => program.clone(),
            None => crate::exe::recorded_exe()?,
        };
        Some(crate::exe::without_deleted_suffix(&recorded))
    }

    /// The same directories, with `dir` standing for application data the environment moved, as
    /// a test names it.
    #[must_use]
    pub fn with_app_data_dir(mut self, dir: impl Into<PathBuf>) -> Paths {
        self.app_data.push(dir.into());
        self
    }

    /// Where the system keeps applications' data for this account, when the environment moves it
    /// from the default the built-in secret locations name: `$XDG_DATA_HOME` on Linux, `%APPDATA%`
    /// and `%LOCALAPPDATA%` on Windows.
    pub fn app_data_dirs(&self) -> &[PathBuf] {
        &self.app_data
    }

    /// Where the configuration files live. It may not exist: every file then takes its default.
    pub fn config_dir(&self) -> &Path {
        &self.config
    }

    /// Where the node writes what it keeps: the audit log and, later, jobs.
    pub fn state_dir(&self) -> &Path {
        &self.state
    }

    /// The directory `~` stands for, when one is known.
    pub fn home(&self) -> Option<&Path> {
        self.home.as_deref()
    }

    /// A configuration file, by its name, such as `policy.toml`.
    pub fn config_file(&self, name: &str) -> PathBuf {
        self.config.join(name)
    }

    /// Where user-defined extension tools live (`tools.d/*.toml`).
    pub fn tools_dir(&self) -> PathBuf {
        self.config.join("tools.d")
    }

    /// The audit log, one JSON object per line.
    pub fn audit_log(&self) -> PathBuf {
        self.state.join("audit.jsonl")
    }

    /// The file whose kernel lock orders writers and readers of the audit log.
    pub fn audit_lock(&self) -> PathBuf {
        self.state.join("audit.lock")
    }

    /// Where cached file thumbnails live inside the node's state directory.
    pub fn thumb_cache_dir(&self) -> PathBuf {
        self.state.join("thumb-cache")
    }
}

fn env_home(var: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    var(home_variable(cfg!(windows)))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(std::env::home_dir)
}

fn home_variable(windows: bool) -> &'static str {
    if windows { "USERPROFILE" } else { "HOME" }
}

/// Application data directories the environment moves from where they are by default under the
/// home directory: `$XDG_DATA_HOME` (absolute, as the XDG specification requires) on Linux, and the
/// roaming and local application data on Windows. macOS keeps them in `~/Library` whatever the
/// environment says.
fn moved_app_data(
    var: &dyn Fn(&str) -> Option<OsString>,
    home: Option<&Path>,
    windows: bool,
) -> Vec<PathBuf> {
    let defaults: &[(&str, &[&str])] = if windows {
        &[
            ("APPDATA", &["AppData", "Roaming"]),
            ("LOCALAPPDATA", &["AppData", "Local"]),
        ]
    } else if cfg!(target_os = "macos") {
        &[]
    } else {
        &[("XDG_DATA_HOME", &[".local", "share"])]
    };
    defaults
        .iter()
        .filter_map(|(name, under_home)| {
            let dir = var(name)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .filter(|dir| windows || dir.is_absolute())?;
            let default = home.map(|home| {
                under_home
                    .iter()
                    .fold(home.to_path_buf(), |path, part| path.join(part))
            });
            (default.as_deref() != Some(dir.as_path())).then_some(dir)
        })
        .collect()
}

/// The directories for an environment given as a lookup, so both platforms' rules can be tested on
/// either.
fn resolve(
    var: &dyn Fn(&str) -> Option<OsString>,
    home: Option<PathBuf>,
    windows: bool,
) -> Result<Paths, ErrorBody> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());

    if let Some(root) = set("LEGION_HOME") {
        let root = std::path::absolute(PathBuf::from(&root)).map_err(|error| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "LEGION_HOME is {}, which is relative, and the current directory cannot be read to resolve it: {error}.",
                    PathBuf::from(root).display()
                ),
            )
            .with_hint("Set LEGION_HOME to an absolute path.")
        })?;
        let mut paths = Paths::under(root);
        paths.app_data = moved_app_data(var, home.as_deref(), windows);
        paths.home = home;
        return Ok(paths);
    }

    let (config, state) = if windows {
        let config = set("APPDATA").map(|dir| PathBuf::from(dir).join("legion"));
        let state = set("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("legion"));
        (config, state)
    } else {
        // The XDG specification says a relative value is invalid and is to be ignored.
        let xdg = |name: &str| set(name).map(PathBuf::from).filter(|dir| dir.is_absolute());
        let under_home = |rest: &[&str]| {
            home.as_ref()
                .map(|home| rest.iter().fold(home.clone(), |path, part| path.join(part)))
        };
        let config = xdg("XDG_CONFIG_HOME")
            .map(|dir| dir.join("legion"))
            .or_else(|| under_home(&[".config", "legion"]));
        let state = xdg("XDG_STATE_HOME")
            .map(|dir| dir.join("legion"))
            .or_else(|| under_home(&[".local", "state", "legion"]));
        (config, state)
    };

    match (config, state) {
        (Some(config), Some(state)) => Ok(Paths {
            config,
            state,
            app_data: moved_app_data(var, home.as_deref(), windows),
            home,
            explicit_home: None,
            program: None,
        }),
        _ => {
            let missing = if windows {
                "APPDATA and LOCALAPPDATA are"
            } else {
                "HOME is"
            };
            Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("Legion cannot tell where its files live: {missing} not set."),
            )
            .with_hint("Set LEGION_HOME to the directory Legion should keep its files in."))
        }
    }
}

fn resolve_gate_default(
    var: &dyn Fn(&str) -> Option<OsString>,
    home: Option<PathBuf>,
    windows: bool,
) -> Result<Paths, ErrorBody> {
    let set = |name: &str| var(name).filter(|value| !value.is_empty());
    let (config, state) = if windows {
        let config = set("APPDATA").map(|dir| PathBuf::from(dir).join("legion"));
        let state = set("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("legion"));
        (config, state)
    } else {
        let config = home.as_ref().map(|h| h.join(".config").join("legion"));
        let state = home
            .as_ref()
            .map(|h| h.join(".local").join("state").join("legion"));
        (config, state)
    };
    match (config, state) {
        (Some(config), Some(state)) => Ok(Paths {
            config,
            state,
            app_data: moved_app_data(var, home.as_deref(), windows),
            home,
            explicit_home: None,
            program: None,
        }),
        _ => {
            let missing = if windows {
                "APPDATA and LOCALAPPDATA are"
            } else {
                "HOME is"
            };
            Err(ErrorBody::new(
                ErrorCode::Failed,
                format!("Legion gate cannot tell where its files live: {missing} not set."),
            )
            .with_hint(
                "Pin --home or --config-dir/--state-dir on the authorized_keys forced command.",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + use<> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), OsString::from(value)))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn legion_home_replaces_both_directories() {
        let root = std::env::temp_dir().join("legion-test-root");
        let vars = env(&[
            ("LEGION_HOME", root.to_str().unwrap_or_default()),
            ("XDG_CONFIG_HOME", "/elsewhere"),
        ]);
        let paths = resolve(&vars, Some(PathBuf::from("/home/me")), false);
        assert_eq!(
            paths,
            Ok(Paths {
                config: root.join("config"),
                state: root.join("state"),
                home: Some(PathBuf::from("/home/me")),
                explicit_home: Some(root),
                program: None,
                app_data: Vec::new(),
            })
        );
    }

    // Whether an XDG directory is absolute is the host's call, and /cfg is not absolute on Windows,
    // where these rules never apply.
    #[cfg(unix)]
    #[test]
    fn unix_follows_xdg_and_falls_back_to_the_home_directory() {
        let home = Some(PathBuf::from("/home/me"));
        let plain = resolve(&env(&[]), home.clone(), false).ok();
        assert_eq!(
            plain.as_ref().map(Paths::config_dir),
            Some(Path::new("/home/me/.config/legion"))
        );
        assert_eq!(
            plain.as_ref().map(Paths::state_dir),
            Some(Path::new("/home/me/.local/state/legion"))
        );

        let xdg = env(&[("XDG_CONFIG_HOME", "/cfg"), ("XDG_STATE_HOME", "/st")]);
        let moved = resolve(&xdg, home.clone(), false).ok();
        assert_eq!(
            moved.as_ref().map(Paths::config_dir),
            Some(Path::new("/cfg/legion"))
        );
        assert_eq!(
            moved.as_ref().map(Paths::state_dir),
            Some(Path::new("/st/legion"))
        );

        let relative = env(&[("XDG_CONFIG_HOME", "cfg")]);
        let ignored = resolve(&relative, home, false).ok();
        assert_eq!(
            ignored.as_ref().map(Paths::config_dir),
            Some(Path::new("/home/me/.config/legion"))
        );
    }

    #[test]
    fn windows_uses_the_roaming_and_local_application_data() {
        let vars = env(&[
            ("APPDATA", r"C:\Users\me\AppData\Roaming"),
            ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
        ]);
        let paths = resolve(&vars, Some(PathBuf::from(r"C:\Users\me")), true).ok();
        assert_eq!(
            paths.as_ref().map(Paths::config_dir),
            Some(
                PathBuf::from(r"C:\Users\me\AppData\Roaming")
                    .join("legion")
                    .as_path()
            )
        );
        assert_eq!(
            paths.as_ref().map(Paths::state_dir),
            Some(
                PathBuf::from(r"C:\Users\me\AppData\Local")
                    .join("legion")
                    .as_path()
            )
        );
    }

    #[test]
    fn application_data_moved_from_its_default_is_noted_for_the_legion_app() {
        // Where the desktop app keeps its data: `$XDG_DATA_HOME` on Linux, the roaming and local
        // application data on Windows.
        #[cfg(unix)]
        {
            let home = Some(PathBuf::from("/home/me"));
            let moved = resolve(&env(&[("XDG_DATA_HOME", "/data/me")]), home.clone(), false);
            let expected: &[PathBuf] = if cfg!(target_os = "macos") {
                &[]
            } else {
                &[PathBuf::from("/data/me")]
            };
            assert_eq!(moved.unwrap().app_data_dirs(), expected);
            for unmoved in [
                env(&[]),
                env(&[("XDG_DATA_HOME", "/home/me/.local/share")]),
                env(&[("XDG_DATA_HOME", "data")]),
            ] {
                let paths = resolve(&unmoved, home.clone(), false).unwrap();
                assert!(paths.app_data_dirs().is_empty());
            }
        }
        let vars = env(&[
            ("APPDATA", r"D:\Profiles\me\Roaming"),
            ("LOCALAPPDATA", r"D:\Profiles\me\Local"),
        ]);
        let moved = resolve(&vars, Some(PathBuf::from(r"C:\Users\me")), true).unwrap();
        assert_eq!(
            moved.app_data_dirs(),
            [
                PathBuf::from(r"D:\Profiles\me\Roaming"),
                PathBuf::from(r"D:\Profiles\me\Local")
            ]
        );
        let gate = resolve_gate_default(&vars, Some(PathBuf::from(r"C:\Users\me")), true).unwrap();
        assert_eq!(gate.app_data_dirs(), moved.app_data_dirs());
        assert!(Paths::under("/legion").app_data_dirs().is_empty());
    }

    #[test]
    fn nowhere_to_live_is_an_error_that_names_the_way_out() {
        let error = resolve(&env(&[]), None, false).err();
        assert_eq!(
            error.as_ref().map(|error| error.code),
            Some(ErrorCode::Failed)
        );
        assert!(
            error
                .and_then(|error| error.hint)
                .is_some_and(|hint| hint.contains("LEGION_HOME"))
        );
        assert!(resolve(&env(&[("APPDATA", r"C:\x")]), None, true).is_err());
    }

    #[test]
    fn the_files_have_fixed_names_under_their_directories() {
        let paths = Paths::under("/legion");
        assert_eq!(
            paths.config_file("policy.toml"),
            Path::new("/legion").join("config").join("policy.toml")
        );
        assert_eq!(
            paths.tools_dir(),
            Path::new("/legion").join("config").join("tools.d")
        );
        assert_eq!(
            paths.audit_log(),
            Path::new("/legion").join("state").join("audit.jsonl")
        );
        assert_eq!(paths.home(), None);
        assert_eq!(
            paths.with_home("/home/me").home(),
            Some(Path::new("/home/me"))
        );
    }

    #[test]
    fn gate_default_ignores_legion_home_and_xdg_overrides() {
        let vars = env(&[
            ("LEGION_HOME", "/attacker/home"),
            ("XDG_CONFIG_HOME", "/attacker/cfg"),
            ("XDG_STATE_HOME", "/attacker/state"),
        ]);
        let unix = resolve_gate_default(&vars, Some(PathBuf::from("/home/me")), false).unwrap();
        assert_eq!(unix.config_dir(), Path::new("/home/me/.config/legion"));
        assert_eq!(unix.state_dir(), Path::new("/home/me/.local/state/legion"));
        assert_eq!(unix.explicit_home(), None);

        let win_vars = env(&[
            ("LEGION_HOME", r"C:\attacker\home"),
            ("APPDATA", r"C:\Users\me\AppData\Roaming"),
            ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
        ]);
        let win =
            resolve_gate_default(&win_vars, Some(PathBuf::from(r"C:\Users\me")), true).unwrap();
        assert_eq!(
            win.config_dir(),
            PathBuf::from(r"C:\Users\me\AppData\Roaming")
                .join("legion")
                .as_path()
        );
        assert_eq!(
            win.state_dir(),
            PathBuf::from(r"C:\Users\me\AppData\Local")
                .join("legion")
                .as_path()
        );
    }
}
