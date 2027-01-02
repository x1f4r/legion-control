//! Version 0.2.1 still reads what this one writes.
//!
//! Machines are updated one after the other, and one can go back to the version before. 0.2.1 refuses
//! each of these files as a whole if it holds a field that it does not know, and a node that cannot
//! read its policy or its fleet answers nobody. So the files are written here by the tools that write
//! them, with everything they can hold, and read by what stood in 0.2.1. These structs are a copy of
//! that version and never change; what is new belongs into a file of its own.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;

use legion_core::config::{InsertNodeName, NodeName, insert_node_name, parse_toml_bytes};
use legion_core::{Call, Door, Node, Paths, Registry};
use legion_net::Fleet;
use legion_tools::device::registry::{
    DEVICES_VERSION, DeviceTombstone, DevicesFile, FleetDevice, PairedBy, lock_config,
    save_devices_locked, upsert_device_principal_locked,
};
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::{Value, json};

/// The files as 0.2.1 has them. `dead_code`: that a field is known is all that counts.
#[allow(dead_code)]
mod old {
    use super::*;

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Policy {
        #[serde(default)]
        pub default: Option<String>,
        #[serde(default)]
        pub secrets: Vec<String>,
        #[serde(default)]
        pub principals: BTreeMap<String, PrincipalEntry>,
        #[serde(default)]
        pub roles: BTreeMap<String, Role>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct PrincipalEntry {
        pub role: String,
        #[serde(default)]
        pub device: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Role {
        #[serde(default)]
        pub allow: Vec<Rule>,
        #[serde(default)]
        pub deny: Vec<Rule>,
        #[serde(default)]
        pub paths: Option<Vec<String>>,
        #[serde(default)]
        pub delegate: bool,
    }

    #[derive(Deserialize)]
    #[serde(try_from = "String")]
    pub struct Rule(String);

    impl TryFrom<String> for Rule {
        type Error = String;

        fn try_from(text: String) -> Result<Rule, String> {
            let known = match text.strip_prefix("effect:") {
                Some(effect) => {
                    ["read", "write", "exec", "destroy", "power", "admin"].contains(&effect)
                }
                None => {
                    !text.is_empty()
                        && text.chars().all(|c| {
                            c.is_ascii_lowercase() || c.is_ascii_digit() || "._-*?".contains(c)
                        })
                }
            };
            known.then(|| Rule(text.clone())).ok_or(text)
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct FleetFile {
        #[serde(default)]
        pub machines: BTreeMap<String, MachineEntry>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct MachineEntry {
        #[serde(default)]
        pub ssh: Option<String>,
        #[serde(default)]
        pub command: Option<Vec<String>>,
        #[serde(default)]
        pub program: Option<String>,
        #[serde(default)]
        pub os: Option<RemoteOs>,
        #[serde(default)]
        pub systems: Option<Vec<SystemEntry>>,
        #[serde(default)]
        pub via: Option<String>,
        #[serde(default)]
        pub mac: Option<String>,
        #[serde(default)]
        pub wake_via: Vec<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct SystemEntry {
        pub name: String,
        #[serde(default)]
        pub ssh: Option<String>,
        #[serde(default)]
        pub command: Option<Vec<String>>,
        #[serde(default)]
        pub program: Option<String>,
        #[serde(default)]
        pub os: Option<RemoteOs>,
    }

    #[derive(Debug, PartialEq, Eq, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum RemoteOs {
        Unix,
        Windows,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct NodeFile {
        #[serde(default)]
        pub name: Option<String>,
        #[serde(default)]
        pub svc: Option<IgnoredAny>,
        #[serde(default)]
        pub serve: Option<IgnoredAny>,
        #[serde(default)]
        pub devices: Option<IgnoredAny>,
        #[serde(default)]
        pub system: Option<String>,
        #[serde(default)]
        pub busy: Option<IgnoredAny>,
        #[serde(default)]
        pub power: Option<IgnoredAny>,
        #[serde(default)]
        pub boot: BTreeMap<String, IgnoredAny>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct DevicesFile {
        pub version: u32,
        #[serde(default)]
        pub devices: BTreeMap<String, FleetDevice>,
        #[serde(default)]
        pub removed: BTreeMap<String, DeviceTombstone>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct PairedBy {
        pub principal: String,
        #[serde(default)]
        pub device: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct FleetDevice {
        pub name: String,
        pub public_key: String,
        pub principal: String,
        #[serde(default)]
        pub role: Option<String>,
        pub paired_at: String,
        pub paired_on: String,
        #[serde(default)]
        pub paired_by: Option<PairedBy>,
        #[serde(default)]
        pub confirmed_by: Option<String>,
        #[serde(default)]
        pub confirmed_at: Option<String>,
        pub updated_at: String,
        pub updated_on: String,
        #[serde(default)]
        pub name_updated_at: Option<String>,
        #[serde(default)]
        pub name_updated_on: Option<String>,
        #[serde(default)]
        pub role_updated_at: Option<String>,
        #[serde(default)]
        pub role_updated_on: Option<String>,
        #[serde(default)]
        pub conflict: bool,
        #[serde(default)]
        pub role_conflict: bool,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct DeviceTombstone {
        pub name: String,
        pub principal: String,
        #[serde(default)]
        pub fingerprint: Option<String>,
        #[serde(default)]
        pub paired_at: Option<String>,
        #[serde(default)]
        pub paired_on: Option<String>,
        #[serde(default)]
        pub paired_by: Option<PairedBy>,
        #[serde(default)]
        pub removed_by: Option<PairedBy>,
        pub removed_at: String,
        pub removed_on: String,
    }
}

struct Machine {
    _home: tempfile::TempDir,
    paths: Paths,
    node: Node,
}

impl Machine {
    fn new() -> Machine {
        let home = tempfile::tempdir().unwrap();
        let paths = Paths::under(home.path());
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        let mut registry = Registry::new();
        legion_tools::register_all(&mut registry);
        legion_net::register(&mut registry, Fleet::new(&paths));
        Machine {
            node: Node::new(paths.clone(), registry),
            paths,
            _home: home,
        }
    }

    async fn call(&self, tool: &str, args: Value) -> Value {
        let call = Call::new(Door::Cli, tool, args);
        self.node.call(call).await.expect("a tool that works")
    }

    fn text(&self, file: &str) -> String {
        std::fs::read_to_string(self.paths.config_file(file)).unwrap()
    }

    /// The file as 0.2.1 reads it.
    fn read<T: DeserializeOwned>(&self, file: &str) -> T {
        let text = self.text(file);
        let read = parse_toml_bytes::<T>(text.as_bytes());
        read.unwrap_or_else(|(why, line)| {
            panic!("0.2.1 cannot read {file}: {why}, line {line:?}:\n{text}")
        })
    }
}

#[tokio::test]
async fn a_node_of_version_0_2_1_reads_the_names_and_the_policy_of_a_new_one() {
    let tower = Machine::new();
    tower.call("meta.init", json!({"name": "tower"})).await;
    let node: old::NodeFile = tower.read("node.toml");
    assert_eq!(node.name.as_deref(), Some("tower"));
    let policy: old::Policy = tower.read("policy.toml");
    assert!(policy.roles.len() >= 3, "the starter roles");

    // A phone that is paired gets a principal of its own.
    let phone = "0123456789abcdef0123456789abcdef";
    {
        let _lock = lock_config(&tower.paths).unwrap();
        upsert_device_principal_locked(&tower.paths, "device:phone", "observer", phone).unwrap();
    }
    let policy: old::Policy = tower.read("policy.toml");
    let entry = &policy.principals["device:phone"];
    assert_eq!(
        (entry.role.as_str(), entry.device.as_deref()),
        ("observer", Some(phone))
    );

    // And what `fleet.sync` and the installation over ssh write into a node.toml that is there.
    let name = NodeName::try_from("nas".to_owned()).unwrap();
    let path = tower.paths.config_file("node.toml");
    for before in [None, Some(&b"# mine\nsystem = \"linux\"\n"[..])] {
        let InsertNodeName::Write(text) = insert_node_name(before, &path, &name).unwrap() else {
            panic!("there is no name in it yet");
        };
        std::fs::write(&path, text).unwrap();
        let node: old::NodeFile = tower.read("node.toml");
        assert_eq!(node.name.as_deref(), Some("nas"));
    }
}

#[tokio::test]
async fn a_node_of_version_0_2_1_reads_the_fleet_of_a_new_one() {
    let tower = Machine::new();
    for machine in [
        json!({"name": "pi", "ssh": "me@pi.example", "program": "/usr/local/bin/legion", "os": "unix"}),
        json!({"name": "shed", "command": ["ssh", "shed.example", "legion", "rpc"]}),
        json!({
            "name": "studio",
            "systems": [
                {"name": "linux", "ssh": "studio.example", "os": "unix"},
                {"name": "windows", "ssh": "studio-win.example", "os": "windows", "program": "legion.exe"},
            ],
            "mac": "02:00:00:00:00:01",
            "wake_via": ["pi"],
        }),
        json!({"name": "old-box", "via": "pi"}),
        json!({"name": "tv", "ssh": "tv.example"}),
    ] {
        tower.call("fleet.add", machine).await;
    }
    tower.call("fleet.remove", json!({"name": "tv"})).await;

    let fleet: old::FleetFile = tower.read("fleet.toml");
    let names: Vec<&str> = fleet.machines.keys().map(String::as_str).collect();
    assert_eq!(names, ["old-box", "pi", "shed", "studio"]);
    let pi = &fleet.machines["pi"];
    assert_eq!(pi.ssh.as_deref(), Some("me@pi.example"));
    assert_eq!(pi.os, Some(old::RemoteOs::Unix));
    assert_eq!(fleet.machines["old-box"].via.as_deref(), Some("pi"));
    let studio = &fleet.machines["studio"];
    assert_eq!(studio.mac.as_deref(), Some("02:00:00:00:00:01"));
    assert_eq!(studio.wake_via, ["pi"]);
    let systems = studio.systems.as_ref().unwrap();
    assert_eq!(systems[1].os, Some(old::RemoteOs::Windows));
}

#[test]
fn a_node_of_version_0_2_1_reads_the_devices_of_a_new_one() {
    let tower = Machine::new();
    let at = "2027-01-01T12:00:00.000000001Z".to_owned();
    let on = "tower".to_owned();
    let by = || {
        Some(PairedBy {
            principal: "owner".to_owned(),
            device: Some("e".repeat(32)),
        })
    };
    // Every field stands here by its name, so whoever adds one has to come by and decide whether
    // 0.2.1 may see it.
    let phone = FleetDevice {
        name: "phone".to_owned(),
        public_key:
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f"
                .to_owned(),
        principal: "device:phone".to_owned(),
        role: Some("observer".to_owned()),
        paired_at: at.clone(),
        paired_on: on.clone(),
        paired_by: by(),
        confirmed_by: Some("owner".to_owned()),
        confirmed_at: Some(at.clone()),
        updated_at: at.clone(),
        updated_on: on.clone(),
        name_updated_at: at.clone(),
        name_updated_on: on.clone(),
        role_updated_at: at.clone(),
        role_updated_on: on.clone(),
        conflict: false,
        role_conflict: true,
    };
    let conflict = FleetDevice {
        name: "tablet".to_owned(),
        confirmed_by: None,
        confirmed_at: None,
        conflict: true,
        ..phone.clone()
    };
    let gone = DeviceTombstone {
        name: "old-phone".to_owned(),
        principal: "device:old-phone".to_owned(),
        fingerprint: Some("SHA256:AAAA".to_owned()),
        paired_at: Some(at.clone()),
        paired_on: Some(on.clone()),
        paired_by: by(),
        removed_by: by(),
        removed_at: at,
        removed_on: on,
    };
    let devices = DevicesFile {
        version: DEVICES_VERSION,
        devices: [("a".repeat(32), phone), ("b".repeat(32), conflict)].into(),
        removed: [("c".repeat(32), gone)].into(),
    };
    {
        let _lock = lock_config(&tower.paths).unwrap();
        save_devices_locked(&tower.paths, &devices).unwrap();
    }

    let read: old::DevicesFile = tower.read("devices.toml");
    assert_eq!(read.version, 1);
    let phone = &read.devices[&"a".repeat(32)];
    assert_eq!(phone.role.as_deref(), Some("observer"));
    assert!(phone.role_conflict && phone.paired_by.as_ref().unwrap().device.is_some());
    assert!(read.devices[&"b".repeat(32)].conflict);
    assert!(read.removed[&"c".repeat(32)].removed_by.is_some());
}

/// Without this the tests above could pass because nothing is refused at all.
#[test]
fn version_0_2_1_refuses_what_it_does_not_know() {
    let refuses = |ok: bool| assert!(!ok, "a field that 0.2.1 does not know was read");
    refuses(parse_toml_bytes::<old::NodeFile>(b"name = \"pi\"\nmesh = true\n").is_ok());
    refuses(parse_toml_bytes::<old::FleetFile>(b"[machines.pi]\nkey = \"00\"\n").is_ok());
    refuses(parse_toml_bytes::<old::Policy>(b"[roles.a]\nallow = [\"effect:reach\"]\n").is_ok());
    refuses(parse_toml_bytes::<old::DevicesFile>(b"version = 1\nmesh = 1\n").is_ok());
}
