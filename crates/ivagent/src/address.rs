//! Addresses: how iv.kdl, runner.kdl and the CLI name an instance, a
//! profile of one, or a tool of that profile, as one path,
//! `<instance>[/<profile>[/<tool>]]`. A tool is named as its interface names
//! it, never as a profile renames it for the model.
//!
//! Each site that takes an address says the [`Depth`] it needs; a
//! [`Pattern`], for selecting tools, may also write `*` for any segment.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::agent::PATCH_INTERFACE;

/// What the runner's names for its own instances and worlds start with, where
/// it selects among them and the image's: `runner/<instance>`.
pub const RUNNER_PREFIX: &str = "runner/";

/// How far down an address goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Depth {
    Instance,
    Profile,
    Tool,
}

impl Depth {
    /// The address form this depth takes, for messages.
    pub fn form(self) -> &'static str {
        match self {
            Self::Instance => "`<instance>`",
            Self::Profile => "`<instance>/<profile>`",
            Self::Tool => "`<instance>/<profile>/<tool>`",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AddressError {
    #[error("`{0}` has an empty segment; an address is {form}", form = Depth::Tool.form())]
    Empty(String),
    #[error("`{0}` has more than three segments; an address is {form}", form = Depth::Tool.form())]
    TooDeep(String),
    #[error("`{address}` is {found}, but this takes {wanted}", found = found.form(), wanted = wanted.form())]
    Depth {
        address: String,
        found: Depth,
        wanted: Depth,
    },
    #[error("`{0}`: `*` selects, so only a pattern may use it")]
    Wildcard(String),
}

/// An instance, a profile of one, or a tool of that profile.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Address {
    pub instance: String,
    pub profile: Option<String>,
    pub tool: Option<String>,
}

impl Address {
    pub fn tool(
        instance: impl Into<String>,
        profile: impl Into<String>,
        tool: impl Into<String>,
    ) -> Self {
        Self {
            instance: instance.into(),
            profile: Some(profile.into()),
            tool: Some(tool.into()),
        }
    }

    pub fn depth(&self) -> Depth {
        match (&self.profile, &self.tool) {
            (None, _) => Depth::Instance,
            (Some(_), None) => Depth::Profile,
            (Some(_), Some(_)) => Depth::Tool,
        }
    }

    /// Parses `text`, refusing an address at any depth but `depth`.
    pub fn parse_at(text: &str, depth: Depth) -> Result<Self, AddressError> {
        let address: Self = text.parse()?;
        match address.depth() {
            found if found == depth => Ok(address),
            found => Err(AddressError::Depth {
                address: text.to_owned(),
                found,
                wanted: depth,
            }),
        }
    }

    /// The profile and tool of a tool address.
    pub fn profile_tool(&self) -> Option<(&str, &str)> {
        Some((self.profile.as_deref()?, self.tool.as_deref()?))
    }
}

/// Splits `text` into one to three non-empty segments.
fn segments(text: &str) -> Result<Vec<&str>, AddressError> {
    let segments: Vec<&str> = text.split('/').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return Err(AddressError::Empty(text.to_owned()));
    }
    if segments.len() > 3 {
        return Err(AddressError::TooDeep(text.to_owned()));
    }
    Ok(segments)
}

impl FromStr for Address {
    type Err = AddressError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let segments = segments(text)?;
        if segments.contains(&"*") {
            return Err(AddressError::Wildcard(text.to_owned()));
        }
        let get = |i: usize| segments.get(i).map(|segment| (*segment).to_owned());
        Ok(Self {
            instance: segments[0].to_owned(),
            profile: get(1),
            tool: get(2),
        })
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.instance)?;
        for segment in [&self.profile, &self.tool].into_iter().flatten() {
            write!(f, "/{segment}")?;
        }
        Ok(())
    }
}

impl Serialize for Address {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Selects tools by address: each segment is a name or `*`, and segments
/// left off match anything, so `code` selects every tool of instance `code`
/// and `*/*/read_file` every `read_file`. The runner's own instances are
/// `runner/<instance>`, so `runner/voice/mic` is a profile of one, and
/// `runner` selects them all.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pattern {
    pub instance: Option<String>,
    pub profile: Option<String>,
    pub tool: Option<String>,
}

impl Pattern {
    pub fn matches(&self, instance: &str, profile: &str, tool: &str) -> bool {
        let is = |want: &Option<String>, have: &str| want.as_deref().is_none_or(|w| w == have);
        let instance = match self.instance.as_deref() {
            Some(want) if want.strip_prefix(RUNNER_PREFIX) == Some("*") => {
                instance.starts_with(RUNNER_PREFIX)
            }
            _ => is(&self.instance, instance),
        };
        instance && is(&self.profile, profile) && is(&self.tool, tool)
    }
}

impl FromStr for Pattern {
    type Err = AddressError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let own = match text {
            _ if format!("{text}/") == RUNNER_PREFIX => Some("*"),
            _ => text.strip_prefix(RUNNER_PREFIX),
        };
        let segments = segments(own.unwrap_or(text))?;
        let get = |i: usize| {
            segments
                .get(i)
                .filter(|segment| **segment != "*")
                .map(|segment| (*segment).to_owned())
        };
        Ok(Self {
            instance: match own {
                Some(_) => Some(format!("{RUNNER_PREFIX}{}", segments[0])),
                None => get(0),
            },
            profile: get(1),
            tool: get(2),
        })
    }
}

impl fmt::Display for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let segment = |s: &Option<String>| s.clone().unwrap_or_else(|| "*".to_owned());
        write!(
            f,
            "{}/{}/{}",
            segment(&self.instance),
            segment(&self.profile),
            segment(&self.tool)
        )
    }
}

// MARK: Patches

/// Whose patch the runner names: the image's, or one of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    /// One the image exports, as a profile of its incoming world.
    Image,
    /// One runner.kdl declares.
    Runner,
}

/// A patch the runner calls, and the hook it enters through; without one,
/// the patch's only hook. `./<profile>[/<hook>]` is one the image exports,
/// and `patch:<name>[/<hook>]` one the runner declares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatchAddress {
    pub side: Side,
    /// The exported profile's name, or the patch's.
    pub name: String,
    pub hook: Option<String>,
}

impl PatchAddress {
    /// The only hook of the patch the image exports as `profile`.
    pub fn export(profile: impl Into<String>) -> Self {
        Self {
            side: Side::Image,
            name: profile.into(),
            hook: None,
        }
    }

    /// The only hook of the runner's patch `name`.
    pub fn runner(name: impl Into<String>) -> Self {
        Self {
            side: Side::Runner,
            ..Self::export(name)
        }
    }
}

impl FromStr for PatchAddress {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let (side, path) = if let Some(path) = text.strip_prefix("./") {
            (Side::Image, path)
        } else if let Some(path) = text.strip_prefix(PATCH_INTERFACE) {
            (Side::Runner, path)
        } else {
            return Err(unaddressed(text));
        };
        let segments: Vec<&str> = path.split('/').collect();
        if segments.iter().any(|segment| segment.is_empty()) {
            return Err(format!("`{text}` has an empty segment"));
        }
        let (name, hook) = match segments[..] {
            [name] => (name, None),
            [name, hook] => (name, Some(hook.to_owned())),
            _ => return Err(unaddressed(text)),
        };
        Ok(Self {
            side,
            name: name.to_owned(),
            hook,
        })
    }
}

fn unaddressed(text: &str) -> String {
    format!(
        "`{text}` isn't a patch's address: `{PATCH_INTERFACE}<name>[/<hook>]` for one of the \
         runner's, or `./<profile>[/<hook>]` for one the image exports"
    )
}

impl fmt::Display for PatchAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.side {
            Side::Image => write!(f, "./{}", self.name)?,
            Side::Runner => write!(f, "{PATCH_INTERFACE}{}", self.name)?,
        }
        match &self.hook {
            Some(hook) => write!(f, "/{hook}"),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_each_depth() {
        assert_eq!("code".parse::<Address>().unwrap().depth(), Depth::Instance);
        assert_eq!(
            "code/workspace".parse::<Address>().unwrap().depth(),
            Depth::Profile
        );
        let tool = Address::parse_at("code/workspace/read_file", Depth::Tool).unwrap();
        assert_eq!(tool, Address::tool("code", "workspace", "read_file"));
        assert_eq!(tool.to_string(), "code/workspace/read_file");
    }

    #[test]
    fn refuses_the_wrong_depth_and_bad_paths() {
        assert!(matches!(
            Address::parse_at("code/workspace", Depth::Tool),
            Err(AddressError::Depth { .. })
        ));
        assert!(matches!(
            "code//x".parse::<Address>(),
            Err(AddressError::Empty(_))
        ));
        assert!(matches!(
            "a/b/c/d".parse::<Address>(),
            Err(AddressError::TooDeep(_))
        ));
        assert!(matches!(
            "code/*".parse::<Address>(),
            Err(AddressError::Wildcard(_))
        ));
    }

    #[test]
    fn patterns_select() {
        let cargo: Pattern = "code/cargo/*".parse().unwrap();
        assert!(cargo.matches("code", "cargo", "run"));
        assert!(!cargo.matches("code", "workspace", "run"));
        let code: Pattern = "code".parse().unwrap();
        assert!(code.matches("code", "workspace", "read_file"));
        let reads: Pattern = "*/*/read_file".parse().unwrap();
        assert!(reads.matches("research", "reader", "read_file"));
        assert!(!reads.matches("research", "reader", "search"));
    }

    #[test]
    fn patterns_select_the_runners_instances() {
        let bash: Pattern = "runner/box/shell/bash".parse().unwrap();
        assert!(bash.matches("runner/box", "shell", "bash"));
        assert!(!bash.matches("box", "shell", "bash"));
        assert_eq!(bash.to_string(), "runner/box/shell/bash");
        let theirs: Pattern = "box".parse().unwrap();
        assert!(!theirs.matches("runner/box", "shell", "bash"));
        for text in ["runner", "runner/*"] {
            let own: Pattern = text.parse().unwrap();
            assert!(own.matches("runner/box", "shell", "bash"), "{text}");
            assert!(!own.matches("box", "shell", "bash"), "{text}");
        }
        let any: Pattern = "*/shell".parse().unwrap();
        assert!(any.matches("runner/box", "shell", "bash"));
        assert!(any.matches("box", "shell", "bash"));
        assert!("runner/a/b/c/d".parse::<Pattern>().is_err());
    }
}
