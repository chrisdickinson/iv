//! Interfaces: the spec side of tool profiles. An interface names tools and
//! holds the text a model sees for them; a factory, registered under the
//! interface's name, implements them. Linking a profile checks that what its
//! factory provides satisfies the interface.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use anyhow::Context;
use indexmap::IndexMap;
use ivcore::schema::Kind;
use ivcore::{InstanceId, Schema, SchemaError};
use ivllm::ToolDefinition;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Value, json};

use crate::attach::{Attachment, Remote, RemoteTool};
use crate::middleware::{Caller, Site, Stack};
use crate::template::{Template, TemplateError};
use crate::text::{Parameters, ProviderPath, Text};
use crate::world::{Tool, ToolImpl, ToolProfile};

// MARK: Specs

/// A named set of tool definitions plus instructions, with optional schemas
/// for its profiles' binding and configuration.
///
/// A profile's parameters come in two kinds. Its *binding* is fixed when the
/// image is built: `iv.kdl` gives it, the image holds it, and model-facing
/// text may substitute it. Its *configuration* is supplied by the runner when
/// it links the image: `runner.kdl` gives it, and text can't see it, so the
/// same image presents the same text wherever it runs. The two schemas share
/// no keys, so an implementation receives them as one object.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Interface {
    pub name: String,
    /// The schema of the binding each profile of this interface gives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<Schema>,
    /// The schema of the configuration a runner supplies for each profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Schema>,
    /// Instructions for the interface as a whole.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Text<Template>>,
    pub tools: Vec<ToolSpec>,
}

/// One tool of an interface. Its text is rendered over the profile's binding
/// and its tools' names: `{{binding.<key>}}` and `{{tool.<name>}}`, the
/// latter after renaming.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: Text<Template>,
    /// Instructions included only when a profile selects the tool.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<Text<Template>>,
    pub parameters: Parameters,
    /// What the tool returns. An implementation's results must be accepted
    /// by it; with none declared, it's any value.
    #[serde(default = "Schema::any", skip_serializing_if = "is_any")]
    pub returns: Schema,
}

fn is_any(schema: &Schema) -> bool {
    *schema == Schema::any()
}

/// Which of an interface's tools a profile uses.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Selection {
    #[default]
    All,
    Only(Vec<String>),
    Except(Vec<String>),
}

/// An interface, a selection of its tools, its binding, and the runner's
/// configuration for it.
#[derive(Clone, Debug)]
pub struct ProfileSpec {
    pub name: String,
    pub interface: Arc<Interface>,
    pub selection: Selection,
    /// Given by the harness and baked into the image.
    pub binding: Value,
    /// Supplied by the runner at link time; an empty object until then.
    pub config: Value,
    /// Renames the profile's tools in its world.
    pub rename: Option<Rename>,
}

impl Interface {
    pub fn tool(&self, name: &str) -> Option<&ToolSpec> {
        self.tools.iter().find(|tool| tool.name == name)
    }
}

impl ProfileSpec {
    /// Returns the interface's tools the profile selects, in the interface's
    /// order. Fails if the selection names a tool the interface lacks. The
    /// binding isn't checked: a world that's only a type may leave it out.
    pub fn select(&self) -> Result<Vec<&ToolSpec>, ProfileError> {
        let names = match &self.selection {
            Selection::All => &[][..],
            Selection::Only(names) | Selection::Except(names) => names.as_slice(),
        };
        if let Some(unknown) = names
            .iter()
            .find(|name| self.interface.tool(name).is_none())
        {
            return Err(ProfileError::UnknownTool {
                profile: self.name.clone(),
                interface: self.interface.name.clone(),
                tool: unknown.clone(),
            });
        }
        Ok(self
            .interface
            .tools
            .iter()
            .filter(|tool| match &self.selection {
                Selection::All => true,
                Selection::Only(names) => names.contains(&tool.name),
                Selection::Except(names) => !names.contains(&tool.name),
            })
            .collect())
    }

    /// Returns the tools [`ProfileSpec::select`] does, for a profile that's
    /// to be implemented. Fails too if the binding doesn't conform to the
    /// interface's binding schema, or if the profile's text can't be
    /// rendered. The configuration isn't checked: it's the runner's, so
    /// [`ProfileSpec::check_config`] checks it at link.
    pub fn check(&self) -> Result<Vec<&ToolSpec>, ProfileError> {
        let selected = self.select()?;
        if let Some(schema) = &self.interface.binding {
            schema
                .validate(&self.binding)
                .map_err(|source| ProfileError::Binding {
                    profile: self.name.clone(),
                    interface: self.interface.name.clone(),
                    source,
                })?;
        }
        let renderer = Renderer::new(self, &selected);
        for (text, what) in texts(&self.interface, &selected) {
            for template in text.values() {
                renderer.render(template, &what)?;
            }
        }
        Ok(selected)
    }

    /// Checks the runner's configuration against the interface's config
    /// schema.
    pub fn check_config(&self) -> Result<(), ProfileError> {
        let Some(schema) = &self.interface.config else {
            return Ok(());
        };
        schema
            .validate(&self.config)
            .map_err(|source| ProfileError::Config {
                profile: self.name.clone(),
                interface: self.interface.name.clone(),
                source,
            })
    }

    /// Returns the binding and configuration as one object, as the
    /// implementation receives them. Their schemas share no keys.
    pub fn settings(&self) -> Value {
        let mut settings = serde_json::Map::new();
        for value in [&self.binding, &self.config] {
            if let Value::Object(object) = value {
                settings.extend(object.clone());
            }
        }
        Value::Object(settings)
    }
}

// MARK: Renaming

/// Renames a profile's tools where a world uses the profile. In a pattern,
/// `*` stands for each tool's original name, so `deps_*` turns `read_file`
/// into `deps_read_file`; a name without `*` names a single tool outright.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rename {
    Pattern { prefix: String, suffix: String },
    Exact(String),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("rename `{0}` must be a name, or a pattern with one `*`")]
pub struct RenameError(String);

impl FromStr for Rename {
    type Err = RenameError;

    fn from_str(pattern: &str) -> Result<Self, Self::Err> {
        match pattern.split_once('*') {
            None if !pattern.is_empty() => Ok(Self::Exact(pattern.to_owned())),
            Some((prefix, suffix)) if !suffix.contains('*') => Ok(Self::Pattern {
                prefix: prefix.to_owned(),
                suffix: suffix.to_owned(),
            }),
            _ => Err(RenameError(pattern.to_owned())),
        }
    }
}

impl Rename {
    pub fn apply(&self, name: &str) -> String {
        match self {
            Self::Pattern { prefix, suffix } => format!("{prefix}{name}{suffix}"),
            Self::Exact(exact) => exact.clone(),
        }
    }
}

impl fmt::Display for Rename {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Pattern { prefix, suffix } => write!(f, "{prefix}*{suffix}"),
            Self::Exact(exact) => f.write_str(exact),
        }
    }
}

/// Serializes as the pattern.
impl Serialize for Rename {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Rename {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

// MARK: Factories

/// What a factory is asked to build.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    /// The selected tools, by their names in the interface.
    pub tools: &'a [&'a str],
    /// The profile's binding and the runner's configuration, as one object.
    pub config: &'a Value,
    /// The directory relative paths in config resolve against.
    pub base: &'a Path,
}

impl Request<'_> {
    /// Deserializes the profile's config.
    pub fn config<T: DeserializeOwned>(&self) -> anyhow::Result<T> {
        serde_json::from_value(self.config.clone()).context("invalid config")
    }

    /// Resolves a configured path: `~/` is the home directory, and other
    /// relative paths are relative to `base`.
    pub fn resolve(&self, path: impl AsRef<Path>) -> PathBuf {
        let path = path.as_ref();
        if let Ok(rest) = path.strip_prefix("~")
            && let Some(home) = std::env::var_os("HOME")
        {
            return PathBuf::from(home).join(rest);
        }
        self.base.join(path)
    }
}

/// A tool implementation a factory provides, with the parameter schema it
/// accepts.
#[derive(Clone)]
pub struct Provided {
    pub name: String,
    pub parameters: Schema,
    /// What the implementation returns.
    pub returns: Schema,
    pub implementation: Arc<dyn ToolImpl>,
}

impl fmt::Debug for Provided {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Provided")
            .field("name", &self.name)
            .field("parameters", &self.parameters)
            .field("returns", &self.returns)
            .finish_non_exhaustive()
    }
}

/// Builds implementations of an interface's tools.
pub trait Factory: Send + Sync {
    /// Returns an implementation of each tool in `request.tools`. Tools it
    /// can't provide are left out, and extra tools are ignored. Fails if the
    /// config is invalid.
    fn provide(&self, request: &Request<'_>) -> anyhow::Result<Vec<Provided>>;
}

impl<F> Factory for F
where
    F: Fn(&Request<'_>) -> anyhow::Result<Vec<Provided>> + Send + Sync,
{
    fn provide(&self, request: &Request<'_>) -> anyhow::Result<Vec<Provided>> {
        self(request)
    }
}

impl Linked {
    /// Builds `profile`'s tools with `factory`, the factory for its
    /// interface, and checks them against the interface.
    pub fn link(
        factory: &dyn Factory,
        profile: &ProfileSpec,
        base: &Path,
    ) -> Result<Self, ProfileError> {
        let selected = profile.check()?;
        profile.check_config()?;
        let interface = &profile.interface;
        let names: Vec<&str> = selected.iter().map(|tool| tool.name.as_str()).collect();
        let settings = profile.settings();
        let provided = factory
            .provide(&Request {
                tools: &names,
                config: &settings,
                base,
            })
            .map_err(|source| ProfileError::Factory {
                profile: profile.name.clone(),
                interface: interface.name.clone(),
                source,
            })?;
        let accepted: Vec<Implemented<'_>> = provided
            .iter()
            .map(|tool| Implemented {
                name: &tool.name,
                parameters: &tool.parameters,
                returns: &tool.returns,
            })
            .collect();
        satisfies(&selected, &accepted).map_err(|mismatches| ProfileError::Unsatisfied {
            profile: profile.name.clone(),
            interface: interface.name.clone(),
            mismatches,
        })?;
        let mut implementations: IndexMap<String, Arc<dyn ToolImpl>> = provided
            .into_iter()
            .map(|tool| (tool.name, tool.implementation))
            .collect();
        let implementations: Vec<_> = names
            .iter()
            .map(|name| {
                implementations
                    .shift_remove(*name)
                    .expect("satisfaction checks every selected tool is provided")
            })
            .collect();
        Ok(Self {
            profile: profile.clone(),
            for_agents: implementations.clone(),
            implementations,
            attachment: None,
        })
    }

    /// Links `profile` to `remote`, whose tools are checked against the
    /// interface when attached rather than now.
    pub fn remote(remote: Arc<dyn Remote>, profile: &ProfileSpec) -> Result<Self, ProfileError> {
        let selected = profile.check()?;
        profile.check_config()?;
        let attachment = Arc::new(Attachment::new(
            profile.name.clone(),
            profile.interface.name.clone(),
            selected.iter().copied().cloned().collect(),
            remote,
        ));
        let implementations: Vec<_> = selected
            .iter()
            .map(|tool| {
                Arc::new(RemoteTool {
                    attachment: attachment.clone(),
                    tool: tool.name.clone(),
                }) as Arc<dyn ToolImpl>
            })
            .collect();
        Ok(Self {
            profile: profile.clone(),
            for_agents: implementations.clone(),
            implementations,
            attachment: Some(attachment),
        })
    }
}

// MARK: Satisfaction

/// A way a factory's tools fall short of the tools they implement.
#[derive(Clone, Debug, PartialEq)]
pub enum Mismatch {
    /// A selected tool the factory didn't provide.
    Missing { tool: String },
    /// A parameter whose spec allows arguments the implementation rejects.
    Parameter {
        tool: String,
        parameter: String,
        problem: ParameterProblem,
    },
    /// Parameters the implementation rejects for a reason no single
    /// parameter explains.
    Parameters {
        tool: String,
        spec: Schema,
        accepted: Schema,
    },
    /// An implementation that may return what the spec doesn't allow.
    Returns {
        tool: String,
        spec: Schema,
        returns: Schema,
    },
    /// An implementation whose schema can't be read, so what it accepts
    /// can't be checked.
    Unreadable { tool: String, error: String },
}

impl Mismatch {
    /// Returns the tool that falls short.
    pub fn tool(&self) -> &str {
        match self {
            Mismatch::Missing { tool }
            | Mismatch::Parameter { tool, .. }
            | Mismatch::Parameters { tool, .. }
            | Mismatch::Returns { tool, .. }
            | Mismatch::Unreadable { tool, .. } => tool,
        }
    }
}

// Problems are diagnostics, built a handful at a time when linking fails, so
// their size doesn't matter.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum ParameterProblem {
    /// Both declare the parameter, with incompatible schemas.
    Type { spec: Schema, accepted: Schema },
    /// The spec declares the parameter; the implementation doesn't accept it.
    Unaccepted,
    /// The implementation requires a parameter the spec makes optional or
    /// doesn't declare.
    Required { declared: bool },
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Mismatch::Missing { tool } => write!(f, "tool `{tool}`: not provided"),
            Mismatch::Parameter {
                tool,
                parameter,
                problem,
            } => {
                write!(f, "tool `{tool}`, parameter `{parameter}`: ")?;
                match problem {
                    ParameterProblem::Type { spec, accepted } => write!(
                        f,
                        "the spec allows {}; the implementation accepts only {}",
                        spec.brief(),
                        accepted.brief()
                    ),
                    ParameterProblem::Unaccepted => {
                        f.write_str("the spec allows it; the implementation doesn't accept it")
                    }
                    ParameterProblem::Required { declared: true } => {
                        f.write_str("the implementation requires it; the spec makes it optional")
                    }
                    ParameterProblem::Required { declared: false } => {
                        f.write_str("the implementation requires it; the spec doesn't declare it")
                    }
                }
            }
            Mismatch::Parameters {
                tool,
                spec,
                accepted,
            } => write!(
                f,
                "tool `{tool}`: the spec allows {}; the implementation accepts only {}",
                spec.brief(),
                accepted.brief()
            ),
            Mismatch::Returns {
                tool,
                spec,
                returns,
            } => write!(
                f,
                "tool `{tool}`: the spec returns {}; the implementation may return {}",
                spec.brief(),
                returns.brief()
            ),
            Mismatch::Unreadable { tool, error } => write!(
                f,
                "tool `{tool}`: the implementation's schema can't be checked: {error}"
            ),
        }
    }
}

/// A tool an implementation provides: what it accepts and what it returns.
#[derive(Clone, Copy, Debug)]
pub struct Implemented<'a> {
    pub name: &'a str,
    pub parameters: &'a Schema,
    pub returns: &'a Schema,
}

/// Checks that `provided` implements every tool in `spec`, each accepting
/// every argument its spec allows and returning only what its spec returns.
/// Returns every mismatch found.
pub fn satisfies(spec: &[&ToolSpec], provided: &[Implemented<'_>]) -> Result<(), Vec<Mismatch>> {
    let mut mismatches = Vec::new();
    for tool in spec {
        match provided.iter().find(|offer| offer.name == tool.name) {
            None => mismatches.push(Mismatch::Missing {
                tool: tool.name.clone(),
            }),
            Some(offer) => {
                mismatches.extend(diagnose(
                    &tool.name,
                    &tool.parameters.schema,
                    offer.parameters,
                ));
                if !tool.returns.accepts(offer.returns) {
                    mismatches.push(Mismatch::Returns {
                        tool: tool.name.clone(),
                        spec: tool.returns.clone(),
                        returns: offer.returns.clone(),
                    });
                }
            }
        }
    }
    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(mismatches)
    }
}

/// Explains why `accepted` doesn't accept `spec`, parameter by parameter
/// where it can.
fn diagnose(tool: &str, spec: &Schema, accepted: &Schema) -> Vec<Mismatch> {
    if accepted.accepts(spec) {
        return Vec::new();
    }
    let mut mismatches = Vec::new();
    if let (Kind::Object(ours), Kind::Object(theirs)) = (&spec.kind, &accepted.kind) {
        let parameter = |parameter: &str, problem| Mismatch::Parameter {
            tool: tool.to_owned(),
            parameter: parameter.to_owned(),
            problem,
        };
        for (key, schema) in &ours.properties {
            match theirs.properties.get(key) {
                Some(theirs) if !theirs.accepts(schema) => mismatches.push(parameter(
                    key,
                    ParameterProblem::Type {
                        spec: schema.clone(),
                        accepted: theirs.clone(),
                    },
                )),
                None if theirs.closed => {
                    mismatches.push(parameter(key, ParameterProblem::Unaccepted));
                }
                _ => {}
            }
        }
        for key in theirs
            .required
            .iter()
            .filter(|key| !ours.required.contains(*key))
        {
            let declared = ours.properties.contains_key(key);
            mismatches.push(parameter(key, ParameterProblem::Required { declared }));
        }
    }
    if mismatches.is_empty() {
        mismatches.push(Mismatch::Parameters {
            tool: tool.to_owned(),
            spec: spec.clone(),
            accepted: accepted.clone(),
        });
    }
    mismatches
}

// MARK: Linked profiles

/// A profile whose factory's tools satisfy its interface, ready to be given
/// to agents.
#[derive(Clone)]
pub struct Linked {
    profile: ProfileSpec,
    /// One per selected tool, in the interface's order.
    implementations: Vec<Arc<dyn ToolImpl>>,
    /// The same tools as agents' models call them: middleware may differ by
    /// caller.
    for_agents: Vec<Arc<dyn ToolImpl>>,
    /// Attaches the tools, for a remote profile.
    attachment: Option<Arc<Attachment>>,
}

impl fmt::Debug for Linked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Linked")
            .field("profile", &self.profile.name)
            .finish_non_exhaustive()
    }
}

impl Linked {
    /// Returns the selected tool named `tool` in the interface, before any
    /// renaming, with its implementation.
    pub fn tool(&self, tool: &str) -> Option<(&ToolSpec, &Arc<dyn ToolImpl>)> {
        let selected = self.profile.select().ok()?;
        let index = selected.iter().position(|spec| spec.name == tool)?;
        Some((selected[index], &self.implementations[index]))
    }

    /// Links `profile` to what `implement` makes of each tool it selects,
    /// for each caller. It's not checked against anything: what it calls was
    /// linked, and checked, elsewhere.
    pub(crate) fn dispatch(
        profile: &ProfileSpec,
        implement: impl Fn(&str, Caller) -> Arc<dyn ToolImpl>,
    ) -> Result<Self, ProfileError> {
        let selected = profile.select()?;
        let tools = |caller| {
            selected
                .iter()
                .map(|tool| implement(&tool.name, caller))
                .collect()
        };
        Ok(Self {
            profile: profile.clone(),
            implementations: tools(Caller::Patch),
            for_agents: tools(Caller::Agent),
            attachment: None,
        })
    }

    /// Returns the profile as `declared`, a type it fits, shows it: with the
    /// tools the type selects, under the names the type gives them, and this
    /// profile's text and implementations.
    pub(crate) fn narrowed(&self, declared: &ProfileSpec) -> Result<Self, ProfileError> {
        let wanted: Vec<String> = declared
            .select()?
            .iter()
            .map(|tool| tool.name.clone())
            .collect();
        let selected = self.profile.select()?;
        let pick = |tools: &[Arc<dyn ToolImpl>]| {
            selected
                .iter()
                .zip(tools)
                .filter(|(tool, _)| wanted.contains(&tool.name))
                .map(|(_, implementation)| implementation.clone())
                .collect()
        };
        Ok(Self {
            implementations: pick(&self.implementations),
            for_agents: pick(&self.for_agents),
            attachment: self.attachment.clone(),
            profile: ProfileSpec {
                name: declared.name.clone(),
                selection: Selection::Only(wanted),
                rename: declared.rename.clone(),
                ..self.profile.clone()
            },
        })
    }

    /// Returns the profile as configured.
    pub fn spec(&self) -> &ProfileSpec {
        &self.profile
    }

    /// Replaces each tool's implementation with what `resolve` makes of it,
    /// before middleware wraps it.
    pub(crate) fn resolve_with(
        &mut self,
        resolve: impl Fn(&str, Caller, Arc<dyn ToolImpl>) -> Arc<dyn ToolImpl>,
    ) {
        let Ok(selected) = self.profile.select() else {
            return;
        };
        let names: Vec<String> = selected.iter().map(|spec| spec.name.clone()).collect();
        for (index, name) in names.iter().enumerate() {
            let implementation = self.implementations[index].clone();
            self.implementations[index] = resolve(name, Caller::Patch, implementation.clone());
            self.for_agents[index] = resolve(name, Caller::Agent, implementation);
        }
    }

    /// Returns tool `tool`'s implementation for `caller`.
    pub(crate) fn tool_for(&self, tool: &str, caller: Caller) -> Option<&Arc<dyn ToolImpl>> {
        let selected = self.profile.select().ok()?;
        let index = selected.iter().position(|spec| spec.name == tool)?;
        Some(match caller {
            Caller::Agent => &self.for_agents[index],
            Caller::Patch | Caller::Factory => &self.implementations[index],
        })
    }

    /// Returns the names of the tools the profile selects, before renaming.
    pub fn selected(&self) -> Vec<&str> {
        self.profile
            .select()
            .map(|selected| selected.iter().map(|spec| spec.name.as_str()).collect())
            .unwrap_or_default()
    }

    /// Wraps each of the profile's tools, a profile of `world` linked into
    /// `instance`, in the layers of `stack` covering it.
    pub fn wrap(&mut self, stack: &Stack, world: &str, instance: &str) {
        self.wrap_pinned(stack, world, instance, None);
    }

    /// Wraps the profile's tools as [`Linked::wrap`] does, telling the
    /// layers the instance the call goes to, when it's pinned to one.
    pub(crate) fn wrap_pinned(
        &mut self,
        stack: &Stack,
        world: &str,
        instance: &str,
        minted: Option<InstanceId>,
    ) {
        let Ok(selected) = self.profile.select() else {
            return;
        };
        for (index, spec) in selected.iter().enumerate() {
            let site = Site {
                world: world.to_owned(),
                instance: instance.to_owned(),
                profile: self.profile.name.clone(),
                interface: self.profile.interface.name.clone(),
                tool: spec.name.clone(),
                minted,
            };
            let implementation = self.implementations[index].clone();
            self.for_agents[index] =
                stack.wrap(&site, Caller::Agent, implementation.clone(), &spec.returns);
            self.implementations[index] =
                stack.wrap(&site, Caller::Patch, implementation, &spec.returns);
        }
    }

    /// Returns what attaches the profile's tools, for a remote profile.
    pub fn attachment(&self) -> Option<&Arc<Attachment>> {
        self.attachment.as_ref()
    }

    /// Returns the tool profile an agent bound to a provider at `path` sees,
    /// with its tools renamed and the interface's text resolved for `path`
    /// and rendered for those names.
    pub fn instantiate(&self, path: &ProviderPath) -> Result<ToolProfile, ProfileError> {
        let selected = self.profile.check()?;
        let renderer = Renderer::new(&self.profile, &selected);
        let resolve = |text: &Text<Template>, what: &str| {
            let template = text.resolve(path).ok_or_else(|| ProfileError::NoVariant {
                profile: self.profile.name.clone(),
                what: what.to_owned(),
                path: path.clone(),
            })?;
            renderer.render(template, what)
        };
        // Tool instructions continue the interface's, as one paragraph.
        let mut sections = Vec::new();
        if let Some(instructions) = &self.profile.interface.instructions {
            sections.push(resolve(instructions, "instructions")?);
        }
        for tool in &selected {
            if let Some(instructions) = &tool.instructions {
                sections.push(resolve(
                    instructions,
                    &format!("tool `{}` instructions", tool.name),
                )?);
            }
        }
        let instructions = sections
            .iter()
            .map(|section| section.trim())
            .filter(|section| !section.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let mut tools = Vec::with_capacity(selected.len());
        for (spec, implementation) in selected.iter().zip(&self.for_agents) {
            let parameters =
                spec.parameters
                    .resolve(path)
                    .map_err(|parameter| ProfileError::NoVariant {
                        profile: self.profile.name.clone(),
                        what: format!("tool `{}` parameter `{parameter}`", spec.name),
                        path: path.clone(),
                    })?;
            tools.push(Tool {
                definition: ToolDefinition {
                    name: renderer.name(&spec.name),
                    description: resolve(
                        &spec.description,
                        &format!("tool `{}` description", spec.name),
                    )?,
                    parameters,
                },
                implementation: implementation.clone(),
            });
        }
        Ok(ToolProfile {
            name: self.profile.name.clone(),
            instructions: (!instructions.is_empty()).then_some(instructions),
            tools,
            attachment: self.attachment.clone(),
        })
    }
}

/// Returns each text of `interface` that `selected` tools contribute, with
/// what it is, for diagnostics.
fn texts<'i>(
    interface: &'i Interface,
    selected: &[&'i ToolSpec],
) -> Vec<(&'i Text<Template>, String)> {
    let mut texts = Vec::new();
    if let Some(instructions) = &interface.instructions {
        texts.push((instructions, "instructions".to_owned()));
    }
    for tool in selected {
        texts.push((
            &tool.description,
            format!("tool `{}` description", tool.name),
        ));
        if let Some(instructions) = &tool.instructions {
            texts.push((instructions, format!("tool `{}` instructions", tool.name)));
        }
    }
    texts
}

/// Renders a profile's templates over its binding and its tools' names.
struct Renderer<'p> {
    profile: &'p ProfileSpec,
    input: Value,
}

impl<'p> Renderer<'p> {
    fn new(profile: &'p ProfileSpec, selected: &[&ToolSpec]) -> Self {
        let mut renderer = Self {
            profile,
            input: Value::Null,
        };
        let names: serde_json::Map<String, Value> = selected
            .iter()
            .map(|tool| (tool.name.clone(), Value::String(renderer.name(&tool.name))))
            .collect();
        renderer.input = json!({"tool": names, "binding": profile.binding});
        renderer
    }

    /// Returns the name a tool goes by after renaming.
    fn name(&self, tool: &str) -> String {
        self.profile
            .rename
            .as_ref()
            .map_or_else(|| tool.to_owned(), |rename| rename.apply(tool))
    }

    fn render(&self, template: &Template, what: &str) -> Result<String, ProfileError> {
        template
            .render(&self.input)
            .map_err(|source| ProfileError::Text {
                profile: self.profile.name.clone(),
                what: what.to_owned(),
                source,
            })
    }
}

// MARK: Errors

#[derive(Debug, thiserror::Error)]
pub enum ProfileError {
    #[error("profile `{profile}` selects `{tool}`, which interface `{interface}` doesn't define")]
    UnknownTool {
        profile: String,
        interface: String,
        tool: String,
    },
    #[error("profile `{profile}` has an invalid binding for interface `{interface}` {source}")]
    Binding {
        profile: String,
        interface: String,
        source: SchemaError,
    },
    #[error("profile `{profile}` has invalid runner config for interface `{interface}` {source}")]
    Config {
        profile: String,
        interface: String,
        source: SchemaError,
    },
    #[error("profile `{profile}`: {what}: {source}")]
    Text {
        profile: String,
        what: String,
        source: TemplateError,
    },
    #[error(
        "profile `{profile}`: {what} has no variant for provider path `{path}` and no fallback"
    )]
    NoVariant {
        profile: String,
        what: String,
        path: ProviderPath,
    },
    #[error("profile `{profile}`: no implementation of interface `{interface}` is registered")]
    NoFactory { profile: String, interface: String },
    #[error("profile `{profile}` (interface `{interface}`): {source:#}")]
    Factory {
        profile: String,
        interface: String,
        source: anyhow::Error,
    },
    #[error(
        "profile `{profile}` doesn't satisfy interface `{interface}` ({} {}):{}",
        mismatches.len(),
        if mismatches.len() == 1 { "problem" } else { "problems" },
        mismatches.iter().map(|mismatch| format!("\n  {mismatch}")).collect::<String>()
    )]
    Unsatisfied {
        profile: String,
        interface: String,
        mismatches: Vec<Mismatch>,
    },
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    // MARK: Renaming

    #[test]
    fn test_rename_substitutes_the_original_name() {
        let rename: Rename = "deps_*".parse().unwrap();
        assert_eq!(rename.apply("read_file"), "deps_read_file");
        let rename: Rename = "*_v2".parse().unwrap();
        assert_eq!(rename.apply("search"), "search_v2");
    }

    #[test]
    fn test_rename_takes_a_name_or_one_star() {
        assert_eq!("ask".parse::<Rename>().unwrap().apply("researcher"), "ask");
        assert!("".parse::<Rename>().is_err());
        assert!("*_*".parse::<Rename>().is_err());
    }

    // MARK: Satisfaction

    #[test]
    fn test_satisfies_names_each_mismatched_parameter() {
        let spec = ToolSpec {
            name: "get_issue".to_owned(),
            description: Text::default(),
            instructions: None,
            parameters: Schema::try_from(json!({
                "type": "object",
                "properties": {
                    "number": {"type": "integer"},
                    "verbose": {"type": "boolean"},
                },
                "required": ["number"],
                "additionalProperties": false,
            }))
            .unwrap()
            .into(),
            returns: Schema::any(),
        };
        let provided = Provided {
            name: "get_issue".to_owned(),
            parameters: Schema::object([("number", Schema::string()), ("repo", Schema::string())]),
            returns: Schema::any(),
            implementation: Arc::new(Noop),
        };
        let mismatches = satisfies(&[&spec], &[implemented(&provided)]).unwrap_err();
        let shown: Vec<String> = mismatches.iter().map(ToString::to_string).collect();
        assert_eq!(
            shown,
            [
                "tool `get_issue`, parameter `number`: the spec allows integer; the \
                 implementation accepts only string",
                "tool `get_issue`, parameter `verbose`: the spec allows it; the implementation \
                 doesn't accept it",
                "tool `get_issue`, parameter `repo`: the implementation requires it; the spec \
                 doesn't declare it",
            ]
        );
    }

    #[test]
    fn test_satisfies_reports_missing_tools() {
        let spec = ToolSpec {
            name: "now".to_owned(),
            description: Text::default(),
            instructions: None,
            parameters: Schema::object([]).into(),
            returns: Schema::any(),
        };
        assert_eq!(
            satisfies(&[&spec], &[]),
            Err(vec![Mismatch::Missing {
                tool: "now".to_owned()
            }])
        );
    }

    #[test]
    fn test_satisfies_checks_what_tools_return() {
        let spec = ToolSpec {
            name: "now".to_owned(),
            description: Text::default(),
            instructions: None,
            parameters: Schema::object([]).into(),
            returns: Schema::object([("now", Schema::string())]),
        };
        let mut provided = Provided {
            name: "now".to_owned(),
            parameters: Schema::object([]),
            returns: Schema::object([("now", Schema::string())]),
            implementation: Arc::new(Noop),
        };
        assert_eq!(satisfies(&[&spec], &[implemented(&provided)]), Ok(()));
        provided.returns = Schema::try_from(json!({"type": "object"})).unwrap();
        let mismatches = satisfies(&[&spec], &[implemented(&provided)]).unwrap_err();
        let shown: Vec<String> = mismatches.iter().map(ToString::to_string).collect();
        assert_eq!(shown.len(), 1);
        assert!(
            shown[0].starts_with("tool `now`: the spec returns"),
            "{}",
            shown[0]
        );
    }

    fn implemented(provided: &Provided) -> Implemented<'_> {
        Implemented {
            name: &provided.name,
            parameters: &provided.parameters,
            returns: &provided.returns,
        }
    }

    struct Noop;

    #[async_trait::async_trait]
    impl ToolImpl for Noop {
        async fn invoke(
            &self,
            _ctx: &ivcore::ActionContext,
            _arguments: Value,
        ) -> anyhow::Result<Value> {
            Ok(Value::Null)
        }
    }
}
