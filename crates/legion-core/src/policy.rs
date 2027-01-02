//! Who may call which tools, and on which paths.
//!
//! `policy.toml` names principals and gives each a role; a role allows and denies tools by name, by
//! glob or by effect, and may confine the file tools to a few directories:
//!
//! ```toml
//! default = "owner"               # the principal of a caller who names none
//!
//! [principals."agent:claude"]
//! role = "operator"
//!
//! [roles.operator]
//! allow = ["effect:read", "effect:write", "effect:exec"]
//! deny  = ["fs.remove", "power.*"]
//! paths = ["~/projects/**"]
//! ```
//!
//! Deny wins over allow. Two roles are built in: `owner`, which allows everything and may act as
//! anyone else, and `nobody`, which allows nothing and is what a principal the file does not name
//! gets. With no file at all the only principal is `owner`, so a fresh install behaves like the
//! shell it was started from.
//!
//! A rule this version cannot read, such as an effect a newer one added, never widens what a role
//! may do: under `allow` it grants nothing, and under `deny` it refuses the whole role, since
//! nobody can say here what it was meant to keep out. [`Policy::unread_rules`] lists both, which is
//! what `meta.doctor` shows. Anything else wrong with the file is an error.
//!
//! Whatever its `paths`, a role keeps its file tools out of the node's own configuration and state
//! unless it allows `effect:admin`: a role that may write files could otherwise rewrite its own
//! policy, or the audit log of what it did.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use legion_os::file_id::PathIdentity;
use legion_proto::{Effect, ErrorBody, ErrorCode, ToolSpec};
use serde::Deserialize;
use serde_json::json;
use unicode_normalization::UnicodeNormalization as _;

use crate::config::{ConfigStore, Document};
use crate::glob;
use crate::paths::Paths;

/// The principal a local shell is, and the role that may do anything.
pub const OWNER: &str = "owner";
/// The role that may do nothing, given to every principal the policy does not name.
pub const NOBODY: &str = "nobody";

const REPAIR_HINT: &str = "Ask the owner of this machine to repair policy.toml.";
const UNREAD_DENY_HINT: &str =
    "Ask the owner of this machine to update legion, or to correct the rule in policy.toml.";

/// Well-known secret locations relative to the home directory (or Windows user profile).
///
/// File tools refuse reading or writing any of these — and recursive walks skip them — for every
/// role without `effect:admin`, unless that role's `paths` explicitly names the location or a path
/// inside it (a broad root such as `~/**` does not count). This is a guard rail for file tools; it
/// does not bind a role that allows `effect:exec`.
///
/// Deliberately NOT covered: `.npmrc` and shell history files (`.bash_history`, `.zsh_history`,
/// fish/PowerShell history), because they cause too many false positives in normal development.
/// Owners who want to protect those or any other custom path can add top-level
/// `secrets = ["~/extra/path"]` in `policy.toml`, which is enforced identically to the built-in
/// list.
///
/// | Path (relative to `~`) | What lives there |
/// | --- | --- |
/// | `.ssh` | SSH private keys and client configuration |
/// | `.gnupg` | GPG private keyrings |
/// | `.aws` | AWS credentials and configuration |
/// | `.azure` | Azure CLI tokens and credentials |
/// | `.kube` | Kubernetes client certificates and tokens |
/// | `.docker/config.json` | Container registry credentials |
/// | `.netrc` | Plaintext remote login credentials |
/// | `.git-credentials` | Git credential-store tokens |
/// | `.config/gh` | GitHub CLI authentication tokens |
/// | `.config/gcloud` | Google Cloud SDK credentials |
/// | `.config/rclone` | rclone remote storage credentials |
/// | `.config/op` | 1Password CLI session and configuration |
/// | `.vault-token` | HashiCorp Vault authentication token |
/// | `.terraform.d/credentials.tfrc.json` | Terraform CLI registry tokens |
/// | `.cargo/credentials.toml` | Cargo registry tokens |
/// | `.pypirc` | PyPI upload tokens and credentials |
/// | `.password-store` | `pass` encrypted password store |
/// | `.local/share/keyrings` | Linux desktop keyrings |
/// | `Library/Keychains` | macOS Keychain databases |
/// | `.claude.json` | Claude Code account state and OAuth metadata |
/// | `.claude/.credentials.json` | Claude Code OAuth credentials |
/// | `.codex/auth.json` | Codex CLI authentication tokens |
/// | `.gemini/oauth_creds.json` | Gemini CLI OAuth credentials |
/// | `.gemini/google_accounts.json` | Gemini CLI account credentials |
/// | `.config/opencode/service.json` | OpenCode local service credentials |
/// | `.local/share/opencode/auth.json` | OpenCode authentication tokens |
/// | `.config/github-copilot` | GitHub Copilot CLI tokens |
/// | `.mozilla` | Firefox browser profiles (Linux) |
/// | `.thunderbird` | Thunderbird mail profiles and credentials |
/// | `.config/google-chrome` | Google Chrome profiles (Linux) |
/// | `.config/chromium` | Chromium profiles (Linux) |
/// | `.config/BraveSoftware/Brave-Browser` | Brave browser profiles (Linux) |
/// | `.config/microsoft-edge` | Microsoft Edge profiles (Linux) |
/// | `Library/Application Support/Google/Chrome` | Google Chrome profiles (macOS) |
/// | `Library/Application Support/Firefox` | Firefox profiles (macOS) |
/// | `Library/Application Support/BraveSoftware/Brave-Browser` | Brave browser profiles (macOS) |
/// | `Library/Application Support/Microsoft Edge` | Microsoft Edge profiles (macOS) |
/// | `Library/Cookies` | Safari and WebKit cookies (macOS) |
/// | `Library/Containers/com.apple.Safari/Data/Library/Cookies` | Safari sandboxed cookies (macOS) |
/// | `AppData/Local/Google/Chrome/User Data` | Google Chrome profiles (Windows) |
/// | `AppData/Local/Microsoft/Edge/User Data` | Microsoft Edge profiles (Windows) |
/// | `AppData/Local/BraveSoftware/Brave-Browser/User Data` | Brave browser profiles (Windows) |
/// | `AppData/Roaming/Mozilla/Firefox` | Firefox profiles (Windows) |
/// | `AppData/Roaming/Microsoft/Credentials` | Windows Credential Manager roaming store |
/// | `AppData/Roaming/Microsoft/Protect` | Windows DPAPI master keys |
/// | `AppData/Local/Microsoft/Credentials` | Windows Credential Manager local store |
/// | `.local/share/com.x1f4r.legion` | Legion app's device key, pairings and pinned host keys (Linux) |
/// | `Library/Application Support/com.x1f4r.legion` | Legion app's device key, pairings and pinned host keys (macOS) |
/// | `AppData/Roaming/com.x1f4r.legion` | Legion app's device key, pairings and pinned host keys (Windows) |
/// | `AppData/Local/com.x1f4r.legion` | Legion app's update floor and staged updates (Windows) |
pub const SECRET_LOCATIONS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker/config.json",
    ".netrc",
    ".git-credentials",
    ".config/gh",
    ".config/gcloud",
    ".config/rclone",
    ".config/op",
    ".vault-token",
    ".terraform.d/credentials.tfrc.json",
    ".cargo/credentials.toml",
    ".pypirc",
    ".password-store",
    ".local/share/keyrings",
    "Library/Keychains",
    ".claude.json",
    ".claude/.credentials.json",
    ".codex/auth.json",
    ".gemini/oauth_creds.json",
    ".gemini/google_accounts.json",
    ".config/opencode/service.json",
    ".local/share/opencode/auth.json",
    ".config/github-copilot",
    ".mozilla",
    ".thunderbird",
    ".config/google-chrome",
    ".config/chromium",
    ".config/BraveSoftware/Brave-Browser",
    ".config/microsoft-edge",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Firefox",
    "Library/Application Support/BraveSoftware/Brave-Browser",
    "Library/Application Support/Microsoft Edge",
    "Library/Cookies",
    "Library/Containers/com.apple.Safari/Data/Library/Cookies",
    "AppData/Local/Google/Chrome/User Data",
    "AppData/Local/Microsoft/Edge/User Data",
    "AppData/Local/BraveSoftware/Brave-Browser/User Data",
    "AppData/Roaming/Mozilla/Firefox",
    "AppData/Roaming/Microsoft/Credentials",
    "AppData/Roaming/Microsoft/Protect",
    "AppData/Local/Microsoft/Credentials",
    ".local/share/com.x1f4r.legion",
    "Library/Application Support/com.x1f4r.legion",
    "AppData/Roaming/com.x1f4r.legion",
    "AppData/Local/com.x1f4r.legion",
];

/// `policy.toml`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// The principal of a caller who names none; `owner` when absent.
    #[serde(default)]
    pub default: Option<Principal>,
    /// Extra secret locations (absolute or starting with `~`) treated identically to
    /// [`SECRET_LOCATIONS`] for every role without `effect:admin`.
    #[serde(default)]
    pub secrets: Vec<PathRoot>,
    /// The principals this node knows, each with its role.
    #[serde(default)]
    pub principals: BTreeMap<Principal, PrincipalEntry>,
    /// The roles principals can be given, besides the built-in `owner` and `nobody`.
    #[serde(default)]
    pub roles: BTreeMap<String, Role>,
    /// Whether this stands in for a file that cannot be read, see [`Policy::owner_only`].
    #[serde(skip)]
    stands_in: bool,
}

/// What the policy says about one principal.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrincipalEntry {
    /// The role it has.
    pub role: String,
    /// Pairing identifier (32 lowercase hex characters) of the single paired device that owns
    /// this `device:*` principal, when created and managed by the device registry (`devices.toml`).
    /// Absent for human-authored and shared principals, which device reconciliation and
    /// `device.set` never modify.
    #[serde(default)]
    pub device: Option<String>,
}

/// A named set of rules.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(from = "RoleEntry")]
pub struct Role {
    /// Tools this role may call.
    pub allow: Vec<Rule>,
    /// Tools it may not, whatever `allow` says. Ends with a rule for every tool when the file has
    /// one here that cannot be read, so that whoever looks at the rules finds the role refused.
    pub deny: Vec<Rule>,
    /// When present, the only directories the file tools may touch.
    pub paths: Option<Vec<PathRoot>>,
    /// Whether a caller with this role may act as another principal. Only the built-in owner role
    /// does: a role that could act as anyone would be the owner under another name, so a file
    /// that sets it on a role of its own is refused.
    pub delegate: bool,
    unread_allow: Vec<UnreadRule>,
    unread_deny: Vec<UnreadRule>,
}

/// A role as the file writes it. Its rules are read one by one, so that one from a newer version
/// costs this role something and not the whole file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleEntry {
    #[serde(default)]
    allow: Vec<toml::Value>,
    #[serde(default)]
    deny: Vec<toml::Value>,
    #[serde(default)]
    paths: Option<Vec<PathRoot>>,
    #[serde(default)]
    delegate: bool,
}

/// A rule in `policy.toml` this version cannot read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnreadRule {
    /// The rule as the file has it: the text of a string, or the TOML of anything else.
    pub rule: String,
    /// Why it cannot be read.
    pub reason: String,
}

impl From<RoleEntry> for Role {
    fn from(entry: RoleEntry) -> Role {
        let (allow, unread_allow) = read_rules(entry.allow);
        let (mut deny, unread_deny) = read_rules(entry.deny);
        if !unread_deny.is_empty() {
            deny.push(Rule::Tools("*".to_owned()));
        }
        Role {
            allow,
            deny,
            paths: entry.paths,
            delegate: entry.delegate,
            unread_allow,
            unread_deny,
        }
    }
}

/// How many rules [`describe_unread_rules`] names before it only counts them.
const MAX_NAMED_UNREAD_RULES: usize = 8;

/// Says of rules out of [`Policy::unread_rules`] which they are, what each costs and why it cannot
/// be read: one under `allow` grants nothing, and one under `deny` refuses its role.
pub fn describe_unread_rules(rules: &[(&str, &'static str, &UnreadRule)]) -> String {
    let mut named: Vec<String> = rules
        .iter()
        .take(MAX_NAMED_UNREAD_RULES)
        .map(|(role, list, UnreadRule { rule, reason })| {
            let cost = if *list == "deny" {
                format!("the role {role} is refused as a whole")
            } else {
                "it grants nothing".to_owned()
            };
            format!("{list} rule {rule:?} of the role {role}, so {cost} ({reason})")
        })
        .collect();
    if rules.len() > named.len() {
        named.push(format!("and {} more", rules.len() - named.len()));
    }
    format!(
        "policy.toml has rules this version of legion cannot read: {}.",
        named.join("; ")
    )
}

/// Why a principal may do nothing at all, see [`Policy::refused_role`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusedRole {
    /// What the principal has, as it follows "has" in a sentence.
    pub role: String,
    /// What would help.
    pub hint: &'static str,
}

fn read_rules(entries: Vec<toml::Value>) -> (Vec<Rule>, Vec<UnreadRule>) {
    let mut rules = Vec::new();
    let mut unread = Vec::new();
    for entry in entries {
        let (rule, read) = match entry {
            toml::Value::String(text) => (text.clone(), Rule::try_from(text)),
            other => (
                other.to_string(),
                Err("a rule is written as text in this version".to_owned()),
            ),
        };
        match read {
            Ok(rule) => rules.push(rule),
            Err(reason) => unread.push(UnreadRule { rule, reason }),
        }
    }
    (rules, unread)
}

impl Role {
    fn owner() -> Role {
        Role {
            allow: vec![Rule::Tools("*".to_owned())],
            delegate: true,
            ..Role::default()
        }
    }

    fn nobody() -> Role {
        Role::default()
    }

    /// The role of everybody but the owner while the file that gives out roles cannot be read.
    /// `nobody` is allowed nothing by a rule, but a tool may still let it act on what is its own;
    /// this one is denied everything by name, which no tool looks past.
    fn refused() -> Role {
        Role {
            deny: vec![Rule::Tools("*".to_owned())],
            ..Role::default()
        }
    }

    /// The rules in `allow` that cannot be read, which grant nothing.
    pub fn unread_allow(&self) -> &[UnreadRule] {
        &self.unread_allow
    }

    /// The rules in `deny` that cannot be read. With one of them the role may do nothing.
    pub fn unread_deny(&self) -> &[UnreadRule] {
        &self.unread_deny
    }

    /// The role as it would be without the rules in `deny` that cannot be read: the most it can
    /// turn out to allow once they are corrected, which is what matters before handing it out.
    pub fn without_unread_deny(&self) -> Role {
        let mut role = self.clone();
        if !role.unread_deny.is_empty() {
            role.unread_deny.clear();
            // The rule for every tool that stood in for them.
            role.deny.pop();
        }
        role
    }
}

/// Who is calling: `owner`, `agent:claude`, `phone`. Letters, digits and `: . _ @ -`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "String")]
pub struct Principal(String);

impl Principal {
    /// Checks a principal's name, as it would be checked in the file.
    pub fn parse(name: &str) -> Result<Principal, ErrorBody> {
        Principal::try_from(name.to_owned()).map_err(|message| {
            ErrorBody::new(ErrorCode::InvalidArgs, format!("{message}."))
                .with_hint("A principal is a name such as owner, phone or agent:claude.")
        })
    }

    /// The name as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for Principal {
    type Error = String;

    fn try_from(name: String) -> Result<Self, Self::Error> {
        let fits = |c: char| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '_' | '@' | '-');
        if name.is_empty() || name.len() > 128 || !name.chars().all(fits) {
            Err(format!(
                "{name:?} is not a principal: use letters, digits and : . _ @ -"
            ))
        } else {
            Ok(Principal(name))
        }
    }
}

/// One allow or deny entry: a tool's name, a glob over names, or `effect:<effect>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rule {
    /// Every tool with this effect.
    Effect(Effect),
    /// Every tool whose name the glob matches; a name without wildcards matches only itself.
    Tools(String),
}

impl Rule {
    /// Whether this rule covers the tool.
    pub fn matches(&self, spec: &ToolSpec) -> bool {
        self.matches_tool(&spec.name, spec.effect)
    }

    fn matches_tool(&self, name: &str, effect: Effect) -> bool {
        match self {
            Rule::Effect(of) => effect == *of,
            Rule::Tools(pattern) => glob::matches(pattern, name),
        }
    }
}

impl fmt::Display for Rule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rule::Effect(effect) => write!(f, "effect:{effect}"),
            Rule::Tools(pattern) => f.write_str(pattern),
        }
    }
}

impl TryFrom<String> for Rule {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if let Some(effect) = text.strip_prefix("effect:") {
            return effect.parse().map(Rule::Effect);
        }
        let fits = |c: char| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-' | '*' | '?')
        };
        if text.is_empty() || !text.chars().all(fits) {
            return Err(format!(
                "{text:?} is not a rule: write a tool name such as fs.read, a glob such as fs.*, or effect:<effect>"
            ));
        }
        Ok(Rule::Tools(text))
    }
}

/// A directory the file tools are confined to: absolute or starting at `~`. A trailing `/**`
/// says what is meant anyway, the directory and everything under it, and is accepted for that.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct PathRoot(String);

impl PathRoot {
    /// The root as written, without a trailing `/**`.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for PathRoot {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        let root = text
            .strip_suffix("/**")
            .or_else(|| text.strip_suffix("\\**"))
            .unwrap_or(&text);
        if root.contains(['*', '?', '[']) {
            return Err(format!(
                "{text:?} is not a path root: a root is a directory, optionally followed by /**, without other wildcards"
            ));
        }
        let from_home = root == "~" || root.starts_with("~/") || root.starts_with("~\\");
        if !from_home && !Path::new(root).is_absolute() {
            return Err(format!(
                "{text:?} is not a path root: write it from the root of the file system or from ~"
            ));
        }
        Ok(PathRoot(root.to_owned()))
    }
}

impl Document for Policy {
    const FILE: &'static str = "policy.toml";

    fn validate(&self) -> Result<(), String> {
        for builtin in [OWNER, NOBODY] {
            if self.roles.contains_key(builtin) {
                return Err(format!(
                    "[roles.{builtin}] cannot be defined: {builtin} is a built-in role"
                ));
            }
        }
        if self
            .principals
            .keys()
            .any(|principal| principal.as_str() == OWNER)
        {
            return Err(
                "[principals.owner] cannot be defined: owner is built in and has the role owner"
                    .to_owned(),
            );
        }
        if let Some((name, _)) = self.roles.iter().find(|(_, role)| role.delegate) {
            return Err(format!(
                "[roles.{name}] sets delegate = true, but acting as another principal is the owner's alone: a role that could act as anyone would be the owner under another name; give the principal role = \"owner\" if that is what is meant"
            ));
        }
        let mut device_owners = std::collections::BTreeMap::<&str, &str>::new();
        for (principal, entry) in &self.principals {
            let known =
                entry.role == OWNER || entry.role == NOBODY || self.roles.contains_key(&entry.role);
            if !known {
                return Err(format!(
                    "principal {principal:?} has the role {:?}, which is neither built in nor defined under [roles]",
                    entry.role
                ));
            }
            if let Some(ref device_id) = entry.device {
                if !principal.as_str().starts_with("device:") {
                    return Err(format!(
                        "principal {principal:?} sets device = {device_id:?}, but `device` ownership markers are only valid on `device:*` principals"
                    ));
                }
                let valid_hex = device_id.len() == 32
                    && device_id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
                if !valid_hex {
                    return Err(format!(
                        "principal {principal:?} has invalid device pairing id {device_id:?}: expected 32 lowercase hex characters"
                    ));
                }
                if let Some(previous) = device_owners.insert(device_id.as_str(), principal.as_str())
                {
                    return Err(format!(
                        "principals {previous:?} and {principal:?} both claim device pairing id {device_id:?}"
                    ));
                }
            }
        }
        if let Some(default) = &self.default
            && default.as_str() != OWNER
            && !self.principals.contains_key(default)
        {
            return Err(format!(
                "default names {default:?}, which has no [principals] entry; give it one, with role = \"nobody\" if that is what is meant"
            ));
        }
        Ok(())
    }
}

impl Policy {
    /// The policy that stands in for a `policy.toml` that cannot be read: a caller whose door
    /// pinned it as `owner` may do everything, and nobody else anything. A caller no door pinned
    /// is not the owner here, since the file that says who it is instead is the one that is broken.
    pub fn owner_only() -> Policy {
        let nobody = Principal(NOBODY.to_owned());
        Policy {
            default: Some(nobody.clone()),
            principals: BTreeMap::from([(
                nobody,
                PrincipalEntry {
                    role: NOBODY.to_owned(),
                    device: None,
                },
            )]),
            stands_in: true,
            ..Policy::default()
        }
    }

    /// The policy of `store`, or [`Policy::owner_only`] and what is wrong with the file, so that the
    /// owner can still reach a machine to repair it. Only for a door that pins its callers.
    pub fn load_or_owner_only(store: &ConfigStore) -> (Arc<Policy>, Option<ErrorBody>) {
        match store.get::<Policy>() {
            Ok(policy) => (policy, None),
            Err(error) => (Arc::new(Policy::owner_only()), Some(error)),
        }
    }

    /// Every rule of every role that this version cannot read, as `(role, list, rule)` with `list`
    /// being `allow` or `deny`.
    pub fn unread_rules(&self) -> Vec<(&str, &'static str, &UnreadRule)> {
        self.roles
            .iter()
            .flat_map(|(name, role)| {
                let allow = role.unread_allow.iter().map(|rule| ("allow", rule));
                let deny = role.unread_deny.iter().map(|rule| ("deny", rule));
                allow
                    .chain(deny)
                    .map(move |(list, rule)| (name.as_str(), list, rule))
            })
            .collect()
    }

    /// Why `principal` may do nothing at all and what would help, or `None` when its role may allow
    /// it something: it has the role `nobody`, or one with a `deny` rule that cannot be read. For
    /// what is not a tool call and so has no rule to ask.
    pub fn refused_role(&self, principal: &str) -> Option<RefusedRole> {
        let (name, role) = self.role_of(principal);
        if self.stands_in && name != OWNER {
            return Some(RefusedRole {
                role: format!("the {NOBODY} role while policy.toml on this machine cannot be read"),
                hint: REPAIR_HINT,
            });
        }
        if name == NOBODY {
            return Some(RefusedRole {
                role: format!("the {NOBODY} role"),
                hint: "Assign a role other than nobody in policy.toml if it should be allowed.",
            });
        }
        let unread = role.unread_deny.first()?;
        Some(RefusedRole {
            role: format!(
                "the role {name}, whose deny rule {:?} this version cannot read,",
                unread.rule
            ),
            hint: UNREAD_DENY_HINT,
        })
    }

    /// The principal of a caller who names none.
    pub fn default_principal(&self) -> &str {
        self.default.as_ref().map_or(OWNER, Principal::as_str)
    }

    /// The pairing identifier that exclusively owns `principal` when `policy.toml` marks it with
    /// `device = "<pairing_id>"`, or `None` for human-authored / shared principals.
    pub fn device_owner(&self, principal: &str) -> Option<&str> {
        self.principals
            .iter()
            .find(|(name, _)| name.as_str() == principal)
            .and_then(|(_, entry)| entry.device.as_deref())
    }

    /// Sorted names of `device:*` principals in `policy.toml` that do not carry a
    /// `device = "<pairing_id>"` ownership marker.
    pub fn unmarked_device_principals(&self) -> Vec<String> {
        self.principals
            .iter()
            .filter(|(name, entry)| name.as_str().starts_with("device:") && entry.device.is_none())
            .map(|(name, _)| name.as_str().to_owned())
            .collect()
    }

    /// The name of a principal's role and its rules: `nobody` for a principal the file does not
    /// name.
    pub fn role_of(&self, principal: &str) -> (String, Role) {
        let role_name = if principal == OWNER {
            OWNER
        } else {
            self.principals
                .iter()
                .find(|(name, _)| name.as_str() == principal)
                .map_or(NOBODY, |(_, entry)| entry.role.as_str())
        };
        let role = match role_name {
            OWNER => Role::owner(),
            _ if self.stands_in => Role::refused(),
            NOBODY => Role::nobody(),
            name => self.roles.get(name).cloned().unwrap_or_else(Role::nobody),
        };
        (role_name.to_owned(), role)
    }

    /// Who a call acts as.
    ///
    /// The caller is the principal the door pinned, or the policy's default when the door pinned
    /// none. A call that asks to act as someone else may, when the caller's role delegates. When
    /// it does not, a pinned door ignores the request, as the design says of a door that pinned a
    /// principal, and an unpinned one refuses it, since its caller could only be trying to widen
    /// what it may do.
    pub fn resolve(
        &self,
        requested: Option<&str>,
        pinned: Option<&str>,
    ) -> Result<String, ErrorBody> {
        let caller = match pinned {
            Some(pinned) => Principal::parse(pinned)?.0,
            None => self.default_principal().to_owned(),
        };
        let Some(requested) = requested else {
            return Ok(caller);
        };
        let requested = Principal::parse(requested)?.0;
        if requested == caller {
            return Ok(caller);
        }
        let (role, rules) = self.role_of(&caller);
        if rules.delegate {
            Ok(requested)
        } else if pinned.is_some() {
            Ok(caller)
        } else {
            Err(ErrorBody::new(
                ErrorCode::Denied,
                format!("{caller} may not act as {requested}: its role {role} does not delegate."),
            )
            .with_hint("Call without --as: only the owner role may act as another principal."))
        }
    }

    /// Who something runs as that a machine asks for over the mesh, in the name of `requested`,
    /// when the machine has the principal `pinned` here.
    ///
    /// Unlike a door that [`resolve`](Policy::resolve) answers for, it never leaves out the name it
    /// was given: behind that machine may be a caller with fewer rights than the machine has. Only
    /// `owner`, the person at the other machine, stands for the machine itself here.
    pub fn resolve_peer(&self, pinned: &str, requested: &str) -> Result<String, ErrorBody> {
        let pinned = Principal::parse(pinned)?;
        let requested = Principal::parse(requested)?;
        if requested == pinned {
            return Ok(pinned.0);
        }
        // Whatever role policy.toml gives to that name, `nobody` speaks for nobody.
        if pinned.as_str() != NOBODY && self.role_of(pinned.as_str()).1.delegate {
            let known = [OWNER, NOBODY].contains(&requested.as_str())
                || self.principals.contains_key(&requested);
            return if known {
                Ok(requested.0)
            } else {
                Err(ErrorBody::new(
                    ErrorCode::Denied,
                    format!("This machine knows no principal {requested}."),
                )
                .with_hint(format!(
                    "Name {requested} in its policy.toml, with the role it is to have."
                )))
            };
        }
        if requested.as_str() == OWNER {
            return Ok(pinned.0);
        }
        Err(ErrorBody::new(
            ErrorCode::Denied,
            format!("The machine that asks is {pinned} here and may not act as {requested}."),
        )
        .with_hint(format!(
            "It may act only as its own principal here, because the role of {pinned} does not delegate."
        )))
    }

    /// Whether `principal` may call the tool, and if so the grant its call carries. `paths` are
    /// the node's: the grant expands `~` to its home and keeps file tools out of its configuration
    /// and state.
    pub fn authorize(
        &self,
        principal: &str,
        spec: &ToolSpec,
        paths: &Paths,
    ) -> Result<Grant, ErrorBody> {
        self.authorize_name(principal, &spec.name, Some(spec.effect), paths)
    }

    /// Whether `principal` may call `tool`, given its `effect` when known.
    ///
    /// When `effect` is `Some`, this behaves identically to [`Policy::authorize`]. When `effect`
    /// is `None` (a tool that exists only on another node whose effect could not be determined),
    /// any matching `deny` rule or any `deny` rule over an effect refuses the call, and only a
    /// wildcard `*` rule in `allow` permits it.
    ///
    /// A tool whose effect is [`Effect::Unknown`] is refused to everybody, `*` or not: no rule was
    /// written with it in mind. The owner, who is denied nothing, is told that this version is too
    /// old for it. Only a tool of another machine can have that effect, so a caller that can ask
    /// that machine for the effect has to, also for a principal that `None` would do for.
    pub fn authorize_name(
        &self,
        principal: &str,
        tool: &str,
        effect: Option<Effect>,
        paths: &Paths,
    ) -> Result<Grant, ErrorBody> {
        let grant = self.grant(principal, paths);
        let role = &grant.role;
        let denied = |message: String, hint: &str| {
            ErrorBody::new(ErrorCode::Denied, message)
                .with_hint(hint)
                .with_details(json!({"principal": principal, "role": role, "tool": tool}))
        };
        if self.stands_in && role != OWNER {
            return Err(denied(
                format!(
                    "{principal} may not use {tool}: policy.toml on this machine cannot be read, and until it is repaired only the owner may do anything."
                ),
                REPAIR_HINT,
            ));
        }
        if let Some(UnreadRule { rule, reason }) = grant.rules.unread_deny.first() {
            return Err(denied(
                format!(
                    "{principal} may not use {tool}: its role {role} denies {rule:?}, which this version of legion cannot read ({reason}), so the whole role is refused."
                ),
                UNREAD_DENY_HINT,
            ));
        }
        if effect == Some(Effect::Unknown) {
            return Err(if role == OWNER {
                ErrorBody::new(
                    ErrorCode::Unsupported,
                    format!(
                        "{tool} is a tool of a newer version of legion: what it can do is not known to this one, so it cannot be called from here."
                    ),
                )
                .with_hint("Update legion on this machine, or run the tool on the machine that has it.")
                .with_details(json!({"tool": tool}))
            } else {
                denied(
                    format!(
                        "{principal} may not use {tool}: what it can do is not known to this version of legion, so no rule of the role {role} can allow it."
                    ),
                    "Ask the owner of this machine to update legion on it.",
                )
            });
        }
        if let Some(effect) = effect {
            let matches_rule = |rule: &Rule| rule.matches_tool(tool, effect);
            if let Some(rule) = grant.rules.deny.iter().find(|rule| matches_rule(rule)) {
                return Err(ErrorBody::new(
                    ErrorCode::Denied,
                    format!(
                        "{principal} may not use {tool}: its role {role} denies it with the rule {rule}."
                    ),
                )
                .with_hint(
                    "Ask the owner of this machine to change policy.toml if it should be allowed.",
                )
                .with_details(json!({"principal": principal, "role": role, "tool": tool, "rule": rule.to_string()})));
            }
            if grant.rules.allow.iter().any(matches_rule) {
                return Ok(grant);
            }
            let (message, hint) = if role == NOBODY
                && !self.principals.keys().any(|p| p.as_str() == principal)
            {
                (
                    format!(
                        "{principal} may not use {tool}: policy.toml does not name {principal}, so it has the role nobody, which allows nothing."
                    ),
                    format!(
                        "Add [principals.\"{principal}\"] with a role to policy.toml, or call without --as."
                    ),
                )
            } else {
                (
                    format!(
                        "{principal} may not use {tool}: its role {role} allows no rule that matches it (its effect is {effect})."
                    ),
                    "Ask the owner of this machine to change policy.toml if it should be allowed."
                        .to_owned(),
                )
            };
            return Err(ErrorBody::new(ErrorCode::Denied, message)
                .with_hint(hint)
                .with_details(json!({"principal": principal, "role": role, "tool": tool})));
        }

        // Effect unknown (extension tool not registered locally and not reported by the target).
        if let Some(rule) = grant.rules.deny.iter().find(|rule| match rule {
            Rule::Tools(pattern) => glob::matches(pattern, tool),
            Rule::Effect(_) => true,
        }) {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                format!(
                    "{principal} may not use {tool}: its role {role} denies it (rule {rule}) and its effect is not known here."
                ),
            )
            .with_hint("Ask the owner of this machine to change policy.toml if it should be allowed.")
            .with_details(json!({"principal": principal, "role": role, "tool": tool, "rule": rule.to_string()})));
        }
        let allows_all =
            grant.rules.allow.iter().any(
                |rule| matches!(rule, Rule::Tools(pattern) if pattern.chars().all(|c| c == '*')),
            );
        if allows_all {
            return Ok(grant);
        }
        let (message, hint) = if role == NOBODY
            && !self.principals.keys().any(|p| p.as_str() == principal)
        {
            (
                format!(
                    "{principal} may not use {tool}: policy.toml does not name {principal}, so it has the role nobody, which allows nothing."
                ),
                format!(
                    "Add [principals.\"{principal}\"] with a role to policy.toml, or call without --as."
                ),
            )
        } else {
            (
                format!(
                    "{principal} may not use {tool}: its effect is not known on this node and role {role} does not allow `*`."
                ),
                "Ask the owner of this machine to change policy.toml if it should be allowed."
                    .to_owned(),
            )
        };
        Err(ErrorBody::new(ErrorCode::Denied, message)
            .with_hint(hint)
            .with_details(json!({"principal": principal, "role": role, "tool": tool})))
    }

    /// Whether `principal`'s role has a `deny` rule that matches `tool` by name or glob (ignoring
    /// `effect:*` deny rules).
    pub fn is_denied_by_name(&self, principal: &str, tool: &str) -> bool {
        let (_, rules) = self.role_of(principal);
        rules
            .deny
            .iter()
            .any(|rule| matches!(rule, Rule::Tools(pattern) if glob::matches(pattern, tool)))
    }

    /// Whether `principal` might be allowed to call `tool` once the target reports its effect.
    ///
    /// Returns `false` when `tool` is already denied by name/glob or when no allow rule could
    /// match it for any effect, so a forwarding node can fail closed without contacting the target.
    pub fn could_allow_with_remote_effect(&self, principal: &str, tool: &str) -> bool {
        let (_, rules) = self.role_of(principal);
        let denied_by_name = rules
            .deny
            .iter()
            .any(|rule| matches!(rule, Rule::Tools(pattern) if glob::matches(pattern, tool)));
        if denied_by_name {
            return false;
        }
        rules.allow.iter().any(|rule| match rule {
            Rule::Effect(_) => true,
            Rule::Tools(pattern) => glob::matches(pattern, tool),
        })
    }

    /// The grant a principal has, whatever it calls; what `meta.whoami` reports.
    pub fn grant(&self, principal: &str, paths: &Paths) -> Grant {
        let (role, rules) = self.role_of(principal);
        Grant {
            principal: principal.to_owned(),
            role,
            rules: Arc::new(rules),
            extra_secrets: Arc::from(self.secrets.clone()),
            paths: paths.clone(),
            protected_cache: Arc::new(OnceLock::new()),
        }
    }
}

/// What a call is allowed, carried in its context: the principal, its role, and the paths it may
/// touch.
#[derive(Clone, Debug)]
pub struct Grant {
    principal: String,
    role: String,
    rules: Arc<Role>,
    extra_secrets: Arc<[PathRoot]>,
    paths: Paths,
    protected_cache: Arc<OnceLock<CachedProtected>>,
}

/// Protected directories, secret locations, and configured roots resolved once for the lifetime of
/// a [`Grant`] so repeated `check_path` and directory-walk checks avoid re-resolving dozens of
/// paths on every call.
#[derive(Debug)]
struct CachedProtected {
    own_dirs: Vec<Result<OwnDir, (Place, PathBuf, Unresolved)>>,
    secrets: Vec<SecretPlace>,
    secret_prefixes: Vec<SecretPrefix>,
    resolved_roots: Vec<Resolved>,
}

/// Whether a path is wanted for reading or for writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// The tool will read it, list it or look at it.
    Read,
    /// The tool will create, change, move or remove it. One that removes, moves or replaces
    /// everything under it asks [`Grant::check_tree`] as well.
    Write,
}

/// Kind of filesystem entry a tool is about to create, replace, or link at a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CreateKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link (regardless of what it points to).
    Symlink,
}

/// A place a tool that acts on a whole tree treats with care, as [`Grant::protected`] names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// The root of a file system, such as `/` or `C:\`.
    Root,
    /// The home directory `~` stands for.
    Home,
    /// The node's configuration directory.
    Config,
    /// The node's state directory: the audit log and, later, jobs.
    State,
    /// A well-known secret location under the home directory (see [`SECRET_LOCATIONS`]).
    Secret,
}

impl Place {
    fn describe(self) -> &'static str {
        match self {
            Place::Root => "the root of a file system",
            Place::Home => "the home directory",
            Place::Config => "Legion's own configuration",
            Place::State => "Legion's own state",
            Place::Secret => "a secret location",
        }
    }
}

impl Access {
    fn verb(self) -> &'static str {
        match self {
            Access::Read => "read",
            Access::Write => "write",
        }
    }
}

impl Grant {
    /// The grant of the owner, for a node with no policy at all.
    pub fn owner(paths: &Paths) -> Grant {
        Policy::default().grant(OWNER, paths)
    }

    /// The principal the call acts as.
    pub fn principal(&self) -> &str {
        &self.principal
    }

    /// The name of its role.
    pub fn role(&self) -> &str {
        &self.role
    }

    /// Whether it may act as someone else.
    pub fn delegates(&self) -> bool {
        self.rules.delegate
    }

    /// Whether this grant's role lets it call the tool.
    pub fn allows(&self, spec: &ToolSpec) -> bool {
        self.allows_tool(&spec.name, spec.effect)
    }

    pub(crate) fn allows_tool(&self, name: &str, effect: Effect) -> bool {
        // The owner sees such a tool, and hears from its call that this version is too old for it.
        if effect == Effect::Unknown && self.role != OWNER {
            return false;
        }
        let matches = |rule: &Rule| rule.matches_tool(name, effect);
        !self.rules.deny.iter().any(matches) && self.rules.allow.iter().any(matches)
    }

    /// Whether this grant's role may use tools of this effect at all, decided as authorising a call
    /// decides: a rule for the effect, or `*`, which covers every tool, allows it, and the same in
    /// `deny` forbids it. A rule that names some tools says nothing about the effect as a whole.
    pub fn allows_effect(&self, effect: Effect) -> bool {
        if effect == Effect::Unknown && self.role != OWNER {
            return false;
        }
        let covers = |rule: &Rule| match rule {
            Rule::Effect(of) => *of == effect,
            Rule::Tools(pattern) => pattern.chars().all(|c| c == '*'),
        };
        !self.rules.deny.iter().any(covers) && self.rules.allow.iter().any(covers)
    }

    /// The directories file tools are confined to, as written in the policy (`~` not expanded), or
    /// `None` when they are not confined. A tool that needs a working directory nobody named takes
    /// the first of them, through [`Grant::check_path`], and the home directory when there are none.
    pub fn roots(&self) -> Option<Vec<String>> {
        self.rules
            .paths
            .as_ref()
            .map(|roots| roots.iter().map(|root| root.as_str().to_owned()).collect())
    }

    /// Checks a path a tool was given and returns the one the tool should use.
    ///
    /// `~` is expanded and relative paths are refused. Every directory on the way is resolved,
    /// symbolic links and `..` included, so the result names the same file the kernel would open;
    /// the last part is kept as given when it is a symbolic link, so a tool that removes or renames
    /// one acts on the link and not on what it points to.
    ///
    /// When the role confines file tools to `paths`, the result must lie under one of them, and so
    /// must the file a symbolic link in the last part leads to: a link inside a root cannot be a
    /// way out of it. A path whose parent directories do not exist yet is checked as it will be
    /// once they do, and `..` among those is refused, since nothing can say where it would lead.
    /// Whatever cannot be told for sure is refused rather than guessed at: a symbolic link on the
    /// way that leads nowhere, a directory that cannot be looked into, and on Windows a path that
    /// names an alternate data stream (`file:stream`). On macOS and Windows, whose file systems
    /// usually ignore case, names that do not exist yet are compared ignoring case too.
    ///
    /// The answer holds when it is given. A tool that uses the path a moment later uses whatever is
    /// there then, so another process that swaps a directory on the way for a symbolic link in
    /// between is not defended against: confinement keeps a confined caller to its own roots, it
    /// does not protect the machine from a local attacker racing it.
    pub fn check_path(&self, path: impl AsRef<Path>, access: Access) -> Result<PathBuf, ErrorBody> {
        let given = path.as_ref();
        let expanded = expand_tilde(given, self.paths.home())?;
        if !expanded.is_absolute() {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!(
                    "{} is a relative path, and Legion takes only absolute ones.",
                    given.display()
                ),
            )
            .with_hint("Write the path from the root of the file system, or from ~."));
        }
        validate_platform_path(
            expanded.as_os_str().as_encoded_bytes(),
            given,
            Platform::HOST,
        )?;

        let Some(roots) = &self.rules.paths else {
            let resolved =
                resolve_keeping_last(&expanded).map_err(|error| error.unconfined(given))?;
            let resolved_path = resolved.path();
            validate_platform_path(
                resolved_path.as_os_str().as_encoded_bytes(),
                given,
                Platform::HOST,
            )?;
            self.keep_out_of_own_dirs(&resolved, given, access)?;
            self.keep_out_of_secret_locations(&resolved, given, access, &[])?;
            return Ok(resolved_path);
        };
        let denied = |reason: &str| {
            ErrorBody::new(
                ErrorCode::Denied,
                format!(
                    "{} may not {} {}: {reason}.",
                    self.principal,
                    access.verb(),
                    given.display()
                ),
            )
        };
        let resolved = resolve_keeping_last(&expanded).map_err(|error| match error {
            Unresolved::Invalid(error) => error,
            Unresolved::Unclear(_, _) => {
                denied("it cannot be resolved cleanly under the role's roots").with_hint(
                    "A confined role may only use a path that resolves, link by link, to a place under its roots.",
                )
            }
        })?;
        let mut resolved_roots = Vec::with_capacity(roots.len());
        for root in roots {
            let expanded = expand_tilde(Path::new(root.as_str()), self.paths.home())?;
            let resolved_root = resolve(&expanded).map_err(|_| {
                denied(&format!("its role's root {} cannot be resolved", root.as_str()))
                    .with_hint("Ask the owner of this machine to fix the role's paths in policy.toml, or the directory they name.")
            })?;
            resolved_roots.push(resolved_root);
        }
        let inside = |path: &Resolved| {
            resolved_roots
                .iter()
                .any(|root| within(path, root, Platform::HOST))
        };
        let outside = || {
            denied(&format!(
                "its role {} confines file tools to {}",
                self.role,
                roots.iter().map(PathRoot::as_str).collect::<Vec<_>>().join(", ")
            ))
            .with_hint("Use a path under one of those directories, or ask the owner to add the directory to the role's paths in policy.toml.")
            .with_details(json!({
                "path": given,
                "roots": roots.iter().map(PathRoot::as_str).collect::<Vec<_>>(),
            }))
        };
        if !inside(&resolved) {
            return Err(outside());
        }
        // A last part that is a symbolic link was kept as given; where it leads must be inside as
        // well. A link that leads nowhere cannot be checked, and writing through it would create a
        // file wherever it points.
        if resolved.link.is_some() {
            let target = dunce::canonicalize(resolved.path()).map(Resolved::existing);
            if !target.is_ok_and(|target| inside(&target)) {
                return Err(outside());
            }
        }
        let resolved_path = resolved.path();
        validate_platform_path(
            resolved_path.as_os_str().as_encoded_bytes(),
            given,
            Platform::HOST,
        )?;
        self.keep_out_of_own_dirs(&resolved, given, access)?;
        self.keep_out_of_secret_locations(&resolved, given, access, &resolved_roots)?;
        Ok(resolved_path)
    }

    /// Whether a path is one of the places a tool must not remove, move or replace as a whole, or a
    /// directory that holds one: the root of a file system, the home directory, the node's
    /// configuration or state directory, or (for roles without `effect:admin` that did not opt in
    /// through `paths`) a well-known secret location, named in that order of precedence.
    ///
    /// `path` is one [`Grant::check_path`] returned. A last part that is a symbolic link is never
    /// one of them, since acting on it acts on the link. Names are compared as the file system
    /// compares them and, where both exist, so are the files themselves, so neither a symbolic link
    /// nor another spelling hides a place. [`Grant::check_tree`] says what to refuse.
    pub fn protected(&self, path: &Path) -> Result<Option<Place>, ErrorBody> {
        let unclear = |error: Unresolved| match error {
            Unresolved::Invalid(error) => error,
            Unresolved::Unclear(code, reason) => ErrorBody::new(
                code,
                format!("{} cannot be checked: {reason}.", path.display()),
            ),
        };
        let resolved = resolve_keeping_last(path).map_err(unclear)?;
        if resolved.link.is_some() {
            return Ok(None);
        }
        if names_of(&resolved, Platform::HOST).1.is_empty() {
            return Ok(Some(Place::Root));
        }
        // Only a path that exists has an identity to find among a place's ancestors.
        let identity = if resolved.missing.is_empty() {
            PathIdentity::from_path(&resolved.existing)
        } else {
            None
        };
        let holds = |place: &Resolved| {
            within(place, &resolved, Platform::HOST)
                || identity.as_ref().is_some_and(|identity| {
                    place.existing.ancestors().any(|ancestor| {
                        PathIdentity::from_path(ancestor).is_some_and(|h| h == *identity)
                    })
                })
        };
        if let Some(home) = self.paths.home() {
            let home = resolve(home).map_err(unclear)?;
            if holds(&home) {
                return Ok(Some(Place::Home));
            }
        }
        let cache = self.protected_cache();
        for entry in &cache.own_dirs {
            let dir = entry
                .as_ref()
                .map_err(|(_, _, error)| unclear(error.clone()))?;
            if holds(&dir.resolved) {
                return Ok(Some(dir.place));
            }
        }
        if !self.allows_effect(Effect::Admin) {
            for secret in &cache.secrets {
                if secret_explicitly_opted_in_whole(secret, &cache.resolved_roots) {
                    continue;
                }
                if holds(&secret.resolved) {
                    return Ok(Some(Place::Secret));
                }
            }
        }
        Ok(None)
    }

    /// Checks a path a tool is about to remove, move or replace with everything under it, after
    /// [`Grant::check_path`] has: the root of a file system and the home directory are refused to
    /// every role, a directory holding the node's configuration or state to a role that does not
    /// allow `effect:admin`, and a secret location (or an ancestor holding one) to a role without
    /// `effect:admin` that did not explicitly opt in via `paths`.
    pub fn check_tree(&self, path: &Path) -> Result<(), ErrorBody> {
        let place = match self.protected(path)? {
            None => return Ok(()),
            Some(Place::Config | Place::State | Place::Secret)
                if self.allows_effect(Effect::Admin) =>
            {
                return Ok(());
            }
            Some(place) => place,
        };
        let hint = match place {
            Place::Root | Place::Home => {
                "Name what is under it instead; no tool takes all of it at once."
            }
            Place::Config | Place::State => {
                "Only a role that allows effect:admin may change Legion's own files; ask the owner of this machine."
            }
            Place::Secret => {
                "Only a role that allows effect:admin, or one whose `paths` names the secret location explicitly, may remove, move or replace it."
            }
        };
        Err(ErrorBody::new(
            ErrorCode::Denied,
            format!(
                "{} may not remove, move or replace all of {}: it is or holds {}.",
                self.principal,
                path.display(),
                place.describe()
            ),
        )
        .with_hint(hint)
        .with_details(json!({"path": path, "place": format!("{place:?}").to_lowercase()})))
    }

    /// Refuses creating, replacing, or linking any path that is — or holds — Legion's own
    /// configuration/state directories or a non-opted-in secret location, for roles without
    /// `effect:admin`.
    ///
    /// Unlike [`Grant::protected`], this never exempts a symbolic link at the target path: a
    /// symlink may never be created at a secret location or any proper ancestor of one, whatever
    /// it points to. When `create_parents` is `true`, every missing parent directory that would be
    /// created is checked with the same rule.
    pub fn check_create(
        &self,
        path: &Path,
        kind: CreateKind,
        create_parents: bool,
    ) -> Result<(), ErrorBody> {
        if self.allows_effect(Effect::Admin) {
            return Ok(());
        }
        let confined = self.rules.paths.is_some();
        let unclear = |error: Unresolved| match error {
            Unresolved::Invalid(error) => error,
            Unresolved::Unclear(code, reason) => {
                let message = if confined {
                    format!("{} cannot be checked.", path.display())
                } else {
                    format!("{} cannot be checked: {reason}.", path.display())
                };
                ErrorBody::new(code, message)
            }
        };
        let resolved = resolve_keeping_last(path).map_err(unclear)?;
        let cache = self.protected_cache();
        let own: Vec<&OwnDir> = cache
            .own_dirs
            .iter()
            .map(|entry| {
                entry.as_ref().map_err(|(place, _, _)| {
                    ErrorBody::new(
                        ErrorCode::Denied,
                        format!(
                            "{} may not create or replace {}: {} cannot be resolved.",
                            self.principal,
                            path.display(),
                            place.describe()
                        ),
                    )
                    .with_hint("Run meta.doctor as the owner to see what is wrong with it.")
                })
            })
            .collect::<Result<_, _>>()?;
        let secrets: Vec<&SecretPlace> = cache
            .secrets
            .iter()
            .filter(|secret| !secret_explicitly_opted_in_whole(secret, &cache.resolved_roots))
            .collect();
        let home_resolved = self.paths.home().and_then(|home| resolve(home).ok());

        let check_one = |candidate: &Resolved,
                         candidate_kind: CreateKind,
                         is_parent: bool|
         -> Result<(), ErrorBody> {
            let identity = if candidate.missing.is_empty() && candidate.link.is_none() {
                PathIdentity::from_path(&candidate.existing)
            } else {
                None
            };
            let holds = |place: &Resolved| {
                within_protected(place, candidate, Platform::HOST)
                    || identity.as_ref().is_some_and(|id| {
                        place
                            .existing
                            .ancestors()
                            .any(|anc| PathIdentity::from_path(anc).is_some_and(|h| h == *id))
                    })
            };
            let at_or_above_home = home_resolved.as_ref().is_some_and(&holds);
            let exempt_existing_home_dir = candidate_kind != CreateKind::Symlink
                && at_or_above_home
                && candidate.missing.is_empty()
                && candidate.link.is_none();

            for dir in &own {
                let touches = within_protected(candidate, &dir.resolved, Platform::HOST)
                    || holds(&dir.resolved);
                if touches && !exempt_existing_home_dir {
                    let what = if is_parent {
                        format!(
                            "creating its missing parents would create an ancestor of {}",
                            dir.place.describe()
                        )
                    } else {
                        format!("it is or holds {}", dir.place.describe())
                    };
                    return Err(ErrorBody::new(
                        ErrorCode::Denied,
                        format!(
                            "{} may not create or replace {}: {what}.",
                            self.principal,
                            path.display()
                        ),
                    )
                    .with_hint("Only a role that allows effect:admin may change Legion's own files or their ancestors.")
                    .with_details(json!({
                        "path": path,
                        "place": format!("{:?}", dir.place).to_lowercase(),
                    })));
                }
            }

            for secret in &secrets {
                let touches = within_protected(candidate, &secret.resolved, Platform::HOST)
                    || holds(&secret.resolved);
                if touches && !exempt_existing_home_dir {
                    let what = if candidate_kind == CreateKind::Symlink {
                        format!(
                            "a symbolic link may not be placed at or above secret location {}",
                            secret.label
                        )
                    } else if is_parent {
                        format!(
                            "creating its missing parents would create an ancestor of secret location {}",
                            secret.label
                        )
                    } else {
                        format!("it is or holds secret location {}", secret.label)
                    };
                    return Err(ErrorBody::new(
                        ErrorCode::Denied,
                        format!(
                            "{} may not create or replace {}: {what}.",
                            self.principal,
                            path.display()
                        ),
                    )
                    .with_hint(format!(
                        "Only roles with effect:admin, or roles whose `paths` explicitly names {}, may create or replace it or its missing parents.",
                        secret.label
                    ))
                    .with_details(json!({
                        "path": path,
                        "place": "secret",
                        "secret": secret.label,
                    })));
                }
            }
            for prefix in &cache.secret_prefixes {
                if prefix.matches_resolved(candidate) {
                    return Err(ErrorBody::new(
                        ErrorCode::Denied,
                        format!(
                            "{} may not create or replace {}: it is a staging file for {}.",
                            self.principal,
                            path.display(),
                            prefix.label
                        ),
                    )
                    .with_hint(format!(
                        "Only roles with effect:admin may touch atomic-write staging files beside {}.",
                        prefix.label
                    ))
                    .with_details(json!({
                        "path": path,
                        "place": "secret",
                        "secret": prefix.label,
                    })));
                }
            }
            Ok(())
        };

        check_one(&resolved, kind, false)?;

        if create_parents && resolved.missing.len() > 1 {
            for prefix_len in 1..resolved.missing.len() {
                let parent_resolved = Resolved {
                    existing: resolved.existing.clone(),
                    missing: resolved.missing[..prefix_len].to_vec(),
                    link: None,
                };
                check_one(&parent_resolved, CreateKind::Dir, true)?;
            }
        }

        Ok(())
    }

    /// Resolves and caches Legion's own directories, secret locations, and configured roots once
    /// for the lifetime of this [`Grant`].
    fn protected_cache(&self) -> &CachedProtected {
        self.protected_cache.get_or_init(|| {
            let (secrets, secret_prefixes) = self.compute_secret_locations();
            CachedProtected {
                own_dirs: self.compute_own_dirs(),
                secrets,
                secret_prefixes,
                resolved_roots: self.resolved_roots_best_effort(),
            }
        })
    }

    /// Pre-resolved filter over Legion's own directories and well-known secret locations for
    /// recursive directory walks (`fs.list`, `fs.find`, `fs.grep`, `fs.copy`, `fs.manifest`).
    ///
    /// Returns an empty filter (blocks nothing) for roles that allow `effect:admin`.
    /// If Legion's own configuration or state directory cannot be resolved, keeps a raw-path
    /// fallback entry and fails closed so walk entries are never treated as safe when in doubt.
    pub fn protected_filter(&self) -> ProtectedFilter {
        if self.allows_effect(Effect::Admin) {
            return ProtectedFilter::allow_all();
        }
        let cache = self.protected_cache();
        let mut entries = Vec::new();
        let mut fail_closed_reason: Option<(Place, String)> = None;
        for entry in &cache.own_dirs {
            match entry {
                Ok(dir) => {
                    let reason = format!(
                        "{}, which only a role that allows effect:admin may read or change",
                        dir.place.describe()
                    );
                    entries.push(ProtectedEntry {
                        place: dir.place,
                        reason,
                        raw_path: dir.dir.clone(),
                        resolved: dir.resolved.clone(),
                        identity: dir.identity.clone(),
                        #[cfg(unix)]
                        dev_ino: dir.dev_ino,
                    });
                }
                Err((place, dir, error)) => {
                    let reason = format!(
                        "{}, which only a role that allows effect:admin may read or change",
                        place.describe()
                    );
                    let detail = match error {
                        Unresolved::Invalid(err) => err.message.as_str(),
                        Unresolved::Unclear(_, msg) => msg.as_str(),
                    };
                    entries.push(ProtectedEntry {
                        place: *place,
                        reason,
                        raw_path: dir.clone(),
                        resolved: raw_fallback_resolved(dir),
                        identity: None,
                        #[cfg(unix)]
                        dev_ino: None,
                    });
                    if fail_closed_reason.is_none() {
                        fail_closed_reason = Some((
                            *place,
                            format!(
                                "{} ({}) could not be resolved ({detail}), so paths cannot be told apart from it",
                                place.describe(),
                                dir.display()
                            ),
                        ));
                    }
                }
            }
        }
        for secret in &cache.secrets {
            // Walks read: what they lead a tool to change is checked by path, and a tree as a
            // whole by `protected`, so a place kept only from changes stays out of the filter.
            if secret.writes_only || secret_explicitly_opted_in_whole(secret, &cache.resolved_roots)
            {
                continue;
            }
            let reason = format!(
                "{} is on Legion's list of secret locations; name it explicitly in the role's `paths` to allow access",
                secret.label
            );
            entries.push(ProtectedEntry {
                place: Place::Secret,
                reason,
                raw_path: secret.raw_path.clone(),
                resolved: secret.resolved.clone(),
                identity: secret.identity.clone(),
                #[cfg(unix)]
                dev_ino: secret.dev_ino,
            });
        }
        let explicit_roots = cache
            .resolved_roots
            .iter()
            .map(|root| {
                let id = if root.missing.is_empty() {
                    PathIdentity::from_path(&root.existing).map(Arc::new)
                } else {
                    None
                };
                #[cfg(unix)]
                let dev_ino = if root.missing.is_empty() {
                    std::fs::symlink_metadata(&root.existing)
                        .ok()
                        .map(|m| (m.dev(), m.ino()))
                } else {
                    None
                };
                ExplicitRoot {
                    resolved: root.clone(),
                    identity: id,
                    #[cfg(unix)]
                    dev_ino,
                }
            })
            .collect();
        let has_identities = entries.iter().any(|entry| entry.identity.is_some());
        ProtectedFilter {
            entries,
            secret_prefixes: cache.secret_prefixes.clone(),
            explicit_roots,
            has_identities,
            fail_closed_reason,
        }
    }

    /// Best-effort resolution of this role's configured `paths` roots.
    fn resolved_roots_best_effort(&self) -> Vec<Resolved> {
        let Some(roots) = &self.rules.paths else {
            return Vec::new();
        };
        roots
            .iter()
            .filter_map(|root| {
                let expanded = expand_tilde(Path::new(root.as_str()), self.paths.home()).ok()?;
                resolve(&expanded).ok()
            })
            .collect()
    }

    /// Well-known secret locations under `self.paths.home()` plus any top-level `secrets` from
    /// `policy.toml`, resolved as far as they exist, along with sibling staging-file prefixes
    /// (`.<name>.legion-tmp-*`) beside active `authorized_keys` files.
    ///
    /// A secret location that cannot be resolved (for example a dangling symlink or an unreadable
    /// parent) is never silently dropped: it falls back to `resolve_keeping_last` and then to a
    /// lexical raw path so both `check_path` and directory walks still block it.
    fn compute_secret_locations(&self) -> (Vec<SecretPlace>, Vec<SecretPrefix>) {
        let mut places = Vec::with_capacity(SECRET_LOCATIONS.len() + self.extra_secrets.len() + 6);
        let mut prefixes = Vec::new();
        let home_resolved = self.paths.home().and_then(|home| resolve(home).ok());
        if let Some(home) = self.paths.home() {
            for rel in SECRET_LOCATIONS {
                let full = rel
                    .split('/')
                    .fold(home.to_path_buf(), |acc, part| acc.join(part));
                let resolved = resolve(&full)
                    .or_else(|_| resolve_keeping_last(&full))
                    .unwrap_or_else(|_| match &home_resolved {
                        Some(base) => {
                            let mut missing = base.missing.clone();
                            missing.extend(rel.split('/').map(OsString::from));
                            Resolved {
                                existing: base.existing.clone(),
                                missing,
                                link: None,
                            }
                        }
                        None => raw_fallback_resolved(&full),
                    });
                places.push(build_secret_place(format!("~/{rel}"), full, resolved));
            }
            // If `~/.ssh/authorized_keys` is a symbolic link (for example into `~/dotfiles`),
            // protect its resolved target and its `.legion.lock` / `.legion-tmp-*` siblings from
            // non-admin file tools so a role with write access on `~/**` cannot edit the target
            // directly. (Path guards apply to file tools, not to roles that allow `exec`.)
            let default_auth_keys = home.join(".ssh").join("authorized_keys");
            if std::fs::symlink_metadata(&default_auth_keys)
                .is_ok_and(|meta| meta.file_type().is_symlink())
            {
                push_auth_keys_secret(
                    &mut places,
                    &mut prefixes,
                    "~/.ssh/authorized_keys",
                    default_auth_keys,
                );
            }
        }
        // The Legion app's data where the environment moves application data from the defaults
        // the built-in locations name.
        for dir in self.paths.app_data_dirs() {
            let full = dir.join("com.x1f4r.legion");
            let resolved = resolve(&full)
                .or_else(|_| resolve_keeping_last(&full))
                .unwrap_or_else(|_| raw_fallback_resolved(&full));
            places.push(build_secret_place(
                full.display().to_string(),
                full,
                resolved,
            ));
        }
        for extra in self.extra_secrets.iter() {
            let full = expand_tilde(Path::new(extra.as_str()), self.paths.home())
                .unwrap_or_else(|_| PathBuf::from(extra.as_str()));
            let resolved = resolve(&full)
                .or_else(|_| resolve_keeping_last(&full))
                .unwrap_or_else(|_| raw_fallback_resolved(&full));
            places.push(build_secret_place(
                extra.as_str().to_owned(),
                full,
                resolved,
            ));
        }
        // Every forced `legion gate` command and every node-to-node session runs this program, so
        // a role that could replace it, or put another program beside it on the PATH, would run
        // code as the account at the next session. (Path guards apply to file tools, not to roles
        // that allow `exec`.)
        if let Some(program) = self.paths.program() {
            push_program_secrets(
                &mut places,
                &program,
                self.paths.home(),
                home_resolved.as_ref(),
                |link| std::fs::read_link(link),
            );
        }
        // Protect Windows OpenSSH's administrator authorized_keys and host keys under
        // `%ProgramData%\ssh` alongside `~/.ssh` from non-admin file tools. (Path guards apply to
        // file tools, not to roles that allow `exec`.)
        #[cfg(windows)]
        {
            let program_data = legion_os::user::windows_program_data_dir()
                .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
            let full = program_data.join("ssh");
            let resolved = resolve(&full)
                .or_else(|_| resolve_keeping_last(&full))
                .unwrap_or_else(|_| raw_fallback_resolved(&full));
            places.push(build_secret_place(
                r"%ProgramData%\ssh".to_owned(),
                full.clone(),
                resolved,
            ));
            let admin_auth = full.join("administrators_authorized_keys");
            if std::fs::symlink_metadata(&admin_auth)
                .is_ok_and(|meta| meta.file_type().is_symlink())
            {
                push_auth_keys_secret(
                    &mut places,
                    &mut prefixes,
                    r"%ProgramData%\ssh\administrators_authorized_keys",
                    admin_auth,
                );
            }
        }
        // If `node.toml` configures `[devices] authorized_keys`, protect that file (following any
        // symlink) together with its `.legion.lock` and `.legion-tmp-*` atomic-write siblings from
        // non-admin file tools. (Path guards apply to file tools, not to roles that allow `exec`.)
        let node_path = self.paths.config_file(crate::config::NodeFile::FILE);
        if let Ok(Some(bytes)) = crate::config::read_regular_file(&node_path)
            && let Ok(node) = crate::config::parse::<crate::config::NodeFile>(&node_path, &bytes)
            && let Some(configured) = node.devices.authorized_keys
        {
            let full = expand_tilde(Path::new(&configured), self.paths.home())
                .unwrap_or_else(|_| PathBuf::from(&configured));
            push_auth_keys_secret(
                &mut places,
                &mut prefixes,
                "[devices] authorized_keys",
                full,
            );
        }
        (places, prefixes)
    }

    /// Refuses access to well-known secret locations for roles without `effect:admin`, unless the
    /// role's `paths` explicitly names the secret location or a subpath covering `place`.
    fn keep_out_of_secret_locations(
        &self,
        resolved: &Resolved,
        given: &Path,
        access: Access,
        resolved_roots: &[Resolved],
    ) -> Result<(), ErrorBody> {
        if self.allows_effect(Effect::Admin) {
            return Ok(());
        }
        let cache = self.protected_cache();
        let secrets = &cache.secrets;
        let prefixes = &cache.secret_prefixes;
        if secrets.is_empty() && prefixes.is_empty() {
            return Ok(());
        }
        let mut places = vec![Cow::Borrowed(resolved)];
        if resolved.link.is_some()
            && let Ok(target) = link_target(resolved)
        {
            places.push(Cow::Owned(target));
        }
        for place in &places {
            let ancestors: Vec<PathIdentity> = place
                .existing
                .ancestors()
                .filter_map(PathIdentity::from_path)
                .collect();
            for secret in secrets {
                if secret.writes_only && access == Access::Read {
                    continue;
                }
                let inside_secret = within_protected(place, &secret.resolved, Platform::HOST)
                    || secret
                        .identity
                        .as_deref()
                        .is_some_and(|identity| ancestors.contains(identity));
                if !inside_secret {
                    continue;
                }
                if secret_explicitly_opted_in_for_place(secret, place, &ancestors, resolved_roots) {
                    continue;
                }
                return Err(ErrorBody::new(
                    ErrorCode::Denied,
                    format!(
                        "{} may not {} {}: {} is on Legion's list of secret locations.",
                        self.principal,
                        access.verb(),
                        given.display(),
                        secret.label
                    ),
                )
                .with_hint(format!(
                    "Only roles with effect:admin may touch secret locations by default. To allow this role, the owner can name {} (or a path inside it) explicitly in the role's `paths` in policy.toml.",
                    secret.label
                ))
                .with_details(json!({
                    "path": given,
                    "secret": secret.label,
                })));
            }
            for prefix in prefixes {
                if !prefix.matches_resolved(place) {
                    continue;
                }
                return Err(ErrorBody::new(
                    ErrorCode::Denied,
                    format!(
                        "{} may not {} {}: it is a staging file for {}.",
                        self.principal,
                        access.verb(),
                        given.display(),
                        prefix.label
                    ),
                )
                .with_hint(format!(
                    "Only roles with effect:admin may touch atomic-write staging files beside {}.",
                    prefix.label
                ))
                .with_details(json!({
                    "path": given,
                    "secret": prefix.label,
                })));
            }
        }
        Ok(())
    }

    /// The node's configuration and state directories, resolved individually as far as they exist,
    /// with the identity of each that does.
    fn compute_own_dirs(&self) -> Vec<Result<OwnDir, (Place, PathBuf, Unresolved)>> {
        [
            (Place::Config, self.paths.config_dir()),
            (Place::State, self.paths.state_dir()),
        ]
        .into_iter()
        .map(|(place, dir)| {
            let resolved = resolve(dir).map_err(|error| (place, dir.to_path_buf(), error))?;
            let identity = if resolved.missing.is_empty() {
                PathIdentity::from_path(&resolved.existing).map(Arc::new)
            } else {
                None
            };
            #[cfg(unix)]
            let dev_ino = if resolved.missing.is_empty() {
                std::fs::symlink_metadata(&resolved.existing)
                    .ok()
                    .map(|m| (m.dev(), m.ino()))
            } else {
                None
            };
            Ok(OwnDir {
                place,
                dir: dir.to_path_buf(),
                resolved,
                identity,
                #[cfg(unix)]
                dev_ino,
            })
        })
        .collect()
    }

    /// Refuses a path in the node's own configuration or state to a role that does not allow
    /// `effect:admin`, and so does a last part that is a symbolic link leading there, which a tool
    /// writing through it would change.
    fn keep_out_of_own_dirs(
        &self,
        resolved: &Resolved,
        given: &Path,
        access: Access,
    ) -> Result<(), ErrorBody> {
        if self.allows_effect(Effect::Admin) {
            return Ok(());
        }
        let refuse = |reason: String| {
            ErrorBody::new(
                ErrorCode::Denied,
                format!(
                    "{} may not {} {}: {reason}.",
                    self.principal,
                    access.verb(),
                    given.display()
                ),
            )
        };
        let own: Vec<&OwnDir> = self
            .protected_cache()
            .own_dirs
            .iter()
            .map(|entry| {
                entry.as_ref().map_err(|(place, _, _)| {
                    refuse(format!(
                        "{} cannot be resolved, so no path can be told apart from it",
                        place.describe()
                    ))
                    .with_hint("Run meta.doctor as the owner to see what is wrong with it.")
                })
            })
            .collect::<Result<_, _>>()?;
        let mut places = vec![Cow::Borrowed(resolved)];
        if resolved.link.is_some() {
            let target = link_target(resolved).map_err(|_| {
                refuse("it is a symbolic link, and where it leads cannot be told".to_owned())
            })?;
            places.push(Cow::Owned(target));
        }
        for place in &places {
            let ancestors: Vec<PathIdentity> = place
                .existing
                .ancestors()
                .filter_map(PathIdentity::from_path)
                .collect();
            for dir in &own {
                let inside = within_protected(place, &dir.resolved, Platform::HOST)
                    || dir
                        .identity
                        .as_deref()
                        .is_some_and(|identity| ancestors.contains(identity));
                if inside {
                    return Err(refuse(format!(
                        "it is in {}, which only a role that allows effect:admin may read or change",
                        dir.place.describe()
                    ))
                    .with_hint("Legion's own files are read through its tools, such as audit.tail and meta.whoami; ask the owner of this machine for more.")
                    .with_details(json!({
                        "path": given,
                        "place": format!("{:?}", dir.place).to_lowercase(),
                    })));
                }
            }
        }
        Ok(())
    }
}

/// One of the node's own directories.
#[derive(Debug)]
struct OwnDir {
    place: Place,
    /// As the node's paths name it.
    dir: PathBuf,
    resolved: Resolved,
    /// Which directory it is, when it exists, so a second name for it is known for what it is.
    identity: Option<Arc<PathIdentity>>,
    #[cfg(unix)]
    dev_ino: Option<(u64, u64)>,
}

/// One built-in or policy-configured secret location resolved as far as it exists.
#[derive(Debug)]
struct SecretPlace {
    label: String,
    raw_path: PathBuf,
    resolved: Resolved,
    identity: Option<Arc<PathIdentity>>,
    #[cfg(unix)]
    dev_ino: Option<(u64, u64)>,
    /// Kept only from being changed, as Legion's own program is: reading and listing it is not
    /// refused. Every write is still checked by path, and whole-tree changes by [`Grant::protected`].
    writes_only: bool,
}

/// Protected sibling filename prefix inside one directory (used for atomic-write staging files
/// `.<name>.legion-tmp-*` beside `authorized_keys`).
#[derive(Clone, Debug)]
struct SecretPrefix {
    label: String,
    reason: String,
    raw_dir: PathBuf,
    dir: Resolved,
    dir_identity: Option<Arc<PathIdentity>>,
    file_prefix: String,
}

impl SecretPrefix {
    fn matches_name(&self, name: &std::ffi::OsStr) -> bool {
        let Some(name_str) = name.to_str() else {
            return false;
        };
        if Platform::HOST.ignores_case() {
            name_str
                .to_ascii_lowercase()
                .starts_with(&self.file_prefix.to_ascii_lowercase())
        } else {
            name_str.starts_with(&self.file_prefix)
        }
    }

    fn matches_resolved(&self, place: &Resolved) -> bool {
        let full = place.path();
        let Some(name) = full.file_name() else {
            return false;
        };
        if !self.matches_name(name) {
            return false;
        }
        let parent_resolved = if place.link.is_some() {
            Resolved::existing(place.existing.clone())
        } else if !place.missing.is_empty() {
            Resolved {
                existing: place.existing.clone(),
                missing: place.missing[..place.missing.len() - 1].to_vec(),
                link: None,
            }
        } else {
            let Some(parent) = place.existing.parent() else {
                return false;
            };
            Resolved::existing(parent.to_path_buf())
        };
        let same_path = within_protected(&parent_resolved, &self.dir, Platform::HOST)
            && within_protected(&self.dir, &parent_resolved, Platform::HOST);
        if same_path {
            return true;
        }
        self.dir_identity.as_deref().is_some_and(|id| {
            parent_resolved.missing.is_empty()
                && PathIdentity::from_path(&parent_resolved.existing).as_ref() == Some(id)
        })
    }

    fn matches_raw_path(&self, path: &Path) -> bool {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        if !self.matches_name(name) {
            return false;
        }
        let same_resolved = raw_path_within_resolved(parent, &self.dir, Platform::HOST)
            && within_protected(&self.dir, &raw_fallback_resolved(parent), Platform::HOST);
        let same_raw = raw_path_within_raw(parent, &self.raw_dir, Platform::HOST)
            && raw_path_within_raw(&self.raw_dir, parent, Platform::HOST);
        same_resolved
            || same_raw
            || self
                .dir_identity
                .as_deref()
                .is_some_and(|id| PathIdentity::from_path(parent).as_ref() == Some(id))
    }
}

/// Registers an `authorized_keys` path (following any symlink), its `.legion.lock` sibling, and
/// its `.legion-tmp-*` atomic-write staging prefix as protected secret locations.
fn push_auth_keys_secret(
    places: &mut Vec<SecretPlace>,
    prefixes: &mut Vec<SecretPrefix>,
    label: &str,
    full: PathBuf,
) {
    let resolved = resolve(&full)
        .or_else(|_| resolve_keeping_last(&full))
        .unwrap_or_else(|_| raw_fallback_resolved(&full));
    let target_path = resolved.path();
    places.push(build_secret_place(label.to_owned(), full.clone(), resolved));
    // If `full` itself was a symbolic link, protect the symlink path too so a non-admin role
    // cannot replace or unlink it either.
    if std::fs::symlink_metadata(&full).is_ok_and(|meta| meta.file_type().is_symlink())
        && let Ok(link_resolved) = resolve_keeping_last(&full)
    {
        places.push(build_secret_place(label.to_owned(), full, link_resolved));
    }
    let Some(parent) = target_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return;
    };
    let base = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or("authorized_keys");

    let lock_path = parent.join(format!(".{base}.legion.lock"));
    let lock_resolved = resolve(&lock_path)
        .or_else(|_| resolve_keeping_last(&lock_path))
        .unwrap_or_else(|_| raw_fallback_resolved(&lock_path));
    places.push(build_secret_place(
        format!("{label} lock file"),
        lock_path,
        lock_resolved,
    ));

    let dir_resolved = resolve(parent)
        .or_else(|_| resolve_keeping_last(parent))
        .unwrap_or_else(|_| raw_fallback_resolved(parent));
    let dir_identity = if dir_resolved.missing.is_empty() && dir_resolved.link.is_none() {
        PathIdentity::from_path(&dir_resolved.existing).map(Arc::new)
    } else {
        None
    };
    prefixes.push(SecretPrefix {
        label: label.to_owned(),
        reason: format!(
            "staging file beside {label} is protected; only roles with effect:admin may touch it"
        ),
        raw_dir: parent.to_path_buf(),
        dir: dir_resolved,
        dir_identity,
        file_prefix: format!(".{base}.legion-tmp-"),
    });
}

/// How many symbolic links on the way to Legion's program are followed: about as many as the system
/// follows before it gives up.
const PROGRAM_LINK_HOPS: usize = 16;

/// Keeps Legion's own program from being changed by roles without `effect:admin`, following it link
/// by link as the system does when `authorized_keys` runs it. The directory of each path that
/// reaches it is kept (`~/.local/bin`, and `~/opt/legion` that `~/.local/bin/legion` leads to), and
/// so is each link on the way ([`is_link`]) that stands for a directory (`~/tools/bin ->
/// ~/dotfiles/bin`, a version manager's `current -> 1.2.3`, a junction on Windows), so none can be
/// moved aside, replaced or planted beside.
/// A link that leads nowhere for a moment, as while an update replaces the program, still names the
/// directory it leads to. `read_link` reads where a link leads.
fn push_program_secrets(
    places: &mut Vec<SecretPlace>,
    program: &Path,
    home: Option<&Path>,
    home_resolved: Option<&Resolved>,
    read_link: impl Fn(&Path) -> io::Result<PathBuf>,
) {
    let resolve_any =
        |path: &Path| resolve_keeping_last(path).unwrap_or_else(|_| raw_fallback_resolved(path));
    // Without `\\?\`, as other paths are spelt, so its places read from `~` (see `where_link_leads`).
    let mut spelt = dunce::simplified(program).to_path_buf();
    for _ in 0..PROGRAM_LINK_HOPS {
        // Walked part by part up to the first link, `walked` holds no link, so `..` is its parent.
        let mut walked = PathBuf::new();
        let mut parts = spelt.components();
        // The parts after the first link, once one is found.
        let mut after_link = None;
        while let Some(part) = parts.next() {
            match part {
                Component::CurDir => continue,
                Component::ParentDir => {
                    walked.pop();
                    continue;
                }
                part => walked.push(part),
            }
            if matches!(part, Component::Normal(_))
                && std::fs::symlink_metadata(&walked).is_ok_and(|meta| is_link(&walked, &meta))
            {
                after_link = Some(parts.as_path());
                break;
            }
        }
        let Some(rest) = after_link else {
            // No link on the way: this is the program itself.
            places.push(program_secret_place(
                resolve_any(&walked),
                home,
                home_resolved,
            ));
            return;
        };
        if rest.as_os_str().is_empty() {
            places.push(program_secret_place(
                resolve_any(&walked),
                home,
                home_resolved,
            ));
        } else {
            let label = spelt_from_home(&walked, home, home_resolved);
            places.push(SecretPlace {
                writes_only: true,
                ..build_secret_place(label, walked.clone(), resolve_any(&walked))
            });
        }
        // A link that cannot be read is kept as it is, and the walk ends there.
        let Ok(target) = read_link(&walked) else {
            return;
        };
        spelt = where_link_leads(&walked, &target, rest);
    }
}

/// Where the link at `link`, which reads `target`, leads, with `rest` (the parts of the path after
/// the link) after it. A relative target is read from the link's directory. Both are taken without
/// Windows' `\\?\` prefix where they can be: after it `/` is part of a name, not a separator, so a
/// relative hop such as `../current/legion.exe` joined to such a path would lead nowhere.
fn where_link_leads(link: &Path, target: &Path, rest: &Path) -> PathBuf {
    let target = dunce::simplified(target);
    let mut leads_to = match link.parent() {
        Some(dir) => dunce::simplified(dir).join(target),
        None => target.to_path_buf(),
    };
    if !rest.as_os_str().is_empty() {
        leads_to.push(rest);
    }
    leads_to
}

/// A path as a secret location's label shows it: from `~` when it lies there, as the built-in
/// secret locations are.
fn spelt_from_home(shown: &Path, home: Option<&Path>, home_resolved: Option<&Resolved>) -> String {
    home_resolved
        .map(Resolved::path)
        .or_else(|| home.map(Path::to_path_buf))
        .and_then(|home| shown.strip_prefix(home).ok().map(Path::to_path_buf))
        .map_or_else(
            || shown.display().to_string(),
            |rel| format!("~/{}", rel.to_string_lossy().replace('\\', "/")),
        )
}

/// The secret place that keeps Legion's own program, or a symbolic link it is run through, from
/// being changed by roles without `effect:admin`: the directory it is in, or the program alone when
/// that directory is the root of a file system, the home directory, or a directory holding the
/// home directory.
fn program_secret_place(
    program_resolved: Resolved,
    home: Option<&Path>,
    home_resolved: Option<&Resolved>,
) -> SecretPlace {
    let program_path = program_resolved.path();
    let dir = program_path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| {
            let resolved = resolve(dir)
                .or_else(|_| resolve_keeping_last(dir))
                .unwrap_or_else(|_| raw_fallback_resolved(dir));
            (dir.to_path_buf(), resolved)
        })
        .filter(|(_, dir)| {
            !names_of(dir, Platform::HOST).1.is_empty()
                && !home_resolved.is_some_and(|home| within(home, dir, Platform::HOST))
        });
    let (full, resolved) = dir.unwrap_or((program_path, program_resolved));
    let label = spelt_from_home(&resolved.path(), home, home_resolved);
    SecretPlace {
        writes_only: true,
        ..build_secret_place(label, full, resolved)
    }
}

fn build_secret_place(label: String, raw_path: PathBuf, resolved: Resolved) -> SecretPlace {
    let identity = if resolved.missing.is_empty() && resolved.link.is_none() {
        PathIdentity::from_path(&resolved.existing).map(Arc::new)
    } else {
        None
    };
    #[cfg(unix)]
    let dev_ino = if resolved.missing.is_empty() && resolved.link.is_none() {
        std::fs::symlink_metadata(&resolved.existing)
            .ok()
            .map(|m| (m.dev(), m.ino()))
    } else {
        None
    };
    SecretPlace {
        label,
        raw_path,
        resolved,
        identity,
        #[cfg(unix)]
        dev_ino,
        writes_only: false,
    }
}

/// Reason reported in `skipped` when a walk entry cannot be inspected to verify it is not protected.
const UNINSPECTABLE_PATH_REASON: &str =
    "path could not be inspected to verify it is not a protected location";

/// Reason reported in `skipped` when a symbolic link's target cannot be resolved during a walk.
const UNRESOLVABLE_LINK_REASON: &str =
    "symbolic link target could not be resolved to verify it is not a protected location";

/// Pre-resolved filter built by [`Grant::protected_filter`] so recursive directory walks skip
/// Legion's own configuration/state directories and secret locations using the exact same rules as
/// [`Grant::check_path`] and [`Grant::protected`].
#[derive(Debug)]
pub struct ProtectedFilter {
    entries: Vec<ProtectedEntry>,
    secret_prefixes: Vec<SecretPrefix>,
    explicit_roots: Vec<ExplicitRoot>,
    has_identities: bool,
    fail_closed_reason: Option<(Place, String)>,
}

#[derive(Debug)]
struct ExplicitRoot {
    resolved: Resolved,
    identity: Option<Arc<PathIdentity>>,
    #[cfg(unix)]
    dev_ino: Option<(u64, u64)>,
}

#[derive(Debug)]
struct ProtectedEntry {
    place: Place,
    reason: String,
    raw_path: PathBuf,
    resolved: Resolved,
    identity: Option<Arc<PathIdentity>>,
    #[cfg(unix)]
    dev_ino: Option<(u64, u64)>,
}

impl ProtectedFilter {
    /// A filter that blocks nothing (used for roles with `effect:admin` and unit tests).
    pub fn allow_all() -> ProtectedFilter {
        ProtectedFilter {
            entries: Vec::new(),
            secret_prefixes: Vec::new(),
            explicit_roots: Vec::new(),
            has_identities: false,
            fail_closed_reason: None,
        }
    }

    /// Whether this filter has no protected locations to skip and no fail-closed condition.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
            && self.secret_prefixes.is_empty()
            && self.fail_closed_reason.is_none()
    }

    /// Returns the matching protected [`Place`] and human-readable reason if `path` (or the target
    /// of `path` when it is a symbolic link) must be skipped during a directory walk.
    ///
    /// Because the walk root already passed [`Grant::check_path`] and every ancestor directory
    /// above `path` was already checked and pruned if blocked, normal entries are checked using
    /// only their own identity and path without re-resolving or walking ancestors. When a path or
    /// link target cannot be inspected or resolved, this fails closed after checking raw paths.
    pub fn blocked(&self, path: &Path) -> Option<(Place, &str)> {
        let mut ignored = 0usize;
        self.blocked_counting(path, &mut ignored)
    }

    /// Like [`ProtectedFilter::blocked`], counting every filesystem call performed so tests can
    /// verify the per-entry I/O bound deterministically.
    fn blocked_counting(&self, path: &Path, fs_calls: &mut usize) -> Option<(Place, &str)> {
        if self.is_empty() {
            return None;
        }
        *fs_calls += 1;
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(_) => {
                if let Some(hit) = self.match_path_only(path) {
                    return Some(hit);
                }
                if let Some((place, ref reason)) = self.fail_closed_reason {
                    return Some((place, reason.as_str()));
                }
                return Some((Place::Secret, UNINSPECTABLE_PATH_REASON));
            }
        };

        if meta.file_type().is_symlink() {
            // Check the symlink path itself first (0 extra FS calls), then follow where it leads.
            if let Some(hit) = self.match_path_only(path) {
                return Some(hit);
            }
            *fs_calls += 1;
            let raw_target = match std::fs::read_link(path) {
                Ok(target) => target,
                Err(_) => return Some((Place::Secret, UNRESOLVABLE_LINK_REASON)),
            };
            let joined = match path.parent() {
                Some(parent) => parent.join(raw_target),
                None => raw_target,
            };
            *fs_calls += 1;
            let target = match resolve(&joined) {
                Ok(target) => target,
                Err(_) => {
                    if let Some(hit) = self.match_path_only(&joined) {
                        return Some(hit);
                    }
                    if let Some((place, ref reason)) = self.fail_closed_reason {
                        return Some((place, reason.as_str()));
                    }
                    return Some((Place::Secret, UNRESOLVABLE_LINK_REASON));
                }
            };
            let target_id = if target.missing.is_empty() && self.has_identities {
                *fs_calls += 1;
                PathIdentity::from_path(&target.existing)
            } else {
                None
            };
            let target_ancestors: Vec<PathIdentity> = if self.has_identities {
                target
                    .existing
                    .ancestors()
                    .filter_map(|anc| {
                        *fs_calls += 1;
                        PathIdentity::from_path(anc)
                    })
                    .collect()
            } else {
                Vec::new()
            };
            for entry in &self.entries {
                let matches_entry = within_protected(&target, &entry.resolved, Platform::HOST)
                    || (target_id.is_some() && target_id.as_ref() == entry.identity.as_deref())
                    || entry
                        .identity
                        .as_deref()
                        .is_some_and(|id| target_ancestors.contains(id));
                if !matches_entry {
                    continue;
                }
                if entry.place == Place::Secret
                    && self.target_opted_in(entry, &target, target_id.as_ref(), &target_ancestors)
                {
                    continue;
                }
                return Some((entry.place, entry.reason.as_str()));
            }
            for prefix in &self.secret_prefixes {
                if prefix.matches_resolved(&target) {
                    return Some((Place::Secret, prefix.reason.as_str()));
                }
            }
            if let Some((place, ref reason)) = self.fail_closed_reason {
                return Some((place, reason.as_str()));
            }
            return None;
        }

        // Normal file or directory: compare ONLY this entry's own identity and path.
        #[cfg(unix)]
        let dev_ino = Some((meta.dev(), meta.ino()));
        #[cfg(not(unix))]
        let entry_handle = if self.has_identities {
            *fs_calls += 1;
            PathIdentity::from_path(path)
        } else {
            None
        };

        for entry in &self.entries {
            #[cfg(unix)]
            let id_match = entry.dev_ino.is_some() && entry.dev_ino == dev_ino;
            #[cfg(not(unix))]
            let id_match =
                entry.identity.is_some() && entry.identity.as_deref() == entry_handle.as_ref();

            let matches_entry = id_match
                || raw_path_within_resolved(path, &entry.resolved, Platform::HOST)
                || raw_path_within_raw(path, &entry.raw_path, Platform::HOST);
            if !matches_entry {
                continue;
            }
            if entry.place == Place::Secret {
                let opted_in = self.explicit_roots.iter().any(|root| {
                    if !root_is_within_secret(
                        &root.resolved,
                        &entry.resolved,
                        entry.identity.as_deref(),
                    ) {
                        return false;
                    }
                    #[cfg(unix)]
                    let root_id_match = root.dev_ino.is_some() && root.dev_ino == dev_ino;
                    #[cfg(not(unix))]
                    let root_id_match = root.identity.is_some()
                        && root.identity.as_deref() == entry_handle.as_ref();
                    root_id_match || raw_path_within_resolved(path, &root.resolved, Platform::HOST)
                });
                if opted_in {
                    continue;
                }
            }
            return Some((entry.place, entry.reason.as_str()));
        }
        for prefix in &self.secret_prefixes {
            if prefix.matches_raw_path(path) {
                return Some((Place::Secret, prefix.reason.as_str()));
            }
        }
        if let Some((place, ref reason)) = self.fail_closed_reason {
            return Some((place, reason.as_str()));
        }
        None
    }

    fn match_path_only(&self, path: &Path) -> Option<(Place, &str)> {
        for entry in &self.entries {
            let matches_entry = raw_path_within_resolved(path, &entry.resolved, Platform::HOST)
                || raw_path_within_raw(path, &entry.raw_path, Platform::HOST);
            if !matches_entry {
                continue;
            }
            if entry.place == Place::Secret
                && self.explicit_roots.iter().any(|root| {
                    root_is_within_secret(
                        &root.resolved,
                        &entry.resolved,
                        entry.identity.as_deref(),
                    ) && raw_path_within_resolved(path, &root.resolved, Platform::HOST)
                })
            {
                continue;
            }
            return Some((entry.place, entry.reason.as_str()));
        }
        for prefix in &self.secret_prefixes {
            if prefix.matches_raw_path(path) {
                return Some((Place::Secret, prefix.reason.as_str()));
            }
        }
        None
    }

    fn target_opted_in(
        &self,
        entry: &ProtectedEntry,
        target: &Resolved,
        target_id: Option<&PathIdentity>,
        target_ancestors: &[PathIdentity],
    ) -> bool {
        self.explicit_roots.iter().any(|root| {
            if !root_is_within_secret(&root.resolved, &entry.resolved, entry.identity.as_deref()) {
                return false;
            }
            within_protected(target, &root.resolved, Platform::HOST)
                || root
                    .identity
                    .as_deref()
                    .is_some_and(|rid| target_id == Some(rid) || target_ancestors.contains(rid))
        })
    }

    /// Convenience wrapper returning whether `path` is blocked.
    pub fn is_blocked(&self, path: &Path) -> bool {
        self.blocked(path).is_some()
    }
}

/// Whether `root` names `secret` itself or a path strictly inside `secret` (a broad ancestor such
/// as `~/**` returns `false`).
fn root_is_within_secret(
    root: &Resolved,
    secret_resolved: &Resolved,
    secret_identity: Option<&PathIdentity>,
) -> bool {
    if within(root, secret_resolved, Platform::HOST) {
        return true;
    }
    secret_identity.is_some_and(|id| {
        root.existing
            .ancestors()
            .any(|ancestor| PathIdentity::from_path(ancestor).is_some_and(|h| h == *id))
    })
}

/// Whether any configured root explicitly names the entire `secret` location itself.
fn secret_explicitly_opted_in_whole(secret: &SecretPlace, resolved_roots: &[Resolved]) -> bool {
    resolved_roots.iter().any(|root| {
        let same_path = within_protected(root, &secret.resolved, Platform::HOST)
            && within_protected(&secret.resolved, root, Platform::HOST);
        let same_handle = secret.identity.as_deref().is_some_and(|sid| {
            root.missing.is_empty() && PathIdentity::from_path(&root.existing).as_ref() == Some(sid)
        });
        same_path || same_handle
    })
}

/// Whether any configured root both explicitly names `secret` (or a subpath inside it) AND covers
/// `place`.
fn secret_explicitly_opted_in_for_place(
    secret: &SecretPlace,
    place: &Resolved,
    place_ancestors: &[PathIdentity],
    resolved_roots: &[Resolved],
) -> bool {
    resolved_roots.iter().any(|root| {
        if !root_is_within_secret(root, &secret.resolved, secret.identity.as_deref()) {
            return false;
        }
        within_protected(place, root, Platform::HOST)
            || (root.missing.is_empty()
                && PathIdentity::from_path(&root.existing)
                    .is_some_and(|rid| place_ancestors.contains(&rid)))
    })
}

/// Where a last part that is a symbolic link leads, resolved as far as that exists.
fn link_target(resolved: &Resolved) -> Result<Resolved, Unresolved> {
    let link = resolved.path();
    let target = std::fs::read_link(&link).map_err(|error| {
        Unresolved::Unclear(
            ErrorCode::Failed,
            format!("{} cannot be read as a link ({error})", link.display()),
        )
    })?;
    // A relative target is relative to the directory the link is in, which is what exists.
    resolve(&resolved.existing.join(target))
}

/// Expands a leading `~` to the home directory. `~user` is refused rather than guessed at.
pub fn expand_tilde(path: &Path, home: Option<&Path>) -> Result<PathBuf, ErrorBody> {
    let mut components = path.components();
    let Some(Component::Normal(first)) = components.next() else {
        return Ok(path.to_path_buf());
    };
    if first == "~" {
        let home = home.ok_or_else(|| {
            ErrorBody::new(
                ErrorCode::Failed,
                format!(
                    "{} starts at ~, and this node does not know its home directory.",
                    path.display()
                ),
            )
            .with_hint("Write the full path, or set HOME (USERPROFILE on Windows) for legion.")
        })?;
        return Ok(home.join(components.as_path()));
    }
    if first.to_string_lossy().starts_with('~') {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!(
                "{} names another user's home, which Legion does not expand.",
                path.display()
            ),
        )
        .with_hint("Write the full path."));
    }
    Ok(path.to_path_buf())
}

/// A path resolved as far as it exists.
#[derive(Clone, Debug)]
struct Resolved {
    /// The deepest part that exists, canonicalised, so its names are spelt as they are on disk.
    existing: PathBuf,
    /// The names below it that do not exist yet, as written.
    missing: Vec<OsString>,
    /// A last part that is a symbolic link, as written: kept rather than followed, so a tool acts on
    /// the link itself.
    link: Option<OsString>,
}

impl Resolved {
    fn existing(path: PathBuf) -> Resolved {
        Resolved {
            existing: path,
            missing: Vec::new(),
            link: None,
        }
    }

    fn path(&self) -> PathBuf {
        let mut path = self.existing.clone();
        path.extend(&self.missing);
        if let Some(link) = &self.link {
            path.push(link);
        }
        path
    }
}

/// Why a path could not be resolved.
#[derive(Clone, Debug)]
enum Unresolved {
    /// The path is wrong as written, whoever asks.
    Invalid(ErrorBody),
    /// Something on the way leads nowhere or cannot be looked at: a confined caller is refused, and
    /// anyone else gets the code with the reason.
    Unclear(ErrorCode, String),
}

impl Unresolved {
    fn unconfined(self, given: &Path) -> ErrorBody {
        match self {
            Unresolved::Invalid(error) => error,
            Unresolved::Unclear(code, reason) => ErrorBody::new(
                code,
                format!("{} cannot be used: {reason}.", given.display()),
            ),
        }
    }
}

/// Lexical fallback [`Resolved`] when a path cannot be resolved on disk (for example a dangling
/// symlink or an unreadable parent), preserving its volume/root prefix and normal components so
/// raw-path comparisons still work.
fn raw_fallback_resolved(path: &Path) -> Resolved {
    let mut existing = PathBuf::new();
    let mut missing = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => existing.push(prefix.as_os_str()),
            Component::RootDir => existing.push(comp.as_os_str()),
            Component::Normal(name) => missing.push(name.to_owned()),
            Component::CurDir | Component::ParentDir => {}
        }
    }
    Resolved {
        existing,
        missing,
        link: None,
    }
}

/// Whether a canonical path is what Windows calls a file that was deleted or replaced while it was
/// open: it moves such a file to a hidden directory of the volume until the last handle is closed.
///
/// That directory counts wherever it is in the path, as a volume can be mounted in a directory of
/// another one. `$Extend` is NTFS's own name, so a directory somebody called that is refused.
fn names_deleted_file(path: &Path) -> bool {
    cfg!(windows) && in_deleted_directory(&path.to_string_lossy())
}

fn in_deleted_directory(path: &str) -> bool {
    path.split('\\')
        .collect::<Vec<_>>()
        .windows(2)
        .any(|pair| pair == ["$Extend", "$Deleted"])
}

/// Whether `path`, which was there and could not be resolved, was removed, renamed or replaced in
/// between, rather than being a link that leads nowhere. Only a link can do that: where any other
/// file is found now, the one that could not be resolved is gone. Windows has more errors than
/// "not found" for a file that is replaced while it is open.
fn changed_meanwhile(path: &Path, error: &io::Error) -> bool {
    let not_found = error.kind() == io::ErrorKind::NotFound;
    match std::fs::symlink_metadata(path) {
        Ok(meta) => (not_found || cfg!(windows)) && !is_link(path, &meta),
        Err(now) => not_found && now.kind() == io::ErrorKind::NotFound,
    }
}

/// Resolves every part of an absolute path that exists, symbolic links and `..` included, and
/// appends the parts that do not exist yet as they are.
///
/// Only a part that is genuinely absent may be appended unresolved. Each part is looked at without
/// following it, so a symbolic link that leads nowhere is found as the link it is, not taken for a
/// directory that does not exist yet, and anything that cannot be looked at stops the walk.
fn resolve(path: &Path) -> Result<Resolved, Unresolved> {
    resolve_with(path, |path| dunce::canonicalize(path))
}

/// How often [`resolve`] looks again when a file is replaced while it is asked for its name. On a
/// busy Windows machine that can happen many times in a row, because each look can be interrupted
/// between opening the file and asking: 15 times was the most in 300000 looks at a file that was
/// replaced without a break. Waiting in between did not help.
const LOOKS_AGAIN: u8 = 64;

/// The same for an error other than "not found". Windows has some for a file that is replaced, but a
/// file that can never be opened gives them, too, and each look at it can be slow on a network drive.
const LOOKS_AGAIN_AFTER_ERROR: u8 = 8;

/// [`resolve`] with the call that asks the system for a path's real name, so a test can have a file
/// replaced as often as it likes.
fn resolve_with(
    path: &Path,
    canonicalize: impl Fn(&Path) -> io::Result<PathBuf>,
) -> Result<Resolved, Unresolved> {
    let mut existing = path.to_path_buf();
    // The parts that do not exist, the last one first.
    let mut missing: Vec<OsString> = Vec::new();
    let mut vanish_retries = 0u8;
    let mut error_retries = 0u8;
    let replaced_all_the_time = |path: &Path| {
        Unresolved::Unclear(
            ErrorCode::Failed,
            format!("{} is being replaced all the time", path.display()),
        )
    };
    loop {
        match std::fs::symlink_metadata(&existing) {
            Ok(_) => {
                match canonicalize(&existing) {
                    // Another file took the name while this one was asked for its own.
                    Ok(resolved) if names_deleted_file(&resolved) => {
                        if vanish_retries == LOOKS_AGAIN {
                            return Err(replaced_all_the_time(&existing));
                        }
                        vanish_retries += 1;
                    }
                    Ok(resolved) => {
                        missing.reverse();
                        return Ok(Resolved {
                            existing: resolved,
                            missing,
                            link: None,
                        });
                    }
                    Err(ref error)
                        if error.kind() == io::ErrorKind::NotFound
                            && changed_meanwhile(&existing, error) =>
                    {
                        if vanish_retries == LOOKS_AGAIN {
                            return Err(replaced_all_the_time(&existing));
                        }
                        vanish_retries += 1;
                    }
                    Err(ref error)
                        if error_retries < LOOKS_AGAIN_AFTER_ERROR
                            && changed_meanwhile(&existing, error) =>
                    {
                        error_retries += 1;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        return Err(Unresolved::Unclear(
                            ErrorCode::NotFound,
                            format!(
                                "{} is a symbolic link that leads nowhere",
                                existing.display()
                            ),
                        ));
                    }
                    Err(error) => {
                        return Err(Unresolved::Unclear(
                            ErrorCode::Failed,
                            format!("{} cannot be resolved ({error})", existing.display()),
                        ));
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match existing.components().next_back() {
                    Some(Component::Normal(name)) => missing.push(name.to_owned()),
                    Some(Component::ParentDir) => {
                        return Err(Unresolved::Invalid(ErrorBody::new(
                            ErrorCode::InvalidArgs,
                            format!(
                                "{} goes up with .. out of a directory that does not exist.",
                                path.display()
                            ),
                        )
                        .with_hint("Write the path without .., the way it will be once its directories exist.")));
                    }
                    _ => {
                        return Err(Unresolved::Invalid(ErrorBody::new(
                            ErrorCode::NotFound,
                            format!(
                                "{} is on a drive or volume that does not exist.",
                                path.display()
                            ),
                        )));
                    }
                }
                existing.pop();
            }
            Err(error) => {
                return Err(Unresolved::Unclear(
                    ErrorCode::Failed,
                    format!("{} cannot be looked at ({error})", existing.display()),
                ));
            }
        }
    }
}

/// Whether `path`, looked at without following it (`meta`), leads somewhere else: a symbolic link,
/// or on Windows any reparse point whose target can be read, such as the directory junctions Scoop,
/// nvm-windows, Volta and fnm make for `current`. Rust reports junctions as symbolic links, but
/// this does not rest on that.
fn is_link(path: &Path, meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && std::fs::read_link(path).is_ok()
        {
            return true;
        }
    }
    #[cfg(not(windows))]
    let _ = path;
    meta.file_type().is_symlink()
}

/// [`resolve`] for every part but the last, which is resolved too unless it is a link
/// ([`is_link`]).
fn resolve_keeping_last(path: &Path) -> Result<Resolved, Unresolved> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return resolve(path);
    };
    let mut resolved = resolve(parent)?;
    if !resolved.missing.is_empty() {
        resolved.missing.push(name.to_owned());
        return Ok(resolved);
    }
    let last = resolved.existing.join(name);
    match std::fs::symlink_metadata(&last) {
        Ok(meta) if is_link(&last, &meta) => resolved.link = Some(name.to_owned()),
        // Resolved like the rest, so it is spelt as it is on disk.
        Ok(_) => resolved = resolve(&last)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            resolved.missing.push(name.to_owned());
        }
        Err(error) => {
            return Err(Unresolved::Unclear(
                ErrorCode::Failed,
                format!("{} cannot be looked at ({error})", last.display()),
            ));
        }
    }
    Ok(resolved)
}

/// The rules a platform's file systems usually follow, as far as confining paths needs them. A
/// parameter rather than `cfg`, so the rules of each are tested on all of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Platform {
    /// Linux and the other Unix systems: `/` separates, case matters.
    Unix,
    /// `/` separates, and APFS as macOS formats it ignores case.
    Mac,
    /// `\` and `/` separate, a path starts at a drive or a share, NTFS ignores case, and a colon
    /// after the drive selects a stream inside a file.
    Windows,
}

impl Platform {
    const HOST: Platform = if cfg!(windows) {
        Platform::Windows
    } else if cfg!(target_os = "macos") {
        Platform::Mac
    } else {
        Platform::Unix
    };

    fn separates(self, byte: u8) -> bool {
        byte == b'/' || (self == Platform::Windows && byte == b'\\')
    }

    fn ignores_case(self) -> bool {
        self != Platform::Unix
    }
}

/// One name in a path, as bytes in the platform's own encoding.
#[derive(Clone, Copy, Debug)]
struct Name<'a> {
    bytes: &'a [u8],
    /// Whether the name exists. One that exists is compared exactly: if it was read from the disk
    /// it is spelt the way the disk spells it, and a name that does not exist cannot be another
    /// spelling of it, or it would exist too. Only two names that do not exist yet are compared the
    /// way the file system will compare them once they do.
    exists: bool,
}

/// The volume a path is on, written the same way however the path spelt it, and the rest of the
/// path. On Windows `\\?\C:\x` and `C:\x` are both on `C:`, and `\\?\UNC\server\share\x` and
/// `\\server\share\x` both on `\\server\share`, so a path too long for the short form still
/// matches a root written in it. Everywhere else the volume is empty.
fn volume(path: &[u8], platform: Platform) -> (Vec<u8>, &[u8]) {
    if platform != Platform::Windows {
        return (Vec::new(), path);
    }
    let separates = |byte: Option<&u8>| byte.is_some_and(|byte| platform.separates(*byte));
    let mut rest = path;
    let verbatim = separates(rest.first())
        && separates(rest.get(1))
        && matches!(rest.get(2), Some(b'?' | b'.'))
        && separates(rest.get(3));
    let unc = if verbatim {
        rest = &rest[4..];
        let unc = rest
            .get(..3)
            .is_some_and(|start| start.eq_ignore_ascii_case(b"UNC"))
            && separates(rest.get(3));
        if unc {
            rest = &rest[4..];
        }
        unc
    } else if separates(rest.first()) && separates(rest.get(1)) {
        rest = &rest[2..];
        true
    } else {
        false
    };
    let take_name = |rest: &mut &[u8]| {
        let end = rest
            .iter()
            .position(|byte| platform.separates(*byte))
            .unwrap_or(rest.len());
        let name = rest[..end].to_ascii_lowercase();
        *rest = &rest[end..];
        name
    };
    if unc {
        let server = take_name(&mut rest);
        rest = rest.get(1..).unwrap_or_default();
        let share = take_name(&mut rest);
        let mut volume = b"\\\\".to_vec();
        volume.extend_from_slice(&server);
        volume.push(b'\\');
        volume.extend_from_slice(&share);
        (volume, rest)
    } else if rest.first().is_some_and(u8::is_ascii_alphabetic) && rest.get(1) == Some(&b':') {
        (vec![rest[0].to_ascii_uppercase(), b':'], &rest[2..])
    } else if verbatim {
        (take_name(&mut rest), rest)
    } else {
        (Vec::new(), rest)
    }
}

/// Whether a path names an alternate data stream: on Windows, a colon anywhere after its volume.
fn names_a_stream(path: &[u8], platform: Platform) -> bool {
    platform == Platform::Windows && volume(path, platform).1.contains(&b':')
}

/// Whether `path` uses the Windows Win32 device namespace (`\\.\...`) or an extended-length
/// verbatim prefix (`\\?\...`) that is neither a standard drive (`\\?\C:\...`) nor a standard
/// UNC share (`\\?\UNC\server\share\...`). Such paths bypass drive/share matching (for example
/// `\\?\Volume{<guid>}\Users\me\.ssh` or `\\?\GLOBALROOT\...`) or open raw devices/pipes
/// (`\\.\PhysicalDrive0`, `\\.\pipe\...`).
fn is_disallowed_windows_device_namespace(path: &[u8]) -> bool {
    let sep = |b: Option<&u8>| b.is_some_and(|byte| Platform::Windows.separates(*byte));
    if !sep(path.first()) || !sep(path.get(1)) {
        return false;
    }
    match path.get(2) {
        Some(b'.') if path.get(3).is_none() || sep(path.get(3)) => true,
        Some(b'?') if path.get(3).is_none() || sep(path.get(3)) => {
            let Some(rest) = path.get(4..) else {
                return true;
            };
            let is_drive = rest.first().is_some_and(u8::is_ascii_alphabetic)
                && rest.get(1) == Some(&b':')
                && rest
                    .get(2)
                    .is_none_or(|byte| Platform::Windows.separates(*byte));
            if is_drive {
                return false;
            }
            if rest
                .get(..3)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"UNC"))
                && sep(rest.get(3))
            {
                let after_unc = &rest[4..];
                let mut parts = after_unc.split(|byte| Platform::Windows.separates(*byte));
                let server = parts.next().unwrap_or_default();
                let share = parts.next().unwrap_or_default();
                let valid_segment = |seg: &[u8]| !seg.is_empty() && seg != b"." && seg != b"..";
                if valid_segment(server) && valid_segment(share) {
                    return false;
                }
            }
            true
        }
        _ => false,
    }
}

/// Pure platform-specific path component check run by [`Grant::check_path`].
///
/// On Windows, Win32 silently strips trailing dots and spaces from path components (so `.kube.`
/// opens `.kube` and `.ssh ` opens `.ssh`), treats a colon after the drive/share prefix as an NTFS
/// alternate data stream, opens raw devices/pipes or alternate volume spellings under `\\.\` and
/// non-drive `\\?\`, and redirects reserved DOS device names (`CON`, `NUL`, `COM1`..`COM9`,
/// `LPT1`..`LPT9`, etc.) regardless of extension. Parameterised by [`Platform`] so every rule is
/// tested on every host OS.
fn validate_platform_path(
    path: &[u8],
    display: &Path,
    platform: Platform,
) -> Result<(), ErrorBody> {
    if platform != Platform::Windows {
        return Ok(());
    }
    if is_disallowed_windows_device_namespace(path) {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!(
                "{} uses a Windows device namespace or non-drive verbatim path, which Legion does not open.",
                display.display()
            ),
        )
        .with_hint(
            "Use a normal Windows drive path (C:\\...) or UNC share path (\\\\server\\share\\...).",
        ));
    }
    if names_a_stream(path, platform) {
        return Err(ErrorBody::new(
            ErrorCode::InvalidArgs,
            format!(
                "{} names an alternate data stream, which Legion does not open.",
                display.display()
            ),
        )
        .with_hint(
            "Name the file itself: on Windows a colon after the drive selects a stream inside a file.",
        ));
    }
    let (_, rest) = volume(path, platform);
    for comp in rest
        .split(|byte| platform.separates(*byte))
        .filter(|part| !part.is_empty())
    {
        if comp == b"." || comp == b".." {
            continue;
        }
        if comp.ends_with(b".") || comp.ends_with(b" ") {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!(
                    "{} has path component {:?} ending in a dot or space, which Windows silently strips.",
                    display.display(),
                    String::from_utf8_lossy(comp)
                ),
            )
            .with_hint("Remove trailing dots and spaces from every path component on Windows."));
        }
        if is_windows_reserved_device_name(comp) {
            return Err(ErrorBody::new(
                ErrorCode::InvalidArgs,
                format!(
                    "{} uses the reserved Windows device name {:?}.",
                    display.display(),
                    String::from_utf8_lossy(comp)
                ),
            )
            .with_hint(
                "Avoid reserved Windows device names (CON, PRN, AUX, NUL, CONIN$, CONOUT$, COM1-COM9, LPT1-LPT9) in path components.",
            ));
        }
    }
    Ok(())
}

/// Whether `comp` matches a Win32 reserved device name (case-insensitively, ignoring any extension
/// or trailing dots/spaces).
fn is_windows_reserved_device_name(comp: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(comp) else {
        return false;
    };
    let stem = text
        .trim_end_matches(['.', ' '])
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ');
    if stem.is_empty() {
        return false;
    }
    if stem.eq_ignore_ascii_case("CON")
        || stem.eq_ignore_ascii_case("PRN")
        || stem.eq_ignore_ascii_case("AUX")
        || stem.eq_ignore_ascii_case("NUL")
        || stem.eq_ignore_ascii_case("CONIN$")
        || stem.eq_ignore_ascii_case("CONOUT$")
    {
        return true;
    }
    // `get` rather than slicing: the third byte of a name such as `naïve` falls inside a
    // character, and a slice there panics.
    let suffix = stem
        .get(..3)
        .filter(|prefix| prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
        .and_then(|_| stem.get(3..));
    if let Some(suffix) = suffix {
        let mut chars = suffix.chars();
        if let (Some(digit), None) = (chars.next(), chars.next()) {
            return matches!(digit, '1'..='9' | '\u{00B9}' | '\u{00B2}' | '\u{00B3}');
        }
    }
    false
}

/// The volume of a resolved path and its names, from the top down.
fn names_of(resolved: &Resolved, platform: Platform) -> (Vec<u8>, Vec<Name<'_>>) {
    let (volume, rest) = volume(resolved.existing.as_os_str().as_encoded_bytes(), platform);
    let mut names: Vec<Name<'_>> = rest
        .split(|byte| platform.separates(*byte))
        .filter(|name| !name.is_empty())
        .map(|bytes| Name {
            bytes,
            exists: true,
        })
        .collect();
    names.extend(resolved.missing.iter().map(|name| Name {
        bytes: name.as_encoded_bytes(),
        exists: false,
    }));
    if let Some(link) = &resolved.link {
        names.push(Name {
            bytes: link.as_encoded_bytes(),
            exists: true,
        });
    }
    (volume, names)
}

/// Whether `path` is `root` or lies under it.
fn within(path: &Resolved, root: &Resolved, platform: Platform) -> bool {
    let (path_volume, path_names) = names_of(path, platform);
    let (root_volume, root_names) = names_of(root, platform);
    path_volume == root_volume
        && path_names.len() >= root_names.len()
        && root_names
            .iter()
            .zip(&path_names)
            .all(|(root, name)| same_name(*root, *name, platform))
}

/// Like [`within`], ignoring whether either side existed when resolved so a cached protected
/// location still matches on case-insensitive platforms if it is created after the grant.
fn within_protected(path: &Resolved, root: &Resolved, platform: Platform) -> bool {
    let (path_volume, path_names) = names_of(path, platform);
    let (root_volume, root_names) = names_of(root, platform);
    path_volume == root_volume
        && path_names.len() >= root_names.len()
        && root_names
            .iter()
            .zip(&path_names)
            .all(|(root, name)| same_name_ignoring_existence(root.bytes, name.bytes, platform))
}

/// Pure in-memory prefix check comparing a raw `path` against a resolved protected `root`.
fn raw_path_within_resolved(path: &Path, root: &Resolved, platform: Platform) -> bool {
    let (path_volume, path_rest) = volume(path.as_os_str().as_encoded_bytes(), platform);
    let (root_volume, root_names) = names_of(root, platform);
    if path_volume != root_volume {
        return false;
    }
    let path_parts: Vec<&[u8]> = path_rest
        .split(|byte| platform.separates(*byte))
        .filter(|part| !part.is_empty())
        .collect();
    path_parts.len() >= root_names.len()
        && root_names
            .iter()
            .zip(&path_parts)
            .all(|(root_name, part)| same_name_ignoring_existence(root_name.bytes, part, platform))
}

/// Pure in-memory prefix check comparing two raw paths.
fn raw_path_within_raw(path: &Path, root: &Path, platform: Platform) -> bool {
    let (path_volume, path_rest) = volume(path.as_os_str().as_encoded_bytes(), platform);
    let (root_volume, root_rest) = volume(root.as_os_str().as_encoded_bytes(), platform);
    if path_volume != root_volume {
        return false;
    }
    let path_parts: Vec<&[u8]> = path_rest
        .split(|byte| platform.separates(*byte))
        .filter(|part| !part.is_empty())
        .collect();
    let root_parts: Vec<&[u8]> = root_rest
        .split(|byte| platform.separates(*byte))
        .filter(|part| !part.is_empty())
        .collect();
    path_parts.len() >= root_parts.len()
        && root_parts
            .iter()
            .zip(&path_parts)
            .all(|(r, p)| same_name_ignoring_existence(r, p, platform))
}

fn same_folded_utf8(a: &[u8], b: &[u8], platform: Platform) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    // A name that is not Unicode is compared exactly: refusing a match is the safe mistake.
    match (std::str::from_utf8(a), std::str::from_utf8(b)) {
        // APFS and HFS+ treat canonically equivalent NFC and NFD names (such as `caf\u{00e9}`
        // and `cafe\u{0301}`) as the same directory entry, so macOS comparisons normalize before
        // comparing.
        (Ok(a), Ok(b)) if platform == Platform::Mac => {
            a.to_lowercase().nfd().eq(b.to_lowercase().nfd())
        }
        (Ok(a), Ok(b)) => a.to_lowercase() == b.to_lowercase(),
        _ => false,
    }
}

fn same_name_ignoring_existence(a: &[u8], b: &[u8], platform: Platform) -> bool {
    if a == b {
        return true;
    }
    if !platform.ignores_case() {
        return false;
    }
    same_folded_utf8(a, b, platform)
}

fn same_name(a: Name<'_>, b: Name<'_>, platform: Platform) -> bool {
    if a.bytes == b.bytes {
        return true;
    }
    if a.exists || b.exists || !platform.ignores_case() {
        return false;
    }
    same_folded_utf8(a.bytes, b.bytes, platform)
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::config::parse;

    /// Paths for a check that never looks at the disk.
    fn nowhere() -> Paths {
        Paths::under("/legion")
    }

    /// A node's directories under `dir`, with its home at `dir/home`.
    fn under(dir: &Path) -> Paths {
        Paths::under(dir.join("legion")).with_home(dir.join("home"))
    }

    fn policy(text: &str) -> Policy {
        parse::<Policy>(Path::new("policy.toml"), text.as_bytes()).unwrap()
    }

    fn spec(name: &str, effect: Effect) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: String::new(),
            effect,
            input_schema: Value::Null,
        }
    }

    const DESIGN_EXAMPLE: &str = r#"
default = "owner"

[principals."agent:claude"]
role = "operator"

[principals.phone]
role = "observer"

[roles.observer]
allow = ["effect:read"]

[roles.operator]
allow = ["effect:read", "effect:write", "effect:exec"]
deny  = ["fs.remove", "power.*"]
paths = ["~/projects/**"]
"#;

    #[test]
    fn no_policy_file_means_only_the_owner_allowed_everything() {
        let empty = Policy::default();
        assert_eq!(empty.default_principal(), "owner");
        assert!(
            empty
                .authorize("owner", &spec("power.reboot", Effect::Power), &nowhere())
                .is_ok()
        );
        let error = empty
            .authorize(
                "agent:claude",
                &spec("meta.version", Effect::Read),
                &nowhere(),
            )
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
        assert!(error.message.contains("nobody"), "{}", error.message);
    }

    #[test]
    fn rules_match_names_globs_and_effects_and_deny_wins() {
        let policy = policy(DESIGN_EXAMPLE);
        let allowed = |who: &str, name: &str, effect: Effect| {
            policy
                .authorize(who, &spec(name, effect), &nowhere())
                .is_ok()
        };
        assert!(allowed("phone", "sys.info", Effect::Read));
        assert!(!allowed("phone", "fs.write", Effect::Write));
        assert!(allowed("agent:claude", "fs.write", Effect::Write));
        assert!(allowed("agent:claude", "exec.run", Effect::Exec));
        // Allowed by effect, denied by name: deny wins.
        assert!(!allowed("agent:claude", "fs.remove", Effect::Write));
        // Denied by glob, whatever the effect.
        assert!(!allowed("agent:claude", "power.targets", Effect::Read));
        assert!(!allowed("agent:claude", "fleet.add", Effect::Admin));
        let error = policy
            .authorize(
                "agent:claude",
                &spec("fs.remove", Effect::Destroy),
                &nowhere(),
            )
            .unwrap_err();
        assert!(
            error.message.contains("rule fs.remove"),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_principal_the_policy_does_not_name_is_nobody() {
        let policy = policy(DESIGN_EXAMPLE);
        let (role, _) = policy.role_of("agent:gemini");
        assert_eq!(role, "nobody");
        let error = policy
            .authorize(
                "agent:gemini",
                &spec("meta.version", Effect::Read),
                &nowhere(),
            )
            .unwrap_err();
        assert!(
            error
                .hint
                .unwrap_or_default()
                .contains("[principals.\"agent:gemini\"]")
        );
    }

    #[test]
    fn the_owner_may_act_as_anyone_and_others_may_not() {
        let policy = policy(DESIGN_EXAMPLE);
        assert_eq!(policy.resolve(None, None).unwrap(), "owner");
        assert_eq!(
            policy.resolve(Some("agent:claude"), None).unwrap(),
            "agent:claude"
        );
        // Even a principal the policy never heard of: it is then nobody.
        assert_eq!(policy.resolve(Some("stranger"), None).unwrap(), "stranger");

        let locked = Policy {
            default: Some(Principal("phone".to_owned())),
            ..policy.clone()
        };
        assert_eq!(locked.resolve(None, None).unwrap(), "phone");
        let error = locked.resolve(Some("owner"), None).unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
        assert_eq!(locked.resolve(Some("phone"), None).unwrap(), "phone");
    }

    #[test]
    fn a_pinned_door_ignores_a_different_as_unless_its_principal_delegates() {
        let policy = policy(DESIGN_EXAMPLE);
        assert_eq!(
            policy.resolve(Some("owner"), Some("phone")).unwrap(),
            "phone"
        );
        assert_eq!(policy.resolve(None, Some("phone")).unwrap(), "phone");
        assert_eq!(
            policy.resolve(Some("agent:claude"), Some("owner")).unwrap(),
            "agent:claude"
        );
        assert!(policy.resolve(Some("not ok"), None).is_err());
        assert!(policy.resolve(None, Some("")).is_err());
    }

    #[test]
    fn a_machine_is_never_held_to_its_own_name_without_a_word() {
        let policy = policy(
            "[principals.boss]\nrole = \"owner\"\n[principals.operator]\nrole = \"operator\"\n[principals.phone]\nrole = \"operator\"\n[roles.operator]\nallow = [\"effect:read\"]\n",
        );
        // Who the machine is here, whom it speaks for, and who that is; `None` for a refusal.
        let table = [
            ("owner", "owner", Some("owner")),
            ("owner", "phone", Some("phone")),
            ("owner", "nobody", Some("nobody")),
            ("owner", "stranger", None),
            // The role counts, never the name.
            ("boss", "phone", Some("phone")),
            ("boss", "owner", Some("owner")),
            ("operator", "operator", Some("operator")),
            ("operator", "owner", Some("operator")),
            ("operator", "phone", None),
            ("operator", "nobody", None),
            ("operator", "stranger", None),
            ("nobody", "owner", Some("nobody")),
            ("nobody", "operator", None),
            ("stranger", "owner", Some("stranger")),
            ("stranger", "operator", None),
        ];
        for (pinned, requested, expected) in table {
            let answer = policy.resolve_peer(pinned, requested);
            match expected {
                Some(principal) => assert_eq!(answer.unwrap(), principal, "{pinned} {requested}"),
                None => {
                    let error = answer.unwrap_err();
                    assert_eq!(error.code, ErrorCode::Denied, "{pinned} {requested}");
                    assert!(error.message.contains(requested), "{}", error.message);
                    assert!(error.hint.is_some());
                }
            }
        }
        for (pinned, requested) in [("owner", ""), ("", "owner"), ("owner", "not ok")] {
            assert!(policy.resolve_peer(pinned, requested).is_err());
        }
    }

    #[test]
    fn a_machine_that_is_nobody_speaks_for_nobody_whatever_the_file_says() {
        let policy = policy("[principals.nobody]\nrole = \"owner\"\n");
        assert!(policy.resolve_peer("nobody", "owner").unwrap() == "nobody");
        let error = policy.resolve_peer("nobody", "phone").unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
    }

    #[test]
    fn only_the_owner_role_delegates() {
        let error = parse::<Policy>(
            Path::new("policy.toml"),
            b"[principals.laptop]\nrole = \"admin\"\n[roles.admin]\nallow = [\"*\"]\ndelegate = true\n",
        )
        .unwrap_err()
        .message;
        assert!(error.contains("[roles.admin]"), "{error}");
        assert!(error.contains("the owner's alone"), "{error}");
        let policy = policy(
            "[principals.laptop]\nrole = \"owner\"\n[principals.phone]\nrole = \"admin\"\n[roles.admin]\nallow = [\"*\"]\ndelegate = false\n",
        );
        assert_eq!(
            policy.resolve(Some("phone"), Some("laptop")).unwrap(),
            "phone"
        );
        assert_eq!(
            policy.resolve(Some("owner"), Some("phone")).unwrap(),
            "phone"
        );
    }

    #[test]
    fn mistakes_in_the_file_are_errors_with_a_line_where_there_is_one() {
        let error = |text: &str| {
            parse::<Policy>(Path::new("policy.toml"), text.as_bytes())
                .unwrap_err()
                .message
        };
        assert!(error("[roles.x]\nallow = \"effect:read\"\n").contains("line 2"));
        assert!(error("[roles.x]\ndeny = { effect = \"read\" }\n").contains("line 2"));
        assert!(error("[roles.x]\nalow = [\"fs.read\"]\n").contains("alow"));
        assert!(error("[roles.x]\npaths = [\"projects\"]\n").contains("line 2"));
        assert!(error("[roles.x]\npaths = [\"~/p*/**\"]\n").contains("wildcards"));
        assert!(
            error("[principals.\"bad name\"]\nrole = \"nobody\"\n").contains("not a principal")
        );
        assert!(error("[principals.x]\nrole = \"operatr\"\n").contains("operatr"));
        assert!(error("[roles.owner]\nallow = []\n").contains("built-in"));
        assert!(error("[principals.owner]\nrole = \"nobody\"\n").contains("built in"));
        assert!(error("default = \"phone\"\n").contains("phone"));
    }

    /// One tool of every effect, of two families, and one that only a newer version can have.
    fn sample_tools() -> Vec<ToolSpec> {
        vec![
            spec("fs.read", Effect::Read),
            spec("fs.write", Effect::Write),
            spec("fs.remove", Effect::Destroy),
            spec("exec.run", Effect::Exec),
            spec("power.reboot", Effect::Power),
            spec("fleet.add", Effect::Admin),
            spec("moon.shine", Effect::Unknown),
        ]
    }

    /// The names of [`sample_tools`] `who` may call, having checked that a grant says the same.
    fn may_call(policy: &Policy, who: &str) -> Vec<String> {
        let grant = policy.grant(who, &nowhere());
        sample_tools()
            .into_iter()
            .filter(|tool| {
                let authorised = policy.authorize(who, tool, &nowhere()).is_ok();
                // The owner sees a tool of an unknown effect listed, and hears why on calling it.
                let listed_only = who == OWNER && tool.effect == Effect::Unknown;
                assert_eq!(
                    grant.allows(tool),
                    authorised || listed_only,
                    "{who}: {}",
                    tool.name
                );
                authorised
            })
            .map(|tool| tool.name)
            .collect()
    }

    #[test]
    fn a_rule_that_cannot_be_read_never_widens_a_role() {
        const ALL_KNOWN: &[&str] = &[
            "fs.read",
            "fs.write",
            "fs.remove",
            "exec.run",
            "power.reboot",
            "fleet.add",
        ];
        // The rules of a role, what it may call, and the rules reported, each with its list.
        type Case = (
            &'static str,
            &'static [&'static str],
            &'static [(&'static str, &'static str)],
        );
        let cases: &[Case] = &[
            // Only rules this version knows: decided as ever, and nothing to report.
            ("allow = [\"effect:read\"]", &["fs.read"], &[]),
            ("allow = [\"*\"]", ALL_KNOWN, &[]),
            (
                "allow = [\"*\"]\ndeny = [\"fs.*\", \"effect:admin\"]",
                &["exec.run", "power.reboot"],
                &[],
            ),
            // An unknown effect in `allow` grants nothing.
            (
                "allow = [\"effect:future\"]",
                &[],
                &[("allow", "effect:future")],
            ),
            // Not even the tools whose effect this version cannot name.
            (
                "allow = [\"effect:unknown\", \"moon.*\"]",
                &[],
                &[("allow", "effect:unknown")],
            ),
            // An unknown rule in `allow` is skipped, whatever it looks like.
            (
                "allow = [\"FS.read\", \"\", \"tag:safe\", 7, { tool = \"fs.read\" }]",
                &[],
                &[
                    ("allow", "FS.read"),
                    ("allow", ""),
                    ("allow", "tag:safe"),
                    ("allow", "7"),
                    ("allow", "{ tool = \"fs.read\" }"),
                ],
            ),
            // The known rules beside it still count, on both sides.
            (
                "allow = [\"effect:future\", \"fs.*\", \"tag:safe\"]\ndeny = [\"effect:destroy\"]",
                &["fs.read", "fs.write"],
                &[("allow", "effect:future"), ("allow", "tag:safe")],
            ),
            // An unknown effect or rule in `deny` refuses the role, whatever it allows.
            (
                "allow = [\"*\"]\ndeny = [\"effect:future\"]",
                &[],
                &[("deny", "effect:future")],
            ),
            (
                "allow = [\"effect:read\", \"fs.read\"]\ndeny = [\"power.*\", \"tag:secret\"]",
                &[],
                &[("deny", "tag:secret")],
            ),
            (
                "allow = [\"*\"]\ndeny = [{ tool = \"fs.read\" }]",
                &[],
                &[("deny", "{ tool = \"fs.read\" }")],
            ),
            (
                "allow = [\"effect:future\", \"*\"]\ndeny = [\"effect:future\"]",
                &[],
                &[("allow", "effect:future"), ("deny", "effect:future")],
            ),
            // A role that inherits nothing: no rules, no tools.
            ("", &[], &[]),
            (
                "deny = [\"effect:future\"]",
                &[],
                &[("deny", "effect:future")],
            ),
        ];
        for (rules, callable, unread) in cases {
            let text = format!(
                "[principals.phone]\nrole = \"tested\"\n\
                 [principals.tv]\nrole = \"beside\"\n\
                 [roles.beside]\nallow = [\"effect:read\"]\n\
                 [roles.tested]\n{rules}\n"
            );
            let policy = policy(&text);
            assert_eq!(may_call(&policy, "phone"), *callable, "{rules}");
            let reported: Vec<(&str, &str, &str)> = policy
                .unread_rules()
                .into_iter()
                .map(|(role, list, unread)| {
                    assert!(!unread.reason.is_empty(), "{rules}");
                    (role, list, unread.rule.as_str())
                })
                .collect();
            let expected: Vec<(&str, &str, &str)> = unread
                .iter()
                .map(|(list, rule)| ("tested", *list, *rule))
                .collect();
            assert_eq!(reported, expected, "{rules}");

            // Whoever decides without the tool's effect, or about more than one tool, agrees.
            let refused = unread.iter().any(|(list, _)| *list == "deny");
            assert_eq!(policy.refused_role("phone").is_some(), refused, "{rules}");
            if refused {
                assert!(policy.is_denied_by_name("phone", "fs.read"), "{rules}");
                assert!(!policy.could_allow_with_remote_effect("phone", "fs.read"));
                let error = policy
                    .authorize_name("phone", "fs.read", None, &nowhere())
                    .unwrap_err();
                assert_eq!(error.code, ErrorCode::Denied, "{rules}");
                let grant = policy.grant("phone", &nowhere());
                assert!(
                    Effect::ALL
                        .iter()
                        .all(|effect| !grant.allows_effect(*effect)),
                    "{rules}"
                );
            }

            // One role's rule is that role's matter.
            assert_eq!(may_call(&policy, "tv"), ["fs.read"], "{rules}");
            assert_eq!(may_call(&policy, "owner"), ALL_KNOWN, "{rules}");
        }
    }

    #[test]
    fn a_role_refused_for_a_rule_says_which_and_what_it_would_allow_without_it() {
        let policy = policy(
            "[principals.phone]\nrole = \"operator\"\n\
             [roles.operator]\nallow = [\"*\"]\ndeny = [\"fs.remove\", \"effect:future\"]\n",
        );
        let error = policy
            .authorize("phone", &spec("fs.read", Effect::Read), &nowhere())
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
        for part in ["phone", "operator", "\"effect:future\"", "read, write"] {
            assert!(error.message.contains(part), "{part}: {}", error.message);
        }
        assert!(error.hint.unwrap().contains("update legion"));
        let refused = policy.refused_role("phone").unwrap();
        assert_eq!(
            refused.role,
            "the role operator, whose deny rule \"effect:future\" this version cannot read,"
        );
        assert!(refused.hint.contains("update legion"));
        let stranger = policy.refused_role("stranger").unwrap();
        assert_eq!(stranger.role, "the nobody role");
        assert!(stranger.hint.contains("role other than nobody"));
        assert_eq!(policy.refused_role("owner"), None);

        // The name stays the role's own: whoever records it must not turn it into another role.
        let (name, role) = policy.role_of("phone");
        assert_eq!(name, "operator");
        let at_most = role.without_unread_deny();
        assert_eq!(at_most.deny, [Rule::Tools("fs.remove".to_owned())]);
        assert!(at_most.unread_deny().is_empty());
        assert_eq!(role.unread_deny().len(), 1);
    }

    #[test]
    fn a_tool_of_an_unknown_effect_is_denied_to_all_and_unsupported_for_the_owner() {
        let policy = policy(
            "[principals.laptop]\nrole = \"owner\"\n\
             [principals.phone]\nrole = \"everything\"\n\
             [principals.tv]\nrole = \"named\"\n\
             [roles.everything]\nallow = [\"*\"]\n\
             [roles.named]\nallow = [\"moon.shine\"]\n",
        );
        let shine = spec("moon.shine", Effect::from_wire("future"));
        for who in ["owner", "laptop"] {
            let error = policy.authorize(who, &shine, &nowhere()).unwrap_err();
            assert_eq!(error.code, ErrorCode::Unsupported, "{who}");
            assert!(error.message.contains("moon.shine"), "{}", error.message);
            assert!(error.hint.unwrap().contains("Update legion"));
            assert!(policy.grant(who, &nowhere()).allows(&shine), "{who}");
        }
        for who in ["phone", "tv", "stranger", "nobody"] {
            let error = policy.authorize(who, &shine, &nowhere()).unwrap_err();
            assert_eq!(error.code, ErrorCode::Denied, "{who}");
            let grant = policy.grant(who, &nowhere());
            assert!(!grant.allows(&shine), "{who}");
            assert!(!grant.allows_effect(Effect::Unknown), "{who}");
        }
    }

    #[test]
    fn a_damaged_policy_leaves_the_pinned_owner_and_nobody_else() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConfigStore::new(dir.path());
        let file = dir.path().join(Policy::FILE);
        let read = spec("fs.read", Effect::Read);

        // A file that parses, or none at all, is used as it is.
        let (policy, error) = Policy::load_or_owner_only(&store);
        assert!(error.is_none());
        assert_eq!(policy.default_principal(), "owner");
        std::fs::write(&file, DESIGN_EXAMPLE).unwrap();
        let (policy, error) = Policy::load_or_owner_only(&store);
        assert!(error.is_none());
        assert!(policy.authorize("phone", &read, &nowhere()).is_ok());

        for damaged in [
            "[principals.phone\nrole = \"observer\"\n",
            "[principals.phone]\nrole = \"gone\"\n",
            "default = \"owner\"\nsurprise = true\n",
            "",
        ] {
            std::fs::write(&file, damaged).unwrap();
            let (policy, error) = Policy::load_or_owner_only(&store);
            assert_eq!(error.unwrap().code, ErrorCode::Failed, "{damaged:?}");

            let pinned = policy.resolve(None, Some("owner")).unwrap();
            assert_eq!(may_call(&policy, &pinned).len(), 6, "{damaged:?}");
            // Acting as another principal gives the owner that one's rights, which are none.
            let phone = policy.resolve(Some("phone"), Some("owner")).unwrap();
            // Nobody pinned this caller, so nobody vouches for it being the owner.
            let unpinned = policy.resolve(None, None).unwrap();
            assert!(policy.resolve(Some("owner"), None).is_err());
            for who in [phone.as_str(), unpinned.as_str(), "agent:claude"] {
                assert!(may_call(&policy, who).is_empty(), "{damaged:?}: {who}");
                let error = policy.authorize(who, &read, &nowhere()).unwrap_err();
                assert_eq!(error.code, ErrorCode::Denied);
                assert!(error.message.contains("cannot be read"), "{error:?}");
                let refused = policy.refused_role(who).unwrap();
                assert!(refused.role.contains("cannot be read"), "{refused:?}");
                assert!(refused.hint.contains("repair policy.toml"));
                // Nor may it do what a tool lets a principal do that is not denied it by name.
                assert!(policy.is_denied_by_name(who, "job.cancel"), "{who}");
                assert!(!policy.could_allow_with_remote_effect(who, "job.cancel"));
            }
            assert!(!policy.is_denied_by_name(&pinned, "job.cancel"));
        }

        // It is a policy a file could say, apart from why it is there.
        assert_eq!(Policy::owner_only().validate(), Ok(()));
    }

    #[test]
    fn a_grant_reports_what_its_role_allows() {
        let policy = policy(DESIGN_EXAMPLE);
        let grant = policy.grant("agent:claude", &nowhere());
        assert_eq!(grant.role(), "operator");
        assert!(!grant.delegates());
        assert!(grant.allows(&spec("fs.read", Effect::Read)));
        assert!(!grant.allows(&spec("fs.remove", Effect::Destroy)));
        assert_eq!(grant.roots(), Some(vec!["~/projects".to_owned()]));
        assert!(Grant::owner(&nowhere()).delegates());
        assert_eq!(Grant::owner(&nowhere()).roots(), None);
    }

    #[test]
    fn tilde_expands_to_the_home_directory_and_only_that() {
        let home = Path::new("/home/me");
        assert_eq!(expand_tilde(Path::new("~"), Some(home)).unwrap(), home);
        assert_eq!(
            expand_tilde(Path::new("~/projects/a"), Some(home)).unwrap(),
            home.join("projects").join("a")
        );
        assert_eq!(
            expand_tilde(Path::new("/etc"), Some(home)).unwrap(),
            Path::new("/etc")
        );
        assert_eq!(
            expand_tilde(Path::new("~bob/x"), Some(home))
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgs
        );
        assert_eq!(
            expand_tilde(Path::new("~/x"), None).unwrap_err().code,
            ErrorCode::Failed
        );
    }

    /// A home with a projects directory, and a grant confined to it.
    struct Confined {
        dir: tempfile::TempDir,
        grant: Grant,
    }

    impl Confined {
        fn new() -> Confined {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join("home").join("projects").join("app")).unwrap();
            std::fs::create_dir_all(dir.path().join("home").join(".ssh")).unwrap();
            std::fs::write(dir.path().join("home").join(".ssh").join("id"), "key").unwrap();
            let grant = policy(DESIGN_EXAMPLE).grant("agent:claude", &under(dir.path()));
            Confined { dir, grant }
        }

        fn home(&self) -> PathBuf {
            dunce::canonicalize(self.dir.path().join("home")).unwrap()
        }

        fn check(&self, path: &str) -> Result<PathBuf, ErrorCode> {
            self.grant
                .check_path(path, Access::Read)
                .map_err(|error| error.code)
        }
    }

    #[test]
    fn paths_inside_the_roots_are_allowed_and_resolved() {
        let confined = Confined::new();
        let projects = confined.home().join("projects");
        assert_eq!(confined.check("~/projects/app"), Ok(projects.join("app")));
        assert_eq!(confined.check("~/projects"), Ok(projects.clone()));
        // Not there yet, but it will be inside once it is.
        assert_eq!(
            confined.check("~/projects/new/dir/file.txt"),
            Ok(projects.join("new").join("dir").join("file.txt"))
        );
        // Up and back down again, through directories that exist.
        assert_eq!(
            confined.check("~/projects/app/../app"),
            Ok(projects.join("app"))
        );
        let absolute = projects.join("app").to_string_lossy().into_owned();
        assert_eq!(confined.check(&absolute), Ok(projects.join("app")));
        assert!(
            confined
                .grant
                .check_path("~/projects/x", Access::Write)
                .is_ok()
        );
    }

    #[test]
    fn escapes_through_dot_dot_and_relative_paths_are_refused() {
        let confined = Confined::new();
        assert_eq!(
            confined.check("~/projects/../.ssh/id"),
            Err(ErrorCode::Denied)
        );
        assert_eq!(confined.check("~/.ssh/id"), Err(ErrorCode::Denied));
        assert_eq!(confined.check("~"), Err(ErrorCode::Denied));
        // Up out of a directory that does not exist: Unix cannot say where that leads and it is
        // refused as written; Windows folds `..` away before looking, which lands outside.
        let up_through_nothing = confined.check("~/projects/nope/../../.ssh");
        if cfg!(windows) {
            assert_eq!(up_through_nothing, Err(ErrorCode::Denied));
        } else {
            assert_eq!(up_through_nothing, Err(ErrorCode::InvalidArgs));
        }
        assert_eq!(confined.check("projects/app"), Err(ErrorCode::InvalidArgs));
        let error = confined
            .grant
            .check_path("~/.ssh/id", Access::Write)
            .unwrap_err();
        assert!(error.message.contains("may not write"), "{}", error.message);
        assert!(error.message.contains("~/projects"), "{}", error.message);
    }

    #[cfg(unix)]
    #[test]
    fn escapes_through_symbolic_links_are_refused() {
        use std::os::unix::fs::symlink;
        let confined = Confined::new();
        let home = confined.home();
        let projects = home.join("projects");
        symlink(home.join(".ssh"), projects.join("keys")).unwrap();
        symlink(home.join(".ssh").join("id"), projects.join("key")).unwrap();
        symlink(projects.join("app"), projects.join("alias")).unwrap();
        symlink(home.join("nowhere"), projects.join("dangling")).unwrap();
        // A directory link on the way out.
        assert_eq!(confined.check("~/projects/keys/id"), Err(ErrorCode::Denied));
        // A file link as the last part.
        assert_eq!(confined.check("~/projects/key"), Err(ErrorCode::Denied));
        // A link that leads nowhere cannot be checked.
        assert_eq!(
            confined.check("~/projects/dangling"),
            Err(ErrorCode::Denied)
        );
        // A link that stays inside is fine, and the last part is kept as the link itself.
        assert_eq!(
            confined.check("~/projects/alias"),
            Ok(projects.join("alias"))
        );
        assert_eq!(
            confined.check("~/projects/alias/x"),
            Ok(projects.join("app").join("x"))
        );
    }

    #[test]
    fn the_place_of_a_deleted_file_is_told_from_any_other() {
        for (path, deleted) in [
            (r"D:\$Extend\$Deleted\001D0000000050B97CB4B79E", true),
            (r"\\server\share\$Extend\$Deleted\001D", true),
            (r"D:\$Extend\shared.txt", false),
            (r"D:\$Extend\x\$Deleted\shared.txt", false),
            (r"D:\work\$Deleted\shared.txt", false),
            (r"D:\work\shared.txt", false),
        ] {
            assert_eq!(in_deleted_directory(path), deleted, "{path}");
        }
    }

    /// A tool that asks for a file while another replaces it gets the file's own path, on Windows
    /// too, where the replaced one has moved elsewhere in between.
    #[test]
    fn a_file_replaced_meanwhile_keeps_its_path() {
        let confined = Confined::new();
        let file = confined.home().join("projects").join("shared.txt");
        std::fs::write(&file, "0").unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let next = file.with_extension("next");
                for n in 0..300 {
                    std::fs::write(&next, n.to_string()).unwrap();
                    // Windows refuses while a reader has the file open without sharing its name.
                    let _ = std::fs::rename(&next, &file);
                }
                done.store(true, std::sync::atomic::Ordering::Release);
            });
            while !done.load(std::sync::atomic::Ordering::Acquire) {
                if let Err(reason) = resolve(&file) {
                    panic!("{reason:?}");
                }
                assert_eq!(confined.check("~/projects/shared.txt"), Ok(file.clone()));
            }
        });
    }

    /// The same without luck: the file is replaced during each of the first looks.
    #[test]
    fn a_file_replaced_many_times_in_a_row_is_found_and_one_that_never_settles_refused() {
        let confined = Confined::new();
        let file = confined.home().join("projects").join("shared.txt");
        std::fs::write(&file, "0").unwrap();
        let gone = || Err(io::Error::from(io::ErrorKind::NotFound));
        let moved = || {
            Ok(PathBuf::from(
                r"D:\$Extend\$Deleted\001D0000000050B97CB4B79E",
            ))
        };
        let answers: &[&dyn Fn() -> io::Result<PathBuf>] = if cfg!(windows) {
            &[&gone, &moved]
        } else {
            &[&gone]
        };
        for replaced in answers {
            let looks = std::cell::Cell::new(0);
            let resolve_after = |times: u32| {
                looks.set(0);
                resolve_with(&file, |path| {
                    looks.set(looks.get() + 1);
                    if looks.get() <= times {
                        replaced()
                    } else {
                        dunce::canonicalize(path)
                    }
                })
            };
            // More than the 15 in a row that were seen.
            assert_eq!(resolve_after(30).unwrap().path(), file);
            assert_eq!(looks.get(), 31);
            let Err(Unresolved::Unclear(code, reason)) = resolve_after(u32::MAX) else {
                panic!("a file without a name of its own was found");
            };
            assert_eq!(code, ErrorCode::Failed);
            assert!(reason.contains("replaced all the time"), "{reason}");
            assert_eq!(looks.get(), u32::from(LOOKS_AGAIN) + 1);
        }

        // A file that can never be opened is given up on sooner.
        let looks = std::cell::Cell::new(0);
        let denied = resolve_with(&file, |_| {
            looks.set(looks.get() + 1);
            Err(io::Error::from(io::ErrorKind::PermissionDenied))
        });
        assert!(matches!(
            denied,
            Err(Unresolved::Unclear(ErrorCode::Failed, _))
        ));
        let again = if cfg!(windows) {
            LOOKS_AGAIN_AFTER_ERROR
        } else {
            0
        };
        assert_eq!(looks.get(), u32::from(again) + 1);

        // One such error late in a row of replacements does not end it.
        #[cfg(windows)]
        {
            let looks = std::cell::Cell::new(0);
            let found = resolve_with(&file, |path| {
                looks.set(looks.get() + 1);
                match looks.get() {
                    20 => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
                    1..=30 => gone(),
                    _ => dunce::canonicalize(path),
                }
            });
            assert_eq!(found.unwrap().path(), file);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_on_the_way_is_refused_not_taken_for_a_missing_directory() {
        use std::os::unix::fs::symlink;
        let confined = Confined::new();
        let home = confined.home();
        symlink(
            home.join(".ssh").join("newdir"),
            home.join("projects").join("escape"),
        )
        .unwrap();
        let error = confined
            .grant
            .check_path("~/projects/escape/authorized_keys", Access::Write)
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
        assert!(error.message.contains("escape"), "{}", error.message);
    }

    #[cfg(unix)]
    #[test]
    fn a_last_part_that_cannot_be_looked_at_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let confined = Confined::new();
        let locked = confined.home().join("projects").join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
        // Root may look anyway, and then there is nothing to test.
        let refused = std::fs::symlink_metadata(locked.join("x"))
            .is_err_and(|error| error.kind() == io::ErrorKind::PermissionDenied);
        let result = confined.check("~/projects/locked/x");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        if refused {
            assert_eq!(result, Err(ErrorCode::Denied));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_root_that_is_itself_a_link_confines_to_where_it_leads() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("data").join("projects");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        symlink(&real, dir.path().join("home").join("projects")).unwrap();
        let grant = policy(DESIGN_EXAMPLE).grant("agent:claude", &under(dir.path()));
        let resolved = grant.check_path("~/projects/a.txt", Access::Write).unwrap();
        assert_eq!(resolved, dunce::canonicalize(&real).unwrap().join("a.txt"));
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn another_spelling_of_a_root_on_a_disk_that_ignores_case_is_the_root() {
        let confined = Confined::new();
        let projects = confined.home().join("projects");
        assert_eq!(confined.check("~/PROJECTS"), Ok(projects.clone()));
        assert_eq!(
            confined.check("~/Projects/App/new.txt"),
            Ok(projects.join("app").join("new.txt"))
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_refuses_streams_and_matches_paths_too_long_for_the_short_form() {
        let confined = Confined::new();
        assert_eq!(
            confined.check("~/projects/app::$DATA"),
            Err(ErrorCode::InvalidArgs)
        );
        let mut deep = confined.home().join("projects");
        for n in 0..30 {
            deep.push(format!("directory{n:02}"));
        }
        std::fs::create_dir_all(&deep).unwrap();
        let long = deep.join("file.txt");
        assert!(long.as_os_str().len() > 260);
        let checked = confined.grant.check_path(&long, Access::Write).unwrap();
        assert!(checked.ends_with(Path::new("directory29").join("file.txt")));
    }

    const KEEPERS: &str = r#"
[principals."agent:claude"]
role = "operator"

[principals.phone]
role = "observer"

[principals.keeper]
role = "keeper"

[roles.operator]
allow = ["effect:read", "effect:write"]
deny = ["fs.remove"]
paths = ["~/**"]

[roles.observer]
allow = ["effect:read"]

[roles.keeper]
allow = ["effect:read", "effect:write", "effect:admin"]
paths = ["~/**"]
"#;

    /// A node whose configuration and state live under its home, as they do by default.
    struct Own {
        _dir: tempfile::TempDir,
        paths: Paths,
        home: PathBuf,
    }

    impl Own {
        fn new() -> Own {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            let paths = Paths::under(home.join(".legion")).with_home(&home);
            std::fs::create_dir_all(paths.config_dir()).unwrap();
            std::fs::write(paths.config_file("policy.toml"), KEEPERS).unwrap();
            std::fs::create_dir_all(paths.state_dir()).unwrap();
            std::fs::write(paths.audit_log(), "").unwrap();
            std::fs::create_dir_all(home.join("projects")).unwrap();
            let home = dunce::canonicalize(home).unwrap();
            Own {
                _dir: dir,
                paths,
                home,
            }
        }

        fn grant(&self, who: &str) -> Grant {
            policy(KEEPERS).grant(who, &self.paths)
        }

        fn check(&self, who: &str, path: &str, access: Access) -> Result<PathBuf, ErrorBody> {
            self.grant(who).check_path(path, access)
        }
    }

    #[test]
    fn legion_s_own_files_are_kept_from_every_role_without_the_admin_effect() {
        let own = Own::new();
        for (who, path, access) in [
            (
                "agent:claude",
                "~/.legion/config/policy.toml",
                Access::Write,
            ),
            ("agent:claude", "~/.legion/config", Access::Write),
            (
                "agent:claude",
                "~/.legion/config/tokens.toml",
                Access::Write,
            ),
            ("agent:claude", "~/.legion/config/new/deeper", Access::Write),
            ("agent:claude", "~/.legion/state/audit.jsonl", Access::Write),
            ("agent:claude", "~/.legion/state/audit.jsonl", Access::Read),
            (
                "agent:claude",
                "~/projects/../.legion/config/policy.toml",
                Access::Read,
            ),
            ("phone", "~/.legion/state/audit.jsonl", Access::Read),
        ] {
            let error = own.check(who, path, access).unwrap_err();
            assert_eq!(error.code, ErrorCode::Denied, "{who} {path}");
            assert!(
                error.message.contains("effect:admin") && error.message.contains(".legion"),
                "{}",
                error.message
            );
        }
        assert!(
            own.check("agent:claude", "~/projects/notes.txt", Access::Write)
                .is_ok()
        );
        assert!(own.check("agent:claude", "~/.legion", Access::Read).is_ok());
        assert!(
            own.check("keeper", "~/.legion/config/policy.toml", Access::Write)
                .is_ok()
        );
        let audit_log = own.home.join(".legion").join("state").join("audit.jsonl");
        assert!(
            Grant::owner(&own.paths)
                .check_path(&audit_log, Access::Write)
                .is_ok()
        );

        // Before the node has written anything there, its directories are kept all the same.
        std::fs::remove_dir_all(own.paths.config_dir()).unwrap();
        let error = own
            .check(
                "agent:claude",
                "~/.legion/config/policy.toml",
                Access::Write,
            )
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
    }

    #[cfg(unix)]
    #[test]
    fn links_do_not_lead_a_role_into_legion_s_own_files() {
        use std::os::unix::fs::symlink;
        let own = Own::new();
        let legion = own.home.join(".legion");
        let projects = own.home.join("projects");
        symlink(legion.join("config"), projects.join("conf")).unwrap();
        symlink(
            legion.join("config").join("policy.toml"),
            projects.join("policy"),
        )
        .unwrap();
        // It leads nowhere yet; written through, it would create tokens.toml.
        symlink(
            legion.join("config").join("tokens.toml"),
            projects.join("tokens"),
        )
        .unwrap();
        for path in [
            "~/projects/conf/policy.toml",
            "~/projects/policy",
            "~/projects/tokens",
        ] {
            for who in ["agent:claude", "phone"] {
                let checked = own.check(who, path, Access::Write);
                assert_eq!(
                    checked.map_err(|error| error.code),
                    Err(ErrorCode::Denied),
                    "{who} {path}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn denied_errors_never_leak_resolved_paths_outside_grants() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home-real-user-name");
        let projects = home.join("projects");
        let outside = dir.path().join("private-vault-outside-grant");
        let legion_dir = dir.path().join("hidden-legion-home");
        let ssh_dir = home.join(".ssh");
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::write(outside.join("secret.txt"), "top-secret").unwrap();
        std::fs::write(ssh_dir.join("id_ed25519"), "key").unwrap();

        let paths = Paths::under(&legion_dir).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        std::fs::write(paths.config_file("tokens.toml"), "").unwrap();

        symlink(&outside, projects.join("escape_dir")).unwrap();
        symlink(outside.join("secret.txt"), projects.join("escape_file")).unwrap();
        symlink(paths.config_dir(), projects.join("legion_link")).unwrap();
        symlink(&ssh_dir, projects.join("ssh_link")).unwrap();

        let pol = policy(
            r#"
[principals.confined]
role = "confined"
[principals.wide]
role = "wide"
[roles.confined]
allow = ["effect:read", "effect:write"]
paths = ["~/projects"]
[roles.wide]
allow = ["effect:read", "effect:write"]
"#,
        );

        let confined = pol.grant("confined", &paths);
        for probe in [
            "~/projects/escape_dir/secret.txt",
            "~/projects/escape_file",
            "~/projects/legion_link/tokens.toml",
            "~/projects/ssh_link/id_ed25519",
        ] {
            let err = confined.check_path(probe, Access::Read).unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied, "{probe}");
            let serialized = serde_json::to_string(&err).unwrap();
            assert!(
                !serialized.contains("private-vault-outside-grant"),
                "{probe} leaked outside target: {serialized}"
            );
            assert!(
                !serialized.contains("hidden-legion-home"),
                "{probe} leaked legion dir: {serialized}"
            );
            assert!(
                !serialized.contains("home-real-user-name"),
                "{probe} leaked expanded home path: {serialized}"
            );
        }

        // Unconfined non-admin accessing Legion's config or ~/.ssh via symlink must not leak the
        // resolved directory path in message or details.
        let wide = pol.grant("wide", &paths);
        let own_err = wide
            .check_path("~/projects/legion_link/tokens.toml", Access::Read)
            .unwrap_err();
        assert_eq!(own_err.code, ErrorCode::Denied);
        let own_json = serde_json::to_string(&own_err).unwrap();
        assert!(
            !own_json.contains("hidden-legion-home"),
            "own-dir refusal leaked legion dir: {own_json}"
        );

        let ssh_err = wide
            .check_path("~/projects/ssh_link/id_ed25519", Access::Read)
            .unwrap_err();
        assert_eq!(ssh_err.code, ErrorCode::Denied);
        let ssh_json = serde_json::to_string(&ssh_err).unwrap();
        assert!(
            !ssh_json.contains("home-real-user-name"),
            "secret refusal leaked expanded home path: {ssh_json}"
        );
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn another_spelling_does_not_lead_a_role_into_legion_s_own_files() {
        let own = Own::new();
        let error = own
            .check(
                "agent:claude",
                "~/.LEGION/Config/policy.toml",
                Access::Write,
            )
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
    }

    #[test]
    fn a_role_allows_an_effect_as_a_whole_only_by_the_effect_or_by_star() {
        let policy = policy(&format!(
            "{KEEPERS}\n[principals.most]\nrole = \"most\"\n[roles.most]\nallow = [\"*\"]\ndeny = [\"effect:admin\"]\n\n[principals.files]\nrole = \"files\"\n[roles.files]\nallow = [\"fs.*\"]\n"
        ));
        let allows =
            |who: &str, effect: Effect| policy.grant(who, &nowhere()).allows_effect(effect);
        assert!(allows("agent:claude", Effect::Write));
        assert!(!allows("agent:claude", Effect::Admin));
        assert!(!allows("agent:claude", Effect::Exec));
        assert!(allows("keeper", Effect::Admin));
        assert!(allows("owner", Effect::Admin));
        assert!(allows("most", Effect::Destroy));
        assert!(!allows("most", Effect::Admin));
        assert!(!allows("files", Effect::Write));
        assert!(!allows("stranger", Effect::Read));
    }

    #[test]
    fn unknown_effect_tools_require_star_without_effect_denies_and_accept_reported_effect() {
        let policy = policy(
            r#"
[principals.observer]
role = "observer"

[principals.ext_only]
role = "ext_only"

[principals.most]
role = "most"

[roles.observer]
allow = ["effect:read"]

[roles.ext_only]
allow = ["ext.*"]
deny = ["ext.blocked"]

[roles.most]
allow = ["*"]
deny = ["effect:admin"]
"#,
        );
        let paths = nowhere();

        // Unknown effect: only wildcard `*` without effect-level deny rules passes.
        assert!(
            policy
                .authorize_name("owner", "ext.probe", None, &paths)
                .is_ok()
        );
        assert_eq!(
            policy
                .authorize_name("most", "ext.probe", None, &paths)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );
        assert_eq!(
            policy
                .authorize_name("observer", "ext.probe", None, &paths)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );
        assert_eq!(
            policy
                .authorize_name("ext_only", "ext.probe", None, &paths)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );
        assert_eq!(
            policy
                .authorize_name("stranger", "ext.probe", None, &paths)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );

        // Pre-connect check: roles that cannot match fail without opening a session.
        assert!(policy.could_allow_with_remote_effect("observer", "ext.probe"));
        assert!(policy.could_allow_with_remote_effect("ext_only", "ext.probe"));
        assert!(!policy.could_allow_with_remote_effect("ext_only", "ext.blocked"));
        assert!(!policy.could_allow_with_remote_effect("ext_only", "other.tool"));
        assert!(!policy.could_allow_with_remote_effect("stranger", "ext.probe"));

        // Once the target reports the extension tool's effect, name and effect rules both apply.
        assert!(
            policy
                .authorize_name("observer", "ext.probe", Some(Effect::Read), &paths)
                .is_ok()
        );
        assert_eq!(
            policy
                .authorize_name("observer", "ext.zap", Some(Effect::Exec), &paths)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );
        assert!(
            policy
                .authorize_name("ext_only", "ext.probe", Some(Effect::Exec), &paths)
                .is_ok()
        );
        assert_eq!(
            policy
                .authorize_name("ext_only", "ext.blocked", Some(Effect::Read), &paths)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );
        assert!(
            policy
                .authorize_name("most", "ext.probe", Some(Effect::Read), &paths)
                .is_ok()
        );
        assert_eq!(
            policy
                .authorize_name("most", "ext.admin", Some(Effect::Admin), &paths)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );
    }

    #[test]
    fn the_places_a_whole_tree_must_not_be_taken_from_are_named() {
        let own = Own::new();
        let grant = own.grant("agent:claude");
        let home = &own.home;
        let legion = home.join(".legion");
        let root = home.ancestors().last().unwrap();
        let place = |path: &Path| grant.protected(path).unwrap();
        assert_eq!(place(root), Some(Place::Root));
        assert_eq!(place(home), Some(Place::Home));
        assert_eq!(place(home.parent().unwrap()), Some(Place::Home));
        assert_eq!(place(&legion), Some(Place::Config));
        assert_eq!(place(&legion.join("config")), Some(Place::Config));
        assert_eq!(place(&legion.join("state")), Some(Place::State));
        assert_eq!(place(&legion.join("config").join("policy.toml")), None);
        assert_eq!(place(&home.join("projects")), None);
        assert_eq!(place(&home.join("projects").join("new")), None);

        let refused = |who: &str, path: &Path| own.grant(who).check_tree(path).is_err();
        assert!(refused("agent:claude", &legion));
        assert!(refused("agent:claude", home));
        assert!(!refused("agent:claude", &home.join("projects")));
        assert!(!refused("keeper", &legion));
        assert!(refused("keeper", home));
        assert!(refused("owner", root));
        let error = own.grant("agent:claude").check_tree(&legion).unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied);
        assert!(error.message.contains("configuration"), "{}", error.message);
    }

    fn resolved(existing: &str, missing: &[&str]) -> Resolved {
        Resolved {
            existing: PathBuf::from(existing),
            missing: missing.iter().map(OsString::from).collect(),
            link: None,
        }
    }

    #[test]
    fn windows_paths_match_their_roots_however_the_volume_is_spelt() {
        let root = resolved(r"C:\Users\me\projects", &[]);
        let inside = |path: &str| within(&resolved(path, &[]), &root, Platform::Windows);
        let long = format!(r"\\?\C:\Users\me\projects\{}", "a".repeat(300));
        assert!(inside(&long));
        assert!(inside(r"c:\Users\me\projects\x"));
        assert!(inside("C:/Users/me/projects"));
        assert!(!inside(r"D:\Users\me\projects"));
        assert!(!inside(r"C:\Users\me\projects2"));
        assert!(!inside(r"C:\Users\me"));

        let share = resolved(r"\\tower\Data\projects", &[]);
        let on_share = |path: &str| within(&resolved(path, &[]), &share, Platform::Windows);
        assert!(on_share(r"\\?\UNC\TOWER\data\projects\x"));
        assert!(!on_share(r"\\pi\data\projects"));
        assert!(!on_share(r"C:\tower\data\projects"));

        // Elsewhere a backslash is part of a name, and the long form is not the short one.
        assert!(!within(&resolved(&long, &[]), &root, Platform::Unix));
    }

    #[test]
    fn case_is_ignored_only_between_names_that_do_not_exist_yet_and_only_where_disks_ignore_it() {
        let root = resolved("/Users/me", &["projects"]);
        let path = resolved("/Users/me", &["PROJECTS", "x"]);
        assert!(within(&path, &root, Platform::Mac));
        assert!(!within(&path, &root, Platform::Unix));
        assert!(within(
            &resolved(r"C:\Users\me", &["Projects", "x"]),
            &resolved(r"C:\Users\me", &["projects"]),
            Platform::Windows
        ));
        // Names read from the disk are spelt the way the disk spells them, so two spellings are
        // two entries, as they are on a volume that minds case.
        let existing = resolved("/Users/me/projects", &[]);
        assert!(!within(
            &resolved("/Users/me/PROJECTS/x", &[]),
            &existing,
            Platform::Mac
        ));
        // And a name that does not exist is no other spelling of one that does, or it would exist.
        assert!(!within(
            &resolved("/Users/me", &["PROJECTS", "x"]),
            &existing,
            Platform::Mac
        ));
        assert!(within(
            &resolved("/Users/me/projects", &["new", "x"]),
            &existing,
            Platform::Mac
        ));
    }

    #[test]
    fn only_windows_has_streams_and_only_after_the_volume() {
        assert!(names_a_stream(
            br"C:\Users\me\key::$DATA",
            Platform::Windows
        ));
        assert!(names_a_stream(
            br"C:\Users\me\notes.txt:hidden",
            Platform::Windows
        ));
        assert!(names_a_stream(br"\\?\C:\Users\me\key:x", Platform::Windows));
        assert!(names_a_stream(br"\\tower\share\key:x", Platform::Windows));
        assert!(!names_a_stream(br"C:\Users\me\key", Platform::Windows));
        assert!(!names_a_stream(br"\\?\C:\Users\me\key", Platform::Windows));
        assert!(!names_a_stream(b"/home/me/a:b", Platform::Unix));
        assert!(!names_a_stream(b"/Users/me/a:b", Platform::Mac));
    }

    #[test]
    fn macos_comparisons_normalize_unicode_nfc_and_nfd_equivalents() {
        // `Privé` in NFC (`\u{00e9}`) vs NFD (`e\u{0301}`), including mixed case.
        let secret_nfc = resolved("/Users/me", &["Priv\u{00e9}"]);
        let probe_nfd = resolved("/Users/me", &["Prive\u{0301}", "keys.txt"]);
        let probe_upper_nfd = resolved("/Users/me", &["PRIVE\u{0301}", "keys.txt"]);
        assert!(within_protected(&probe_nfd, &secret_nfc, Platform::Mac));
        assert!(within_protected(
            &probe_upper_nfd,
            &secret_nfc,
            Platform::Mac
        ));
        assert!(within(&probe_nfd, &secret_nfc, Platform::Mac));

        // Even when the configured secret already exists as NFC and the probe uses NFD,
        // `within_protected` must still match on macOS.
        let existing_nfc = resolved("/Users/me/Priv\u{00e9}", &[]);
        assert!(within_protected(&probe_nfd, &existing_nfc, Platform::Mac));

        // Linux (ext4/btrfs) and Windows (NTFS) treat NFC and NFD as distinct names.
        assert!(!within_protected(&probe_nfd, &secret_nfc, Platform::Unix));
        assert!(!within_protected(
            &resolved(r"C:\Users\me", &["Prive\u{0301}", "keys.txt"]),
            &resolved(r"C:\Users\me", &["Priv\u{00e9}"]),
            Platform::Windows
        ));
    }

    #[test]
    fn an_unconfined_grant_still_resolves_and_refuses_relative_paths() {
        let dir = tempfile::tempdir().unwrap();
        let grant = Grant::owner(&Paths::under(dir.path().join("legion")).with_home(dir.path()));
        let resolved = grant
            .check_path("~/anything/at/all", Access::Write)
            .unwrap();
        assert_eq!(
            resolved,
            dunce::canonicalize(dir.path())
                .unwrap()
                .join("anything")
                .join("at")
                .join("all")
        );
        assert_eq!(
            grant.check_path("relative", Access::Read).unwrap_err().code,
            ErrorCode::InvalidArgs
        );
    }

    #[test]
    fn secret_locations_are_refused_without_admin_unless_explicitly_named_in_paths() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".ssh").join("allowed")).unwrap();
        std::fs::write(home.join(".ssh").join("id_ed25519"), "PRIVATE KEY").unwrap();
        std::fs::write(home.join(".ssh").join("allowed").join("note.txt"), "ok").unwrap();
        std::fs::create_dir_all(home.join(".aws")).unwrap();
        std::fs::write(home.join(".aws").join("credentials"), "secret").unwrap();
        std::fs::create_dir_all(home.join(".docker")).unwrap();
        std::fs::write(home.join(".docker").join("config.json"), "{}").unwrap();
        std::fs::write(home.join(".claude.json"), "{}").unwrap();
        std::fs::create_dir_all(home.join(".config").join("gh")).unwrap();
        std::fs::write(home.join(".config").join("gh").join("hosts.yml"), "tok").unwrap();
        std::fs::create_dir_all(home.join("projects")).unwrap();
        std::fs::write(home.join("projects").join("readme.md"), "hi").unwrap();

        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        let policy = crate::config::parse::<Policy>(
            Path::new("policy.toml"),
            br#"
[roles.wide_reader]
allow = ["effect:read", "effect:write"]

[roles.home_reader]
allow = ["effect:read"]
paths = ["~/**"]

[roles.ssh_optin]
allow = ["effect:read"]
paths = ["~/.ssh/**"]

[roles.partial_optin]
allow = ["effect:read"]
paths = ["~/**", "~/.ssh/allowed/**"]

[principals.wide]
role = "wide_reader"

[principals.homey]
role = "home_reader"

[principals.sshuser]
role = "ssh_optin"

[principals.partial]
role = "partial_optin"
"#,
        )
        .unwrap();

        // Unconfined non-admin is refused secret locations for both Read and Write, but can read normal files.
        let wide = policy.grant("wide", &paths);
        assert!(
            wide.check_path("~/projects/readme.md", Access::Read)
                .is_ok()
        );
        for secret in [
            "~/.ssh/id_ed25519",
            "~/.aws/credentials",
            "~/.docker/config.json",
            "~/.claude.json",
            "~/.config/gh/hosts.yml",
        ] {
            let err_r = wide.check_path(secret, Access::Read).unwrap_err();
            assert_eq!(err_r.code, ErrorCode::Denied, "{secret}");
            assert!(
                err_r.message.contains("secret locations"),
                "{secret}: {}",
                err_r.message
            );
            assert!(
                err_r.hint.as_deref().is_some_and(|h| h.contains("paths")),
                "{secret}: {:?}",
                err_r.hint
            );
            let err_w = wide.check_path(secret, Access::Write).unwrap_err();
            assert_eq!(err_w.code, ErrorCode::Denied, "write {secret}");
        }

        // Broad `~/**` confinement does NOT count as explicitly naming a secret location.
        let homey = policy.grant("homey", &paths);
        assert!(
            homey
                .check_path("~/projects/readme.md", Access::Read)
                .is_ok()
        );
        assert_eq!(
            homey
                .check_path("~/.ssh/id_ed25519", Access::Read)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );
        assert_eq!(
            homey
                .check_path("~/.claude.json", Access::Read)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );

        // Explicitly naming `~/.ssh/**` opts in for `.ssh`, while other secrets stay refused.
        let sshuser = policy.grant("sshuser", &paths);
        assert!(
            sshuser
                .check_path("~/.ssh/id_ed25519", Access::Read)
                .is_ok()
        );
        assert_eq!(
            sshuser
                .check_path("~/.aws/credentials", Access::Read)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );

        // Naming a subpath `~/.ssh/allowed/**` alongside `~/**` allows only that subpath, not sibling keys.
        let partial = policy.grant("partial", &paths);
        assert!(
            partial
                .check_path("~/.ssh/allowed/note.txt", Access::Read)
                .is_ok()
        );
        assert_eq!(
            partial
                .check_path("~/.ssh/id_ed25519", Access::Read)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );

        // Owner (admin) can access every secret location.
        let owner = policy.grant("owner", &paths);
        assert!(owner.check_path("~/.ssh/id_ed25519", Access::Read).is_ok());
        assert!(owner.check_path("~/.claude.json", Access::Write).is_ok());

        // `protected` and `check_tree` treat secret locations and ancestors holding them as Place::Secret.
        assert_eq!(
            wide.protected(&home.join(".ssh")).unwrap(),
            Some(Place::Secret)
        );
        assert_eq!(
            wide.protected(&home.join(".config")).unwrap(),
            Some(Place::Secret)
        );
        assert!(wide.check_tree(&home.join(".config")).is_err());
        assert_eq!(sshuser.protected(&home.join(".ssh")).unwrap(), None);
        assert_eq!(owner.protected(&home.join(".ssh")).unwrap(), None);

        // Symlinks into secret locations are also refused.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                home.join(".ssh").join("id_ed25519"),
                home.join("projects").join("keylink"),
            )
            .unwrap();
            let err = wide
                .check_path("~/projects/keylink", Access::Read)
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied);
            assert!(err.message.contains("secret locations"), "{}", err.message);
        }

        // ProtectedFilter blocks secret locations for non-admin and skips nothing for owner.
        let filter = wide.protected_filter();
        assert_eq!(
            filter.blocked(&home.join(".ssh")).map(|(p, _)| p),
            Some(Place::Secret)
        );
        assert_eq!(
            filter.blocked(&home.join(".claude.json")).map(|(p, _)| p),
            Some(Place::Secret)
        );
        assert!(
            filter
                .blocked(&home.join("projects").join("readme.md"))
                .is_none()
        );
        assert!(owner.protected_filter().is_empty());
    }

    #[test]
    fn the_legion_app_s_data_directories_are_secret_locations() {
        // The desktop app keeps this device's private SSH key, its pairings and the host keys it
        // pins in `legion-app.json` under its data directory, and its update floor and staged
        // updates beside it. A role that may read the key can log in as the device wherever it is
        // paired, and one that may write there can swap the pinned host keys or the update floor.
        let dir = tempfile::tempdir().unwrap();
        let paths = under(dir.path());
        let home = paths.home().unwrap().to_path_buf();
        let stores = [
            ".local/share/com.x1f4r.legion",
            "Library/Application Support/com.x1f4r.legion",
            "AppData/Roaming/com.x1f4r.legion",
            "AppData/Local/com.x1f4r.legion",
        ];
        for store in stores {
            let full = store
                .split('/')
                .fold(home.clone(), |acc, part| acc.join(part));
            std::fs::create_dir_all(full.join("updates")).unwrap();
            std::fs::write(full.join("legion-app.json"), "{\"device_key\":\"x\"}").unwrap();
            std::fs::write(full.join("updates").join("floor.json"), "{}").unwrap();
        }
        std::fs::create_dir_all(home.join("projects")).unwrap();
        let policy = policy(
            r#"
[roles.wide]
allow = ["effect:read", "effect:write"]

[roles.home]
allow = ["effect:read", "effect:write"]
paths = ["~/**"]

[principals.wide]
role = "wide"

[principals.homey]
role = "home"
"#,
        );
        let owner = policy.grant("owner", &paths);
        for who in ["wide", "homey"] {
            let grant = policy.grant(who, &paths);
            assert!(grant.check_path("~/projects", Access::Read).is_ok());
            for store in stores {
                for file in ["legion-app.json", "updates/floor.json"] {
                    let path = format!("~/{store}/{file}");
                    for access in [Access::Read, Access::Write] {
                        let error = grant.check_path(&path, access).unwrap_err();
                        assert_eq!(error.code, ErrorCode::Denied, "{who} {access:?} {path}");
                        assert!(error.message.contains("secret locations"), "{error:?}");
                    }
                    assert!(owner.check_path(&path, Access::Read).is_ok(), "{path}");
                }
                let full = store
                    .split('/')
                    .fold(home.clone(), |acc, part| acc.join(part));
                assert_eq!(grant.protected(&full).unwrap(), Some(Place::Secret));
                assert!(
                    grant
                        .protected_filter()
                        .blocked(&full.join("legion-app.json"))
                        .is_some()
                );
            }
        }
    }

    #[test]
    fn the_program_legion_runs_and_its_directory_are_kept_from_roles_without_admin() {
        // Every forced `legion gate` command runs this program, so a role that may replace it, or
        // put another program beside it on the PATH, runs code as the account at the next session.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bin = home.join(".local").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("legion"), "program").unwrap();
        std::fs::create_dir_all(home.join("projects")).unwrap();
        let policy = policy(
            r#"
[roles.wide]
allow = ["effect:read", "effect:write", "effect:destroy"]

[roles.home]
allow = ["effect:read", "effect:write", "effect:destroy"]
paths = ["~/**"]

[roles.bin]
allow = ["effect:read", "effect:write"]
paths = ["~/.local/bin/**"]

[principals.wide]
role = "wide"

[principals.homey]
role = "home"

[principals.binny]
role = "bin"
"#,
        );
        let paths = under(dir.path()).with_program(bin.join("legion"));
        for who in ["wide", "homey"] {
            let grant = policy.grant(who, &paths);
            assert!(grant.check_path("~/projects/a.txt", Access::Write).is_ok());
            for path in ["~/.local/bin/legion", "~/.local/bin/git"] {
                let error = grant.check_path(path, Access::Write).unwrap_err();
                assert_eq!(error.code, ErrorCode::Denied, "{who} {path}");
                assert!(error.message.contains("secret locations"), "{error:?}");
            }
            assert!(
                grant
                    .check_create(&bin.join("ssh"), CreateKind::File, false)
                    .is_err()
            );
            assert_eq!(grant.protected(&bin).unwrap(), Some(Place::Secret));
            assert!(grant.check_tree(&bin).is_err());
        }
        // Naming the directory explicitly opts in, as it does for every secret location.
        let binny = policy.grant("binny", &paths);
        assert!(
            binny
                .check_path("~/.local/bin/legion", Access::Write)
                .is_ok()
        );
        let owner = policy.grant("owner", &paths);
        assert!(
            owner
                .check_path("~/.local/bin/legion", Access::Write)
                .is_ok()
        );

        // A program in the home directory, or in a directory holding it, is kept by itself.
        std::fs::write(home.join("legion"), "program").unwrap();
        // (`legion` beside `home` is the node's own directory in these tests.)
        std::fs::write(dir.path().join("legion-cli"), "program").unwrap();
        for program in [home.join("legion"), dir.path().join("legion-cli")] {
            let paths = under(dir.path()).with_program(&program);
            let wide = policy.grant("wide", &paths);
            assert!(wide.check_path("~/projects/a.txt", Access::Write).is_ok());
            assert!(wide.check_path("~/notes.txt", Access::Write).is_ok());
            assert_eq!(
                wide.check_path(&program, Access::Write).unwrap_err().code,
                ErrorCode::Denied,
                "{}",
                program.display()
            );
        }
    }

    #[test]
    fn the_legion_app_s_data_is_kept_where_the_environment_moves_it() {
        // `$XDG_DATA_HOME` outside `~/.local/share`, or application data redirected off the
        // profile on Windows: the app keeps its key there instead.
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let store = data.join("com.x1f4r.legion");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::create_dir_all(data.join("other")).unwrap();
        std::fs::write(store.join("legion-app.json"), "{\"device_key\":\"x\"}").unwrap();
        std::fs::write(data.join("other").join("notes.txt"), "notes").unwrap();
        let policy = policy(
            r#"
[roles.wide]
allow = ["effect:read", "effect:write"]

[principals.wide]
role = "wide"
"#,
        );
        let paths = under(dir.path()).with_app_data_dir(&data);
        let wide = policy.grant("wide", &paths);
        for access in [Access::Read, Access::Write] {
            let error = wide
                .check_path(store.join("legion-app.json"), access)
                .unwrap_err();
            assert_eq!(error.code, ErrorCode::Denied, "{access:?}");
        }
        assert!(
            wide.check_path(data.join("other").join("notes.txt"), Access::Write)
                .is_ok()
        );
        assert_eq!(wide.protected(&store).unwrap(), Some(Place::Secret));
        let owner = policy.grant("owner", &paths);
        assert!(
            owner
                .check_path(store.join("legion-app.json"), Access::Read)
                .is_ok()
        );
    }

    #[test]
    fn the_program_s_directory_may_be_read_but_not_changed() {
        // Replacing the program is what is kept from roles; reading it, or the programs beside it
        // in a shared directory such as `/usr/bin` or `~/Downloads`, is not.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let downloads = home.join("Downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        std::fs::write(downloads.join("legion"), "program").unwrap();
        std::fs::write(downloads.join("report.pdf"), "pdf").unwrap();
        let policy = policy(
            r#"
[roles.wide]
allow = ["effect:read", "effect:write", "effect:destroy"]

[principals.wide]
role = "wide"
"#,
        );
        let paths = under(dir.path()).with_program(downloads.join("legion"));
        let wide = policy.grant("wide", &paths);
        for path in [
            "~/Downloads",
            "~/Downloads/legion",
            "~/Downloads/report.pdf",
        ] {
            assert!(wide.check_path(path, Access::Read).is_ok(), "{path}");
            assert!(wide.check_path(path, Access::Write).is_err(), "{path}");
        }
        let filter = wide.protected_filter();
        assert!(filter.blocked(&downloads.join("report.pdf")).is_none());
        assert!(filter.blocked(&downloads).is_none());
        assert!(wide.check_tree(&downloads).is_err());
        assert!(
            wide.check_create(&downloads.join("git"), CreateKind::File, false)
                .is_err()
        );
    }

    #[test]
    fn the_program_s_directory_stays_kept_while_the_program_is_away() {
        // Mid-upgrade the program may be missing for a moment, and on Linux the running one is
        // named `legion (deleted)` once a new binary is renamed over it. Its directory is easiest
        // to plant in just then.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bin = home.join(".local").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(home.join("projects")).unwrap();
        let policy = policy(
            r#"
[roles.wide]
allow = ["effect:read", "effect:write", "effect:destroy"]

[principals.wide]
role = "wide"
"#,
        );
        let recorded = [
            Some(bin.join("legion")),
            // Only Linux names a running program that was replaced `legion (deleted)`.
            cfg!(unix).then(|| bin.join("legion (deleted)")),
        ];
        for recorded in recorded.into_iter().flatten() {
            let paths = under(dir.path()).with_program(&recorded);
            assert_eq!(paths.program(), Some(bin.join("legion")));
            let wide = policy.grant("wide", &paths);
            assert!(wide.check_path("~/projects/a.txt", Access::Write).is_ok());
            for path in ["~/.local/bin/legion", "~/.local/bin/git"] {
                let error = wide.check_path(path, Access::Write).unwrap_err();
                assert_eq!(error.code, ErrorCode::Denied, "{path}");
            }
            assert!(wide.check_tree(&bin).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_program_run_through_a_symbolic_link_keeps_the_link_s_directory_too() {
        // `~/.local/bin/legion -> ~/opt/legion/legion`, as Homebrew and hand installs lay it out:
        // the link's path is what `authorized_keys` runs and its directory is the one on the
        // PATH, so both directories are kept.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bin = home.join(".local").join("bin");
        let opt = home.join("opt").join("legion");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&opt).unwrap();
        std::fs::create_dir_all(home.join("projects")).unwrap();
        std::fs::write(opt.join("legion"), "program").unwrap();
        std::os::unix::fs::symlink(opt.join("legion"), bin.join("legion")).unwrap();
        let policy = policy(
            r#"
[roles.wide]
allow = ["effect:read", "effect:write", "effect:destroy"]

[roles.home]
allow = ["effect:read", "effect:write", "effect:destroy"]
paths = ["~/**"]

[principals.wide]
role = "wide"

[principals.homey]
role = "home"
"#,
        );
        let paths = under(dir.path()).with_program(bin.join("legion"));
        for who in ["wide", "homey"] {
            let grant = policy.grant(who, &paths);
            assert!(grant.check_path("~/projects/a.txt", Access::Write).is_ok());
            for path in [
                "~/.local/bin/legion",
                "~/.local/bin/git",
                "~/opt/legion/legion",
                "~/opt/legion/helper",
            ] {
                let error = grant.check_path(path, Access::Write).unwrap_err();
                assert_eq!(error.code, ErrorCode::Denied, "{who} {path}");
            }
            assert!(
                grant
                    .check_create(&bin.join("ssh"), CreateKind::File, false)
                    .is_err()
            );
            for kept in [&bin, &opt] {
                assert_eq!(grant.protected(kept).unwrap(), Some(Place::Secret));
                assert!(grant.check_tree(kept).is_err(), "{}", kept.display());
            }
        }

        // A link in the home directory is kept by itself, beside the directory it leads to.
        std::os::unix::fs::symlink(opt.join("legion"), home.join("legion")).unwrap();
        let paths = under(dir.path()).with_program(home.join("legion"));
        let wide = policy.grant("wide", &paths);
        assert!(wide.check_path("~/notes.txt", Access::Write).is_ok());
        assert!(
            wide.check_create(&home.join("legion"), CreateKind::File, false)
                .is_err()
        );
        assert!(
            wide.check_path("~/opt/legion/helper", Access::Write)
                .is_err()
        );
    }

    /// A policy with one role that may write anywhere, `wide`.
    fn wide_policy() -> Policy {
        policy(
            r#"
[roles.wide]
allow = ["effect:read", "effect:write", "effect:destroy"]

[principals.wide]
role = "wide"
"#,
        )
    }

    #[cfg(unix)]
    fn link(target: &Path, at: &Path) {
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, at).unwrap();
    }

    /// Makes a directory junction at `at` to `target`, as `mklink /J` does.
    #[cfg(windows)]
    fn junction(target: &Path, at: &Path) {
        let made = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(at)
            .arg(target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
    }

    fn refused_write(grant: &Grant, path: &str) {
        let error = grant.check_path(path, Access::Write).unwrap_err();
        assert_eq!(error.code, ErrorCode::Denied, "{path}");
    }

    #[cfg(unix)]
    #[test]
    fn the_directory_a_link_leads_to_is_kept_while_its_program_is_away() {
        // Mid-upgrade `~/.local/bin/legion -> ~/opt/legion/legion` briefly leads nowhere.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bin = home.join(".local").join("bin");
        let opt = home.join("opt").join("legion");
        std::fs::create_dir_all(&opt).unwrap();
        link(&opt.join("legion"), &bin.join("legion"));
        let paths = under(dir.path()).with_program(bin.join("legion"));
        let wide = wide_policy().grant("wide", &paths);
        for path in [
            "~/opt/legion/legion",
            "~/opt/legion/helper",
            "~/.local/bin/git",
        ] {
            refused_write(&wide, path);
        }
        assert!(wide.check_tree(&opt).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_directory_on_the_way_to_the_program_is_kept() {
        // `~/tools/bin -> ~/dotfiles/bin`, or a version manager's `current -> 1.2.3`: the link
        // can be neither moved nor replaced, nor can the directory holding it, while what is
        // beside it stays open.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let real = home.join("dotfiles").join("bin");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("legion"), "program").unwrap();
        let tools = home.join("tools");
        link(&real, &tools.join("bin"));
        let paths = under(dir.path()).with_program(tools.join("bin").join("legion"));
        let wide = wide_policy().grant("wide", &paths);
        for path in ["~/tools/bin", "~/tools/bin/git", "~/dotfiles/bin/git"] {
            refused_write(&wide, path);
        }
        assert!(wide.check_tree(&tools).is_err());
        for kind in [CreateKind::Dir, CreateKind::Symlink, CreateKind::File] {
            assert!(
                wide.check_create(&tools.join("bin"), kind, false).is_err(),
                "{kind:?}"
            );
        }
        assert!(wide.check_path("~/tools/notes.txt", Access::Write).is_ok());
        assert!(wide.check_path("~/tools/bin/legion", Access::Read).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn every_hop_of_a_chain_of_links_to_the_program_is_kept() {
        // `~/.local/bin/lgn -> ~/opt/links/legion -> ../current/legion`, with
        // `~/opt/current -> ~/releases/v1`.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let bin = home.join(".local").join("bin");
        let opt = home.join("opt");
        let releases = home.join("releases").join("v1");
        std::fs::create_dir_all(&releases).unwrap();
        std::fs::write(releases.join("legion"), "program").unwrap();
        link(
            Path::new("../current/legion"),
            &opt.join("links").join("legion"),
        );
        link(&releases, &opt.join("current"));
        link(&opt.join("links").join("legion"), &bin.join("lgn"));
        let paths = under(dir.path()).with_program(bin.join("lgn"));
        let wide = wide_policy().grant("wide", &paths);
        for path in [
            "~/.local/bin/git",
            "~/opt/links/git",
            "~/opt/current",
            "~/releases/v1/git",
        ] {
            refused_write(&wide, path);
        }
        for held in [opt.clone(), opt.join("links")] {
            assert!(wide.check_tree(&held).is_err(), "{}", held.display());
        }
        assert!(
            wide.check_create(&opt.join("current"), CreateKind::Symlink, false)
                .is_err()
        );
        assert!(wide.check_path("~/opt/notes.txt", Access::Write).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_on_the_way_to_the_program_is_kept_as_a_link() {
        // Scoop, nvm-windows, Volta and fnm make `current` a directory junction to the version in
        // use, which needs no right to make symbolic links.
        let dir = tempfile::tempdir().unwrap();
        let app = dir
            .path()
            .join("home")
            .join("scoop")
            .join("apps")
            .join("legion");
        let version = app.join("1.2.3");
        std::fs::create_dir_all(&version).unwrap();
        std::fs::write(version.join("legion.exe"), "program").unwrap();
        let current = app.join("current");
        junction(&version, &current);
        let meta = std::fs::symlink_metadata(&current).unwrap();
        assert!(is_link(&current, &meta));
        assert_eq!(
            resolve_keeping_last(&current).unwrap().link,
            Some(OsString::from("current"))
        );
        let paths = under(dir.path()).with_program(current.join("legion.exe"));
        let wide = wide_policy().grant("wide", &paths);
        for path in [
            "~/scoop/apps/legion/current",
            "~/scoop/apps/legion/current/git.exe",
            "~/scoop/apps/legion/1.2.3/git.exe",
        ] {
            refused_write(&wide, path);
        }
        assert!(wide.check_tree(&app).is_err());
        assert!(
            wide.check_path("~/scoop/apps/legion/notes.txt", Access::Write)
                .is_ok()
        );
        assert!(
            wide.check_path("~/scoop/apps/legion/current/legion.exe", Access::Read)
                .is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_that_cannot_be_read_is_kept_alone() {
        // The walk stops at a link it cannot read, without taking the directory holding the link
        // (here all of `~/tools`) in its stead.
        let dir = tempfile::tempdir().unwrap();
        let home = dunce::canonicalize(dir.path()).unwrap().join("home");
        let real = home.join("dotfiles").join("bin");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("legion"), "program").unwrap();
        let tools = home.join("tools");
        link(&real, &tools.join("bin"));
        link(
            &real.join("legion"),
            &home.join(".local").join("bin").join("legion"),
        );
        let unreadable = |_: &Path| Err(io::Error::from(io::ErrorKind::PermissionDenied));
        for (program, kept) in [
            (tools.join("bin").join("legion"), tools.join("bin")),
            (
                home.join(".local").join("bin").join("legion"),
                home.join(".local").join("bin"),
            ),
        ] {
            let mut places = Vec::new();
            push_program_secrets(&mut places, &program, Some(&home), None, unreadable);
            let raw: Vec<_> = places.iter().map(|place| place.raw_path.clone()).collect();
            assert_eq!(raw, [kept], "{}", program.display());
        }
    }

    #[test]
    fn a_link_leads_on_from_its_own_directory() {
        // A relative target is read from the link's directory, leaving `..` for the walk; an
        // absolute one stands alone; the parts after a linked directory follow its target.
        let cases = [
            (
                "/home/me/.local/bin/legion",
                "../../opt/legion/legion",
                "",
                "/home/me/.local/bin/../../opt/legion/legion",
            ),
            (
                "/home/me/.local/bin/legion",
                "/home/me/opt/legion/legion",
                "",
                "/home/me/opt/legion/legion",
            ),
            (
                "/home/me/tools/bin",
                "../dotfiles/bin",
                "legion",
                "/home/me/tools/../dotfiles/bin/legion",
            ),
            (
                "/home/me/opt/current",
                "/home/me/releases/v1",
                "bin/legion",
                "/home/me/releases/v1/bin/legion",
            ),
        ];
        for (link, target, rest, leads_to) in cases {
            assert_eq!(
                where_link_leads(Path::new(link), Path::new(target), Path::new(rest)),
                Path::new(leads_to),
                "{link} -> {target}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_link_leads_on_from_a_verbatim_path_as_from_any_other() {
        // After `\\?\`, `/` is part of a name, so a hop written with `/` would lead nowhere.
        let cases = [
            (
                r"\\?\C:\Users\me\bin\legion.exe",
                "../scoop/apps/legion/current/legion.exe",
                "",
                r"C:\Users\me\bin\..\scoop\apps\legion\current\legion.exe",
            ),
            (
                r"C:\Users\me\scoop\apps\legion\current",
                r"\\?\C:\Users\me\scoop\apps\legion\1.2.3",
                "legion.exe",
                r"C:\Users\me\scoop\apps\legion\1.2.3\legion.exe",
            ),
        ];
        for (link, target, rest, leads_to) in cases {
            assert_eq!(
                where_link_leads(Path::new(link), Path::new(target), Path::new(rest)),
                Path::new(leads_to),
                "{link} -> {target}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_verbatim_program_path_is_kept_as_it_is_spelt_elsewhere() {
        // A program started through a canonical path records it with `\\?\`; the places it keeps
        // are still spelt, and labelled from `~`, as every other path is.
        let dir = tempfile::tempdir().unwrap();
        let home = dunce::canonicalize(dir.path()).unwrap().join("home");
        let app = home.join("scoop").join("apps").join("legion");
        std::fs::create_dir_all(app.join("1.2.3")).unwrap();
        std::fs::write(app.join("1.2.3").join("legion.exe"), "program").unwrap();
        junction(&app.join("1.2.3"), &app.join("current"));
        let program = std::fs::canonicalize(&app)
            .unwrap()
            .join("current")
            .join("legion.exe");
        assert!(
            program.to_string_lossy().starts_with(r"\\?\"),
            "{}",
            program.display()
        );
        let mut places = Vec::new();
        push_program_secrets(&mut places, &program, Some(&home), None, |link| {
            std::fs::read_link(link)
        });
        assert_eq!(places[0].raw_path, app.join("current"));
        assert_eq!(places[0].label, "~/scoop/apps/legion/current");
    }

    #[test]
    fn check_create_refuses_symlinks_entries_and_missing_parents_of_secret_locations() {
        let dir = tempfile::tempdir().unwrap();
        let paths = under(dir.path());
        let home = paths.home().unwrap();
        std::fs::create_dir_all(home.join("projects")).unwrap();
        std::fs::create_dir_all(home.join(".config")).unwrap();

        let policy = policy(
            r#"
default = "owner"

[roles.wide]
allow = ["effect:read", "effect:write", "effect:destroy"]

[principals.wide]
role = "wide"
"#,
        );
        let wide = policy.grant("wide", &paths);
        let owner = policy.grant("owner", &paths);

        // `~/.codex` is absent, and is the proper ancestor of secret `~/.codex/auth.json`.
        // Every entry kind (symlink, dir, file) at `~/.codex` is refused.
        for kind in [CreateKind::Symlink, CreateKind::Dir, CreateKind::File] {
            let err = wide
                .check_create(&home.join(".codex"), kind, false)
                .unwrap_err();
            assert_eq!(err.code, ErrorCode::Denied, "{kind:?}");
            assert!(err.message.contains(".codex/auth.json"), "{}", err.message);
        }

        // Creating a file or directory under missing `~/.codex` with create_parents=true is refused.
        let err = wide
            .check_create(
                &home.join(".codex").join("other.txt"),
                CreateKind::File,
                true,
            )
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);
        let err = wide
            .check_create(&home.join(".codex").join("sub"), CreateKind::Dir, true)
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Denied);

        // A symlink at existing `~/.config` (ancestor of `~/.config/gh`) is refused.
        assert_eq!(
            wide.check_create(&home.join(".config"), CreateKind::Symlink, false)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );
        // Creating a sibling file inside ALREADY-EXISTING `~/.config` is allowed.
        assert!(
            wide.check_create(
                &home.join(".config").join("myapp").join("settings.toml"),
                CreateKind::File,
                true,
            )
            .is_ok()
        );
        // Normal files under `~/projects` are allowed.
        assert!(
            wide.check_create(
                &home.join("projects").join("sub").join("a.txt"),
                CreateKind::File,
                true,
            )
            .is_ok()
        );
        // Admin (owner) is allowed.
        assert!(
            owner
                .check_create(&home.join(".codex"), CreateKind::Symlink, false)
                .is_ok()
        );
    }

    #[test]
    fn windows_path_validation_refuses_trailing_dot_space_and_reserved_devices_on_every_platform() {
        let check = |raw: &str, platform: Platform| {
            validate_platform_path(raw.as_bytes(), Path::new(raw), platform)
        };

        for bad in [
            r"C:\Users\me\.kube.\config",
            r"C:\Users\me\.ssh \authorized_keys",
            r"C:\Users\me\projects\file.",
            r"C:\Users\me\projects\file ",
            r"C:\Users\me\projects\...",
            r"\\?\C:\Users\me\.kube.\config",
            r"\\server\share\.ssh \id_ed25519",
            r"C:\Users\me\projects\CON",
            r"C:\Users\me\projects\nul.txt",
            r"C:\Users\me\projects\COM1.log",
            "C:\\Users\\me\\projects\\com\u{00B9}",
            r"C:\Users\me\projects\LPT9",
            "C:\\Users\\me\\projects\\lpt\u{00B3}.dat",
            r"C:\Users\me\projects\CONIN$",
            r"C:\Users\me\projects\CONOUT$",
            r"C:\Users\me\projects\aux .txt",
            r"C:\Users\me\projects\prn",
            r"C:\Users\me\projects\file.txt:stream",
        ] {
            let err = check(bad, Platform::Windows).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgs, "{bad}");
        }

        for good_windows in [
            r"C:\Users\me\.kube\config",
            r"C:\Users\me\.ssh\authorized_keys",
            r"C:\Users\me\projects\..\ok\file.txt",
            r"C:\Users\me\projects\.\file.txt",
            r"C:\Users\me\projects\console.txt",
            r"C:\Users\me\projects\COM0",
            r"\\?\C:\Users\me\projects\readme.md",
            r"\\?\UNC\tower\share\projects\readme.md",
        ] {
            assert!(
                check(good_windows, Platform::Windows).is_ok(),
                "{good_windows}"
            );
        }

        // Win32 device namespace (`\\.\...`) and non-drive/non-UNC verbatim prefixes
        // (`\\?\Volume{...}`, `\\?\GLOBALROOT\...`, `\\?\Pipe\...`) are always refused.
        for device_ns in [
            r"\\.\PhysicalDrive0",
            r"\\.\pipe\docker_engine",
            r"\\.\C:\Users\me\.ssh\id_ed25519",
            "//./NUL",
            r"\\.\COM1",
            r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\Users\me\.ssh\authorized_keys",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\Users\me\.ssh\id_ed25519",
            r"\\?\Pipe\mypipe",
            r"\\?\C:relative",
            r"\\?\UNC\tower",
            r"\\?\UNC\.\share\file",
            r"\\?\",
        ] {
            let err = check(device_ns, Platform::Windows).unwrap_err();
            assert_eq!(err.code, ErrorCode::InvalidArgs, "{device_ns}");
        }

        // Unix and macOS do not strip trailing dots/spaces or reserve DOS device names.
        for non_windows in [Platform::Unix, Platform::Mac] {
            for path in [
                "/home/me/.kube./config",
                "/home/me/.ssh /authorized_keys",
                "/home/me/projects/CON",
                "/home/me/projects/file:stream",
            ] {
                assert!(check(path, non_windows).is_ok(), "{non_windows:?} {path}");
            }
        }
    }

    #[test]
    fn windows_device_name_check_takes_names_whose_third_byte_is_inside_a_character() {
        let check =
            |raw: &str| validate_platform_path(raw.as_bytes(), Path::new(raw), Platform::Windows);
        for name in [
            "naïve & “quoted” $name %x%.txt",
            "coñ",
            "coñ1.txt",
            "lpτ1",
            "über",
            "日本語.txt",
            "Ελληνικά",
            "😀",
        ] {
            let raw = format!(r"C:\Users\me\projects\{name}");
            assert!(check(&raw).is_ok(), "{raw}");
        }
        assert!(check("C:\\Users\\me\\projects\\COM\u{00B2}.txt").is_err());
    }

    #[test]
    fn protected_filter_caches_identities_and_bounds_fs_calls_per_entry() {
        let dir = tempfile::tempdir().unwrap();
        let paths = under(dir.path());
        let home = paths.home().unwrap();
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::create_dir_all(paths.state_dir()).unwrap();

        // Populate several real secret locations on disk.
        let secret_dirs = [
            ".ssh",
            ".gnupg",
            ".aws",
            ".kube",
            ".config/gh",
            ".config/gcloud",
        ];
        for rel in secret_dirs {
            std::fs::create_dir_all(home.join(rel)).unwrap();
        }
        std::fs::write(home.join(".claude.json"), "{}").unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(home.join(".codex/auth.json"), "{}").unwrap();

        // Create 200 regular files nested 5 directories deep under ~/projects.
        let deep_root = home.join("projects/a/b/c/d");
        std::fs::create_dir_all(&deep_root).unwrap();
        let mut normal_entries = Vec::new();
        for i in 0..200 {
            let file = deep_root.join(format!("file_{i:03}.txt"));
            std::fs::write(&file, b"ok").unwrap();
            normal_entries.push(file);
        }

        let policy = policy(
            r#"
default = "owner"
[roles.wide]
allow = ["effect:read", "effect:write"]
[principals.wide]
role = "wide"
"#,
        );
        let wide = policy.grant("wide", &paths);
        let filter = wide.protected_filter();

        // Walking 200 deep entries must do O(1) filesystem calls per entry (<= 1 on Unix, <= 2 on Windows).
        let max_per_entry = if cfg!(unix) { 1 } else { 2 };
        let mut total_calls = 0usize;
        for entry in &normal_entries {
            let mut calls = 0usize;
            assert!(
                filter.blocked_counting(entry, &mut calls).is_none(),
                "{}",
                entry.display()
            );
            assert!(
                calls <= max_per_entry,
                "expected <= {max_per_entry} fs calls for {}, got {calls}",
                entry.display()
            );
            total_calls += calls;
        }
        assert!(total_calls <= normal_entries.len() * max_per_entry);

        // Every secret location and Legion's own dirs are still blocked in O(1) calls.
        for secret in [
            home.join(".ssh"),
            home.join(".gnupg"),
            home.join(".aws"),
            home.join(".kube"),
            home.join(".claude.json"),
            home.join(".codex/auth.json"),
            home.join(".config/gh"),
            home.join(".config/gcloud"),
        ] {
            let mut calls = 0usize;
            let hit = filter.blocked_counting(&secret, &mut calls);
            assert_eq!(
                hit.map(|(p, _)| p),
                Some(Place::Secret),
                "{}",
                secret.display()
            );
            assert!(calls <= max_per_entry, "{}: {calls}", secret.display());
        }
        for own in [paths.config_dir(), paths.state_dir()] {
            let mut calls = 0usize;
            assert!(filter.blocked_counting(own, &mut calls).is_some());
            assert!(calls <= max_per_entry, "{}: {calls}", own.display());
        }

        // A secret location created AFTER the grant's cache was populated is still caught by check_path.
        std::fs::write(home.join(".netrc"), "machine example").unwrap();
        assert_eq!(
            wide.check_path("~/.netrc", Access::Read).unwrap_err().code,
            ErrorCode::Denied
        );
    }

    #[test]
    fn walk_helpers_fail_closed_with_raw_path_fallback_when_resolution_fails() {
        let dir = tempfile::tempdir().unwrap();
        let paths = under(dir.path());
        let home = paths.home().unwrap();
        std::fs::create_dir_all(home.join("projects")).unwrap();
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::create_dir_all(paths.state_dir()).unwrap();

        let policy = policy(
            r#"
default = "owner"
[roles.wide]
allow = ["effect:read", "effect:write"]
[principals.wide]
role = "wide"
"#,
        );

        // 1. `blocked` fails closed when a path cannot be inspected, falling back to raw-path match first.
        let wide = policy.grant("wide", &paths);
        let filter = wide.protected_filter();
        let missing_secret = home.join(".ssh").join("id_ed25519");
        let (place, reason) = filter
            .blocked(&missing_secret)
            .expect("missing secret path must be blocked by raw fallback");
        assert_eq!(place, Place::Secret);
        assert!(reason.contains(".ssh"), "{reason}");

        let missing_normal = home.join("projects").join("vanished.txt");
        let (_, reason) = filter
            .blocked(&missing_normal)
            .expect("uninspectable path must fail closed");
        assert!(reason.contains("could not be inspected"), "{reason}");

        // 2. Unresolvable symlink loop in walk fails closed; dangling secret location (`~/.ssh`) is NOT dropped.
        #[cfg(unix)]
        {
            let loop_a = home.join("projects").join("loop_a");
            let loop_b = home.join("projects").join("loop_b");
            std::os::unix::fs::symlink(&loop_b, &loop_a).unwrap();
            std::os::unix::fs::symlink(&loop_a, &loop_b).unwrap();
            let (_, reason) = filter
                .blocked(&loop_a)
                .expect("unresolvable symlink loop must fail closed in walk");
            assert!(reason.contains("could not be resolved"), "{reason}");

            // Make `~/.ssh` itself a dangling symlink so `resolve(&full)` fails: `compute_secret_locations`
            // must NOT silently drop `~/.ssh`!
            let ssh_path = home.join(".ssh");
            std::os::unix::fs::symlink(dir.path().join("missing_ssh_target"), &ssh_path).unwrap();
            let wide2 = policy.grant("wide", &paths);
            let filter2 = wide2.protected_filter();
            let (place, reason) = filter2
                .blocked(&ssh_path)
                .expect("dangling ~/.ssh must still be blocked");
            assert_eq!(place, Place::Secret);
            assert!(reason.contains(".ssh"), "{reason}");

            // 3. Unresolvable `config_dir` (dangling symlink) must NOT be dropped by `protected_filter`:
            // raw-path matches `config_dir` directly AND other paths fail closed with a clear reason.
            let broken_dir = tempfile::tempdir().unwrap();
            let broken_paths = under(broken_dir.path());
            let broken_home = broken_paths.home().unwrap();
            std::fs::create_dir_all(broken_home.join("projects")).unwrap();
            std::fs::write(broken_home.join("projects").join("ok.txt"), b"ok").unwrap();
            std::fs::create_dir_all(broken_paths.config_dir().parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(
                broken_dir.path().join("missing_config_target"),
                broken_paths.config_dir(),
            )
            .unwrap();
            let broken_grant = policy.grant("wide", &broken_paths);
            let broken_filter = broken_grant.protected_filter();
            assert!(!broken_filter.is_empty());
            let (cfg_place, cfg_reason) = broken_filter
                .blocked(broken_paths.config_dir())
                .expect("unresolvable config_dir must still be blocked by raw path");
            assert_eq!(cfg_place, Place::Config);
            assert!(cfg_reason.contains("configuration"), "{cfg_reason}");

            let (other_place, other_reason) = broken_filter
                .blocked(&broken_home.join("projects").join("ok.txt"))
                .expect("unresolved own_dir must fail closed for walk entries");
            assert_eq!(other_place, Place::Config);
            assert!(
                other_reason.contains("could not be resolved"),
                "{other_reason}"
            );
        }
    }

    #[test]
    fn expanded_secret_locations_and_top_level_policy_secrets_are_enforced_identically() {
        let dir = tempfile::tempdir().unwrap();
        let paths = under(dir.path());
        let home = paths.home().unwrap();
        std::fs::create_dir_all(home.join("projects")).unwrap();
        std::fs::create_dir_all(home.join("extra").join("vault")).unwrap();
        std::fs::write(home.join("extra").join("vault").join("key.pem"), "SECRET").unwrap();
        std::fs::write(home.join(".npmrc"), "//registry/:_authToken=x").unwrap();
        std::fs::write(home.join(".bash_history"), "ls\n").unwrap();

        // Every newly required entry is present in SECRET_LOCATIONS.
        for required in [
            ".config/rclone",
            ".config/op",
            ".vault-token",
            ".terraform.d/credentials.tfrc.json",
            ".cargo/credentials.toml",
            ".pypirc",
            ".config/microsoft-edge",
            ".thunderbird",
            "Library/Application Support/BraveSoftware/Brave-Browser",
            "Library/Application Support/Microsoft Edge",
            "Library/Cookies",
            "Library/Containers/com.apple.Safari/Data/Library/Cookies",
            "AppData/Roaming/Microsoft/Credentials",
            "AppData/Roaming/Microsoft/Protect",
            "AppData/Local/Microsoft/Credentials",
            "AppData/Local/BraveSoftware/Brave-Browser/User Data",
        ] {
            assert!(
                SECRET_LOCATIONS.contains(&required),
                "SECRET_LOCATIONS missing {required}"
            );
        }

        // Without custom `secrets`, `.npmrc` and `.bash_history` are deliberately NOT blocked,
        // while newly added built-ins such as `.config/rclone`, `.cargo/credentials.toml`, and
        // `.vault-token` ARE blocked.
        let default_pol = policy(
            r#"
default = "owner"
[roles.wide]
allow = ["effect:read", "effect:write"]
[principals.wide]
role = "wide"
"#,
        );
        let wide_default = default_pol.grant("wide", &paths);
        assert!(wide_default.check_path("~/.npmrc", Access::Read).is_ok());
        assert!(
            wide_default
                .check_path("~/.bash_history", Access::Read)
                .is_ok()
        );
        for builtin in [
            "~/.config/rclone/rclone.conf",
            "~/.config/op/config",
            "~/.vault-token",
            "~/.terraform.d/credentials.tfrc.json",
            "~/.cargo/credentials.toml",
            "~/.pypirc",
            "~/.config/microsoft-edge/Default/Cookies",
            "~/.thunderbird/profiles.ini",
        ] {
            assert_eq!(
                wide_default
                    .check_path(builtin, Access::Read)
                    .unwrap_err()
                    .code,
                ErrorCode::Denied,
                "{builtin}"
            );
        }

        // Top-level `secrets = [...]` in policy.toml is enforced identically to built-ins across
        // check_path, check_create, protected/check_tree, protected_filter, and role opt-in.
        let custom_pol = policy(
            r#"
default = "owner"
secrets = ["~/.npmrc", "~/extra/vault", "~/missing_parent/token.txt"]

[roles.wide]
allow = ["effect:read", "effect:write"]

[roles.home_only]
allow = ["effect:read"]
paths = ["~/**"]

[roles.vault_reader]
allow = ["effect:read"]
paths = ["~/extra/vault/**"]

[principals.wide]
role = "wide"

[principals.homey]
role = "home_only"

[principals.vault]
role = "vault_reader"
"#,
        );
        let wide = custom_pol.grant("wide", &paths);
        let homey = custom_pol.grant("homey", &paths);
        let vault = custom_pol.grant("vault", &paths);
        let owner = custom_pol.grant("owner", &paths);

        assert_eq!(
            wide.check_path("~/.npmrc", Access::Read).unwrap_err().code,
            ErrorCode::Denied
        );
        assert_eq!(
            homey
                .check_path("~/extra/vault/key.pem", Access::Read)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );
        assert_eq!(
            wide.check_create(&home.join("missing_parent"), CreateKind::Symlink, false)
                .unwrap_err()
                .code,
            ErrorCode::Denied
        );
        assert_eq!(
            wide.protected(&home.join("extra").join("vault")).unwrap(),
            Some(Place::Secret)
        );
        assert_eq!(
            wide.protected_filter()
                .blocked(&home.join("extra").join("vault"))
                .map(|(p, _)| p),
            Some(Place::Secret)
        );
        assert!(
            vault
                .check_path("~/extra/vault/key.pem", Access::Read)
                .is_ok()
        );
        assert!(owner.check_path("~/.npmrc", Access::Read).is_ok());
    }

    #[test]
    fn configured_devices_authorized_keys_is_closed_to_non_admin_roles() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let ssh_dir = dir.path().join("custom-ssh");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ssh_dir).unwrap();
        let auth_keys = ssh_dir.join("authorized_keys");
        std::fs::write(&auth_keys, "").unwrap();

        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let escaped = auth_keys.display().to_string().replace('\\', "\\\\");
        std::fs::write(
            paths.config_file("node.toml"),
            format!("[devices]\nauthorized_keys = \"{escaped}\"\n"),
        )
        .unwrap();

        let pol = policy(&format!(
            r#"
default = "owner"

[roles.wide]
allow = ["effect:read", "effect:write"]

[roles.parent_scoped]
allow = ["effect:read", "effect:write"]
paths = ["{}/**"]

[principals.wide]
role = "wide"

[principals.scoped]
role = "parent_scoped"
"#,
            ssh_dir.display().to_string().replace('\\', "\\\\")
        ));
        let wide = pol.grant("wide", &paths);
        let scoped = pol.grant("scoped", &paths);
        let owner = pol.grant("owner", &paths);

        for grant in [&wide, &scoped] {
            assert_eq!(
                grant.check_path(&auth_keys, Access::Read).unwrap_err().code,
                ErrorCode::Denied
            );
            assert_eq!(
                grant
                    .check_path(&auth_keys, Access::Write)
                    .unwrap_err()
                    .code,
                ErrorCode::Denied
            );
            assert_eq!(
                grant
                    .check_create(&auth_keys, CreateKind::File, false)
                    .unwrap_err()
                    .code,
                ErrorCode::Denied
            );
            assert_eq!(
                grant.protected_filter().blocked(&auth_keys).map(|(p, _)| p),
                Some(Place::Secret)
            );
        }
        assert!(owner.check_path(&auth_keys, Access::Write).is_ok());

        // Lock and atomic-write staging siblings beside configured authorized_keys are also closed.
        let lock_sibling = ssh_dir.join(".authorized_keys.legion.lock");
        let tmp_sibling = ssh_dir.join(".authorized_keys.legion-tmp-123-0-456");
        let unrelated = ssh_dir.join("notes.txt");
        for sibling in [&lock_sibling, &tmp_sibling] {
            for grant in [&wide, &scoped] {
                assert_eq!(
                    grant.check_path(sibling, Access::Write).unwrap_err().code,
                    ErrorCode::Denied,
                    "{}",
                    sibling.display()
                );
                assert_eq!(
                    grant
                        .check_create(sibling, CreateKind::File, false)
                        .unwrap_err()
                        .code,
                    ErrorCode::Denied,
                    "{}",
                    sibling.display()
                );
                assert_eq!(
                    grant.protected_filter().blocked(sibling).map(|(p, _)| p),
                    Some(Place::Secret),
                    "{}",
                    sibling.display()
                );
            }
            assert!(owner.check_path(sibling, Access::Write).is_ok());
        }
        assert!(scoped.check_path(&unrelated, Access::Write).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_authorized_keys_target_and_siblings_are_closed_to_non_admin_roles() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let dotfiles = home.join("dotfiles");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();

        let target_keys = dotfiles.join("authorized_keys");
        std::fs::write(&target_keys, "# existing\n").unwrap();
        symlink(&target_keys, home.join(".ssh").join("authorized_keys")).unwrap();

        let paths = Paths::under(dir.path().join("legion")).with_home(&home);
        let pol = policy(
            r#"
default = "owner"

[roles.home_writer]
allow = ["effect:read", "effect:write"]
paths = ["~/**"]

[principals.helper]
role = "home_writer"
"#,
        );
        let helper = pol.grant("helper", &paths);
        let owner = pol.grant("owner", &paths);

        let lock_sibling = dotfiles.join(".authorized_keys.legion.lock");
        let tmp_sibling = dotfiles.join(".authorized_keys.legion-tmp-99-1-12345");
        let other_dotfile = dotfiles.join("gitconfig");

        for protected_path in [&target_keys, &lock_sibling, &tmp_sibling] {
            assert_eq!(
                helper
                    .check_path(protected_path, Access::Read)
                    .unwrap_err()
                    .code,
                ErrorCode::Denied,
                "read {}",
                protected_path.display()
            );
            assert_eq!(
                helper
                    .check_path(protected_path, Access::Write)
                    .unwrap_err()
                    .code,
                ErrorCode::Denied,
                "write {}",
                protected_path.display()
            );
            assert_eq!(
                helper
                    .check_create(protected_path, CreateKind::File, false)
                    .unwrap_err()
                    .code,
                ErrorCode::Denied,
                "create {}",
                protected_path.display()
            );
            assert_eq!(
                helper
                    .protected_filter()
                    .blocked(protected_path)
                    .map(|(p, _)| p),
                Some(Place::Secret),
                "walk {}",
                protected_path.display()
            );
            assert!(owner.check_path(protected_path, Access::Write).is_ok());
        }
        // Unrelated files in the same dotfiles directory remain writable by home_writer.
        assert!(helper.check_path(&other_dotfile, Access::Write).is_ok());
    }

    #[test]
    fn policy_validates_device_principal_ownership_markers() {
        let valid = policy(
            r#"
[roles.observer]
allow = ["effect:read"]

[principals."device:phone"]
role = "observer"
device = "0123456789abcdef0123456789abcdef"

[principals."device:legacy"]
role = "observer"
"#,
        );
        assert_eq!(
            valid.device_owner("device:phone"),
            Some("0123456789abcdef0123456789abcdef")
        );
        assert_eq!(valid.device_owner("device:legacy"), None);
        assert_eq!(
            valid.unmarked_device_principals(),
            vec!["device:legacy".to_owned()]
        );

        let non_device_marker = parse::<Policy>(
            Path::new("policy.toml"),
            br#"
[roles.observer]
allow = ["effect:read"]

[principals.tablet]
role = "observer"
device = "0123456789abcdef0123456789abcdef"
"#,
        );
        assert!(
            non_device_marker.is_err(),
            "device marker must be rejected on non-device:* principals"
        );

        let bad_hex = parse::<Policy>(
            Path::new("policy.toml"),
            br#"
[roles.observer]
allow = ["effect:read"]

[principals."device:phone"]
role = "observer"
device = "not-a-hex-id"
"#,
        );
        assert!(bad_hex.is_err(), "non-hex device marker must be rejected");

        let duplicate_owner = parse::<Policy>(
            Path::new("policy.toml"),
            br#"
[roles.observer]
allow = ["effect:read"]

[principals."device:a"]
role = "observer"
device = "0123456789abcdef0123456789abcdef"

[principals."device:b"]
role = "observer"
device = "0123456789abcdef0123456789abcdef"
"#,
        );
        assert!(
            duplicate_owner.is_err(),
            "two principals claiming the same pairing id must be rejected"
        );
    }

    #[test]
    fn validate_platform_path_rules_for_content_special_filenames() {
        // Filenames valid on both Unix and Windows.
        for name in [
            "100%.txt",
            "a%41.txt",
            "hash#1.txt",
            "hello world.txt",
            "café 日本.txt",
        ] {
            let unix = format!("/home/me/projects/special/{name}");
            assert!(
                validate_platform_path(unix.as_bytes(), Path::new(&unix), Platform::Unix).is_ok(),
                "unix should accept {name}"
            );
            let win = format!(r"C:\Users\me\projects\special\{name}");
            assert!(
                validate_platform_path(win.as_bytes(), Path::new(&win), Platform::Windows).is_ok(),
                "windows should accept {name}"
            );
        }

        // Names accepted on Unix but refused with InvalidArgs on Windows.
        for name in [
            "trailing.",
            "trailing ",
            "CON.txt",
            "NUL",
            "file.txt:stream",
        ] {
            let unix = format!("/home/me/projects/special/{name}");
            assert!(
                validate_platform_path(unix.as_bytes(), Path::new(&unix), Platform::Unix).is_ok(),
                "unix should accept {name}"
            );
            let win = format!(r"C:\Users\me\projects\special\{name}");
            let err = validate_platform_path(win.as_bytes(), Path::new(&win), Platform::Windows)
                .unwrap_err();
            assert_eq!(
                err.code,
                ErrorCode::InvalidArgs,
                "windows must reject {name} with InvalidArgs: {err:?}"
            );
        }
    }
}
