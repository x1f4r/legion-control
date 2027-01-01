use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// What a tool can do to the machine, which is what policy rules and MCP annotations are written
/// against: a role can allow every `read` tool without naming them, including ones added later.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Looks without changing anything.
    Read,
    /// Changes files or configuration.
    Write,
    /// Runs a program.
    Exec,
    /// Removes or overwrites something that cannot be had back.
    Destroy,
    /// Sleeps, restarts or powers off a machine.
    Power,
    /// Changes Legion itself: its tools, its policy, its fleet.
    Admin,
    /// An effect this version has no name for, which a tool of a newer version can have.
    ///
    /// It sorts after the others because nothing is known about how far it reaches, and no rule
    /// allows it. Only [`Effect::from_wire`] makes it: a policy, an extension or an argument that
    /// names an effect wrongly is a mistake, and is still refused as one.
    #[serde(skip_deserializing)]
    Unknown,
}

impl Effect {
    /// Every effect this version knows, from the mildest to the widest.
    pub const ALL: [Effect; 6] = [
        Effect::Read,
        Effect::Write,
        Effect::Exec,
        Effect::Destroy,
        Effect::Power,
        Effect::Admin,
    ];

    /// The effect as policy files and the wire spell it.
    pub fn as_str(self) -> &'static str {
        match self {
            Effect::Read => "read",
            Effect::Write => "write",
            Effect::Exec => "exec",
            Effect::Destroy => "destroy",
            Effect::Power => "power",
            Effect::Admin => "admin",
            Effect::Unknown => "unknown",
        }
    }

    /// The effect another machine calls `text`: [`Effect::Unknown`] when this version has no such
    /// effect, so one new tool there does not make its whole tool list unreadable here.
    pub fn from_wire(text: &str) -> Effect {
        text.parse().unwrap_or(Effect::Unknown)
    }
}

fn effect_from_wire<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Effect, D::Error> {
    String::deserialize(deserializer).map(|text| Effect::from_wire(&text))
}

impl fmt::Display for Effect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Effect {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Effect::ALL
            .into_iter()
            .find(|effect| effect.as_str() == text)
            .ok_or_else(|| {
                let known: Vec<&str> = Effect::ALL.iter().map(|effect| effect.as_str()).collect();
                format!(
                    "`{text}` is not an effect; the effects are {}",
                    known.join(", ")
                )
            })
    }
}

/// How a tool describes itself, which is all a client needs to call it correctly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// `family.verb`, such as `fs.read`.
    pub name: String,
    /// What the tool does and when to reach for it, for a person or an agent choosing a tool.
    pub description: String,
    /// What the tool can do to the machine, [`Effect::Unknown`] when it comes from a machine whose
    /// version knows an effect this one does not.
    #[serde(deserialize_with = "effect_from_wire")]
    pub effect: Effect,
    /// A JSON Schema for the one object the tool takes.
    pub input_schema: Value,
}

/// Optional constraints on tool discovery. Filters only narrow a caller's existing list.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolFilter {
    /// Match a dotted family prefix, such as `fs` or `fs.*`.
    pub family: Option<String>,
    /// Match one exact policy effect.
    pub effect: Option<Effect>,
}

impl ToolFilter {
    /// Both constraints must match when supplied together.
    pub fn matches(&self, spec: &ToolSpec) -> bool {
        self.effect.is_none_or(|effect| spec.effect == effect)
            && self.family.as_deref().is_none_or(|family| {
                let prefix = family.trim().trim_end_matches(".*").trim_end_matches('.');
                spec.name
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('.'))
            })
    }
}
