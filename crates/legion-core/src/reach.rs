//! `reach.toml`: the services this machine offers by name, and who may reach them.
//!
//! An entry that says something wrong offers or grants nothing, and the others stay. Anything wrong
//! outside the entries, and a file that does not parse, means no service and no grant at all. The
//! owner needs no grant, so he can still come in and repair it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;

use jiff::Timestamp;
use legion_proto::{ErrorBody, ErrorCode};
use legion_wire::PeerKey;
use legion_wire::pipe::Target;
use serde::Deserialize;
use toml_edit::{TableLike, Value};

use crate::config::{ConfigStore, Document, parse};
use crate::peers::edit::{self, Entries};
use crate::peers::{PeerBook, files};
use crate::policy::{NOBODY, Principal};

/// The most the file may hold.
const MOST: u64 = 4 * 1024 * 1024;

/// How a service is spoken to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceKind {
    /// Bytes.
    Tcp,
    /// Web pages, which the web front can serve under a name of their own.
    Http,
    /// Packets.
    Udp,
}

impl ServiceKind {
    /// The kind as the file spells it.
    pub fn as_str(self) -> &'static str {
        match self {
            ServiceKind::Tcp => "tcp",
            ServiceKind::Http => "http",
            ServiceKind::Udp => "udp",
        }
    }
}

/// Something on this machine, under a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Service {
    /// Its name.
    pub name: String,
    /// Where it is.
    pub target: Target,
    /// How it is spoken to.
    pub kind: ServiceKind,
    /// The host name it wants to be called by, if it is a web page.
    pub host: Option<String>,
}

/// Who may reach a service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceGrant {
    /// Who.
    pub principal: String,
    /// Which.
    pub service: String,
    /// Until when.
    pub until: Option<Timestamp>,
    /// The machines or devices this was asked from, none for this machine itself.
    pub by: Vec<PeerKey>,
}

/// What [`Reach::allows`] lets through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allowed {
    /// What is dialled.
    pub dial: Target,
    /// The service it belongs to.
    pub service: Option<String>,
    /// The host name that service wants to be called by.
    pub host: Option<String>,
}

/// The whole file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Reach {
    /// What there is.
    pub services: Vec<Service>,
    /// Who may reach it. The owner needs none of these.
    pub grants: Vec<ServiceGrant>,
}

/// The file as it is written.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Written {
    version: Option<u32>,
    #[serde(default)]
    service: Vec<toml::Table>,
    #[serde(default)]
    grant: Vec<toml::Table>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenService {
    name: String,
    target: String,
    kind: ServiceKind,
    host: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WrittenGrant {
    principal: Principal,
    service: String,
    until: Option<toml::Value>,
    #[serde(default)]
    by: Vec<PeerKey>,
}

/// What the file says, entry by entry.
#[derive(Debug, Default, Deserialize)]
#[serde(try_from = "Written")]
struct File {
    services: Entries<Service>,
    grants: Entries<ServiceGrant>,
}

impl TryFrom<Written> for File {
    type Error = String;

    fn try_from(written: Written) -> Result<File, String> {
        version_ok(written.version)?;
        let file = <File as Document>::FILE;
        let mut services = Entries::read(
            file,
            "service",
            "a service is not offered",
            written.service,
            service,
        );
        services.only_once(
            |service| service.name.clone(),
            |service| {
                format!(
                    "{file}: no service {} is offered, because several have this name.",
                    service.name
                )
            },
        );
        let grants = Entries::read(file, "grant", "a grant gives nothing", written.grant, grant);
        Ok(File { services, grants })
    }
}

impl Document for File {
    const FILE: &'static str = "reach.toml";
    // It grants nothing.
    const EMPTY_IS_DEFAULT: bool = true;
}

/// Whether this version knows how to read a file that says this of itself.
pub(crate) fn version_ok(version: Option<u32>) -> Result<(), String> {
    match version {
        None | Some(1) => Ok(()),
        Some(version) => Err(format!(
            "it has version = {version}, and this legion knows only version 1"
        )),
    }
}

fn service(written: WrittenService) -> Result<Service, String> {
    if !edit::name_ok(&written.name) {
        return Err(format!(
            "{:?} cannot be the name of a service",
            written.name
        ));
    }
    let host = written.host;
    if host.is_some() && written.kind != ServiceKind::Http {
        return Err("only a service of the kind http has a host".to_owned());
    }
    if host
        .as_ref()
        .is_some_and(|host| host.is_empty() || !host.bytes().all(|byte| byte.is_ascii_graphic()))
    {
        return Err("host is no name of a host".to_owned());
    }
    Ok(Service {
        target: target(&written.target, written.kind)?,
        name: written.name,
        kind: written.kind,
        host,
    })
}

fn grant(written: WrittenGrant) -> Result<ServiceGrant, String> {
    let until = written.until.as_ref();
    Ok(ServiceGrant {
        principal: written.principal.as_str().to_owned(),
        service: written.service,
        until: until.map(|value| edit::time("until", value)).transpose()?,
        by: edit::by(written.by)?,
    })
}

/// Reads where a service is: `127.0.0.1:3000`, `[::1]:3000`, `unix:/run/notes.sock`, `pipe:notes`.
fn target(text: &str, kind: ServiceKind) -> Result<Target, String> {
    let wrong = || {
        format!(
            "target = {text:?} is not an address with a port, unix: with a path, or pipe: with a name"
        )
    };
    if text.chars().any(char::is_control) {
        return Err(wrong());
    }
    let local = if let Some(path) = text.strip_prefix("unix:") {
        path.starts_with('/')
            .then(|| Target::Unix(path.to_owned()))
            .ok_or_else(wrong)?
    } else if let Some(name) = text.strip_prefix("pipe:") {
        // A name on this machine, and no way to a pipe on another one.
        (!name.is_empty() && !name.contains(['\\', '/']))
            .then(|| Target::Pipe(name.to_owned()))
            .ok_or_else(wrong)?
    } else {
        let (host, port) = text.rsplit_once(':').ok_or_else(wrong)?;
        let port: u16 = port.parse().map_err(|_| wrong())?;
        let bare = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'));
        let host = match bare {
            Some(address) => address
                .parse::<Ipv6Addr>()
                .map_err(|_| wrong())?
                .to_string(),
            None if host.is_empty() || host.contains([':', '/', '[', ']', '@']) => {
                return Err(wrong());
            }
            None if host.contains(char::is_whitespace) => return Err(wrong()),
            None => host.to_owned(),
        };
        if port == 0 {
            return Err(wrong());
        }
        if let Some(why) = host.parse().ok().and_then(never_dialled) {
            return Err(format!(
                "target = {text:?} leads to {why}, which nobody may reach"
            ));
        }
        return Ok(match kind {
            ServiceKind::Udp => Target::Udp { host, port },
            ServiceKind::Tcp | ServiceKind::Http => Target::Tcp { host, port },
        });
    };
    if kind == ServiceKind::Udp {
        return Err("a service of the kind udp needs an address with a port".to_owned());
    }
    Ok(local)
}

/// The text for a target, as [`target`] reads it. `None` for one that can be no service.
fn target_text(target: &Target) -> Option<String> {
    Some(match target {
        Target::Tcp { host, port } | Target::Udp { host, port } => {
            if host.contains(':') {
                format!("[{host}]:{port}")
            } else {
                format!("{host}:{port}")
            }
        }
        Target::Unix(path) => format!("unix:{path}"),
        Target::Pipe(name) => format!("pipe:{name}"),
        Target::Service(_) | Target::Sshd | Target::Accepted { .. } => return None,
    })
}

/// What stands behind an address that nobody may reach through this machine, the owner neither, in
/// words such as "the network of one link". `None` for every other one.
///
/// Such an address leads to what has no login because only its neighbours can reach it, as the
/// service of a cloud that hands out the rights of the machine. Whoever dials asks here for each
/// address that a name has led to.
pub fn never_dialled(address: IpAddr) -> Option<&'static str> {
    /// Where one cloud keeps that service under IPv6.
    const CLOUD: Ipv6Addr = Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254);
    match address.to_canonical() {
        address if address.is_unspecified() => Some("no address at all"),
        address if address.is_multicast() => Some("many machines at once"),
        IpAddr::V4(Ipv4Addr::BROADCAST) => Some("many machines at once"),
        // All of 0.0.0.0/8 is this machine by one name or another, and none of them is an address.
        IpAddr::V4(address) if address.octets()[0] == 0 => Some("no address at all"),
        IpAddr::V4(address) if address.is_link_local() => Some("the network of one link"),
        IpAddr::V6(address) if address.is_unicast_link_local() => Some("the network of one link"),
        IpAddr::V6(CLOUD) => Some("the service of a cloud"),
        // IPv4 in the oldest form, which to_canonical does not see.
        IpAddr::V6(address) => {
            let old = address.to_ipv4().filter(|_| !address.is_loopback());
            old.and_then(|old| never_dialled(old.into()))
        }
        IpAddr::V4(_) => None,
    }
}

impl Reach {
    /// Reads the file. Entries that say something wrong are left out; see
    /// [`problems`](Reach::problems).
    pub fn load(store: &ConfigStore) -> Result<Reach, ErrorBody> {
        files::small_enough(&place(store), MOST)?;
        let file = store.get::<File>()?;
        Ok(file.reach())
    }

    /// What is wrong with the file, in sentences for `meta.doctor`. Whatever it names gives less
    /// than it seems to.
    pub fn problems(store: &ConfigStore) -> Vec<String> {
        let file = match files::small_enough(&place(store), MOST).and_then(|()| store.get::<File>())
        {
            Ok(file) => file,
            Err(error) => {
                return vec![format!(
                    "No service of this machine can be reached by anybody but its owner: {}",
                    error.message
                )];
            }
        };
        let mut problems = file.services.bad.clone();
        problems.extend(file.grants.bad.iter().cloned());
        let reach = file.reach();
        for grant in &reach.grants {
            if reach.service(&grant.service).is_none() {
                problems.push(format!(
                    "reach.toml: {} may reach the service {:?}, and there is none of that name.",
                    grant.principal, grant.service
                ));
            }
        }
        problems
    }

    /// Changes the file under its lock, from what is on disk then, and keeps its comments. Entries
    /// that could not be read stay as they are.
    pub fn edit<T>(
        store: &ConfigStore,
        change: impl FnOnce(&mut Reach) -> Result<T, ErrorBody>,
    ) -> Result<T, ErrorBody> {
        let path = place(store);
        files::locked(&files::lock_beside(&path), || {
            let (text, old) = files::read_text::<File>(&path, MOST, "version = 1\n")?;
            let mut new = old.reach();
            let done = change(&mut new)?;
            if new == old.reach() {
                return Ok(done);
            }
            let mut doc = edit::document(&text)?;
            edit::bring_in(
                &mut doc,
                "service",
                &old.services.good,
                &new.services,
                |one, other| one.name == other.name,
                write_service,
            );
            edit::bring_in(
                &mut doc,
                "grant",
                &old.grants.good,
                &new.grants,
                |one, other| one.principal == other.principal && one.service == other.service,
                write_grant,
            );
            let text = doc.to_string();
            let again = parse::<File>(&path, text.as_bytes())?;
            if !edit::alike(&again.services.all(), &new.services)
                || !edit::alike(&again.grants.all(), &new.grants)
            {
                return Err(files::not_sayable(
                    &path,
                    again.services.bad.iter().chain(&again.grants.bad),
                    old.services.bad.iter().chain(&old.grants.bad),
                ));
            }
            files::write(&path, text.as_bytes())?;
            Ok(done)
        })
    }

    /// Takes the grants out of the file whose time is over, and those that a key has made which was
    /// stolen, and gives them back. So a clock that goes back does not revive one.
    pub fn drop_ended(
        store: &ConfigStore,
        book: &PeerBook,
        now: Timestamp,
    ) -> Result<Vec<ServiceGrant>, ErrorBody> {
        let ended = |grant: &ServiceGrant| !grant.lasts(now) || book.stolen(&grant.by);
        // Asked often, and hardly ever is there anything to do.
        if !Reach::load(store)?.grants.iter().any(ended) {
            return Ok(Vec::new());
        }
        Reach::edit(store, |reach| {
            Ok(reach.grants.extract_if(.., |grant| ended(grant)).collect())
        })
    }

    /// The service with this name.
    pub fn service(&self, name: &str) -> Option<&Service> {
        self.services.iter().find(|service| service.name == name)
    }

    /// The services that `principal` has been granted and may still reach.
    ///
    /// For whoever dials: the address of a service can be a name, which [`allows`](Reach::allows)
    /// cannot look up. He looks it up for each of these in the same way as the name he was asked
    /// for, and compares the addresses.
    pub fn granted<'a>(
        &'a self,
        principal: &'a str,
        now: Timestamp,
    ) -> impl Iterator<Item = &'a Service> {
        self.services.iter().filter(move |service| {
            principal != NOBODY
                && self.grants.iter().any(|grant| {
                    grant.principal == principal
                        && grant.service == service.name
                        && grant.lasts(now)
                })
        })
    }

    /// Whether `principal` may reach `target`, and where that is. `owner` says whether its role is
    /// the one of the owner.
    ///
    /// Anybody but the owner reaches a service he was granted, by its name or by exactly its address
    /// and port, and nothing else. Only addresses are compared. So a name has to be looked up before
    /// this is asked, and then asked for each address it has led to.
    pub fn allows(
        &self,
        principal: &str,
        owner: bool,
        target: &Target,
        now: Timestamp,
    ) -> Result<Allowed, ErrorBody> {
        if principal == NOBODY {
            return Err(refused(principal));
        }
        if let Target::Tcp { host, .. } | Target::Udp { host, .. } = target
            && let Some(why) = host.parse().ok().and_then(never_dialled)
        {
            return Err(ErrorBody::new(
                ErrorCode::Denied,
                format!("{host} is {why}, which nobody may reach through this machine."),
            ));
        }
        let to = |service: &Service, dial: &Target| Allowed {
            dial: dial.clone(),
            service: Some(service.name.clone()),
            host: service.host.clone(),
        };
        match target {
            Target::Service(name) => {
                if let Some(service) = self.granted(principal, now).find(|one| one.name == *name) {
                    return Ok(to(service, &service.target));
                }
                if !owner {
                    // The same answer as for one that is not there, which is nobody's business.
                    return Err(refused(principal));
                }
                let service = self.service(name).ok_or_else(|| {
                    ErrorBody::new(
                        ErrorCode::NotFound,
                        format!("This machine offers no service {name:?}."),
                    )
                    .with_hint("`legion net.services` lists those it offers.")
                })?;
                Ok(to(service, &service.target))
            }
            // Which stream a connection belongs to is known only where it was reported.
            Target::Accepted { .. } => Err(refused(principal)),
            _ if owner => Ok(Allowed {
                dial: target.clone(),
                service: None,
                host: None,
            }),
            Target::Tcp { .. } | Target::Udp { .. } => self
                .granted(principal, now)
                .find(|service| same_address(&service.target, target))
                .map(|service| to(service, target))
                .ok_or_else(|| refused(principal)),
            Target::Unix(_) | Target::Pipe(_) | Target::Sshd => Err(refused(principal)),
        }
    }
}

impl ServiceGrant {
    /// Whether its time has not passed.
    fn lasts(&self, now: Timestamp) -> bool {
        self.until.is_none_or(|until| now < until)
    }
}

impl File {
    fn reach(&self) -> Reach {
        Reach {
            services: self.services.all(),
            grants: self.grants.all(),
        }
    }
}

fn place(store: &ConfigStore) -> PathBuf {
    store.path_of::<File>()
}

fn refused(principal: &str) -> ErrorBody {
    ErrorBody::new(
        ErrorCode::Denied,
        format!("{principal} may not reach this on this machine."),
    )
    .with_hint("The owner of the machine can offer it as a service with `legion service add`, and grant it with `legion service allow`.")
}

/// Whether both are the same address, port and protocol. A name is the same as nothing.
fn same_address(one: &Target, other: &Target) -> bool {
    let address = |host: &str| host.parse::<IpAddr>().ok().map(|host| host.to_canonical());
    match (one, other) {
        (
            Target::Tcp { host, port },
            Target::Tcp {
                host: other,
                port: same,
            },
        )
        | (
            Target::Udp { host, port },
            Target::Udp {
                host: other,
                port: same,
            },
        ) => port == same && address(host).is_some_and(|host| address(other) == Some(host)),
        _ => false,
    }
}

fn write_service(service: &Service, table: &mut dyn TableLike) {
    edit::set(table, "name", Some(service.name.as_str().into()));
    edit::set(
        table,
        "target",
        target_text(&service.target).map(Value::from),
    );
    edit::set(table, "kind", Some(service.kind.as_str().into()));
    edit::set(table, "host", service.host.as_deref().map(Value::from));
}

fn write_grant(grant: &ServiceGrant, table: &mut dyn TableLike) {
    edit::set(table, "principal", Some(grant.principal.as_str().into()));
    edit::set(table, "service", Some(grant.service.as_str().into()));
    let until = grant.until.map(|until| Value::from(until.to_string()));
    edit::set(table, "until", until);
    let by = (!grant.by.is_empty()).then(|| edit::texts(&grant.by));
    edit::set(table, "by", by);
}
