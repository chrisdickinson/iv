//! Triggers: a frontend's ways to call a patch on demand, e.g. a `/voice`
//! command or a key chord. They're the harness's, configured by the runner,
//! so a patch stays a plain input and output, and an image can be bound
//! differently on each runner.
//!
//! A trigger passes its hook text: a command's arguments, or the prompt's
//! contents for keys. The hook takes `{"text": …}`, or any object with one
//! property, a string, which gets the text.

use std::fmt;
use std::str::FromStr;

use ivcore::schema::Kind;
use ivcore::{NodeId, Schema};
use serde_json::{Value, json};

use crate::image::Runtime;

/// A trigger as the runner configures it.
#[derive(Clone, Debug, PartialEq)]
pub struct TriggerSpec {
    /// What it calls.
    pub call: ExportAddress,
    /// The command's name, without its slash.
    pub command: Option<String>,
    pub keys: Option<Keys>,
    pub delivery: Delivery,
    /// What to call when the trigger fires again while its call is
    /// running: to tell it to finish, e.g. to stop listening and transcribe.
    pub finish: Option<ExportAddress>,
}

/// A tool of the incoming world: the image's exports, which a consumer
/// instantiates without naming. `./<profile>[/<tool>]`, a tool being a hook
/// of the profile's patch; without one, the patch's only hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportAddress {
    pub profile: String,
    pub tool: Option<String>,
}

impl std::str::FromStr for ExportAddress {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let form = "`./<profile>[/<tool>]`";
        let Some(path) = text.strip_prefix("./") else {
            return Err(format!(
                "`{text}` isn't an address in the incoming world, {form}"
            ));
        };
        let segments: Vec<&str> = path.split('/').collect();
        if segments.iter().any(|segment| segment.is_empty()) {
            return Err(format!("`{text}` has an empty segment"));
        }
        match segments[..] {
            [profile] => Ok(Self {
                profile: profile.to_owned(),
                tool: None,
            }),
            [profile, tool] => Ok(Self {
                profile: profile.to_owned(),
                tool: Some(tool.to_owned()),
            }),
            _ => Err(format!(
                "`{text}` isn't an address in the incoming world, {form}"
            )),
        }
    }
}

impl fmt::Display for ExportAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "./{}", self.profile)?;
        match &self.tool {
            Some(tool) => write!(f, "/{tool}"),
            None => Ok(()),
        }
    }
}

/// Where a trigger's result goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Delivery {
    /// Into the prompt, at the cursor, to edit before sending: dictation.
    Input,
    /// In place of the prompt the trigger took, to edit before sending: a
    /// rewrite. If the prompt changed meanwhile, at the cursor.
    Replace,
    /// Sent as the user's message.
    Send,
    /// Shown in the transcript.
    #[default]
    Note,
}

impl FromStr for Delivery {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "input" => Ok(Self::Input),
            "replace" => Ok(Self::Replace),
            "send" => Ok(Self::Send),
            "note" => Ok(Self::Note),
            other => Err(format!(
                "`into` must be \"input\", \"replace\", \"send\" or \"note\", not `{other}`"
            )),
        }
    }
}

/// A key chord: `alt-v`, `ctrl-alt-x`, `f5`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Keys {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub key: Key,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// Lowercase, unless shifted.
    Char(char),
    F(u8),
}

impl FromStr for Keys {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let error = || {
            format!("`{s}` isn't a key chord; expected e.g. \"alt-v\", \"ctrl-alt-x\" or \"f5\"")
        };
        let mut keys = Keys {
            ctrl: false,
            alt: false,
            shift: false,
            key: Key::F(0),
        };
        let mut parts: Vec<&str> = s.split('-').collect();
        // `alt--` binds the minus key.
        if s.ends_with("--") {
            parts.truncate(parts.len() - 2);
            parts.push("-");
        }
        let (last, modifiers) = parts.split_last().ok_or_else(error)?;
        for modifier in modifiers {
            let flag = match modifier.to_ascii_lowercase().as_str() {
                "ctrl" | "c" => &mut keys.ctrl,
                "alt" | "meta" | "m" => &mut keys.alt,
                "shift" | "s" => &mut keys.shift,
                _ => return Err(error()),
            };
            if std::mem::replace(flag, true) {
                return Err(error());
            }
        }
        let mut chars = last.chars();
        keys.key = match (chars.next(), chars.next()) {
            (Some(c), None) if !c.is_control() => {
                if c.is_uppercase() {
                    keys.shift = true;
                }
                Key::Char(if keys.shift {
                    c.to_ascii_uppercase()
                } else {
                    c.to_ascii_lowercase()
                })
            }
            _ => match last.to_ascii_lowercase().strip_prefix('f') {
                Some(n) => match n.parse() {
                    Ok(n @ 1..=24) => Key::F(n),
                    _ => return Err(error()),
                },
                None => return Err(error()),
            },
        };
        if !(keys.ctrl || keys.alt) && matches!(keys.key, Key::Char(_)) {
            return Err(format!(
                "`{s}` would take a key the prompt types; add `ctrl-` or `alt-`"
            ));
        }
        Ok(keys)
    }
}

impl fmt::Display for Keys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.alt {
            f.write_str("Alt+")?;
        }
        match self.key {
            Key::Char(c) if c.is_uppercase() => write!(f, "Shift+{c}"),
            Key::Char(c) => write!(f, "{}", c.to_ascii_uppercase()),
            Key::F(n) => {
                if self.shift {
                    f.write_str("Shift+")?;
                }
                write!(f, "F{n}")
            }
        }
    }
}

/// A trigger bound to the exported profiles it calls.
#[derive(Clone, Debug)]
pub struct Trigger {
    pub name: String,
    pub target: Target,
    /// Called when the trigger fires while its call is running.
    pub finish: Option<Target>,
    pub command: Option<String>,
    pub keys: Option<Keys>,
    pub delivery: Delivery,
}

/// An exported profile a trigger calls, and the hook of its patch it
/// enters through.
#[derive(Clone, Debug)]
pub struct Target {
    pub profile: String,
    pub hook: NodeId,
    /// The hook input's property that takes the text.
    field: String,
}

impl Target {
    /// The hook's input for `text`.
    pub fn input(&self, text: &str) -> Value {
        json!({ self.field.as_str(): text })
    }
}

impl Trigger {
    /// The text of a result: a string, an object's only string, or JSON.
    pub fn text(data: &Value) -> String {
        let only = match data {
            Value::Object(map) if map.len() == 1 => map.values().next(),
            _ => Some(data),
        };
        match only {
            Some(Value::String(text)) => text.clone(),
            _ => serde_json::to_string_pretty(data).unwrap_or_else(|_| data.to_string()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TriggerError {
    #[error("trigger `{trigger}` calls profile `{target}`, which the image doesn't export")]
    UnknownTarget { trigger: String, target: String },
    #[error("trigger `{trigger}`: `{target}` has no hook `{hook}`")]
    UnknownHook {
        trigger: String,
        target: String,
        hook: String,
    },
    #[error("trigger `{trigger}`: `{target}` has {count} hooks; choose one with `hook`")]
    AmbiguousHook {
        trigger: String,
        target: String,
        count: usize,
    },
    #[error(
        "trigger `{trigger}`: hook `{hook}` takes {schema}, but a trigger passes text: \
         `{{text}}` or an object with one string property"
    )]
    Input {
        trigger: String,
        hook: String,
        schema: String,
    },
    #[error("triggers `{first}` and `{second}` both bind {binding}")]
    Duplicate {
        first: String,
        second: String,
        binding: String,
    },
    #[error("trigger `{0}` has neither `command` nor `keys`, so nothing can fire it")]
    Unbound(String),
}

impl Runtime {
    /// Binds `specs` to the exported profiles they call, checking that each hook takes
    /// text and that no two triggers share a command or keys.
    pub fn triggers<'a>(
        &self,
        specs: impl IntoIterator<Item = (&'a String, &'a TriggerSpec)>,
    ) -> Result<Vec<Trigger>, TriggerError> {
        let mut triggers: Vec<Trigger> = Vec::new();
        for (name, spec) in specs {
            let trigger = self.trigger(name, spec)?;
            for other in &triggers {
                let binding = match (&trigger.command, &other.command, trigger.keys, other.keys) {
                    (Some(a), Some(b), ..) if a == b => format!("`/{a}`"),
                    (_, _, Some(a), Some(b)) if a == b => a.to_string(),
                    _ => continue,
                };
                return Err(TriggerError::Duplicate {
                    first: other.name.clone(),
                    second: trigger.name.clone(),
                    binding,
                });
            }
            triggers.push(trigger);
        }
        Ok(triggers)
    }

    fn trigger(&self, name: &str, spec: &TriggerSpec) -> Result<Trigger, TriggerError> {
        if spec.command.is_none() && spec.keys.is_none() {
            return Err(TriggerError::Unbound(name.to_owned()));
        }
        Ok(Trigger {
            name: name.to_owned(),
            target: self.target(name, &spec.call)?,
            finish: spec
                .finish
                .as_ref()
                .map(|finish| self.target(name, finish))
                .transpose()?,
            command: spec.command.clone(),
            keys: spec.keys,
            delivery: spec.delivery,
        })
    }

    /// Resolves `target`, a patch, and `hook` for trigger `name`.
    fn target(&self, name: &str, address: &ExportAddress) -> Result<Target, TriggerError> {
        let (target, hook) = (address.profile.as_str(), address.tool.as_deref());
        let patch =
            self.exports
                .profiles()
                .get(target)
                .ok_or_else(|| TriggerError::UnknownTarget {
                    trigger: name.to_owned(),
                    target: target.to_owned(),
                })?;
        let hook: NodeId = match hook {
            Some(hook) => hook.into(),
            None => {
                let hooks: Vec<&NodeId> = patch.hooks().map(|(hook, _)| hook).collect();
                match hooks.as_slice() {
                    [hook] => (*hook).clone(),
                    _ => {
                        return Err(TriggerError::AmbiguousHook {
                            trigger: name.to_owned(),
                            target: target.to_owned(),
                            count: hooks.len(),
                        });
                    }
                }
            }
        };
        let schema = patch.hook(&hook).ok_or_else(|| TriggerError::UnknownHook {
            trigger: name.to_owned(),
            target: target.to_owned(),
            hook: hook.to_string(),
        })?;
        let field = text_field(schema).ok_or_else(|| TriggerError::Input {
            trigger: name.to_owned(),
            hook: hook.to_string(),
            schema: schema.brief().to_string(),
        })?;
        Ok(Target {
            profile: target.to_owned(),
            hook,
            field,
        })
    }
}

/// The property of `schema` that takes a trigger's text: `text`, or the
/// only property of an object whose only property is a string.
fn text_field(schema: &Schema) -> Option<String> {
    if schema.accepts(&Schema::object([("text", Schema::string())])) {
        return Some("text".to_owned());
    }
    let Kind::Object(object) = &schema.kind else {
        return None;
    };
    let mut properties = object.properties.iter();
    match (properties.next(), properties.next()) {
        (Some((name, property)), None) if property.accepts(&Schema::string()) => Some(name.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_keys_parse_chords() {
        let keys: Keys = "alt-v".parse().unwrap();
        assert_eq!(
            (keys.alt, keys.ctrl, keys.key),
            (true, false, Key::Char('v'))
        );
        assert_eq!(keys.to_string(), "Alt+V");
        let keys: Keys = "ctrl-alt-X".parse().unwrap();
        assert!(keys.ctrl && keys.alt && keys.shift);
        assert_eq!(keys.key, Key::Char('X'));
        assert_eq!("f5".parse::<Keys>().unwrap().key, Key::F(5));
        assert_eq!("alt--".parse::<Keys>().unwrap().key, Key::Char('-'));
        assert!("v".parse::<Keys>().is_err());
        assert!("alt-alt-v".parse::<Keys>().is_err());
        assert!("hyper-v".parse::<Keys>().is_err());
        assert!("f99".parse::<Keys>().is_err());
        assert_eq!("replace".parse(), Ok(Delivery::Replace));
    }

    #[test]
    fn test_text_field_takes_text_or_a_lone_string() {
        let text = Schema::object([("text", Schema::string())]);
        assert_eq!(text_field(&text).as_deref(), Some("text"));
        let message = Schema::object([("message", Schema::string())]);
        assert_eq!(text_field(&message).as_deref(), Some("message"));
        let two = Schema::object([("a", Schema::string()), ("b", Schema::string())]);
        assert_eq!(text_field(&two), None);
        assert_eq!(text_field(&Schema::integer()), None);
    }

    #[test]
    fn test_text_reads_results() {
        assert_eq!(Trigger::text(&json!("hi")), "hi");
        assert_eq!(Trigger::text(&json!({"reply": "hi"})), "hi");
        assert_eq!(Trigger::text(&json!({"n": 1})), "{\n  \"n\": 1\n}");
    }
}
