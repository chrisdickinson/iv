//! Model-facing text that varies by provider: a fallback plus variants keyed
//! by provider path, resolved once an agent is bound to a provider.

use std::fmt;
use std::str::FromStr;

use indexmap::IndexMap;
use ivcore::Schema;
use ivcore::schema::Kind;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Names a provider family, model, and version as `:`-separated segments,
/// e.g. `anthropic:claude:opus:5.5`. Segments compare as exact strings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ProviderPath(Vec<String>);

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("`{0}` is not a provider path (`:`-separated, non-empty segments)")]
pub struct ProviderPathError(String);

impl FromStr for ProviderPath {
    type Err = ProviderPathError;

    fn from_str(source: &str) -> Result<Self, Self::Err> {
        let segments: Vec<String> = source.split(':').map(str::to_owned).collect();
        if segments
            .iter()
            .any(|segment| segment.is_empty() || segment.contains(char::is_whitespace))
        {
            return Err(ProviderPathError(source.to_owned()));
        }
        Ok(Self(segments))
    }
}

impl fmt::Display for ProviderPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join(":"))
    }
}

impl Serialize for ProviderPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for ProviderPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

impl ProviderPath {
    /// Returns whether the path has no segments, so only fallbacks apply.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns whether this path is a segment-wise prefix of `other`, e.g.
    /// `anthropic:claude` of `anthropic:claude:opus:5.5`.
    pub fn is_prefix_of(&self, other: &ProviderPath) -> bool {
        other.0.starts_with(&self.0)
    }
}

/// Text with a fallback and variants keyed by provider path. The variant
/// whose key is the longest prefix of the bound provider's path wins; the
/// fallback applies when none matches.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Text<T = String> {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback: Option<T>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub variants: IndexMap<ProviderPath, T>,
}

impl<T: Default> Default for Text<T> {
    fn default() -> Self {
        Self::plain(T::default())
    }
}

impl<T> From<T> for Text<T> {
    fn from(value: T) -> Self {
        Self::plain(value)
    }
}

impl<T> Text<T> {
    /// Returns text without variants.
    pub fn plain(value: T) -> Self {
        Self {
            fallback: Some(value),
            variants: IndexMap::new(),
        }
    }

    /// Returns the text for a provider at `path`, or `None` if no variant
    /// matches and there is no fallback.
    pub fn resolve(&self, path: &ProviderPath) -> Option<&T> {
        self.variants
            .iter()
            .filter(|(key, _)| key.is_prefix_of(path))
            .max_by_key(|(key, _)| key.0.len())
            .map(|(_, value)| value)
            .or(self.fallback.as_ref())
    }

    /// Returns the fallback, if any, then every variant.
    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.fallback.iter().chain(self.variants.values())
    }

    pub fn try_map<U, E>(self, mut f: impl FnMut(T) -> Result<U, E>) -> Result<Text<U>, E> {
        Ok(Text {
            fallback: self.fallback.map(&mut f).transpose()?,
            variants: self
                .variants
                .into_iter()
                .map(|(key, value)| Ok((key, f(value)?)))
                .collect::<Result<_, E>>()?,
        })
    }
}

/// A parameter schema whose descriptions may vary by provider path.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Parameters {
    /// The schema, with plain descriptions.
    pub schema: Schema,
    /// Descriptions that vary, by the path of parameter names leading to
    /// each, e.g. `["meta", "name"]`. Array items are passed through.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub descriptions: Vec<(Vec<String>, Text)>,
}

impl From<Schema> for Parameters {
    fn from(schema: Schema) -> Self {
        Self {
            schema,
            descriptions: Vec::new(),
        }
    }
}

impl Parameters {
    /// Returns the schema with descriptions for a provider at `path`, or the
    /// path of the first parameter whose description has no matching variant
    /// and no fallback.
    pub fn resolve(&self, path: &ProviderPath) -> Result<Schema, String> {
        let mut schema = self.schema.clone();
        for (parameter, text) in &self.descriptions {
            let description = text.resolve(path).ok_or_else(|| parameter.join("."))?;
            let target = descend(&mut schema, parameter)
                .expect("description paths name parameters of the schema");
            target.description = Some(description.clone());
        }
        Ok(schema)
    }
}

/// Returns the schema of the parameter at `path`, descending through arrays'
/// items.
fn descend<'s>(schema: &'s mut Schema, path: &[String]) -> Option<&'s mut Schema> {
    let Some((head, rest)) = path.split_first() else {
        return Some(schema);
    };
    match &mut schema.kind {
        Kind::Object(object) => descend(object.properties.get_mut(head)?, rest),
        Kind::Array(items) => descend(items, path),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // MARK: Provider paths

    #[test]
    fn test_longest_matching_variant_wins() {
        let text = Text {
            fallback: Some("default"),
            variants: IndexMap::from([
                ("anthropic".parse().unwrap(), "anthropic"),
                ("anthropic:claude:opus:5.5".parse().unwrap(), "opus"),
                ("openai:gpt".parse().unwrap(), "gpt"),
            ]),
        };
        let resolve = |path: &str| text.resolve(&path.parse().unwrap()).copied();
        assert_eq!(resolve("anthropic:claude:opus:5.5"), Some("opus"));
        assert_eq!(resolve("anthropic:claude:sonnet:5.5"), Some("anthropic"));
        assert_eq!(resolve("thinkingmachines:inkling"), Some("default"));
    }

    #[test]
    fn test_segments_compare_exactly() {
        let text = Text {
            fallback: None,
            variants: IndexMap::from([("anthropic:claude:opus:5".parse().unwrap(), "opus 5")]),
        };
        assert_eq!(
            text.resolve(&"anthropic:claude:opus:5.5".parse().unwrap()),
            None
        );
        assert_eq!(
            text.resolve(&"anthropic:claude:opus:5".parse().unwrap()),
            Some(&"opus 5")
        );
    }

    #[test]
    fn test_provider_path_rejects_empty_segments() {
        assert!("anthropic::opus".parse::<ProviderPath>().is_err());
        assert!("".parse::<ProviderPath>().is_err());
    }

    // MARK: Parameters

    #[test]
    fn test_parameters_resolve_nested_descriptions() {
        let parameters = Parameters {
            schema: Schema::object([(
                "items",
                Schema::array(Schema::object([(
                    "id",
                    Schema::string().describe("An id."),
                )])),
            )]),
            descriptions: vec![(
                vec!["items".to_owned(), "id".to_owned()],
                Text {
                    fallback: None,
                    variants: IndexMap::from([(
                        "openai".parse().unwrap(),
                        "The item's id.".to_owned(),
                    )]),
                },
            )],
        };
        let resolved = parameters.resolve(&"openai:gpt".parse().unwrap()).unwrap();
        assert_eq!(
            serde_json::to_value(resolved).unwrap()["properties"]["items"]["items"]["properties"]["id"]
                ["description"],
            "The item's id."
        );
        assert_eq!(
            parameters.resolve(&"anthropic".parse().unwrap()),
            Err("items.id".to_owned())
        );
    }
}
