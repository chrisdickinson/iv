//! Prompt templates: text with `{{ path.to.value }}` substitutions.

use std::str::FromStr;

use indexmap::IndexMap;
use ivcore::Schema;
use ivcore::schema::{Kind, Object};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq)]
pub struct Template {
    parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Text(String),
    Var(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    #[error("unclosed `{{{{` at byte {0}")]
    Unclosed(usize),
    #[error("empty substitution at byte {0}")]
    Empty(usize),
    #[error("input has no value at `{0}`")]
    Missing(String),
}

impl FromStr for Template {
    type Err = TemplateError;

    fn from_str(source: &str) -> Result<Self, Self::Err> {
        let mut parts = Vec::new();
        let mut rest = source;
        let mut offset = 0;
        while let Some(start) = rest.find("{{") {
            if start > 0 {
                parts.push(Part::Text(rest[..start].to_owned()));
            }
            let after = &rest[start + 2..];
            let end = after
                .find("}}")
                .ok_or(TemplateError::Unclosed(offset + start))?;
            let path: Vec<String> = after[..end]
                .trim()
                .split('.')
                .map(str::trim)
                .filter(|segment| !segment.is_empty())
                .map(str::to_owned)
                .collect();
            if path.is_empty() {
                return Err(TemplateError::Empty(offset + start));
            }
            parts.push(Part::Var(path));
            let consumed = start + 2 + end + 2;
            offset += consumed;
            rest = &rest[consumed..];
        }
        if !rest.is_empty() {
            parts.push(Part::Text(rest.to_owned()));
        }
        Ok(Self { parts })
    }
}

impl Template {
    /// Substitutes values from `input`. Strings are inserted verbatim; other
    /// values are inserted as JSON.
    pub fn render(&self, input: &Value) -> Result<String, TemplateError> {
        let mut output = String::new();
        for part in &self.parts {
            match part {
                Part::Text(text) => output.push_str(text),
                Part::Var(path) => {
                    let value = path
                        .iter()
                        .try_fold(input, |value, segment| value.get(segment))
                        .ok_or_else(|| TemplateError::Missing(path.join(".")))?;
                    match value {
                        Value::String(text) => output.push_str(text),
                        other => output.push_str(&other.to_string()),
                    }
                }
            }
        }
        Ok(output)
    }

    /// Returns the input schema the template implies: an open object
    /// requiring each substituted path. Leaves are strings; a path used both
    /// as a leaf and as a prefix of another path accepts any value.
    pub fn schema(&self) -> Schema {
        let mut root = Shape::Branch(IndexMap::new());
        for part in &self.parts {
            if let Part::Var(path) = part {
                root.insert(path);
            }
        }
        root.into_schema()
    }
}

enum Shape {
    Leaf,
    Branch(IndexMap<String, Shape>),
    Conflict,
}

impl Shape {
    fn insert(&mut self, path: &[String]) {
        let Some((head, tail)) = path.split_first() else {
            return;
        };
        let Shape::Branch(children) = self else {
            return;
        };
        let child = children.entry(head.clone()).or_insert_with(|| {
            if tail.is_empty() {
                Shape::Leaf
            } else {
                Shape::Branch(IndexMap::new())
            }
        });
        match (&*child, tail.is_empty()) {
            (Shape::Leaf, false) | (Shape::Branch(_), true) => *child = Shape::Conflict,
            _ => child.insert(tail),
        }
    }

    fn into_schema(self) -> Schema {
        match self {
            Shape::Leaf => Schema::string(),
            Shape::Conflict => Schema::any(),
            Shape::Branch(children) => {
                let required = children.keys().cloned().collect();
                let properties = children
                    .into_iter()
                    .map(|(key, shape)| (key, shape.into_schema()))
                    .collect();
                Kind::Object(Object {
                    properties,
                    required,
                    closed: false,
                })
                .into()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Template, TemplateError};

    #[test]
    fn test_renders_nested_paths() {
        let template: Template = "Hi {{ user.name }}, you are {{age}}.".parse().unwrap();
        let rendered = template
            .render(&json!({"user": {"name": "Ada"}, "age": 36}))
            .unwrap();
        assert_eq!(rendered, "Hi Ada, you are 36.");
    }

    #[test]
    fn test_reports_missing_value() {
        let template: Template = "{{a.b}}".parse().unwrap();
        assert_eq!(
            template.render(&json!({"a": {}})),
            Err(TemplateError::Missing("a.b".to_owned()))
        );
    }

    #[test]
    fn test_rejects_unclosed_substitution() {
        assert_eq!(
            "abc {{ name".parse::<Template>(),
            Err(TemplateError::Unclosed(4))
        );
    }

    #[test]
    fn test_infers_schema_from_paths() {
        let template: Template = "{{message}} {{ctx.cwd}}".parse().unwrap();
        assert_eq!(
            serde_json::to_value(template.schema()).unwrap(),
            json!({
                "type": "object",
                "properties": {
                    "message": {"type": "string"},
                    "ctx": {
                        "type": "object",
                        "properties": {"cwd": {"type": "string"}},
                        "required": ["cwd"],
                    },
                },
                "required": ["message", "ctx"],
            })
        );
    }

    #[test]
    fn test_infers_any_for_conflicting_paths() {
        let template: Template = "{{a}} {{a.b}}".parse().unwrap();
        assert_eq!(
            serde_json::to_value(template.schema()).unwrap(),
            json!({"type": "object", "properties": {"a": {}}, "required": ["a"]})
        );
    }
}
