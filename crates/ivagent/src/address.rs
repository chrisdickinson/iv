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
/// and `*/*/read_file` every `read_file`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pattern {
    pub instance: Option<String>,
    pub profile: Option<String>,
    pub tool: Option<String>,
}

impl Pattern {
    pub fn matches(&self, instance: &str, profile: &str, tool: &str) -> bool {
        let is = |want: &Option<String>, have: &str| want.as_deref().is_none_or(|w| w == have);
        is(&self.instance, instance) && is(&self.profile, profile) && is(&self.tool, tool)
    }
}

impl FromStr for Pattern {
    type Err = AddressError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let segments = segments(text)?;
        let get = |i: usize| {
            segments
                .get(i)
                .filter(|segment| **segment != "*")
                .map(|segment| (*segment).to_owned())
        };
        Ok(Self {
            instance: get(0),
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
}
