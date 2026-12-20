//! Parsing: `iv.kdl`, with the prelude's interfaces, into a [`Config`], and
//! `runner.kdl` into a [`RunnerConfig`].

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use indexmap::{IndexMap, IndexSet};
use ivagent::mcp::oauth::{Browser, OAuth, SystemBrowser};
use ivagent::mcp::{Auth, McpServer, Transport};
use ivagent::{
    Address, AgentSpec, CallArgs, Caller, Capability, Depth, ERROR, ExitSpec, ExportAddress, Image,
    ImageInstance, InstanceConfig, InstanceOwner, Interface, Layer, LayerKind, ObjectArgs,
    PATCH_INTERFACE, Parameters, Pattern, ProfileSpec, ProviderPath, Reason, Remote, Rename,
    Requirement, SUCCESS, ScriptArgs, Selection, Selector, Slot, Template, Text, ToolSpec,
};
use ivagent::{Delivery, TriggerSpec};
use ivcore::schema::{Kind, Object};
use ivcore::{Edge, OUT, Schema};
use ivllm::{AnthropicConfig, AppleConfig, MistralConfig, SendReasoning};
use kdl::{KdlDocument, KdlNode, KdlValue};
use serde_json::{Map, Number, Value};

use crate::{
    Config, ConfigError, PatchConfig, PatchNode, ProviderConfig, ProviderKind, RunnerConfig, World,
};

/// The interfaces of the built-in tools.
const PRELUDE: &str = include_str!("std.kdl");

const DEFAULT_PROMPT: &str = "{{message}}";

/// Parses `text`, read from `path`, into a configuration.
pub(crate) fn config(text: &str, path: &Path) -> Result<Config, ConfigError> {
    config_importing(text, path, &mut Vec::new())
}

/// Parses `text`, read from `path`, which the files in `importing` import,
/// each the one before it.
fn config_importing(
    text: &str,
    path: &Path,
    importing: &mut Vec<PathBuf>,
) -> Result<Config, ConfigError> {
    let prelude = Source {
        path: Path::new("std.kdl"),
        text: PRELUDE,
    };
    let mut interfaces: IndexMap<String, Arc<Interface>> = IndexMap::new();
    for node in prelude.document()?.nodes() {
        let interface = prelude.interface(node)?;
        interfaces.insert(interface.name.clone(), Arc::new(interface));
    }
    let builtin = interfaces.len();

    let source = Source { path, text };
    let doc = source.document()?;
    // Interfaces come first, so a profile can use one defined below it.
    for node in doc.nodes() {
        if node.name().value() != "interface" {
            continue;
        }
        let interface = source.interface(node)?;
        if interface.name.starts_with(PATCH_INTERFACE) {
            return Err(source.error(
                node,
                format!(
                    "interface `{}`: `{PATCH_INTERFACE}` interfaces are generated for patches",
                    interface.name
                ),
            ));
        }
        match interfaces.get_index_of(&interface.name) {
            Some(index) if index < builtin => {
                return Err(source.error(
                    node,
                    format!(
                        "interface `{}` is already defined by the prelude (std.kdl)",
                        interface.name
                    ),
                ));
            }
            Some(_) => {
                return Err(source.error(
                    node,
                    format!("interface `{}` is defined twice", interface.name),
                ));
            }
            None => {
                interfaces.insert(interface.name.clone(), Arc::new(interface));
            }
        }
    }
    // Then each patch's interface, so a world can call any patch with one
    // hook.
    for node in doc.nodes() {
        if node.name().value() != "patch" {
            continue;
        }
        let name = source.name(node)?;
        let interface = source.patch_interface(node, &name)?;
        interfaces.insert(interface.name.clone(), Arc::new(interface));
    }

    let mut exports = None;
    let mut slots = IndexMap::new();
    let mut worlds = IndexMap::new();
    let mut instances = IndexMap::new();
    let mut patch_nodes = Vec::new();
    // Then each import's world, and the interfaces of its profiles, named
    // `<world>.<interface>`.
    let mut modules = IndexMap::new();
    for node in doc.nodes() {
        if node.name().value() != "import" {
            continue;
        }
        let name = source.name(node)?;
        let (args, _) = source.entries(node, &[])?;
        let file = match args.as_slice() {
            [_, file] => file.as_string(),
            _ => None,
        }
        .ok_or_else(|| {
            source.error(
                node,
                format!("import `{name}` names the file it imports: `import {name} \"<path>\"`"),
            )
        })?;
        let file = path.parent().unwrap_or(Path::new("")).join(file);
        let canonical = file.canonicalize().unwrap_or_else(|_| file.clone());
        if importing.contains(&canonical) || canonical == path.canonicalize().unwrap_or_default() {
            return Err(source.error(
                node,
                format!("import `{name}`: `{}` imports itself", file.display()),
            ));
        }
        let text = std::fs::read_to_string(&file).map_err(|error| {
            source.error(
                node,
                format!("import `{name}`: reading `{}`: {error}", file.display()),
            )
        })?;
        importing.push(path.canonicalize().unwrap_or_else(|_| path.to_owned()));
        let module = config_importing(&text, &file, importing);
        importing.pop();
        let module = module?;
        let mut world = IndexMap::new();
        for (profile, spec) in &module.exports {
            let mut interface = Interface::clone(&spec.interface);
            interface.name = format!("{name}.{}", interface.name);
            // Models see a one-hook profile's tool by the profile's name,
            // and another's hooks as `<profile>_<hook>`, so every patch's
            // `start` stays apart; addresses name the hook.
            let rename = spec.rename.clone().or_else(|| {
                Some(match interface.tools.len() {
                    1 => Rename::Exact(profile.clone()),
                    _ => Rename::Pattern {
                        prefix: format!("{profile}_"),
                        suffix: String::new(),
                    },
                })
            });
            let interface = Arc::new(interface);
            interfaces.insert(interface.name.clone(), interface.clone());
            world.insert(
                profile.clone(),
                ProfileSpec {
                    interface,
                    rename,
                    ..spec.clone()
                },
            );
        }
        source.insert(&mut worlds, node, "world", name.clone(), world)?;
        modules.insert(name, module);
    }
    for node in doc.nodes() {
        match node.name().value() {
            "interface" | "import" => {}
            // Parsed last: their nodes name instances.
            "patch" => patch_nodes.push(node),
            "database_url" => {
                return Err(source.error(
                    node,
                    "`database_url` is the runner's: it belongs in runner.kdl",
                ));
            }
            "export" => {
                if exports.is_some() {
                    return Err(source.error(node, "list every export in one `export`"));
                }
                exports = Some(source.exports(node, &interfaces)?);
            }
            name @ ("default_patch" | "default_agent") => {
                return Err(source.error(
                    node,
                    format!(
                        "`{name}` is gone: the TUI opens the `chat` profile of the \
                         image's world, `export {{ profile chat \"{PATCH_INTERFACE}<patch>\" }}`"
                    ),
                ));
            }
            "provider" => {
                let name = source.name(node)?;
                let slot = source.slot(node, &name)?;
                source.insert(&mut slots, node, "provider slot", name, slot)?;
            }
            "profile" => {
                let name = source.name(node)?;
                return Err(source.error(
                    node,
                    format!(
                        "profiles live in worlds now: move profile `{name}` into a world, e.g. \
                         `world \"tools\" {{ profile \"{name}\" {{ … }} }}`"
                    ),
                ));
            }
            "world" => {
                let name = source.name(node)?;
                if node.entries().len() > 1 {
                    return Err(source.error(
                        node,
                        format!(
                            "world `{name}` takes only its name; what it offers goes in children"
                        ),
                    ));
                }
                let world = source.world(node, &name, &interfaces)?;
                source.insert(&mut worlds, node, "world", name, world)?;
            }
            "instance" | "input" => {
                let name = source.name(node)?;
                let owner = match node.name().value() {
                    "input" => InstanceOwner::Input,
                    _ => InstanceOwner::Export,
                };
                let instance = source.instance(node, &name, owner)?;
                source.insert(&mut instances, node, "instance", name, instance)?;
            }
            "agent" => {
                let name = source.name(node)?;
                return Err(source.error(
                    node,
                    format!(
                        "agents are patch nodes now: write `patch \"{name}\" {{ hook start {{ … }}; \
                         agent {name} {{ … }}; terminal … }}`, moving `description` to the patch"
                    ),
                ));
            }
            other => {
                return Err(source.error(node, format!("unknown top-level node `{other}`")));
            }
        }
    }
    // A patch's own instances, named apart from every other instance.
    for node in &patch_nodes {
        let patch = source.name(node)?;
        for child in node.iter_children() {
            if child.name().value() == "instance" {
                let name = source.name(child)?;
                let owner = InstanceOwner::Patch {
                    patch: patch.clone(),
                };
                let instance = source.instance(child, &name, owner)?;
                source.insert(&mut instances, child, "instance", name, instance)?;
            }
        }
    }
    let mut patches = IndexMap::new();
    for node in patch_nodes {
        let name = source.name(node)?;
        let patch = source.patch(node, &name, &worlds, &instances)?;
        source.insert(&mut patches, node, "patch", name, patch)?;
    }
    Ok(Config {
        exports: exports.unwrap_or_default(),
        slots,
        interfaces,
        worlds,
        instances,
        patches,
        modules,
    })
}

/// Parses `text`, read from `path`, into a runner configuration whose `root`
/// is as written.
/// Parses `text`, read from `path`, as KDL.
pub(crate) fn document(text: &str, path: &Path) -> Result<KdlDocument, ConfigError> {
    Source { path, text }.document()
}

pub(crate) fn runner(text: &str, path: &Path) -> Result<RunnerConfig, ConfigError> {
    let source = Source { path, text };
    let doc = source.document()?;
    let mut database_url = None;
    let mut root = None;
    let mut providers = IndexMap::new();
    let mut implementations = IndexMap::new();
    let mut instances = IndexMap::new();
    let mut worlds = IndexMap::new();
    let mut triggers = IndexMap::new();
    let mut middleware = None;
    for node in doc.nodes() {
        match node.name().value() {
            "database_url" => database_url = Some(source.string(node)?),
            "trigger" => {
                let name = source.name(node)?;
                let trigger = source.trigger(node, &name)?;
                source.insert(&mut triggers, node, "trigger", name, trigger)?;
            }
            "middleware" => {
                if middleware.is_some() {
                    return Err(source.error(node, "`middleware` appears more than once"));
                }
                middleware = Some(source.middleware(node)?);
            }
            "profile" => {
                let name = source.name(node)?;
                return Err(source.error(
                    node,
                    format!(
                        "profiles live in worlds: configure profile `{name}` in an instance of \
                         its world, e.g. `instance \"tools\" {{ profile \"{name}\" {{ … }} }}`"
                    ),
                ));
            }
            "instance" => {
                let name = source.name(node)?;
                let instance = source.runner_instance(node, &name)?;
                source.insert(&mut instances, node, "instance", name, instance)?;
            }
            "world" => {
                let name = source.name(node)?;
                let world = source.runner_world(node, &name)?;
                source.insert(&mut worlds, node, "world", name, world)?;
            }
            "root" => root = Some(PathBuf::from(source.string(node)?)),
            "provider" => {
                let name = source.name(node)?;
                let provider = source.provider(node, &name)?;
                source.insert(&mut providers, node, "provider", name, provider)?;
            }
            "implement" => {
                let interface = source.name(node)?;
                let transport = source.implement(node, &interface)?;
                source.insert(
                    &mut implementations,
                    node,
                    "implementation",
                    interface,
                    transport,
                )?;
            }
            name @ ("default_agent" | "default_patch" | "export" | "interface" | "agent") => {
                return Err(source.error(
                    node,
                    format!("`{name}` describes the harness: it belongs in iv.kdl"),
                ));
            }
            other => {
                return Err(source.error(node, format!("unknown top-level node `{other}`")));
            }
        }
    }
    Ok(RunnerConfig {
        database_url,
        root: root.unwrap_or_default(),
        providers,
        implementations,
        triggers,
        browser: Arc::new(SystemBrowser::default()),
        middleware: middleware.unwrap_or_default(),
        instances: RunnerInstances {
            path: path.to_owned(),
            text: text.into(),
            instances,
        },
        worlds,
    })
}

/// The runner's `instance` nodes, their profiles' config kept unparsed
/// until the image they configure gives its schemas.
#[derive(Clone, Debug, Default)]
pub(crate) struct RunnerInstances {
    path: PathBuf,
    text: Arc<str>,
    instances: IndexMap<String, RunnerInstance>,
}

/// A runner's `world` node: how it makes instances of the world.
#[derive(Clone, Debug)]
pub(crate) struct RunnerWorld {
    pub(crate) factory: FactorySpec,
    /// The most instances of the world alive at once.
    pub(crate) max: Option<usize>,
}

/// A world's factory: the built-in `local` one, or an MCP server
/// implementing the prelude's `factory` interface.
#[derive(Clone, Debug)]
pub(crate) enum FactorySpec {
    /// Directories on the host, copies of `seed` (relative to the root).
    Local {
        seed: Option<PathBuf>,
    },
    Remote(Transport),
}

/// A runner's `instance` node: its profiles' config nodes and the MCP
/// servers implementing its profiles, by profile.
#[derive(Clone, Debug, Default)]
pub(crate) struct RunnerInstance {
    profiles: IndexMap<String, KdlNode>,
    implementations: IndexMap<String, Transport>,
}

impl RunnerInstances {
    /// Returns the MCP server implementing `instance`'s `profile`, if any.
    pub(crate) fn implementation(&self, instance: &str, profile: &str) -> Option<&Transport> {
        self.instances.get(instance)?.implementations.get(profile)
    }

    /// Returns how the runner configures each instance's profiles, each
    /// shaped by the schema `image` gives its interface, with MCP servers
    /// spawned in `root`. An instance or profile the image lacks is shaped
    /// without a schema, so linking reports it.
    pub(crate) fn config(
        &self,
        image: &Image,
        root: &Path,
        browser: &Arc<dyn Browser>,
    ) -> Result<IndexMap<String, InstanceConfig>, ConfigError> {
        let source = Source {
            path: &self.path,
            text: &self.text,
        };
        let mut instances = IndexMap::with_capacity(self.instances.len());
        for (instance, runner) in &self.instances {
            let mut config = InstanceConfig::default();
            let (image, instance_name) = within(image, instance);
            for (name, node) in &runner.profiles {
                let interface = image
                    .instances
                    .get(instance_name)
                    .and_then(|instance| image.worlds.get(&instance.world))
                    .and_then(|profiles| profiles.get(name))
                    .and_then(|profile| image.interfaces.get(&profile.interface));
                let (schema, binding) = interface.map_or((None, None), |interface| {
                    (interface.config.as_ref(), interface.binding.as_ref())
                });
                source.misplaced(node, binding, |key| {
                    format!(
                        "instance `{instance}` profile `{name}`: `{key}` is bound by the image (in \
                         iv.kdl's `binding {{ }}`), so the runner can't configure it"
                    )
                })?;
                config
                    .profiles
                    .insert(name.clone(), source.config_object(node, schema)?);
            }
            for (name, transport) in &runner.implementations {
                let mut transport = transport.clone();
                if let Transport::Stdio { dir, .. } = &mut transport {
                    root.clone_into(dir);
                }
                config.implementations.insert(
                    name.clone(),
                    Arc::new(McpServer::new(transport).with_browser(browser.clone()))
                        as Arc<dyn Remote>,
                );
            }
            instances.insert(instance.clone(), config);
        }
        Ok(instances)
    }
}

/// Returns the image, `image` or a module it imports, that names
/// `name` (`<module>/…/<name>`), and the name within it.
fn within<'a>(image: &'a Image, name: &'a str) -> (&'a Image, &'a str) {
    match name.split_once('/') {
        Some((module, rest)) if image.modules.contains_key(module) => {
            within(&image.modules[module], rest)
        }
        _ => (image, name),
    }
}

/// A KDL document being parsed, kept to locate errors.
#[derive(Clone, Copy)]
struct Source<'a> {
    path: &'a Path,
    text: &'a str,
}

// MARK: Nodes

impl Source<'_> {
    fn document(&self) -> Result<KdlDocument, ConfigError> {
        self.text
            .parse::<KdlDocument>()
            .map_err(|error| ConfigError::Parse {
                path: self.path.to_owned(),
                message: format_kdl_error(self.text, &error),
            })
    }

    /// Returns an error at `node`'s line.
    fn error(&self, node: &KdlNode, message: impl fmt::Display) -> ConfigError {
        let offset = node.span().offset().min(self.text.len());
        let line = self.text[..offset].matches('\n').count() + 1;
        ConfigError::Parse {
            path: self.path.to_owned(),
            message: format!("line {line}: {message}"),
        }
    }

    fn insert<T>(
        &self,
        map: &mut IndexMap<String, T>,
        node: &KdlNode,
        kind: &str,
        name: String,
        value: T,
    ) -> Result<(), ConfigError> {
        if map.contains_key(&name) {
            return Err(self.error(node, format!("{kind} `{name}` is defined twice")));
        }
        map.insert(name, value);
        Ok(())
    }

    /// Splits `node`'s entries into arguments and properties, rejecting
    /// properties not in `allowed`.
    fn entries<'n>(
        &self,
        node: &'n KdlNode,
        allowed: &[&str],
    ) -> Result<(Vec<&'n KdlValue>, IndexMap<&'n str, &'n KdlValue>), ConfigError> {
        let mut args = Vec::new();
        let mut props = IndexMap::new();
        for entry in node.entries() {
            match entry.name() {
                None => args.push(entry.value()),
                Some(key) if allowed.contains(&key.value()) => {
                    if props.insert(key.value(), entry.value()).is_some() {
                        return Err(self.error(
                            node,
                            format!("`{}` repeats `{}=`", node.name().value(), key.value()),
                        ));
                    }
                }
                Some(key) => {
                    return Err(self.error(
                        node,
                        format!(
                            "`{}` has unknown property `{}=`",
                            node.name().value(),
                            key.value()
                        ),
                    ));
                }
            }
        }
        Ok((args, props))
    }

    /// Returns `node`'s one argument.
    fn value<'n>(&self, node: &'n KdlNode) -> Result<&'n KdlValue, ConfigError> {
        match self.entries(node, &[])?.0.as_slice() {
            [value] => Ok(value),
            _ => Err(self.error(
                node,
                format!("`{}` takes exactly one argument", node.name().value()),
            )),
        }
    }

    fn string(&self, node: &KdlNode) -> Result<String, ConfigError> {
        self.value(node)?
            .as_string()
            .map(str::to_owned)
            .ok_or_else(|| self.error(node, format!("`{}` must be a string", node.name().value())))
    }

    /// Returns `node`'s first argument, its name, ignoring the rest.
    fn name(&self, node: &KdlNode) -> Result<String, ConfigError> {
        node.entries()
            .first()
            .filter(|entry| entry.name().is_none())
            .and_then(|entry| entry.value().as_string())
            .map(str::to_owned)
            .ok_or_else(|| {
                self.error(
                    node,
                    format!("`{}` is missing its name", node.name().value()),
                )
            })
    }

    /// Returns `node`'s only child named `key`, if it has one.
    fn child<'n>(&self, node: &'n KdlNode, key: &str) -> Result<Option<&'n KdlNode>, ConfigError> {
        let mut found = None;
        for candidate in node.iter_children() {
            if candidate.name().value() == key {
                if found.is_some() {
                    return Err(self.error(candidate, format!("`{key}` appears more than once")));
                }
                found = Some(candidate);
            }
        }
        Ok(found)
    }

    fn child_string(&self, node: &KdlNode, key: &str) -> Result<Option<String>, ConfigError> {
        self.child(node, key)?
            .map(|child| self.string(child))
            .transpose()
    }

    fn required_string(&self, node: &KdlNode, key: &str) -> Result<String, ConfigError> {
        self.child_string(node, key)?.ok_or_else(|| {
            self.error(
                node,
                format!("`{}` is missing `{key}`", node.name().value()),
            )
        })
    }

    fn child_int<T: TryFrom<i128>>(
        &self,
        node: &KdlNode,
        key: &str,
    ) -> Result<Option<T>, ConfigError> {
        let Some(child) = self.child(node, key)? else {
            return Ok(None);
        };
        self.value(child)?
            .as_integer()
            .and_then(|value| T::try_from(value).ok())
            .map(Some)
            .ok_or_else(|| self.error(child, format!("`{key}` must be a non-negative integer")))
    }

    fn child_bool(&self, node: &KdlNode, key: &str) -> Result<Option<bool>, ConfigError> {
        let Some(child) = self.child(node, key)? else {
            return Ok(None);
        };
        self.value(child)?
            .as_bool()
            .map(Some)
            .ok_or_else(|| self.error(child, format!("`{key}` must be #true or #false")))
    }

    fn child_f32(&self, node: &KdlNode, key: &str) -> Result<Option<f32>, ConfigError> {
        let Some(child) = self.child(node, key)? else {
            return Ok(None);
        };
        self.value(child)?
            .as_float()
            .map(|value| Some(value as f32))
            .ok_or_else(|| self.error(child, format!("`{key}` must be a number")))
    }

    /// Returns model-facing text: `node`'s argument is the fallback, and its
    /// children, keyed by provider path, are variants.
    fn text(&self, node: &KdlNode, owner: &str) -> Result<Text, ConfigError> {
        let key = node.name().value();
        let fallback =
            match self.entries(node, &[])?.0.as_slice() {
                [] => None,
                [value] => Some(value.as_string().map(str::to_owned).ok_or_else(|| {
                    self.error(node, format!("{owner}: `{key}` must be a string"))
                })?),
                _ => {
                    return Err(
                        self.error(node, format!("{owner}: `{key}` takes at most one argument"))
                    );
                }
            };
        let mut variants: IndexMap<ProviderPath, String> = IndexMap::new();
        for child in node.iter_children() {
            let path: ProviderPath =
                child.name().value().parse().map_err(|error| {
                    self.error(child, format!("{owner}: `{key}` variant: {error}"))
                })?;
            if variants.contains_key(&path) {
                return Err(self.error(
                    child,
                    format!("{owner}: `{key}` has two variants for `{path}`"),
                ));
            }
            if child.children().is_some() {
                return Err(
                    self.error(child, format!("{owner}: a `{key}` variant takes only text"))
                );
            }
            let text = self.string(child)?;
            variants.insert(path, text);
        }
        if fallback.is_none() && variants.is_empty() {
            return Err(self.error(
                node,
                format!("{owner}: `{key}` needs text, variants keyed by provider path, or both"),
            ));
        }
        Ok(Text { fallback, variants })
    }

    fn child_text(
        &self,
        node: &KdlNode,
        key: &str,
        owner: &str,
    ) -> Result<Option<Text>, ConfigError> {
        self.child(node, key)?
            .map(|child| self.text(child, owner))
            .transpose()
    }

    fn child_template(
        &self,
        node: &KdlNode,
        key: &str,
        owner: &str,
    ) -> Result<Option<Text<Template>>, ConfigError> {
        let Some(child) = self.child(node, key)? else {
            return Ok(None);
        };
        self.text(child, owner)?
            .try_map(|text| text.parse::<Template>())
            .map(Some)
            .map_err(|error| self.error(child, format!("{owner}: `{key}`: {error}")))
    }

    /// Parses `export`: a world, unnamed, whose profiles are patches'
    /// interfaces, `profile <name> "patch:<patch>"`.
    fn exports(
        &self,
        node: &KdlNode,
        interfaces: &IndexMap<String, Arc<Interface>>,
    ) -> Result<World, ConfigError> {
        if !node.entries().is_empty() {
            return Err(self.error(node, "`export` takes only children"));
        }
        for child in node.iter_children() {
            match child.name().value() {
                "profile" if child.children().is_some() => {
                    return Err(self.error(
                        child,
                        "`export`: a profile takes only its name and interface",
                    ));
                }
                "profile" => {}
                "patch" => {
                    let patch = self.name(child)?;
                    return Err(self.error(
                        child,
                        format!(
                            "`export` is a world: export a patch as a profile, \
                             `profile {patch} \"{PATCH_INTERFACE}{patch}\"`"
                        ),
                    ));
                }
                other => {
                    return Err(self.error(
                        child,
                        format!("`export` has unknown child node `{other}` (expected `profile`)"),
                    ));
                }
            }
        }
        let world = self.world(node, "export", interfaces)?;
        for (child, (profile, spec)) in node.iter_children().zip(&world) {
            if !spec.interface.name.starts_with(PATCH_INTERFACE) {
                return Err(self.error(
                    child,
                    format!(
                        "`export`: profile `{profile}` is `{}`, but only patches are \
                         exported for now, `\"{PATCH_INTERFACE}<patch>\"`",
                        spec.interface.name
                    ),
                ));
            }
        }
        Ok(world)
    }

    /// Returns every argument of `node`, each a string.
    fn strings(&self, node: &KdlNode) -> Result<Vec<String>, ConfigError> {
        self.entries(node, &[])?
            .0
            .into_iter()
            .map(|value| {
                value.as_string().map(str::to_owned).ok_or_else(|| {
                    self.error(node, format!("`{}` takes strings", node.name().value()))
                })
            })
            .collect()
    }
}

// MARK: Providers

/// The children every runner `provider` takes.
const PROVIDER_KEYS: &[&str] = &["kind", "path", "capabilities"];

/// The children each kind of provider takes besides those, which say how to
/// reach it.
const KIND_KEYS: &[(&str, &[&str])] = &[
    (
        "openai",
        &[
            "base_url",
            "model",
            "api_key_env",
            "max_tokens",
            "temperature",
            "reasoning_effort",
            "send_reasoning",
        ],
    ),
    (
        "anthropic",
        &[
            "base_url",
            "model",
            "api_key_env",
            "max_tokens",
            "effort",
            "fallbacks",
        ],
    ),
    (
        "bedrock",
        &[
            "model",
            "region",
            "profile",
            "max_tokens",
            "effort",
            "additional_model_request_fields",
            "cache",
        ],
    ),
    ("apple", &["command", "socket", "max_tokens", "temperature"]),
    (
        "mistral",
        &[
            "base_url",
            "model",
            "api_key_env",
            "max_tokens",
            "temperature",
            "reasoning_effort",
        ],
    ),
];

fn is_provider_key(key: &str) -> bool {
    PROVIDER_KEYS.contains(&key) || KIND_KEYS.iter().any(|(_, keys)| keys.contains(&key))
}

impl Source<'_> {
    /// Parses a list of capabilities, a slot's `capabilities` (what it
    /// requires) or a runner's provider's (what it declares), in any mix of
    /// three forms: arguments for those without a value (`capabilities "tools"
    /// "image"`), properties for those with one (`context_size=32768`), and
    /// children (`capabilities { image; context_size 32768 }`). A slot names
    /// its least context size `context_size_request`; a provider declares its
    /// window as `context_size`.
    fn capabilities(
        &self,
        node: &KdlNode,
        owner: &str,
        slot: bool,
    ) -> Result<Vec<Capability>, ConfigError> {
        let parse = |at: &KdlNode, name: &str, value: Option<&KdlValue>| {
            let name = match (slot, name) {
                (true, "context_size_request") => "context_size",
                (true, "context_size") => {
                    return Err(self.error(
                        at,
                        format!(
                            "{owner}: a slot asks for a context size with \
                             `context_size_request`; `context_size` is what a runner's provider \
                             declares"
                        ),
                    ));
                }
                (false, "context_size_request") => {
                    return Err(self.error(
                        at,
                        format!(
                            "{owner}: `context_size_request` is a slot's, in iv.kdl; a provider \
                             declares its window with `context_size`"
                        ),
                    ));
                }
                (_, name) => name,
            };
            let value =
                match value {
                    None => None,
                    Some(value) => Some(value.as_integer().ok_or_else(|| {
                        self.error(at, format!("{owner}: `{name}` takes a number"))
                    })?),
                };
            Capability::parse(name, value)
                .map_err(|error| self.error(at, format!("{owner}: {error}")))
        };
        let mut capabilities = Vec::new();
        for entry in node.entries() {
            capabilities.push(match entry.name() {
                Some(key) => parse(node, key.value(), Some(entry.value()))?,
                None => {
                    let name = entry.value().as_string().ok_or_else(|| {
                        self.error(
                            node,
                            format!("{owner}: capabilities are named with strings"),
                        )
                    })?;
                    parse(node, name, None)?
                }
            });
        }
        for child in node.iter_children() {
            let value = match child.entries() {
                [] => None,
                [entry] if entry.name().is_none() => Some(entry.value()),
                _ => {
                    return Err(self.error(
                        child,
                        format!(
                            "{owner}: `{}` takes at most one value",
                            child.name().value()
                        ),
                    ));
                }
            };
            capabilities.push(parse(child, child.name().value(), value)?);
        }
        Ok(capabilities)
    }

    /// Parses a provider requirement slot in `iv.kdl`.
    fn slot(&self, node: &KdlNode, name: &str) -> Result<Slot, ConfigError> {
        let mut requires = Vec::new();
        for child in node.iter_children() {
            match child.name().value() {
                // `requires` is the older spelling.
                "capabilities" | "requires" => {
                    for capability in
                        self.capabilities(child, &format!("provider slot `{name}`"), true)?
                    {
                        requires.push(Requirement {
                            capability,
                            reason: Reason::Declared,
                        });
                    }
                }
                key if is_provider_key(key) => {
                    return Err(self.error(
                        child,
                        format!(
                            "provider slot `{name}`: `{key}` configures the provider that fills \
                             the slot, so it belongs in runner.kdl"
                        ),
                    ));
                }
                other => {
                    return Err(self.error(
                        child,
                        format!("provider slot `{name}` has unknown child node `{other}`"),
                    ));
                }
            }
        }
        Ok(Slot { requires })
    }

    /// Parses a provider in `runner.kdl`.
    fn provider(&self, node: &KdlNode, name: &str) -> Result<ProviderConfig, ConfigError> {
        let kind = self.required_string(node, "kind")?;
        let Some((_, kind_keys)) = KIND_KEYS.iter().find(|(known, _)| *known == kind) else {
            return Err(self.error(node, format!("provider `{name}` has unknown kind `{kind}`")));
        };
        for child in node.iter_children() {
            match child.name().value() {
                key if PROVIDER_KEYS.contains(&key) || kind_keys.contains(&key) => {}
                key if is_provider_key(key) => {
                    return Err(self.error(
                        child,
                        format!("provider `{name}`: kind `{kind}` doesn't take `{key}`"),
                    ));
                }
                "requires" => {
                    return Err(self.error(
                        child,
                        format!(
                            "provider `{name}`: `requires` is the slot's, in iv.kdl; a runner's \
                             provider declares `capabilities`"
                        ),
                    ));
                }
                other => {
                    return Err(self.error(
                        child,
                        format!("provider `{name}` has unknown child node `{other}`"),
                    ));
                }
            }
        }
        let path = match self.child(node, "path")? {
            None => ProviderPath::default(),
            Some(child) => self
                .string(child)?
                .parse()
                .map_err(|error| self.error(child, format!("provider `{name}`: {error}")))?,
        };
        let kind = match kind.as_str() {
            "openai" => ProviderKind::Openai {
                base_url: self.required_string(node, "base_url")?,
                model: self.required_string(node, "model")?,
                api_key_env: self.child_string(node, "api_key_env")?,
                max_tokens: self.child_int(node, "max_tokens")?,
                temperature: self.child_f32(node, "temperature")?,
                reasoning_effort: self.child_string(node, "reasoning_effort")?,
                send_reasoning: match self.child_string(node, "send_reasoning")?.as_deref() {
                    None | Some("never") => SendReasoning::Never,
                    Some("turn") => SendReasoning::Turn,
                    Some("always") => SendReasoning::Always,
                    Some(other) => {
                        return Err(self.error(
                            node,
                            format!(
                                "provider `{name}`: `send_reasoning` must be \"never\", \"turn\" \
                                 or \"always\", not `{other}`"
                            ),
                        ));
                    }
                },
            },
            "anthropic" => ProviderKind::Anthropic {
                base_url: self
                    .child_string(node, "base_url")?
                    .unwrap_or_else(|| AnthropicConfig::DEFAULT_BASE_URL.to_owned()),
                model: self.required_string(node, "model")?,
                api_key_env: self
                    .child_string(node, "api_key_env")?
                    .unwrap_or_else(|| "ANTHROPIC_API_KEY".to_owned()),
                max_tokens: self
                    .child_int(node, "max_tokens")?
                    .unwrap_or(AnthropicConfig::DEFAULT_MAX_TOKENS),
                effort: self.child_string(node, "effort")?,
                fallbacks: match self.child_string(node, "fallbacks")?.as_deref() {
                    None | Some("default") => true,
                    Some("none") => false,
                    Some(other) => {
                        return Err(self.error(
                            node,
                            format!(
                                "provider `{name}`: `fallbacks` must be \"default\" or \"none\", \
                                 not `{other}`"
                            ),
                        ));
                    }
                },
            },
            "bedrock" => ProviderKind::Bedrock {
                model: self.required_string(node, "model")?,
                region: self.child_string(node, "region")?,
                profile: self.child_string(node, "profile")?,
                max_tokens: self.child_int(node, "max_tokens")?,
                effort: self.child_string(node, "effort")?,
                additional_model_request_fields: match self
                    .child(node, "additional_model_request_fields")?
                {
                    None => None,
                    Some(child) => {
                        let fields: serde_json::Value = serde_json::from_str(&self.string(child)?)
                            .map_err(|error| {
                                self.error(
                                    child,
                                    format!(
                                        "provider `{name}`: `additional_model_request_fields` \
                                         must be a JSON object: {error}"
                                    ),
                                )
                            })?;
                        if !fields.is_object() {
                            return Err(self.error(
                                child,
                                format!(
                                    "provider `{name}`: `additional_model_request_fields` must be \
                                     a JSON object"
                                ),
                            ));
                        }
                        Some(fields)
                    }
                },
                cache: self.child_bool(node, "cache")?.unwrap_or(false),
            },
            "mistral" => ProviderKind::Mistral {
                base_url: self
                    .child_string(node, "base_url")?
                    .unwrap_or_else(|| MistralConfig::DEFAULT_BASE_URL.to_owned()),
                model: self.required_string(node, "model")?,
                api_key_env: self
                    .child_string(node, "api_key_env")?
                    .unwrap_or_else(|| MistralConfig::DEFAULT_API_KEY_ENV.to_owned()),
                max_tokens: self.child_int(node, "max_tokens")?,
                temperature: self.child_f32(node, "temperature")?,
                reasoning_effort: self.child_string(node, "reasoning_effort")?,
            },
            "apple" => ProviderKind::Apple {
                command: self
                    .child_string(node, "command")?
                    .unwrap_or_else(|| AppleConfig::DEFAULT_COMMAND.to_owned()),
                socket: self.child_string(node, "socket")?.map(PathBuf::from),
                max_tokens: self.child_int(node, "max_tokens")?,
                temperature: self.child_f32(node, "temperature")?,
            },
            _ => unreachable!("kinds are checked against `KIND_KEYS`"),
        };
        let mut capabilities = IndexSet::new();
        if let Some(child) = self.child(node, "capabilities")? {
            let owner = format!("provider `{name}`");
            for capability in self.capabilities(child, &owner, false)? {
                if let Capability::ContextSize(_) = capability
                    && capabilities
                        .iter()
                        .any(|have| matches!(have, Capability::ContextSize(_)))
                {
                    return Err(
                        self.error(child, format!("{owner}: `context_size` is declared twice"))
                    );
                }
                capabilities.insert(capability);
            }
        }
        Ok(ProviderConfig {
            path,
            capabilities,
            kind,
        })
    }
}

// MARK: Triggers

impl Source<'_> {
    /// Parses a runner's `trigger`: a command or keys that call an exported
    /// profile.
    fn trigger(&self, node: &KdlNode, name: &str) -> Result<TriggerSpec, ConfigError> {
        for child in node.iter_children() {
            let key = child.name().value();
            if ["patch", "profile", "hook"].contains(&key) {
                return Err(self.error(
                    child,
                    format!(
                        "trigger `{name}`: a trigger calls a tool of the incoming world (the \
                         image's `export`) by address, `call \"./<profile>[/<tool>]\"`, in \
                         place of `{key}`"
                    ),
                ));
            }
            if !["call", "command", "keys", "into", "finish"].contains(&key) {
                return Err(self.error(
                    child,
                    format!("trigger `{name}` has unknown child node `{key}`"),
                ));
            }
        }
        let command = match self.child(node, "command")? {
            None => None,
            Some(child) => {
                let command = self.string(child)?;
                let command = command.strip_prefix('/').unwrap_or(&command);
                if command.is_empty() || command.contains(char::is_whitespace) {
                    return Err(self.error(
                        child,
                        format!("trigger `{name}`: `command` must be one word, e.g. \"/voice\""),
                    ));
                }
                Some(command.to_owned())
            }
        };
        let keys = match self.child(node, "keys")? {
            None => None,
            Some(child) => Some(
                self.string(child)?
                    .parse()
                    .map_err(|error| self.error(child, format!("trigger `{name}`: {error}")))?,
            ),
        };
        let delivery = match self.child(node, "into")? {
            None => Delivery::default(),
            Some(child) => self
                .string(child)?
                .parse()
                .map_err(|error| self.error(child, format!("trigger `{name}`: {error}")))?,
        };
        let address = |child: &KdlNode| {
            self.string(child)?
                .parse::<ExportAddress>()
                .map_err(|error| self.error(child, format!("trigger `{name}`: {error}")))
        };
        let call = match self.child(node, "call")? {
            Some(child) => address(child)?,
            None => {
                return Err(self.error(
                    node,
                    format!("trigger `{name}` is missing `call \"./<profile>[/<tool>]\"`"),
                ));
            }
        };
        Ok(TriggerSpec {
            call,
            command,
            keys,
            delivery,
            finish: self.child(node, "finish")?.map(address).transpose()?,
        })
    }
}

// MARK: Implementations

impl Source<'_> {
    /// Parses a runner's `implement`: an MCP server serving `interface`,
    /// spawned (`command`) or remote (`mcp`). A spawned server runs in the
    /// runner's root, which is filled in once resolved.
    fn implement(&self, node: &KdlNode, interface: &str) -> Result<Transport, ConfigError> {
        let owner = format!("implementation of `{interface}`");
        let mut command = None;
        let mut url = None;
        let mut auth = None;
        let mut env = IndexMap::new();
        for child in node.iter_children() {
            match child.name().value() {
                "command" => {
                    let mut words = self.strings(child)?.into_iter();
                    let program = words.next().ok_or_else(|| {
                        self.error(child, format!("{owner}: `command` needs a program"))
                    })?;
                    command = Some((program, words.collect::<Vec<_>>()));
                }
                "mcp" => url = Some(self.string(child)?),
                "auth" => auth = Some(self.auth(child, &owner)?),
                "env" => {
                    for entry in child.entries() {
                        let (Some(key), Some(value)) = (entry.name(), entry.value().as_string())
                        else {
                            return Err(self.error(
                                child,
                                format!(
                                    "{owner}: `env` takes string properties, e.g. KEY=\"value\""
                                ),
                            ));
                        };
                        env.insert(key.value().to_owned(), value.to_owned());
                    }
                }
                other => {
                    return Err(
                        self.error(child, format!("{owner} has unknown child node `{other}`"))
                    );
                }
            }
        }
        match (command, url) {
            (Some((command, args)), None) => {
                if auth.is_some() {
                    return Err(self.error(
                        node,
                        format!("{owner}: `auth` applies to `mcp` servers, not `command`s"),
                    ));
                }
                Ok(Transport::Stdio {
                    command,
                    args,
                    env,
                    dir: PathBuf::new(),
                })
            }
            (None, Some(url)) => {
                if !env.is_empty() {
                    return Err(self.error(
                        node,
                        format!("{owner}: `env` applies to `command`s, not `mcp` servers"),
                    ));
                }
                Ok(Transport::Http {
                    url,
                    auth: auth.unwrap_or_default(),
                })
            }
            _ => Err(self.error(
                node,
                format!("{owner} needs exactly one of `command` or `mcp`"),
            )),
        }
    }
}

impl Source<'_> {
    /// Parses an `implement`'s `auth`: "none", "bearer" with `env=`, or
    /// "oauth" with optional `client_id=`, `client_secret_env=`, `scope=`,
    /// and `redirect_port=`.
    fn auth(&self, node: &KdlNode, owner: &str) -> Result<Auth, ConfigError> {
        let (args, props) = self.entries(
            node,
            &[
                "env",
                "client_id",
                "client_secret_env",
                "scope",
                "redirect_port",
            ],
        )?;
        let string = |key: &str| -> Result<Option<String>, ConfigError> {
            props
                .get(key)
                .map(|value| {
                    value.as_string().map(str::to_owned).ok_or_else(|| {
                        self.error(node, format!("{owner}: `auth`'s `{key}=` takes a string"))
                    })
                })
                .transpose()
        };
        let only = |allowed: &[&str]| -> Result<(), ConfigError> {
            match props.keys().find(|key| !allowed.contains(key)) {
                Some(key) => Err(self.error(
                    node,
                    format!(
                        "{owner}: `auth \"{}\"` doesn't take `{key}=`",
                        args.first()
                            .and_then(|value| value.as_string())
                            .unwrap_or("")
                    ),
                )),
                None => Ok(()),
            }
        };
        match args.as_slice() {
            [kind] if kind.as_string() == Some("none") => {
                only(&[])?;
                Ok(Auth::None)
            }
            [kind] if kind.as_string() == Some("bearer") => {
                only(&["env"])?;
                let env = string("env")?.ok_or_else(|| {
                    self.error(
                        node,
                        format!(
                            "{owner}: `auth \"bearer\"` needs `env=`, the variable holding the \
                             token"
                        ),
                    )
                })?;
                Ok(Auth::Bearer { env })
            }
            [kind] if kind.as_string() == Some("oauth") => {
                only(&["client_id", "client_secret_env", "scope", "redirect_port"])?;
                let redirect_port = props
                    .get("redirect_port")
                    .map(|value| {
                        value
                            .as_integer()
                            .and_then(|port| u16::try_from(port).ok())
                            .ok_or_else(|| {
                                self.error(
                                    node,
                                    format!("{owner}: `redirect_port=` takes a port number"),
                                )
                            })
                    })
                    .transpose()?;
                let oauth = OAuth {
                    client_id: string("client_id")?,
                    client_secret_env: string("client_secret_env")?,
                    scope: string("scope")?,
                    redirect_port,
                    store: None,
                };
                if oauth.client_secret_env.is_some() && oauth.client_id.is_none() {
                    return Err(self.error(
                        node,
                        format!("{owner}: `client_secret_env=` needs a `client_id=`"),
                    ));
                }
                Ok(Auth::OAuth(oauth))
            }
            _ => Err(self.error(
                node,
                format!("{owner}: `auth` takes \"none\", \"bearer\" with `env=`, or \"oauth\""),
            )),
        }
    }
}

// MARK: Interfaces

impl Source<'_> {
    fn interface(&self, node: &KdlNode) -> Result<Interface, ConfigError> {
        if node.name().value() != "interface" {
            return Err(self.error(node, "the prelude may only define interfaces"));
        }
        let name = self.name(node)?;
        let owner = format!("interface `{name}`");
        let mut binding = None;
        let mut config = None;
        let mut tools: Vec<ToolSpec> = Vec::new();
        for child in node.iter_children() {
            match child.name().value() {
                block @ ("binding" | "config") => {
                    let slot = if block == "binding" {
                        &mut binding
                    } else {
                        &mut config
                    };
                    if slot.is_some() {
                        return Err(self.error(child, format!("{owner} has two `{block}` blocks")));
                    }
                    let owner = format!("{owner} {block}");
                    self.only_params(child, &owner)?;
                    let parameters = self.params(child, &owner)?;
                    if !parameters.descriptions.is_empty() {
                        return Err(self.error(
                            child,
                            format!(
                                "{owner}: {block} descriptions aren't model-facing, so they take \
                                 no variants"
                            ),
                        ));
                    }
                    *slot = Some(parameters.schema);
                }
                "instructions" => {}
                "tool" => {
                    let tool = self.tool(child, &owner)?;
                    if tools.iter().any(|existing| existing.name == tool.name) {
                        return Err(self
                            .error(child, format!("{owner} defines tool `{}` twice", tool.name)));
                    }
                    tools.push(tool);
                }
                other => {
                    return Err(
                        self.error(child, format!("{owner} has unknown child node `{other}`"))
                    );
                }
            }
        }
        if let (Some(Kind::Object(bound)), Some(Kind::Object(configured))) = (
            binding.as_ref().map(|schema: &Schema| &schema.kind),
            config.as_ref().map(|schema: &Schema| &schema.kind),
        ) && let Some(key) = bound
            .properties
            .keys()
            .find(|key| configured.properties.contains_key(*key))
        {
            return Err(self.error(
                node,
                format!("{owner}: `{key}` is in both `binding` and `config`; pick one"),
            ));
        }
        let interface = Interface {
            name,
            binding,
            config,
            instructions: self.child_template(node, "instructions", &owner)?,
            tools,
        };
        self.check_substitutions(node, &interface)?;
        Ok(interface)
    }

    fn tool(&self, node: &KdlNode, interface: &str) -> Result<ToolSpec, ConfigError> {
        let name = self.name(node)?;
        let owner = format!("{interface} tool `{name}`");
        for child in node.iter_children() {
            match child.name().value() {
                "description" | "instructions" | "param" | "returns" => {}
                other => {
                    return Err(
                        self.error(child, format!("{owner} has unknown child node `{other}`"))
                    );
                }
            }
        }
        let returns = match self.child(node, "returns")? {
            Some(child) => self.returns(child, &owner)?,
            None => Schema::any(),
        };
        Ok(ToolSpec {
            returns,
            description: self
                .child_template(node, "description", &owner)?
                .unwrap_or_default(),
            instructions: self.child_template(node, "instructions", &owner)?,
            parameters: self.params(node, &owner)?,
            name,
        })
    }

    /// Parses `returns <type>`, which takes `items=` and `param` children as
    /// a param does, or `returns "any"`. An object is closed unless
    /// `open=#true`. It isn't model-facing, so its descriptions take no
    /// variants.
    fn returns(&self, node: &KdlNode, tool: &str) -> Result<Schema, ConfigError> {
        let owner = format!("{tool} returns");
        let (args, props) = self.entries(node, &["items", "open"])?;
        let [type_name] = args.as_slice() else {
            return Err(self.error(node, format!("{owner} must have a type")));
        };
        let open = match props.get("open") {
            None => false,
            Some(value) => value
                .as_bool()
                .ok_or_else(|| self.error(node, format!("{owner}: `open=` must be a boolean")))?,
        };
        let type_name = type_name
            .as_string()
            .ok_or_else(|| self.error(node, format!("{owner}: the type must be a string")))?;
        let items =
            match props.get("items") {
                None => None,
                Some(value) => Some(value.as_string().ok_or_else(|| {
                    self.error(node, format!("{owner}: `items=` must be a string"))
                })?),
            };
        if open && type_name != "object" {
            return Err(self.error(node, format!("{owner}: only an object may be `open=`")));
        }
        if type_name == "any" {
            if let Some(child) = node.iter_children().next() {
                return Err(self.error(child, format!("{owner}: `any` takes no children")));
            }
            return Ok(Schema::any());
        }
        if let Some(child) = node
            .iter_children()
            .find(|child| !matches!(child.name().value(), "param" | "value"))
        {
            return Err(self.error(
                child,
                format!("{owner} has unknown child node `{}`", child.name().value()),
            ));
        }
        let parameters = self.param_type(node, type_name, items, &owner)?;
        if !parameters.descriptions.is_empty() {
            return Err(self.error(
                node,
                format!("{owner}: its descriptions aren't model-facing, so they take no variants"),
            ));
        }
        let mut schema = parameters.schema;
        if let Kind::Object(object) = &mut schema.kind {
            object.closed = !open;
        }
        Ok(schema)
    }

    /// Checks that the interface's text substitutes only its own tools and
    /// its binding, and, when it declares a binding schema, only keys of
    /// that schema. Config is the runner's, so text can't substitute it.
    fn check_substitutions(
        &self,
        node: &KdlNode,
        interface: &Interface,
    ) -> Result<(), ConfigError> {
        let texts = interface
            .instructions
            .iter()
            .chain(
                interface
                    .tools
                    .iter()
                    .flat_map(|tool| std::iter::once(&tool.description).chain(&tool.instructions)),
            )
            .flat_map(Text::values);
        let keys = match interface.binding.as_ref().map(|schema| &schema.kind) {
            Some(Kind::Object(object)) => Some(&object.properties),
            _ => None,
        };
        for path in texts.flat_map(Template::paths) {
            let shown = path.join(".");
            let problem = match path {
                [scope, tool] if scope == "tool" => interface
                    .tool(tool)
                    .is_none()
                    .then(|| format!("`{{{{{shown}}}}}` names a tool the interface lacks")),
                [scope, key, ..] if scope == "binding" => keys
                    .is_some_and(|keys| !keys.contains_key(key))
                    .then(|| format!("`{{{{{shown}}}}}` names a key its binding lacks")),
                [scope, ..] if scope == "config" => Some(format!(
                    "`{{{{{shown}}}}}`: config is the runner's, so text can't depend on it; \
                     declare the key in `binding` instead"
                )),
                _ => Some(format!(
                    "`{{{{{shown}}}}}` must be `{{{{tool.<name>}}}}` or `{{{{binding.<key>}}}}`"
                )),
            };
            if let Some(problem) = problem {
                return Err(self.error(node, format!("interface `{}`: {problem}", interface.name)));
            }
        }
        Ok(())
    }
}

// MARK: Instances

impl Source<'_> {
    /// Parses a runner's `instance` node: `profile <name> { }` configures
    /// one of its profiles, and `implement <profile> { }` implements one
    /// with an MCP server.
    /// Parses `world <name> { factory …; max N }`: `factory "local" { seed
    /// "<dir>" }`, or `factory { command … }` / `factory { mcp "<url>" }`
    /// for an MCP server implementing the `factory` interface.
    fn runner_world(&self, node: &KdlNode, name: &str) -> Result<RunnerWorld, ConfigError> {
        let owner = format!("world `{name}`");
        if node.entries().len() > 1 {
            return Err(self.error(
                node,
                format!("{owner} takes only its name; its `factory` and `max` go in children"),
            ));
        }
        let mut factory = None;
        let mut max = None;
        for child in node.iter_children() {
            match child.name().value() {
                "factory" => {
                    let (args, _) = self.entries(child, &[])?;
                    let spec = match args.as_slice() {
                        [] => FactorySpec::Remote(self.implement(child, "factory")?),
                        [kind] if kind.as_string() == Some("local") => {
                            let mut seed = None;
                            for grandchild in child.iter_children() {
                                match grandchild.name().value() {
                                    "seed" => seed = Some(PathBuf::from(self.string(grandchild)?)),
                                    other => {
                                        return Err(self.error(
                                            grandchild,
                                            format!(
                                                "{owner}: the `local` factory takes only `seed`, \
                                                 not `{other}`"
                                            ),
                                        ));
                                    }
                                }
                            }
                            FactorySpec::Local { seed }
                        }
                        _ => {
                            return Err(self.error(
                                child,
                                format!(
                                    "{owner}: `factory` is `factory \"local\" {{ seed … }}`, or an \
                                     MCP server: `factory {{ command … }}` or `factory {{ mcp \"<url>\" }}`"
                                ),
                            ));
                        }
                    };
                    if factory.replace(spec).is_some() {
                        return Err(self.error(child, format!("{owner} has two factories")));
                    }
                }
                "max" => {
                    let count = self
                        .value(child)?
                        .as_integer()
                        .and_then(|max| usize::try_from(max).ok())
                        .filter(|max| *max > 0)
                        .ok_or_else(|| {
                            self.error(child, format!("{owner}: `max` is a positive integer"))
                        })?;
                    max = Some(count);
                }
                other => {
                    return Err(self.error(
                        child,
                        format!(
                            "{owner} has unknown child node `{other}` (expected `factory` or `max`); \
                             the runner configures instances' profiles in `instance` nodes"
                        ),
                    ));
                }
            }
        }
        let factory = factory.ok_or_else(|| {
            self.error(
                node,
                format!("{owner} needs a `factory` to make its instances"),
            )
        })?;
        Ok(RunnerWorld { factory, max })
    }

    fn runner_instance(&self, node: &KdlNode, name: &str) -> Result<RunnerInstance, ConfigError> {
        let owner = format!("instance `{name}`");
        if node.entries().len() > 1 {
            return Err(self.error(
                node,
                format!("{owner} takes only its name; its profiles go in children"),
            ));
        }
        let mut world = RunnerInstance::default();
        for child in node.iter_children() {
            match child.name().value() {
                "profile" => {
                    let profile = self.name(child)?;
                    if child.entries().len() > 1 {
                        return Err(self.error(
                            child,
                            format!(
                                "{owner}: profile `{profile}` takes only its name; its config \
                                 goes in children"
                            ),
                        ));
                    }
                    self.insert(
                        &mut world.profiles,
                        child,
                        &format!("{owner} profile"),
                        profile,
                        child.clone(),
                    )?;
                }
                "implement" => {
                    let profile = self.name(child)?;
                    let transport = self.implement(child, &profile)?;
                    self.insert(
                        &mut world.implementations,
                        child,
                        &format!("{owner} implementation of profile"),
                        profile,
                        transport,
                    )?;
                }
                other => {
                    return Err(self.error(
                        child,
                        format!(
                            "{owner} has unknown child node `{other}` (expected `profile` or \
                             `implement`)"
                        ),
                    ));
                }
            }
        }
        Ok(world)
    }
}

// MARK: Middleware

impl Source<'_> {
    /// Parses `middleware { intercept … }`: each intercept selects
    /// invocations by an address pattern (`code/cargo/*`), `world=`,
    /// `interface=` and `caller=` ("agent" or "patch"), and `invoke=`s a
    /// patch of the image.
    /// A `background` selects the same way (agents' calls only) and lets an
    /// agent stop waiting on a covered call after `yield_secs=`, leaving it
    /// running as a job.
    fn middleware(&self, node: &KdlNode) -> Result<Vec<Layer>, ConfigError> {
        if !node.entries().is_empty() {
            return Err(self.error(
                node,
                "`middleware` takes no arguments; its intercepts go in children",
            ));
        }
        node.iter_children()
            .map(|child| {
                let kind = child.name().value();
                let keys: &[&str] = match kind {
                    "intercept" => &["world", "interface", "caller", "invoke"],
                    "background" => &["world", "interface", "yield_secs"],
                    _ => {
                        return Err(self.error(
                            child,
                            format!(
                                "middleware has unknown child `{kind}` (expected `intercept` \
                                 or `background`)"
                            ),
                        ));
                    }
                };
                if child.children().is_some() {
                    return Err(self.error(
                        child,
                        format!("`{kind}` takes an address pattern and properties, not children"),
                    ));
                }
                if ["instance", "profile", "tool"]
                    .iter()
                    .any(|key| child.entry(*key).is_some())
                {
                    return Err(self.error(
                        child,
                        format!(
                            "`{kind}` selects tools by address, with `*` for any segment, e.g. \
                             `{kind} \"code/cargo/*\"`"
                        ),
                    ));
                }
                let (args, props) = self.entries(child, keys)?;
                let tools = match args[..] {
                    [] => Pattern::default(),
                    [pattern] => pattern
                        .as_string()
                        .ok_or_else(|| {
                            self.error(child, format!("`{kind}`'s address pattern is a string"))
                        })?
                        .parse()
                        .map_err(|error| self.error(child, format!("`{kind}`: {error}")))?,
                    _ => {
                        return Err(
                            self.error(child, format!("`{kind}` takes one address pattern"))
                        );
                    }
                };
                let get = |key: &str| -> Result<Option<String>, ConfigError> {
                    props
                        .get(key)
                        .map(|value| {
                            value.as_string().map(str::to_owned).ok_or_else(|| {
                                self.error(child, format!("`{kind} {key}=` must be a string"))
                            })
                        })
                        .transpose()
                };
                let caller = match get("caller")?.as_deref() {
                    None => None,
                    Some("agent") => Some(Caller::Agent),
                    Some("patch") => Some(Caller::Patch),
                    Some(other) => {
                        return Err(self.error(
                            child,
                            format!("`intercept caller=` is \"agent\" or \"patch\", not `{other}`"),
                        ));
                    }
                };
                let kind = if kind == "background" {
                    let secs = props
                        .get("yield_secs")
                        .ok_or_else(|| {
                            self.error(child, "`background` needs `yield_secs=`, how long to wait")
                        })?
                        .as_float()
                        .or_else(|| props["yield_secs"].as_integer().map(|secs| secs as f64))
                        .filter(|secs| secs.is_finite() && *secs >= 0.0)
                        .ok_or_else(|| {
                            self.error(
                                child,
                                "`background yield_secs=` must be a non-negative number",
                            )
                        })?;
                    LayerKind::Background {
                        yield_after: Duration::from_secs_f64(secs),
                    }
                } else {
                    let invoke = get("invoke")?.ok_or_else(|| {
                        self.error(
                            child,
                            "`intercept` needs `invoke=\"./<profile>\"`, the exported profile \
                             whose patch it calls",
                        )
                    })?;
                    let address = invoke
                        .parse::<ExportAddress>()
                        .map_err(|error| self.error(child, format!("`invoke=`: {error}")))?;
                    if address.tool.is_some() {
                        return Err(self.error(
                            child,
                            format!(
                                "`invoke=\"{invoke}\"` names a profile, `./<profile>`: its \
                                 patch's `start` hook takes the call"
                            ),
                        ));
                    }
                    LayerKind::Patch(address.profile)
                };
                Ok(Layer {
                    only: Selector {
                        tools,
                        world: get("world")?,
                        interface: get("interface")?,
                        caller,
                    },
                    kind,
                })
            })
            .collect()
    }
}

// MARK: Profiles

impl Source<'_> {
    /// Parses profile `name` of world `world`.
    fn profile(
        &self,
        node: &KdlNode,
        name: &str,
        interface_name: &str,
        world: &str,
        interfaces: &IndexMap<String, Arc<Interface>>,
    ) -> Result<ProfileSpec, ConfigError> {
        let owner = format!("world `{world}` profile `{name}`");
        let runner_form = |key: &str| {
            let key = if key.is_empty() {
                String::new()
            } else {
                format!("{key} ")
            };
            format!("instance \"<name>\" {{ profile \"{name}\" {{ {key}… }} }}")
        };
        // The interface, if it's known, says where a misplaced key belongs.
        let named = interfaces.get(interface_name);
        let keys = |schema: fn(&Interface) -> Option<&Schema>| -> Vec<String> {
            match named
                .and_then(|interface| schema(interface))
                .map(|schema| &schema.kind)
            {
                Some(Kind::Object(object)) => object.properties.keys().cloned().collect(),
                _ => Vec::new(),
            }
        };
        let bound = keys(|interface| interface.binding.as_ref());
        let configured = keys(|interface| interface.config.as_ref());
        for child in node.iter_children() {
            let retired = match child.name().value() {
                "only" | "except" | "binding" | "as" => continue,
                "interface" => format!(
                    "the interface is the profile's argument: `profile {name} \"{}\"`",
                    self.string(child)?
                ),
                "config" => format!(
                    "config is the runner's: give it in runner.kdl as `{}`{}",
                    runner_form(""),
                    if bound.is_empty() {
                        String::new()
                    } else {
                        format!(
                            ", and bind {} here in `binding {{ }}`",
                            bound
                                .iter()
                                .map(|key| format!("`{key}`"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    }
                ),
                "kind" => "`kind` is now `interface`, e.g. `interface \"fs\"`".to_owned(),
                "write" => "`write` is retired; select tools with `only` or `except`".to_owned(),
                "prefix" => {
                    "`prefix` is retired; rename tools with `as`, e.g. `as \"deps_*\"`".to_owned()
                }
                key if bound.iter().any(|bound| bound == key) => {
                    format!("move `{key}` into the profile's `binding {{ }}` block")
                }
                key if configured.iter().any(|configured| configured == key) => format!(
                    "`{key}` is config, which the runner supplies: give it in runner.kdl as `{}`",
                    runner_form(key)
                ),
                "agent" | "description" => format!(
                    "a profile calls a patch through its interface, e.g. `profile {name} \
                     \"{PATCH_INTERFACE}{name}\"`"
                ),
                other => format!("unknown child node `{other}`"),
            };
            return Err(self.error(child, format!("{owner}: {retired}")));
        }
        let interface = interfaces.get(interface_name).ok_or_else(|| {
            self.error(
                node,
                format!("{owner} uses unknown interface `{interface_name}`"),
            )
        })?;
        let selection = match (self.child(node, "only")?, self.child(node, "except")?) {
            (None, None) => Selection::All,
            (Some(only), None) => Selection::Only(self.strings(only)?),
            (None, Some(except)) => Selection::Except(self.strings(except)?),
            (Some(_), Some(except)) => {
                return Err(self.error(except, format!("{owner} has both `only` and `except`")));
            }
        };
        let binding = match self.child(node, "binding")? {
            None => Value::Object(Map::new()),
            Some(binding) => {
                if !binding.entries().is_empty() {
                    return Err(
                        self.error(binding, format!("{owner}: `binding` takes no arguments"))
                    );
                }
                self.misplaced(binding, interface.config.as_ref(), |key| {
                    format!(
                        "{owner}: `{key}` is config, which the runner supplies: give it in \
                         runner.kdl as `{}`",
                        runner_form(key)
                    )
                })?;
                self.config_object(binding, interface.binding.as_ref())?
            }
        };
        let rename = match self.child(node, "as")? {
            None => None,
            Some(child) => Some(self.rename(child, &owner)?),
        };
        let profile = ProfileSpec {
            name: name.to_owned(),
            interface: interface.clone(),
            selection,
            binding,
            config: Value::Object(Map::new()),
            rename,
        };
        profile.check().map_err(|error| self.error(node, error))?;
        Ok(profile)
    }

    /// Rejects a child of `node` that `other`, the schema of the other kind
    /// of profile parameter, declares, with `message`.
    fn misplaced(
        &self,
        node: &KdlNode,
        other: Option<&Schema>,
        message: impl Fn(&str) -> String,
    ) -> Result<(), ConfigError> {
        let Some(Kind::Object(other)) = other.map(|schema| &schema.kind) else {
            return Ok(());
        };
        match node
            .iter_children()
            .find(|child| other.properties.contains_key(child.name().value()))
        {
            Some(child) => Err(self.error(child, message(child.name().value()))),
            None => Ok(()),
        }
    }

    /// Converts a binding or config block's children to a JSON object. With a schema,
    /// each key's schema decides its shape: an array collects every argument
    /// of every node with that name, so a single `allow` node still makes an
    /// array, and an object takes its node's children. Without one, a key
    /// with one argument is a scalar; a key that repeats or has several
    /// arguments, an array; a key with children, an object.
    fn config_object(&self, node: &KdlNode, schema: Option<&Schema>) -> Result<Value, ConfigError> {
        let object = match schema.map(|schema| &schema.kind) {
            Some(Kind::Object(object)) => Some(object),
            _ => None,
        };
        let mut groups: IndexMap<&str, Vec<&KdlNode>> = IndexMap::new();
        for child in node.iter_children() {
            groups.entry(child.name().value()).or_default().push(child);
        }
        let mut map = Map::new();
        for (key, nodes) in groups {
            let property = match object {
                Some(object) => match object.properties.get(key) {
                    Some(property) => Some(property),
                    None if object.closed => {
                        let expected = object
                            .properties
                            .keys()
                            .map(|key| format!("`{key}`"))
                            .collect::<Vec<_>>();
                        let expected = if expected.is_empty() {
                            "it takes none".to_owned()
                        } else {
                            format!("expected {}", expected.join(", "))
                        };
                        return Err(
                            self.error(nodes[0], format!("unknown config key `{key}`; {expected}"))
                        );
                    }
                    None => None,
                },
                None => None,
            };
            map.insert(key.to_owned(), self.config_value(key, &nodes, property)?);
        }
        Ok(Value::Object(map))
    }

    fn config_value(
        &self,
        key: &str,
        nodes: &[&KdlNode],
        schema: Option<&Schema>,
    ) -> Result<Value, ConfigError> {
        match schema.map(|schema| &schema.kind) {
            Some(Kind::Array(items)) => {
                let mut values = Vec::new();
                for node in nodes {
                    let (args, _) = self.entries(node, &[])?;
                    if node.children().is_some() {
                        if !args.is_empty() {
                            return Err(self.error(
                                node,
                                format!("config key `{key}` has both arguments and children"),
                            ));
                        }
                        values.push(self.config_object(node, Some(items))?);
                    }
                    for arg in args {
                        values.push(self.json(node, arg)?);
                    }
                }
                Ok(Value::Array(values))
            }
            Some(Kind::Any) | None if nodes.len() > 1 => nodes
                .iter()
                .map(|node| self.loose(key, node))
                .collect::<Result<_, _>>()
                .map(Value::Array),
            Some(Kind::Any) | None => self.loose(key, nodes[0]),
            Some(_) if nodes.len() > 1 => Err(self.error(
                nodes[1],
                format!("config key `{key}` appears more than once"),
            )),
            Some(Kind::Object(_)) => {
                if !self.entries(nodes[0], &[])?.0.is_empty() {
                    return Err(self.error(
                        nodes[0],
                        format!("config key `{key}` takes children, not arguments"),
                    ));
                }
                self.config_object(nodes[0], schema)
            }
            Some(_) => {
                let value = self.value(nodes[0])?;
                self.json(nodes[0], value)
            }
        }
    }

    /// Converts a node with no schema to guide it.
    fn loose(&self, key: &str, node: &KdlNode) -> Result<Value, ConfigError> {
        let (args, _) = self.entries(node, &[])?;
        match (args.as_slice(), node.children().is_some()) {
            ([], true) => self.config_object(node, None),
            ([value], false) => self.json(node, value),
            ([], false) => Err(self.error(node, format!("config key `{key}` has no value"))),
            (values, false) => values
                .iter()
                .map(|value| self.json(node, value))
                .collect::<Result<_, _>>()
                .map(Value::Array),
            (_, true) => Err(self.error(
                node,
                format!("config key `{key}` has both arguments and children"),
            )),
        }
    }

    fn json(&self, node: &KdlNode, value: &KdlValue) -> Result<Value, ConfigError> {
        Ok(match value {
            KdlValue::String(text) => Value::String(text.clone()),
            KdlValue::Integer(integer) => i64::try_from(*integer)
                .map(Value::from)
                .or_else(|_| u64::try_from(*integer).map(Value::from))
                .map_err(|_| self.error(node, format!("{integer} is too large")))?,
            KdlValue::Float(float) => Number::from_f64(*float)
                .map(Value::Number)
                .ok_or_else(|| self.error(node, format!("{float} is not a finite number")))?,
            KdlValue::Bool(boolean) => Value::Bool(*boolean),
            KdlValue::Null => Value::Null,
        })
    }
}

// MARK: Agents

impl Source<'_> {
    /// The children of an agent node that configure it; the rest route its
    /// outputs.
    const AGENT_KEYS: &'static [&'static str] =
        &["provider", "system", "prompt", "using", "max_turns", "exit"];

    /// Parses patch node `node`, an agent named `name` (`<patch>/<node>`).
    /// Its children that aren't [`Self::AGENT_KEYS`] are routes, which the
    /// patch checks.
    fn agent(&self, node: &KdlNode, name: &str, owner: &str) -> Result<AgentSpec, ConfigError> {
        let mut exits = Vec::new();
        for child in node.iter_children() {
            match child.name().value() {
                "exit" => exits.push(self.exit(child, owner)?),
                "world" => {
                    return Err(self.error(
                        child,
                        format!(
                            "{owner}: an agent can't hold a world; define it at the top level and \
                             name an instance of it, e.g. `world \"tools\" {{ … }}`, `instance \
                             \"tools\" \"tools\"`, and `using \"tools\"`"
                        ),
                    ));
                }
                "description" => {
                    return Err(self.error(
                        child,
                        format!(
                            "{owner}: `description` describes the patch to its callers, so it \
                             belongs to the patch"
                        ),
                    ));
                }
                _ => {}
            }
        }
        let prompt = self.prompt(node, owner)?;
        Ok(AgentSpec {
            name: name.to_owned(),
            provider: self.required_string(node, "provider")?,
            system: self.child_text(node, "system", owner)?.unwrap_or_default(),
            prompt,
            instance: self.using(node, owner)?,
            exits,
            max_turns: self.max_turns(node, owner)?,
        })
    }

    /// Parses an agent's `max_turns`: a count, or `unlimited`, the default.
    fn max_turns(&self, node: &KdlNode, owner: &str) -> Result<Option<usize>, ConfigError> {
        let Some(child) = self.child(node, "max_turns")? else {
            return Ok(None);
        };
        let value = self.value(child)?;
        if value.as_string() == Some("unlimited") {
            return Ok(None);
        }
        value
            .as_integer()
            .and_then(|turns| usize::try_from(turns).ok())
            .filter(|turns| *turns > 0)
            .map(Some)
            .ok_or_else(|| {
                self.error(
                    child,
                    format!("{owner}: `max_turns` is a positive integer, or `unlimited`"),
                )
            })
    }

    /// Parses `instance <name> "<world>"` (or `input`): an instance of a
    /// world, which agents and scripts name with `using`, and calls by
    /// address. Where it's declared says who owns it.
    fn instance(
        &self,
        node: &KdlNode,
        name: &str,
        owner: InstanceOwner,
    ) -> Result<ImageInstance, ConfigError> {
        let kind = node.name().value();
        let what = format!("{kind} `{name}`");
        // What an instance of a module's world passes as its inputs.
        let mut inputs = IndexMap::new();
        for child in node.iter_children() {
            if kind != "instance" || child.name().value() != "input" {
                return Err(self.error(
                    child,
                    format!(
                        "{what} takes no children but an instance of a module's world's \
                         `input <name> \"<instance>\"`"
                    ),
                ));
            }
            let input = self.name(child)?;
            let (args, _) = self.entries(child, &[])?;
            let passed = match args.as_slice() {
                [_, passed] => passed.as_string().map(str::to_owned),
                _ => None,
            }
            .ok_or_else(|| {
                self.error(
                    child,
                    format!("{what}: `input {input} \"<instance>\"` names what it passes"),
                )
            })?;
            self.insert(&mut inputs, child, "input", input, passed)?;
        }
        if node.entry("scope").is_some() {
            return Err(self.error(
                node,
                format!(
                    "{what}: `scope=` is gone; where an instance is declared says when it's \
                     minted: in a patch, one per entry into it; at the top level, one per \
                     instance of the image; as an `input`, whatever its instantiator passes"
                ),
            ));
        }
        let (args, _) = self.entries(node, &[])?;
        let world = match args.as_slice() {
            [_, world] => world.as_string().map(str::to_owned),
            _ => None,
        }
        .ok_or_else(|| {
            self.error(
                node,
                format!("{what} names the world it instantiates: `{kind} \"{name}\" \"<world>\"`"),
            )
        })?;
        Ok(ImageInstance {
            world,
            owner,
            inputs,
        })
    }

    /// Returns an agent's prompt, checking that every variant infers the
    /// same input.
    pub(crate) fn prompt(
        &self,
        node: &KdlNode,
        owner: &str,
    ) -> Result<Text<Template>, ConfigError> {
        let prompt = match self.child_template(node, "prompt", owner)? {
            Some(prompt) => prompt,
            None => Text::plain(
                DEFAULT_PROMPT
                    .parse()
                    .expect("the default prompt is a valid template"),
            ),
        };
        self.check_prompt(self.child(node, "prompt")?.unwrap_or(node), owner, &prompt)?;
        Ok(prompt)
    }

    /// Checks that every variant of a prompt infers the same input schema:
    /// an agent's hook can't depend on its model.
    fn check_prompt(
        &self,
        node: &KdlNode,
        owner: &str,
        prompt: &Text<Template>,
    ) -> Result<(), ConfigError> {
        let mut labeled = prompt
            .fallback
            .iter()
            .map(|template| ("the fallback".to_owned(), template))
            .chain(
                prompt
                    .variants
                    .iter()
                    .map(|(path, template)| (format!("`{path}`"), template)),
            );
        let Some((first, template)) = labeled.next() else {
            return Ok(());
        };
        let expected = template.schema();
        for (label, template) in labeled {
            let schema = template.schema();
            if schema != expected {
                return Err(self.error(
                    node,
                    format!(
                        "{owner}: every `prompt` variant must infer the same input, but {label} \
                         infers {} and {first} infers {}",
                        schema.brief(),
                        expected.brief()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Parses world `name`'s profiles; its caller checks its name. A profile
    /// is `profile <name> "<interface>"`, the interface defaulting to its
    /// name; a patch's is `patch:<patch>`.
    fn world(
        &self,
        node: &KdlNode,
        name: &str,
        interfaces: &IndexMap<String, Arc<Interface>>,
    ) -> Result<World, ConfigError> {
        let owner = format!("world `{name}`");
        let mut profiles = IndexMap::new();
        for child in node.iter_children() {
            let (profile, spec) = match child.name().value() {
                "profile" => {
                    let profile = self.name(child)?;
                    let (args, _) = self.entries(child, &[])?;
                    let interface = match args[..] {
                        [_] => profile.clone(),
                        [_, interface] => {
                            interface.as_string().map(str::to_owned).ok_or_else(|| {
                                self.error(child, format!("{owner}: an interface is a string"))
                            })?
                        }
                        _ => {
                            return Err(self.error(
                                child,
                                format!(
                                    "{owner}: profile `{profile}` takes its name and an \
                                     interface; `as` and the rest go in children"
                                ),
                            ));
                        }
                    };
                    let spec = self.profile(child, &profile, &interface, name, interfaces)?;
                    (profile, spec)
                }
                "agent" => {
                    let agent = self.name(child)?;
                    return Err(self.error(
                        child,
                        format!(
                            "{owner}: agents are patch nodes now, and a world calls a patch: \
                             `patch \"{agent}\"`"
                        ),
                    ));
                }
                "patch" => {
                    let patch = self.name(child)?;
                    return Err(self.error(
                        child,
                        format!(
                            "{owner}: a patch is a profile of its interface, \
                             `profile {patch} \"{PATCH_INTERFACE}{patch}\"`"
                        ),
                    ));
                }
                other => {
                    return Err(self.error(
                        child,
                        format!("{owner} has unknown child node `{other}` (expected `profile`)"),
                    ));
                }
            };
            self.insert(
                &mut profiles,
                child,
                &format!("{owner} profile"),
                profile,
                spec,
            )?;
        }
        Ok(profiles)
    }

    /// Parses an `as` node's rename.
    fn rename(&self, node: &KdlNode, owner: &str) -> Result<Rename, ConfigError> {
        self.string(node)?
            .parse()
            .map_err(|error| self.error(node, format!("{owner}: {error}")))
    }

    pub(crate) fn exit(&self, node: &KdlNode, agent: &str) -> Result<ExitSpec, ConfigError> {
        let name = self.name(node)?;
        let owner = format!("{agent} exit `{name}`");
        for child in node.iter_children() {
            match child.name().value() {
                "description" | "param" => {}
                other => {
                    return Err(
                        self.error(child, format!("{owner} has unknown child node `{other}`"))
                    );
                }
            }
        }
        Ok(ExitSpec {
            description: self
                .child_text(node, "description", &owner)?
                .unwrap_or_default(),
            parameters: self.params(node, &owner)?,
            name,
        })
    }
}

// MARK: Patches

impl Source<'_> {
    /// Parses a `patch` block. Each node lists its outputs as children, each
    /// naming the nodes it goes to: `success "ask"`, or `out "a" "b"` for a
    /// thread to each.
    fn patch(
        &self,
        node: &KdlNode,
        name: &str,
        worlds: &IndexMap<String, World>,
        instances: &IndexMap<String, ImageInstance>,
    ) -> Result<PatchConfig, ConfigError> {
        let owner = format!("patch `{name}`");
        if node.entries().len() > 1 {
            return Err(self.error(
                node,
                format!("{owner} takes only its name; its nodes go in children"),
            ));
        }
        let mut patch = PatchConfig {
            description: self.child_text(node, "description", &owner)?,
            ..PatchConfig::default()
        };
        // Each node's routes: (route, owner, node, output, targets), checked
        // once every node is known.
        let mut routes: Vec<(&KdlNode, String, String, &str, Vec<String>)> = Vec::new();
        for child in node.iter_children() {
            let kind = child.name().value();
            // Instances are gathered before patches are parsed.
            if kind == "description" || kind == "instance" {
                continue;
            }
            let id = match kind {
                "agent" => self.agent_id(child, &owner)?,
                _ => self.name(child)?,
            };
            let owner = format!("{owner} {kind} `{id}`");
            // The outputs it has; an agent's are its exits.
            let outputs: Vec<String> = match kind {
                "hook" | "render" | "wait" | "select" => vec![OUT.to_owned()],
                "call" | "script" | "next" => vec![SUCCESS.to_owned(), ERROR.to_owned()],
                "terminal" | "agent" => Vec::new(),
                other => {
                    return Err(self.error(
                        child,
                        format!(
                            "patch `{name}` has unknown node kind `{other}` (expected hook, \
                             terminal, call, next, script, render, agent, wait or select)"
                        ),
                    ));
                }
            };
            let (spec, outputs) = match kind {
                // An intercept's `done` carries whatever the tool returns.
                "terminal" if self.child(child, "returns")?.is_some() => {
                    self.entries_named(child, &[], &owner)?;
                    if child
                        .iter_children()
                        .any(|grandchild| grandchild.name().value() == "param")
                    {
                        return Err(self.error(
                            child,
                            format!("{owner} takes `param`s or `returns`, not both"),
                        ));
                    }
                    let returns = self.child(child, "returns")?.expect("checked above");
                    (PatchNode::Terminal(self.returns(returns, &owner)?), outputs)
                }
                "next" => {
                    self.entries_named(child, &[], &owner)?;
                    (PatchNode::Next, outputs)
                }
                "hook" | "terminal" => {
                    self.entries_named(child, &[], &owner)?;
                    let parameters = self.params(child, &owner)?;
                    if !parameters.descriptions.is_empty() {
                        return Err(self.error(
                            child,
                            format!(
                                "{owner}: its descriptions aren't model-facing, so they take no \
                                 variants"
                            ),
                        ));
                    }
                    if kind == "hook" {
                        (PatchNode::Hook(parameters.schema), outputs)
                    } else {
                        (PatchNode::Terminal(parameters.schema), outputs)
                    }
                }
                "call" => {
                    if ["instance", "profile", "tool"]
                        .iter()
                        .any(|key| child.entry(*key).is_some())
                    {
                        return Err(self.error(
                            child,
                            format!(
                                "{owner}: `call` names its tool by address, e.g. `call {} \
                                 \"code/workspace/read_file\"`",
                                self.name(child)?
                            ),
                        ));
                    }
                    let (args, _) = self.entries(child, &[])?;
                    let [_, address] = args[..] else {
                        return Err(self.error(
                            child,
                            format!(
                                "{owner}: `call` takes its id and a tool's address, \
                                 `<instance>/<profile>/<tool>`"
                            ),
                        ));
                    };
                    let address = self.address(child, address, Depth::Tool, &owner)?;
                    let (profile, tool) = address.profile_tool().expect("a tool's address");
                    let world = instances
                        .get(&address.instance)
                        .and_then(|instance| worlds.get(&instance.world))
                        .ok_or_else(|| {
                            self.error(
                                child,
                                format!("{owner} names unknown instance `{}`", address.instance),
                            )
                        })?;
                    let spec = world.get(profile).ok_or_else(|| {
                        self.error(
                            child,
                            format!(
                                "{owner}: instance `{}` has no profile `{profile}`",
                                address.instance
                            ),
                        )
                    })?;
                    if !spec.check()?.iter().any(|selected| selected.name == tool) {
                        return Err(self.error(
                            child,
                            format!("{owner}: profile `{profile}` doesn't select a tool `{tool}`"),
                        ));
                    }
                    let args = CallArgs { tool: address };
                    (PatchNode::Call(args), outputs)
                }
                "script" => {
                    if ["instance", "profile"]
                        .iter()
                        .any(|key| child.entry(*key).is_some())
                    {
                        return Err(self.error(
                            child,
                            format!(
                                "{owner}: a script names its instance with `using \"<instance>\"`, \
                                 and imports a profile's tools from `iv:<instance>/<profile>`"
                            ),
                        ));
                    }
                    self.entries_named(child, &[], &owner)?;
                    let instance = self.using(child, &owner)?;
                    if let Some(instance) = &instance
                        && !instances.contains_key(instance)
                    {
                        return Err(self.error(
                            child,
                            format!("{owner} names unknown instance `{instance}`"),
                        ));
                    }
                    let parameters = self.params(child, &owner)?;
                    if !parameters.descriptions.is_empty() {
                        return Err(self.error(
                            child,
                            format!(
                                "{owner}: its descriptions aren't model-facing, so they take no \
                                 variants"
                            ),
                        ));
                    }
                    let returns = match self.child(child, "returns")? {
                        Some(returns) => self.returns(returns, &owner)?,
                        None => Schema::any(),
                    };
                    let source = self
                        .child(child, "source")?
                        .map(|source| self.string(source))
                        .transpose()?
                        .ok_or_else(|| {
                            self.error(
                                child,
                                format!(
                                    "{owner} needs its `source`, a module whose default export \
                                     runs it"
                                ),
                            )
                        })?;
                    let args = ScriptArgs {
                        instance,
                        source,
                        input: parameters.schema,
                        returns,
                    };
                    (PatchNode::Script(Box::new(args)), outputs)
                }
                "render" => {
                    self.entries_named(child, &[], &owner)?;
                    let mut fields = IndexMap::new();
                    for field in child
                        .iter_children()
                        .filter(|grandchild| grandchild.name().value() == "field")
                    {
                        let key = self.name(field)?;
                        let template = match self.entries(field, &[])?.0.as_slice() {
                            [_, template] => template.as_string(),
                            _ => None,
                        }
                        .ok_or_else(|| {
                            self.error(field, format!("{owner} field `{key}` needs a template"))
                        })?;
                        let template: Template = template.parse().map_err(|error| {
                            self.error(field, format!("{owner} field `{key}`: {error}"))
                        })?;
                        self.insert(&mut fields, field, &format!("{owner} field"), key, template)?;
                    }
                    (PatchNode::Render(ObjectArgs { fields }), outputs)
                }
                "agent" => {
                    let agent = self.agent(child, &format!("{name}/{id}"), &owner)?;
                    let outputs = agent
                        .outputs()
                        .into_iter()
                        .map(|(output, _)| output)
                        .collect();
                    (PatchNode::Agent(Box::new(agent)), outputs)
                }
                _ => {
                    self.entries_named(child, &[], &owner)?;
                    let join = if kind == "wait" {
                        PatchNode::Wait
                    } else {
                        PatchNode::Select
                    };
                    (join, outputs)
                }
            };
            // Children that aren't routes.
            let reserved: &[&str] = match kind {
                "hook" => &["param"],
                "terminal" => &["param", "returns"],
                "script" => &["param", "returns", "source", "using"],
                "render" => &["field"],
                "agent" => Self::AGENT_KEYS,
                _ => &[],
            };
            for route in child
                .iter_children()
                .filter(|grandchild| !reserved.contains(&grandchild.name().value()))
            {
                let output = route.name().value();
                if !outputs.iter().any(|known| known == output) {
                    let expected = if outputs.is_empty() {
                        "it has no outputs".to_owned()
                    } else {
                        format!(
                            "its outputs are {}",
                            outputs
                                .iter()
                                .map(|output| format!("`{output}`"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    return Err(self.error(
                        route,
                        format!("{owner} has no output `{output}`; {expected}"),
                    ));
                }
                let (targets, _) = self.entries(route, &[])?;
                let targets = targets
                    .iter()
                    .map(|target| target.as_string().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
                    .filter(|targets| !targets.is_empty())
                    .ok_or_else(|| {
                        self.error(
                            route,
                            format!("{owner} output `{output}` must name the nodes it goes to"),
                        )
                    })?;
                routes.push((route, owner.clone(), id.clone(), output, targets));
            }
            self.insert(
                &mut patch.nodes,
                child,
                &format!("patch `{name}` node"),
                id,
                spec,
            )?;
        }
        for (route, owner, from, output, targets) in routes {
            for target in targets {
                match patch.nodes.get(&target) {
                    None => {
                        return Err(self.error(
                            route,
                            format!("{owner} output `{output}` goes to unknown node `{target}`"),
                        ));
                    }
                    Some(PatchNode::Hook(_)) => {
                        return Err(self.error(
                            route,
                            format!(
                                "{owner} output `{output}` goes to hook `{target}`; hooks have no \
                                 incoming edges"
                            ),
                        ));
                    }
                    Some(_) => patch.edges.push(Edge {
                        from: from.as_str().into(),
                        output: output.into(),
                        to: target.as_str().into(),
                    }),
                }
            }
        }
        if !patch
            .nodes
            .values()
            .any(|node| matches!(node, PatchNode::Hook(_)))
        {
            return Err(self.error(node, format!("{owner} has no hooks")));
        }
        Ok(patch)
    }

    /// Returns an agent node's id, refusing the form that named a top-level
    /// agent, `agent <id> "<agent>"`.
    fn agent_id(&self, node: &KdlNode, owner: &str) -> Result<String, ConfigError> {
        match self.entries(node, &[])?.0.as_slice() {
            [id, agent, ..] => Err(self.error(
                node,
                format!(
                    "{owner} agent `{}`: agents are written inline now: give this node agent \
                     `{}`'s definition, `agent {} {{ provider …; prompt …; exit … }}`, beside its \
                     routes",
                    id.as_string().unwrap_or_default(),
                    agent.as_string().unwrap_or_default(),
                    id.as_string().unwrap_or_default(),
                ),
            )),
            _ => self.name(node),
        }
    }

    /// Returns patch `node`'s interface, `patch:<name>`: a tool per hook. It
    /// runs before worlds parse, so a world can call any patch.
    fn patch_interface(&self, node: &KdlNode, name: &str) -> Result<Interface, ConfigError> {
        let owner = format!("patch `{name}`");
        let mut hooks = Vec::new();
        for hook in node
            .iter_children()
            .filter(|child| child.name().value() == "hook")
        {
            hooks.push((self.name(hook)?, self.params(hook, &owner)?.schema));
        }
        let description = self.child_text(node, "description", &owner)?;
        Ok(ivagent::agent::interface(
            name,
            hooks
                .iter()
                .map(|(hook, schema)| (hook.as_str(), schema.clone())),
            description.as_ref(),
        ))
    }

    /// Returns `node`'s properties, rejecting any argument but its name.
    fn entries_named<'n>(
        &self,
        node: &'n KdlNode,
        allowed: &[&str],
        owner: &str,
    ) -> Result<IndexMap<&'n str, &'n KdlValue>, ConfigError> {
        let (args, props) = self.entries(node, allowed)?;
        if args.len() > 1 {
            return Err(self.error(node, format!("{owner} takes only its id as an argument")));
        }
        Ok(props)
    }

    /// Parses `node`'s `using`, an instance's address, if it has one.
    fn using(&self, node: &KdlNode, owner: &str) -> Result<Option<String>, ConfigError> {
        let Some(using) = self.child(node, "using")? else {
            return Ok(None);
        };
        let (args, _) = self.entries(using, &[])?;
        let [address] = args[..] else {
            return Err(self.error(using, format!("{owner}: `using` takes an instance")));
        };
        Ok(Some(
            self.address(using, address, Depth::Instance, owner)?
                .instance,
        ))
    }

    /// Parses `value`, an entry of `node`, as an address at `depth`.
    fn address(
        &self,
        node: &KdlNode,
        value: &KdlValue,
        depth: Depth,
        owner: &str,
    ) -> Result<Address, ConfigError> {
        let text = value.as_string().ok_or_else(|| {
            self.error(
                node,
                format!("{owner}: an address is a string, {}", depth.form()),
            )
        })?;
        Address::parse_at(text, depth)
            .map_err(|error| self.error(node, format!("{owner}: {error}")))
    }
}

// MARK: Parameters

struct Param {
    name: String,
    schema: Schema,
    optional: bool,
    /// Description variants of this parameter and those nested in it, by
    /// paths starting with its name.
    descriptions: Vec<(Vec<String>, Text)>,
}

impl Source<'_> {
    /// Rejects children of `node` other than `param`.
    fn only_params(&self, node: &KdlNode, owner: &str) -> Result<(), ConfigError> {
        match node
            .iter_children()
            .find(|child| child.name().value() != "param")
        {
            Some(child) => Err(self.error(
                child,
                format!("{owner} has unknown child node `{}`", child.name().value()),
            )),
            None => Ok(()),
        }
    }

    /// Returns the parameters `node`'s `param` children declare, as a closed
    /// object.
    fn params(&self, node: &KdlNode, owner: &str) -> Result<Parameters, ConfigError> {
        let params = node
            .iter_children()
            .filter(|child| child.name().value() == "param")
            .map(|child| self.param(child, owner))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(object_parameters(params))
    }

    /// Parses `param <name> <type>`. Its description is either a
    /// `description=` property or, to vary by provider, a `description`
    /// child.
    fn param(&self, node: &KdlNode, owner: &str) -> Result<Param, ConfigError> {
        let (args, props) = self.entries(node, &["description", "optional", "items"])?;
        let [name, type_name] = args.as_slice() else {
            return Err(self.error(node, format!("{owner} param must have a name and a type")));
        };
        let (Some(name), Some(type_name)) = (name.as_string(), type_name.as_string()) else {
            return Err(self.error(
                node,
                format!("{owner} param's name and type must be strings"),
            ));
        };
        let owner = format!("{owner} param `{name}`");
        let string_prop = |key: &str| {
            props
                .get(key)
                .map(|value| {
                    value.as_string().ok_or_else(|| {
                        self.error(node, format!("{owner}: `{key}=` must be a string"))
                    })
                })
                .transpose()
        };
        let items = string_prop("items")?;
        let optional = match props.get("optional") {
            None => false,
            Some(value) => value.as_bool().ok_or_else(|| {
                self.error(node, format!("{owner}: `optional=` must be a boolean"))
            })?,
        };
        if let Some(child) = node
            .iter_children()
            .find(|child| !matches!(child.name().value(), "param" | "value" | "description"))
        {
            return Err(self.error(
                child,
                format!("{owner} has unknown child node `{}`", child.name().value()),
            ));
        }
        let mut descriptions = Vec::new();
        let description = match (
            string_prop("description")?,
            self.child_text(node, "description", &owner)?,
        ) {
            (Some(_), Some(_)) => {
                return Err(self.error(
                    node,
                    format!("{owner} has both `description=` and a `description` child"),
                ));
            }
            (Some(text), None) => Some(text.to_owned()),
            (None, Some(text)) if text.variants.is_empty() => text.fallback,
            (None, Some(text)) => {
                let fallback = text.fallback.clone();
                descriptions.push((vec![name.to_owned()], text));
                fallback
            }
            (None, None) => None,
        };
        let nested = self.param_type(node, type_name, items, &owner)?;
        descriptions.extend(nested.descriptions.into_iter().map(|(path, text)| {
            let path = std::iter::once(name.to_owned()).chain(path).collect();
            (path, text)
        }));
        let mut schema = nested.schema;
        if let Some(description) = description {
            schema = schema.describe(description);
        }
        Ok(Param {
            name: name.to_owned(),
            schema,
            optional,
            descriptions,
        })
    }

    fn param_type(
        &self,
        node: &KdlNode,
        type_name: &str,
        items: Option<&str>,
        owner: &str,
    ) -> Result<Parameters, ConfigError> {
        let scalar = |name: &str| match name {
            "string" => Some(Schema::string()),
            "integer" => Some(Schema::integer()),
            "number" => Some(Schema::number()),
            "boolean" => Some(Schema::boolean()),
            _ => None,
        };
        let enumerated = type_name == "enum" || (type_name == "array" && items == Some("enum"));
        if !enumerated
            && let Some(child) = node
                .iter_children()
                .find(|child| child.name().value() == "value")
        {
            return Err(self.error(
                child,
                format!("{owner}: only an enum (or an array of them) takes `value`s"),
            ));
        }
        if let Some(schema) = scalar(type_name) {
            return Ok(schema.into());
        }
        match type_name {
            "enum" => Ok(self.enum_values(node, owner)?.into()),
            "array" => {
                let items = items
                    .ok_or_else(|| self.error(node, format!("{owner}: an array needs `items=`")))?;
                // Description paths pass through arrays to their items.
                let element = match items {
                    "object" => self.params(node, owner)?,
                    "enum" => self.enum_values(node, owner)?.into(),
                    other => scalar(other)
                        .ok_or_else(|| {
                            self.error(
                                node,
                                format!(
                                    "{owner}: `items=` must be a scalar type, \"enum\" or \
                                     \"object\", not `{other}`"
                                ),
                            )
                        })?
                        .into(),
                };
                Ok(Parameters {
                    schema: Schema::array(element.schema),
                    descriptions: element.descriptions,
                })
            }
            "object" => self.params(node, owner),
            // Any JSON value, e.g. an intercepted call's arguments.
            "any" => Ok(Schema::any().into()),
            other => Err(self.error(
                node,
                format!(
                    "{owner}: unknown type `{other}` (expected string, integer, number, boolean, \
                     enum, array, object or any)"
                ),
            )),
        }
    }
}

impl Source<'_> {
    /// Parses an enum's `value` children, one value each.
    fn enum_values(&self, node: &KdlNode, owner: &str) -> Result<Schema, ConfigError> {
        let mut values: Vec<Value> = Vec::new();
        for child in node
            .iter_children()
            .filter(|child| child.name().value() == "value")
        {
            let (args, _) = self.entries(child, &[])?;
            let ([value], None) = (args.as_slice(), child.children()) else {
                return Err(self.error(child, format!("{owner}: a `value` takes one value")));
            };
            let value = self.json(child, value)?;
            if values.contains(&value) {
                return Err(self.error(child, format!("{owner}: value {value} is listed twice")));
            }
            values.push(value);
        }
        if values.is_empty() {
            return Err(self.error(
                node,
                format!("{owner}: an enum needs `value` children, e.g. `value \"fast\"`"),
            ));
        }
        Ok(Kind::Enum(values).into())
    }
}

fn object_parameters(params: Vec<Param>) -> Parameters {
    let mut properties = IndexMap::new();
    let mut required = IndexSet::new();
    let mut descriptions = Vec::new();
    for param in params {
        if !param.optional {
            required.insert(param.name.clone());
        }
        descriptions.extend(param.descriptions);
        properties.insert(param.name, param.schema);
    }
    Parameters {
        schema: Kind::Object(Object {
            properties,
            required,
            closed: true,
        })
        .into(),
        descriptions,
    }
}

fn format_kdl_error(input: &str, error: &kdl::KdlError) -> String {
    let mut lines = Vec::new();
    for diagnostic in error.diagnostics.iter().take(5) {
        let offset = diagnostic.span.offset();
        let line = input[..offset.min(input.len())].matches('\n').count() + 1;
        let mut message = format!(
            "line {line}: {}",
            diagnostic.message.as_deref().unwrap_or("invalid KDL")
        );
        if let Some(label) = &diagnostic.label {
            message.push_str(&format!(" ({label})"));
        }
        if let Some(help) = &diagnostic.help {
            message.push_str(&format!(": {help}"));
        }
        lines.push(message);
    }
    if lines.is_empty() {
        "invalid KDL document".to_owned()
    } else {
        let mut message = lines.join("; ");
        if error.diagnostics.len() > 5 {
            message.push_str(&format!(
                " (and {} more diagnostics)",
                error.diagnostics.len() - 5
            ));
        }
        message
    }
}

#[cfg(test)]
mod tests {
    use ivcore::schema::{Kind, Object};

    use super::*;

    #[track_caller]
    fn object_of(schema: &Schema) -> &Object {
        match &schema.kind {
            Kind::Object(object) => object,
            other => panic!("expected an object schema, found {other:?}"),
        }
    }

    // MARK: Exits

    #[test]
    fn test_required_and_optional_params() {
        let text = r#"
exit report {
    param answer "string" description="The answer."
    param note "string" optional=#true
}
"#;
        let source = Source {
            path: Path::new("iv.kdl"),
            text,
        };
        let doc = source.document().unwrap();
        let exit = source.exit(&doc.nodes()[0], "agent `a`").unwrap();
        let object = object_of(&exit.parameters.schema);
        assert!(object.required.contains("answer"));
        assert!(!object.required.contains("note"));
        assert_eq!(
            object.properties["answer"].description.as_deref(),
            Some("The answer.")
        );
    }

    #[test]
    fn test_object_param_with_nested_params() {
        let text = r#"
exit report {
    param meta "object" {
        param name "string"
        param count "integer" optional=#true
    }
}
"#;
        let source = Source {
            path: Path::new("iv.kdl"),
            text,
        };
        let doc = source.document().unwrap();
        let exit = source.exit(&doc.nodes()[0], "agent `a`").unwrap();
        let object = object_of(&exit.parameters.schema);
        let nested = object_of(&object.properties["meta"]);
        assert!(nested.required.contains("name"));
        assert!(!nested.required.contains("count"));
        assert_eq!(nested.properties["count"].kind, Kind::Integer);
    }

    #[test]
    fn test_array_param_with_object_items() {
        let text = r#"
exit report {
    param items "array" items="object" {
        param id "string"
    }
}
"#;
        let source = Source {
            path: Path::new("iv.kdl"),
            text,
        };
        let doc = source.document().unwrap();
        let exit = source.exit(&doc.nodes()[0], "agent `a`").unwrap();
        let object = object_of(&exit.parameters.schema);
        match &object.properties["items"].kind {
            Kind::Array(element) => assert!(object_of(element).required.contains("id")),
            other => panic!("expected an array schema, found {other:?}"),
        }
    }

    #[test]
    fn test_unknown_type_is_an_error() {
        let text = "exit report {\n    param x \"wat\"\n}\n";
        let source = Source {
            path: Path::new("iv.kdl"),
            text,
        };
        let doc = source.document().unwrap();
        let error = source.exit(&doc.nodes()[0], "agent `a`").unwrap_err();
        assert!(
            error
                .to_string()
                .contains("line 2: agent `a` exit `report` param `x`: unknown type"),
            "{error}"
        );
    }
}
