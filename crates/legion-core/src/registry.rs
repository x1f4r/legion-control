//! The tools a node offers and the configuration files they read.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use legion_proto::{Effect, ErrorBody, ToolSpec};
use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::config::{ConfigStore, Document, NodeFile};
use crate::ctx::CallPeer;
use crate::paths::Paths;
use crate::policy::{Grant, Policy};
use crate::tool::{FnTool, Handler, Tool};

/// One health check a [`ToolSource`] reports to `meta.doctor`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceCheck {
    /// What was checked, such as `tools.d` or `tools.d/broken.toml`.
    pub name: String,
    /// Whether it is as it should be.
    pub ok: bool,
    /// What was found.
    pub detail: String,
    /// What to do about it, when something is wrong.
    pub hint: Option<String>,
}

/// A reloadable source of tools consulted after the built-in [`Registry`].
///
/// Built-in tools are fixed once the node starts, while extension tools on disk can be added,
/// changed or removed without restarting a long-lived door. [`Node`](crate::Node) checks its
/// built-in registry first so built-ins always win, and then asks each registered source.
pub trait ToolSource: Send + Sync + 'static {
    /// Looks up one tool by name.
    fn get(&self, paths: &Paths, builtins: &Registry, name: &str) -> Option<Arc<dyn Tool>>;

    /// Every valid tool this source currently offers.
    fn specs(&self, paths: &Paths, builtins: &Registry) -> Vec<ToolSpec>;

    /// Health checks for `meta.doctor`, such as reporting extension files that did not parse.
    fn checks(&self, _paths: &Paths, _builtins: &Registry) -> Vec<SourceCheck> {
        Vec::new()
    }
}

/// Says whether the paired device with a pairing identifier may still use the session it has open:
/// an error when it was removed or is held back, or when that cannot be told.
pub type PairingCheck = fn(&Paths, &ConfigStore, &str) -> Result<(), ErrorBody>;

/// Says whether a machine or device that came over the mesh may still use the session it has open,
/// as the principal that the session was opened for: an error when its key was removed or blocked,
/// when it has another principal by now, or when that cannot be told.
pub(crate) type PeerCheck = Arc<dyn Fn(&CallPeer, &str) -> Result<(), ErrorBody> + Send + Sync>;

/// Every tool a node offers, by name, and every configuration document `meta.doctor` checks.
///
/// Each tool family has a `register(&mut Registry)` that adds its tools here, and the doors read
/// from the same registry, so a tool added once appears in all of them.
pub struct Registry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    documents: Vec<DocumentInfo>,
    sources: Vec<Arc<dyn ToolSource>>,
    pairing_check: Option<PairingCheck>,
    peer_check: Option<PeerCheck>,
    finish: Vec<&'static str>,
}

impl Default for Registry {
    fn default() -> Self {
        Registry::new()
    }
}

impl Registry {
    /// A registry with no tools, knowing the documents every node reads: `node.toml` and
    /// `policy.toml`.
    pub fn new() -> Registry {
        let mut registry = Registry {
            tools: BTreeMap::new(),
            documents: Vec::new(),
            sources: Vec::new(),
            pairing_check: None,
            peer_check: None,
            finish: Vec::new(),
        };
        registry.add_document::<NodeFile>();
        registry.add_document::<Policy>();
        registry
    }

    /// Adds a tool written as an `async fn(&Ctx, Args) -> Result<Out, ToolError>`.
    ///
    /// The tool's input schema is generated from `Args`, whose doc comments become the argument
    /// descriptions. Arguments are parsed before the function runs, refusing fields `Args` does not
    /// have; `Out` must serialize to a JSON object.
    ///
    /// ```
    /// use legion_core::proto::{Effect, ErrorBody, ErrorCode, EventKind};
    /// use legion_core::{Access, Ctx, Registry, ToolError};
    /// use schemars::JsonSchema;
    /// use serde::{Deserialize, Serialize};
    /// use serde_json::json;
    ///
    /// #[derive(Deserialize, JsonSchema)]
    /// struct Args {
    ///     /// The file to measure. (This comment is the argument's description in the schema.)
    ///     path: String,
    /// }
    ///
    /// #[derive(Serialize)]
    /// struct Size {
    ///     bytes: u64,
    /// }
    ///
    /// async fn size(ctx: &Ctx, args: Args) -> Result<Size, ToolError> {
    ///     // Every path a tool is given goes through the grant before it is touched.
    ///     let path = ctx.grant().check_path(&args.path, Access::Read)?;
    ///     ctx.emit(EventKind::Log, json!(format!("measuring {}", path.display())));
    ///     let meta = std::fs::metadata(&path).map_err(|error| {
    ///         ErrorBody::new(ErrorCode::NotFound, format!("{} cannot be read: {error}.", path.display()))
    ///     })?;
    ///     Ok(Size { bytes: meta.len() })
    /// }
    ///
    /// /// What a tool family's module exposes.
    /// pub fn register(registry: &mut Registry) {
    ///     registry.add_fn("demo.size", Effect::Read, "Say how big a file is.", size);
    /// }
    ///
    /// let mut registry = Registry::new();
    /// register(&mut registry);
    /// let spec = registry.get("demo.size").map(|tool| tool.spec().clone());
    /// assert_eq!(spec.map(|spec| spec.input_schema["required"].clone()), Some(json!(["path"])));
    /// ```
    ///
    /// # Panics
    ///
    /// When `name` is not `family.verb` in lower case, or is already taken: both are mistakes in
    /// the code that registers it, which the first test building the registry catches.
    pub fn add_fn<A, O, F>(&mut self, name: &str, effect: Effect, description: &str, handler: F)
    where
        A: DeserializeOwned + JsonSchema + Send + 'static,
        O: Serialize + 'static,
        F: for<'a> Handler<'a, A, O>,
    {
        self.add(FnTool::new(name, effect, description, handler));
    }

    /// Adds a tool that implements [`Tool`] itself.
    ///
    /// # Panics
    ///
    /// As [`Registry::add_fn`]. Tools defined at run time go through [`Registry::try_add`].
    #[allow(
        clippy::panic,
        reason = "a built-in tool's name is fixed in the code that adds it"
    )]
    pub fn add(&mut self, tool: impl Tool) {
        if let Err(error) = self.try_add(tool) {
            panic!("{}", error.message);
        }
    }

    /// Adds a tool, or says why it cannot be added: its name is not `family.verb` in lower case,
    /// or a tool already has it.
    pub fn try_add(&mut self, tool: impl Tool) -> Result<(), ErrorBody> {
        // The name is known without forcing a built-in tool's schema.
        let name = tool.name().to_owned();
        if !is_tool_name(&name) {
            return Err(ErrorBody::new(
                legion_proto::ErrorCode::InvalidArgs,
                format!(
                    "{name:?} is not a tool name: write family.verb in lower case, such as fs.read."
                ),
            ));
        }
        if self.tools.contains_key(&name) {
            return Err(ErrorBody::new(
                legion_proto::ErrorCode::Exists,
                format!("A tool called {name} is already registered."),
            ));
        }
        self.tools.insert(name, Arc::new(tool));
        Ok(())
    }

    /// Makes a configuration document known, so `meta.doctor` checks that its file parses. Adding
    /// one twice has no further effect.
    pub fn add_document<D: Document>(&mut self) {
        if self.documents.iter().all(|known| known.file != D::FILE) {
            self.documents.push(DocumentInfo {
                file: D::FILE,
                check: |store| store.get::<D>().map(|_| ()),
            });
        }
    }

    /// The tool with this name.
    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    /// Whether any registered built-in tool belongs to `family` (the segment before the first `.`).
    pub fn has_family(&self, family: &str) -> bool {
        self.tools
            .keys()
            .any(|name| name.split('.').next() == Some(family))
    }

    /// Every tool's spec, sorted by name.
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.spec_refs().cloned().collect()
    }

    pub(crate) fn spec_refs(&self) -> impl Iterator<Item = &ToolSpec> {
        self.tools.values().map(|tool| tool.spec())
    }

    /// Every tool's name, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.keys().map(String::as_str)
    }

    /// Like filtering Node::tool_specs by grant, without generating the built-in schemas.
    pub(crate) fn allowed_names(&self, paths: &Paths, grant: &Grant) -> Vec<String> {
        let mut tools: Vec<_> = self
            .tools
            .iter()
            .map(|(name, tool)| (Cow::Borrowed(name.as_str()), tool.effect()))
            .collect();
        for source in &self.sources {
            tools.extend(
                source
                    .specs(paths, self)
                    .into_iter()
                    .map(|spec| (Cow::Owned(spec.name), spec.effect)),
            );
        }
        if tools.len() > self.tools.len() {
            // Resolve shadows before filtering. A denied built-in still hides an extension.
            tools.sort_by(|a, b| a.0.cmp(&b.0));
            tools.dedup_by(|a, b| a.0 == b.0);
        }
        tools
            .into_iter()
            .filter(|(name, effect)| grant.allows_tool(name, *effect))
            .map(|(name, _)| name.into_owned())
            .collect()
    }

    /// The configuration documents this node reads.
    pub fn documents(&self) -> &[DocumentInfo] {
        &self.documents
    }

    /// Sets how the node finds out whether a paired device may still use it, which it does for every
    /// call of a session with a pairing identifier
    /// ([`Node::check_caller`](crate::Node::check_caller)) and while the call runs.
    ///
    /// `finish` names the tools whose calls run to their end although the device that made them is
    /// removed meanwhile. That is for the tool that removes devices: cut off in the middle, a
    /// device removing itself would stay trusted by the machines not told yet.
    pub fn set_pairing_check(&mut self, check: PairingCheck, finish: &'static [&'static str]) {
        self.pairing_check = Some(check);
        self.finish.extend(finish);
    }

    /// The same for whoever came over the mesh ([`Call::peer`](crate::Call::peer)). Without such a
    /// check every call from there is refused. For a paired device that came that way both checks
    /// must agree, and a tool named in either `finish` runs to its end.
    pub fn set_peer_check(
        &mut self,
        check: impl Fn(&CallPeer, &str) -> Result<(), ErrorBody> + Send + Sync + 'static,
        finish: &'static [&'static str],
    ) {
        self.peer_check = Some(Arc::new(check));
        self.finish.extend(finish);
    }

    pub(crate) fn pairing_check(&self) -> Option<PairingCheck> {
        self.pairing_check
    }

    pub(crate) fn peer_check(&self) -> Option<&PeerCheck> {
        self.peer_check.as_ref()
    }

    /// Whether a call of `tool` is left to run although its caller may no longer be here.
    pub(crate) fn finishes(&self, tool: &str) -> bool {
        self.finish.contains(&tool)
    }

    /// Registers a reloadable source of tools consulted after built-ins.
    pub fn add_source(&mut self, source: impl ToolSource) {
        self.sources.push(Arc::new(source));
    }

    /// The reloadable tool sources registered on this node.
    pub fn sources(&self) -> &[Arc<dyn ToolSource>] {
        &self.sources
    }
}

impl fmt::Debug for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Registry")
            .field("tools", &self.tools.keys().collect::<Vec<_>>())
            .field("documents", &self.documents)
            .finish()
    }
}

/// A configuration document a node reads, and how to check that its file parses.
#[derive(Clone, Copy)]
pub struct DocumentInfo {
    file: &'static str,
    check: fn(&ConfigStore) -> Result<(), ErrorBody>,
}

impl DocumentInfo {
    /// The file's name, such as `policy.toml`.
    pub fn file(&self) -> &'static str {
        self.file
    }

    /// Reads the file as the document it is, as a call that needed it would.
    pub fn check(&self, store: &ConfigStore) -> Result<(), ErrorBody> {
        (self.check)(store)
    }
}

impl fmt::Debug for DocumentInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.file)
    }
}

/// `family.verb`, lower case, each part starting with a letter: `fs.read`, `job.start`.
pub fn is_tool_name(name: &str) -> bool {
    let mut parts = name.split('.');
    let part_fits = |part: &str| {
        part.chars().next().is_some_and(|c| c.is_ascii_lowercase())
            && part
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    };
    let first = parts.next().is_some_and(part_fits);
    let mut rest = 0;
    for part in parts {
        if !part_fits(part) {
            return false;
        }
        rest += 1;
    }
    first && rest >= 1
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{Ctx, NoArgs, ToolError};

    #[derive(Serialize)]
    struct Pong {
        pong: bool,
    }

    async fn ping(_ctx: &Ctx, _args: NoArgs) -> Result<Pong, ToolError> {
        Ok(Pong { pong: true })
    }

    #[test]
    fn function_schemas_are_generated_once_on_demand() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static GENERATED: AtomicUsize = AtomicUsize::new(0);

        #[derive(serde::Deserialize, JsonSchema)]
        struct Args {
            #[schemars(schema_with = "count_schema")]
            answer: bool,
        }

        fn count_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
            GENERATED.fetch_add(1, Ordering::Relaxed);
            bool::json_schema(generator)
        }

        async fn echo(_ctx: &Ctx, args: Args) -> Result<Pong, ToolError> {
            Ok(Pong { pong: args.answer })
        }

        let mut registry = Registry::new();
        registry.add_fn("test.echo", Effect::Read, "Echo.", echo);
        registry.add_fn("test.ping", Effect::Read, "Ping.", ping);
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let owner = Policy::default().grant("owner", &paths);
        assert_eq!(
            registry.allowed_names(&paths, &owner),
            ["test.echo", "test.ping"]
        );
        let echo = registry.get("test.echo").unwrap();
        assert_eq!(registry.get("test.ping").unwrap().spec().name, "test.ping");
        assert_eq!(GENERATED.load(Ordering::Relaxed), 0);
        assert_eq!(
            echo.spec().input_schema["properties"]["answer"]["type"],
            "boolean"
        );
        assert_eq!(echo.spec(), &registry.specs()[0]);
        assert_eq!(GENERATED.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn discovery_borrows_builtins_and_keeps_the_first_spec_for_each_name() {
        struct Source(&'static str);

        impl ToolSource for Source {
            fn get(&self, _: &Paths, _: &Registry, _: &str) -> Option<Arc<dyn Tool>> {
                None
            }

            fn specs(&self, _: &Paths, builtins: &Registry) -> Vec<ToolSpec> {
                let mut spec = builtins.specs().remove(0);
                spec.description = self.0.to_owned();
                spec.effect = Effect::Read;
                let mut other = spec.clone();
                other.name = "ext.ping".to_owned();
                if self.0 == "First." {
                    other.effect = Effect::Admin;
                }
                vec![spec, other]
            }
        }

        let mut registry = Registry::new();
        registry.add_fn("test.ping", Effect::Admin, "Built-in.", ping);
        registry.add_source(Source("First."));
        registry.add_source(Source("Second."));
        let dir = tempfile::tempdir().unwrap();
        let node = crate::Node::new(Paths::under(dir.path()), registry);
        let specs = node.tool_specs();
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].name, "ext.ping");
        assert_eq!(specs[0].description, "First.");
        assert_eq!(specs[1].description, "Built-in.");
        assert!(matches!(specs[1], std::borrow::Cow::Borrowed(_)));
        assert_eq!(serde_json::to_value(specs).unwrap(), json!(node.specs()));

        // A later source cannot make a denied tool visible by giving it a weaker effect.
        let policy: Policy = toml::from_str(
            r#"
                [principals.reader]
                role = "reader"
                [roles.reader]
                allow = ["*.ping"]
                deny = ["effect:admin"]
            "#,
        )
        .unwrap();
        for principal in ["owner", "reader"] {
            let grant = policy.grant(principal, node.paths());
            let expected: Vec<_> = node
                .specs()
                .into_iter()
                .filter(|spec| grant.allows(spec))
                .map(|spec| spec.name)
                .collect();
            assert_eq!(
                node.registry().allowed_names(node.paths(), &grant),
                expected
            );
        }
    }

    #[test]
    fn tools_are_listed_by_name_with_a_generated_schema() {
        let mut registry = Registry::new();
        registry.add_fn("test.ping", Effect::Read, "Answers.", ping);
        registry.add_fn("a.ping", Effect::Write, "Answers too.", ping);
        let names: Vec<&str> = registry.names().collect();
        assert_eq!(names, ["a.ping", "test.ping"]);
        let spec = &registry.specs()[1];
        assert_eq!(spec.effect, Effect::Read);
        assert_eq!(spec.input_schema["type"], json!("object"));
    }

    #[test]
    fn a_name_is_family_dot_verb_and_is_taken_once() {
        let mut registry = Registry::new();
        assert!(
            registry
                .try_add(FnTool::new("test.ping", Effect::Read, "", ping))
                .is_ok()
        );
        let again = registry.try_add(FnTool::new("test.ping", Effect::Read, "", ping));
        assert_eq!(
            again.map_err(|error| error.code),
            Err(legion_proto::ErrorCode::Exists)
        );
        for wrong in [
            "ping",
            "Test.ping",
            "test.",
            ".ping",
            "test.Ping",
            "test.p-ing",
            "1.x",
        ] {
            assert!(!is_tool_name(wrong), "{wrong} was taken for a tool name");
        }
        for right in ["fs.read", "job.status", "ext.my_tool", "a.b.c", "fs2.read"] {
            assert!(is_tool_name(right), "{right} was refused");
        }
    }

    #[test]
    #[should_panic(expected = "already registered")]
    fn adding_a_built_in_twice_is_a_mistake_that_stops_the_program() {
        let mut registry = Registry::new();
        registry.add_fn("test.ping", Effect::Read, "", ping);
        registry.add_fn("test.ping", Effect::Read, "", ping);
    }

    #[test]
    fn every_registry_knows_node_and_policy() {
        let mut registry = Registry::new();
        registry.add_document::<Policy>();
        let files: Vec<&str> = registry
            .documents()
            .iter()
            .map(DocumentInfo::file)
            .collect();
        assert_eq!(files, ["node.toml", "policy.toml"]);
    }
}
