//! What patches and worlds are passed: which instances a name reaches, and
//! whether an instance fits the slot it's passed to.
//!
//! A slot's type is a world, taken structurally: any instance whose world
//! has the type's profiles fits it. Fitting is strict for now: a profile's
//! interface must be the same one, it must select every tool the type's
//! does, and it must have the type's binding if the type gives one. Its
//! tools' names don't matter, as whoever is passed the instance sees the
//! type's.

use indexmap::IndexMap;
use ivagent::{ImageInstance, InstanceOwner, Interface, PATCH_INTERFACE, ProfileSpec};
use serde_json::{Value, json};

use crate::{Config, World};

/// The worlds and instances of an image, and what its patches take.
#[derive(Clone, Copy)]
pub(crate) struct Names<'a> {
    pub(crate) worlds: &'a IndexMap<String, World>,
    pub(crate) modules: &'a IndexMap<String, Config>,
    pub(crate) instances: &'a IndexMap<String, ImageInstance>,
    /// The world each patch's slots take an instance of, by patch and slot.
    pub(crate) slots: &'a IndexMap<String, IndexMap<String, String>>,
}

impl<'a> Names<'a> {
    /// Returns what `world` takes: the world whose instances fit each of its
    /// inputs, by input. A module's are its image's.
    pub(crate) fn inputs(&self, world: &str) -> IndexMap<&'a str, &'a str> {
        match self.modules.get(world) {
            Some(module) => module
                .instances
                .iter()
                .filter(|(_, instance)| instance.owner == InstanceOwner::Input)
                .map(|(name, instance)| (name.as_str(), instance.world.as_str()))
                .collect(),
            None => self
                .worlds
                .get(world)
                .into_iter()
                .flat_map(|world| &world.inputs)
                .map(|(name, world)| (name.as_str(), world.as_str()))
                .collect(),
        }
    }

    /// The worlds that type `world`'s inputs: a module's are its own.
    pub(crate) fn types(&self, world: &str) -> &'a IndexMap<String, World> {
        self.modules
            .get(world)
            .map_or(self.worlds, |module| &module.worlds)
    }

    /// Whether `world` is one of this file's that's only attached.
    pub(crate) fn is_attached(&self, world: &str) -> bool {
        self.worlds
            .get(world)
            .is_some_and(|world| !world.inputs.is_empty())
    }

    /// Whether anything mints instances of `world`: one is declared, or
    /// another world attaches it.
    pub(crate) fn is_minted(&self, world: &str) -> bool {
        self.instances
            .values()
            .any(|instance| instance.world == world)
            || self
                .worlds
                .values()
                .flat_map(|other| &other.attachments)
                .any(|attachment| attachment.image.world == world)
    }

    /// Returns the instance declared at the top level as `name`.
    pub(crate) fn top_level(&self, name: &str) -> Option<&'a ImageInstance> {
        self.instances
            .get(name)
            .filter(|instance| !matches!(instance.owner, InstanceOwner::Patch { .. }))
    }

    /// Whether `world` types an input: a patch's, or a world's.
    pub(crate) fn is_type(&self, world: &str) -> bool {
        self.slots
            .values()
            .flat_map(IndexMap::values)
            .chain(self.worlds.values().flat_map(|other| other.inputs.values()))
            .any(|name| name == world)
    }

    /// Returns the slots of the patch that implements `profile`, a profile
    /// of `world`, if one of this image does.
    pub(crate) fn patch_slots(
        &self,
        world: &World,
        profile: &str,
    ) -> Option<&'a IndexMap<String, String>> {
        if world.attached.contains_key(profile) {
            return None;
        }
        let interface = &world.profiles.get(profile)?.interface.name;
        self.slots.get(interface.strip_prefix(PATCH_INTERFACE)?)
    }

    /// Returns the slots of `profile`'s patch that `world` leaves for each
    /// call to pass.
    pub(crate) fn open(&self, world: &World, profile: &str) -> Vec<&'a str> {
        let bound = world.bindings.get(profile);
        self.patch_slots(world, profile)
            .into_iter()
            .flat_map(IndexMap::keys)
            .filter(|slot| !bound.is_some_and(|bound| bound.contains_key(*slot)))
            .map(String::as_str)
            .collect()
    }

    /// Checks that an instance of world `name` fits a slot whose type is
    /// `declared`.
    pub(crate) fn instance_fits(&self, name: &str, declared: &World) -> Result<(), String> {
        // An unknown world is reported where it's named.
        match self.worlds.get(name) {
            Some(world) => self.world_fits(world, declared),
            None => Ok(()),
        }
    }

    /// Checks that an instance of `world` fits a slot whose type is
    /// `declared`.
    pub(crate) fn world_fits(&self, world: &World, declared: &World) -> Result<(), String> {
        for profile in declared.profiles.keys() {
            if let Some(slot) = self.open(world, profile).first() {
                return Err(format!(
                    "its profile `{profile}` takes an instance as `{slot}` and isn't passed one"
                ));
            }
        }
        fits(world, declared)
    }
}

/// Checks that whatever has `passed`'s profiles has those of `declared`, or
/// says which one it lacks.
pub(crate) fn fits(passed: &World, declared: &World) -> Result<(), String> {
    for (name, wanted) in &declared.profiles {
        let wants = &wanted.interface.name;
        let Some(has) = passed.profiles.get(name) else {
            return Err(format!("it has no profile `{name}` (`{wants}`)"));
        };
        if has.interface.name != *wants {
            return Err(format!(
                "its profile `{name}` is `{}`, not `{wants}`",
                has.interface.name
            ));
        }
        if has.interface != wanted.interface {
            return Err(format!(
                "its profile `{name}` is `{wants}`, but defined differently"
            ));
        }
        let selected = names(has);
        if let Some(tool) = names(wanted).iter().find(|tool| !selected.contains(tool)) {
            return Err(format!("its profile `{name}` doesn't select `{tool}`"));
        }
        if !is_empty(&wanted.binding) && has.binding != wanted.binding {
            return Err(format!(
                "its profile `{name}` is bound to {}, not {}",
                has.binding, wanted.binding
            ));
        }
    }
    Ok(())
}

fn names(profile: &ProfileSpec) -> Vec<&str> {
    profile
        .select()
        .map(|tools| tools.iter().map(|tool| tool.name.as_str()).collect())
        .unwrap_or_default()
}

fn is_empty(binding: &Value) -> bool {
    binding.as_object().is_none_or(|object| object.is_empty())
}

/// Checks that a patch with interface `interface` can fill the role
/// `role` declares: it has a hook for each of the role's tools, which takes
/// the instance's id, or nothing.
pub(crate) fn fills(interface: &Interface, role: &Interface) -> Result<(), String> {
    let arguments = json!({"instance": ivcore::InstanceId::generate()});
    for tool in &role.tools {
        let Some(hook) = interface.tool(&tool.name) else {
            return Err(format!("it has no hook `{}`", tool.name));
        };
        let schema = &hook.parameters.schema;
        let arguments = ivagent::middleware::fit(schema, arguments.clone());
        schema.validate(&arguments).map_err(|error| {
            format!(
                "its hook `{}` can't take `{{instance}}` ({error})",
                tool.name
            )
        })?;
    }
    Ok(())
}

/// What a script imports from one `iv:<instance>/<profile>` module.
#[derive(Debug, PartialEq)]
pub(crate) struct Import<'s> {
    pub(crate) instance: &'s str,
    pub(crate) profile: &'s str,
    /// The tools named in `import { … }`.
    pub(crate) tools: Vec<&'s str>,
}

/// Returns the instance modules `source` imports. It reads the text, not
/// the syntax, so a line that starts as a comment is skipped.
pub(crate) fn imports(source: &str) -> Vec<Import<'_>> {
    let mut imports = Vec::new();
    for quote in ['"', '\''] {
        for (at, opening) in source.match_indices(&format!("{quote}iv:")) {
            let before = &source[..at];
            let line = before.rsplit('\n').next().unwrap_or_default().trim_start();
            let rest = &source[at + opening.len()..];
            let Some((instance, profile)) = rest
                .split_once(quote)
                .and_then(|(module, _)| module.split_once('/'))
            else {
                continue;
            };
            let from = before.trim_end().strip_suffix("from").map(str::trim_end);
            let is_import = from.is_some() || before.trim_end().ends_with("import");
            if !is_import
                || instance == "."
                || ["//", "*", "/*"].iter().any(|c| line.starts_with(c))
            {
                continue;
            }
            let tools = from
                .and_then(|before| before.strip_suffix('}'))
                .and_then(|before| before.rsplit_once('{'))
                .map(|(_, names)| {
                    names
                        .split(',')
                        .filter_map(|name| name.split_whitespace().next())
                        .collect()
                })
                .unwrap_or_default();
            imports.push(Import {
                instance,
                profile,
                tools,
            });
        }
    }
    imports
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_imports_finds_each_instance_module_and_its_tools() {
        let source = "import { bash, read_file as read } from \"iv:code/shell\";\n\
                      import {\n  run,\n} from 'iv:ws/cargo';\n\
                      // import { gone } from \"iv:old/shell\";\n\
                      import { start } from \"iv:./chat\";\n\
                      import { next } from \"iv:middleware\";\n\
                      const text = \"iv:not/imported\";\n";
        assert_eq!(
            imports(source),
            [
                Import {
                    instance: "code",
                    profile: "shell",
                    tools: vec!["bash", "read_file"],
                },
                Import {
                    instance: "ws",
                    profile: "cargo",
                    tools: vec!["run"],
                },
            ]
        );
    }
}
