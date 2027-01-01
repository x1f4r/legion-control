//! Installing the guard as a service of the system, so that the node is there from the start of the
//! machine and comes back whatever ends it.
//!
//! Only the seam, but for the plan and how it is passed on: nothing is installed yet, and nothing
//! that is there is touched.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{OsError, Result};

/// How long a node that was told to end may take.
pub const NODE_STOP: Duration = Duration::from_secs(7);
/// When the guard ends a node that did not.
pub const GUARD_STOP: Duration = Duration::from_secs(8);
/// When the service manager ends the guard.
pub const MANAGER_STOP: Duration = Duration::from_secs(15);

/// The exit code of a node that wants to be started again at once.
pub const EXIT_RESTART: i32 = 75;
/// The exit code of a node that was told to stay down.
pub const EXIT_STAY_DOWN: i32 = 76;

/// What rights the node has, and who may replace its program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// Those of the account. The usual one.
    Limited,
    /// Those of an administrator, on Windows. Only administrators can replace the program.
    Elevated,
    /// Those of the account and access to all its folders, on macOS. Only administrators can replace
    /// the program.
    FullDisk,
}

impl Form {
    const ALL: [Form; 3] = [Form::Limited, Form::Elevated, Form::FullDisk];

    fn as_str(self) -> &'static str {
        match self {
            Form::Limited => "limited",
            Form::Elevated => "elevated",
            Form::FullDisk => "full-disk",
        }
    }
}

/// Everything about an installation, worked out by the account it is for. The half that runs with
/// the rights of an administrator may be another account, and gets all of it as arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServicePlan {
    /// The name of the account.
    pub account: String,
    /// Its number on Unix.
    pub uid: Option<u32>,
    /// Its SID on Windows.
    pub sid: Option<String>,
    /// Its home directory.
    pub home: PathBuf,
    /// Where its configuration is.
    pub config: PathBuf,
    /// Where its state is.
    pub state: PathBuf,
    /// The program to copy from.
    pub program: PathBuf,
    /// A service of the system, which starts with the machine, and not one of the account.
    pub system: bool,
    /// What rights the node has.
    pub form: Form,
    /// Networks the node may use on macOS without a question, such as `192.168.1.0/24`.
    pub allow_lan: Vec<String>,
}

impl ServicePlan {
    /// The plan for the account this process runs as.
    pub fn for_me(system: bool, form: Form) -> Result<ServicePlan> {
        let _ = (system, form);
        Err(OsError::not_yet("installing a node as a service"))
    }

    /// The plan as arguments of a command line: a name and its value, one after the other.
    pub fn to_args(&self) -> Vec<OsString> {
        let mut args = Vec::new();
        let mut put = |name: &str, value: &OsStr| {
            args.push(OsString::from(name));
            args.push(value.to_owned());
        };
        put("--account", self.account.as_ref());
        if let Some(uid) = self.uid {
            put("--uid", uid.to_string().as_ref());
        }
        if let Some(sid) = &self.sid {
            put("--sid", sid.as_ref());
        }
        put("--home", self.home.as_ref());
        put("--config", self.config.as_ref());
        put("--state", self.state.as_ref());
        put("--program", self.program.as_ref());
        put(
            "--service-of",
            if self.system { "system" } else { "account" }.as_ref(),
        );
        put("--form", self.form.as_str().as_ref());
        for network in &self.allow_lan {
            put("--allow-lan", network.as_ref());
        }
        args
    }

    /// Reads what [`ServicePlan::to_args`] has written. Anything that is missing, unknown or there
    /// twice is an error: whoever reads this has more rights than whoever wrote it, and guesses
    /// nothing.
    pub fn from_args(args: &[OsString]) -> Result<ServicePlan> {
        let mut given = Given::read(args)?;
        let plan = ServicePlan {
            account: given.text("--account")?,
            uid: match given.optional("--uid")? {
                Some(uid) => Some(uid.parse().map_err(|_| wrong("--uid is no number"))?),
                None => None,
            },
            sid: given.optional("--sid")?,
            home: given.path("--home")?,
            config: given.path("--config")?,
            state: given.path("--state")?,
            program: given.path("--program")?,
            system: match given.text("--service-of")?.as_str() {
                "system" => true,
                "account" => false,
                _ => return Err(wrong("--service-of is neither system nor account")),
            },
            form: {
                let form = given.text("--form")?;
                Form::ALL
                    .into_iter()
                    .find(|known| known.as_str() == form)
                    .ok_or_else(|| wrong("--form is none that this version knows"))?
            },
            allow_lan: std::mem::take(&mut given.networks),
        };
        match given.values.first() {
            None => Ok(plan),
            Some((name, _)) => Err(wrong(&format!("{} is not known", name.display()))),
        }
    }
}

/// The arguments of a plan that were not looked at yet.
struct Given<'a> {
    values: Vec<(&'a OsStr, &'a OsStr)>,
    networks: Vec<String>,
}

impl<'a> Given<'a> {
    fn read(args: &'a [OsString]) -> Result<Given<'a>> {
        let (pairs, rest) = args.as_chunks::<2>();
        if !rest.is_empty() {
            return Err(wrong("the last argument has no value"));
        }
        let mut given = Given {
            values: Vec::new(),
            networks: Vec::new(),
        };
        for [name, value] in pairs {
            if name == "--allow-lan" {
                given.networks.push(text(name, value)?);
            } else if given.values.iter().any(|(known, _)| known == name) {
                return Err(wrong(&format!("{} is there twice", name.display())));
            } else {
                given.values.push((name, value));
            }
        }
        Ok(given)
    }

    fn take(&mut self, name: &str) -> Option<&'a OsStr> {
        let at = self.values.iter().position(|(known, _)| *known == name)?;
        Some(self.values.remove(at).1)
    }

    fn optional(&mut self, name: &str) -> Result<Option<String>> {
        self.take(name)
            .map(|value| text(name.as_ref(), value))
            .transpose()
    }

    fn text(&mut self, name: &str) -> Result<String> {
        self.optional(name)?
            .filter(|value| !value.is_empty())
            .ok_or_else(|| wrong(&format!("{name} is missing")))
    }

    fn path(&mut self, name: &str) -> Result<PathBuf> {
        let path = self.take(name).map(Path::new);
        match path {
            Some(path) if path.is_absolute() => Ok(path.to_owned()),
            Some(_) => Err(wrong(&format!("{name} is no absolute path"))),
            None => Err(wrong(&format!("{name} is missing"))),
        }
    }
}

fn text(name: &OsStr, value: &OsStr) -> Result<String> {
    let value = value.to_str().map(str::to_owned);
    value.ok_or_else(|| wrong(&format!("{} is no text", name.display())))
}

fn wrong(what: &str) -> OsError {
    OsError::InvalidArgument {
        detail: format!("a plan for a service cannot be used: {what}"),
    }
}

/// How it is with the service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceState {
    /// There is none.
    Missing,
    /// It is installed and does not run.
    Stopped,
    /// It runs.
    Running {
        /// The process of the guard.
        pid: Option<u32>,
        /// Whether it is a service of the system.
        system: bool,
        /// What rights the node has.
        form: Form,
        /// The version of the guard, which stays what it was when the program is updated.
        guard_version: Option<String>,
    },
}

/// What an installation has done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    /// The file of the guard.
    pub guard: PathBuf,
    /// What does not work as well in this form as in another one, as sentences.
    pub weaker: Vec<String>,
}

/// Installs the service, or brings one that is there up to date, and starts it.
pub fn install(plan: &ServicePlan) -> Result<Installed> {
    let _ = plan;
    Err(OsError::not_yet("installing a node as a service"))
}

/// Takes away everything an installation has made.
pub fn remove(system: bool) -> Result<()> {
    let _ = system;
    Err(OsError::not_yet("removing the service of a node"))
}

/// How it is with the service.
pub fn status() -> Result<ServiceState> {
    Err(OsError::not_yet("asking for the service of a node"))
}

/// Ends the service until [`start`], also over a restart of the machine.
pub fn stop() -> Result<()> {
    Err(OsError::not_yet("stopping the service of a node"))
}

/// Starts the service, and from then on with the machine.
pub fn start() -> Result<()> {
    Err(OsError::not_yet("starting the service of a node"))
}

/// Where the programs of an installation are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Places {
    /// The guard.
    pub guard: PathBuf,
    /// The program.
    pub program: PathBuf,
    /// The last program that has shown that it works.
    pub saved: PathBuf,
    /// Whether the guard may replace the program.
    pub guard_may_write: bool,
}

impl Places {
    /// The places of the service as the system has them. Never read from a file that the account
    /// can write.
    pub fn of_service() -> Result<Places> {
        Err(OsError::not_yet("finding the programs of a node"))
    }
}

/// Whether this process can get the rights of an administrator without a question. Never yet, so
/// whoever asks tells a person what to do.
pub fn may_raise() -> bool {
    false
}

/// What stands between this machine and its peers, as sentences for a person: a firewall that blocks
/// one of these programs or this port, and how it is opened. Nothing is known yet.
pub fn firewall_state(programs: &[PathBuf], port: u16) -> Vec<String> {
    let _ = (programs, port);
    Vec::new()
}

/// Whether anybody but this account and the administrators can write this file or a folder above it.
pub fn others_may_write(program: &Path) -> Result<bool> {
    let _ = program;
    Err(OsError::not_yet("finding out who may replace a program"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> ServicePlan {
        let root = if cfg!(windows) {
            r"C:\Users\me"
        } else {
            "/home/me"
        };
        let home = PathBuf::from(root);
        ServicePlan {
            account: "me".to_owned(),
            uid: Some(1000),
            sid: None,
            config: home.join("a folder with -- in it").join("legion"),
            state: home.join("état").join("legion"),
            program: home.join("bin").join("legion"),
            home,
            system: true,
            form: Form::FullDisk,
            allow_lan: vec!["192.168.1.0/24".to_owned(), "10.0.0.0/24".to_owned()],
        }
    }

    #[test]
    fn a_plan_arrives_as_it_was_made() {
        let mut plan = plan();
        assert_eq!(ServicePlan::from_args(&plan.to_args()).unwrap(), plan);
        for form in Form::ALL {
            plan.form = form;
            plan.system = !plan.system;
            plan.uid = None;
            plan.sid = Some("S-1-5-21-1-2-3-1001".to_owned());
            plan.allow_lan.clear();
            assert_eq!(ServicePlan::from_args(&plan.to_args()).unwrap(), plan);
        }
    }

    #[test]
    fn a_plan_that_is_not_whole_is_refused() {
        let args = plan().to_args();
        assert!(ServicePlan::from_args(&[]).is_err());
        // Without each of its arguments in turn, but for those that may be missing.
        for at in (0..args.len()).step_by(2) {
            let name = args[at].to_str().unwrap();
            if ["--uid", "--allow-lan"].contains(&name) {
                continue;
            }
            let mut less = args.clone();
            less.drain(at..at + 2);
            let error = ServicePlan::from_args(&less).unwrap_err();
            assert!(error.to_string().contains(name), "{error}");
        }
        for more in [&["--uid"][..], &["--home", "/home/me"], &["--later", "1"]] {
            let mut args = args.clone();
            args.extend(more.iter().map(OsString::from));
            assert!(ServicePlan::from_args(&args).is_err(), "{more:?}");
        }
        let mut relative = plan();
        relative.program = PathBuf::from("legion");
        assert!(ServicePlan::from_args(&relative.to_args()).is_err());
    }

    #[test]
    fn whoever_waits_longer_ends_later() {
        assert!(NODE_STOP < GUARD_STOP && GUARD_STOP < MANAGER_STOP);
        assert_ne!(EXIT_RESTART, EXIT_STAY_DOWN);
    }
}
