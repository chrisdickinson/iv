//! Prompt templates: text with `{{ path.to.value }}` substitutions, each
//! optionally piped through filters, as in `{{ items | code | join }}`.
//! `{{ . }}` substitutes the whole input.

use std::fmt;
use std::str::FromStr;

use indexmap::IndexMap;
use ivcore::Schema;
use ivcore::schema::{Kind, Object};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Template {
    parts: Vec<Part>,
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Text(String),
    Var {
        path: Vec<String>,
        filters: Vec<Filter>,
    },
}

/// A transformation applied to a substituted value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    /// Wraps a value, or each item of an array, in backticks.
    Code,
    /// Joins an array's items with `, `.
    Join,
    /// Writes any value as JSON; a string is quoted.
    Json,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TemplateError {
    #[error("unclosed `{{{{` at byte {0}")]
    Unclosed(usize),
    #[error("empty substitution at byte {0}")]
    Empty(usize),
    #[error("unknown filter `{name}` at byte {offset} (expected `code`, `join` or `json`)")]
    UnknownFilter { name: String, offset: usize },
    #[error("input has no value at `{0}`")]
    Missing(String),
    #[error("`{filter}` needs an array at `{path}`")]
    NotArray { filter: Filter, path: String },
}

impl fmt::Display for Filter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Filter::Code => "code",
            Filter::Join => "join",
            Filter::Json => "json",
        })
    }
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
            let mut pipeline = after[..end].split('|');
            let head = pipeline.next().unwrap_or_default().trim();
            let path: Vec<String> = head
                .split('.')
                .map(str::trim)
                .filter(|segment| !segment.is_empty())
                .map(str::to_owned)
                .collect();
            if path.is_empty() && head != "." {
                return Err(TemplateError::Empty(offset + start));
            }
            let filters = pipeline
                .map(|name| match name.trim() {
                    "code" => Ok(Filter::Code),
                    "join" => Ok(Filter::Join),
                    "json" => Ok(Filter::Json),
                    other => Err(TemplateError::UnknownFilter {
                        name: other.to_owned(),
                        offset: offset + start,
                    }),
                })
                .collect::<Result<_, _>>()?;
            parts.push(Part::Var { path, filters });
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

/// Writes the template's source, normalizing whitespace in substitutions.
impl Template {
    /// Returns a template of `text` as is, with no substitutions. Text
    /// containing `{{` reads back as substitutions once serialized.
    pub fn literal(text: impl Into<String>) -> Self {
        Self {
            parts: vec![Part::Text(text.into())],
        }
    }
}

impl fmt::Display for Template {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for part in &self.parts {
            match part {
                Part::Text(text) => f.write_str(text)?,
                Part::Var { path, filters } if path.is_empty() => {
                    f.write_str("{{.")?;
                    for filter in filters {
                        write!(f, " | {filter}")?;
                    }
                    f.write_str("}}")?;
                }
                Part::Var { path, filters } => {
                    write!(f, "{{{{{}", path.join("."))?;
                    for filter in filters {
                        write!(f, " | {filter}")?;
                    }
                    f.write_str("}}")?;
                }
            }
        }
        Ok(())
    }
}

/// Serializes as the template's source.
impl Serialize for Template {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Template {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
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
                Part::Var { path, filters } => {
                    let found = path
                        .iter()
                        .try_fold(input, |value, segment| value.get(segment))
                        .ok_or_else(|| TemplateError::Missing(path.join(".")))?;
                    let mut value = found.clone();
                    for filter in filters {
                        value = filter.apply(value).ok_or_else(|| TemplateError::NotArray {
                            filter: *filter,
                            path: path.join("."),
                        })?;
                    }
                    output.push_str(&text(value));
                }
            }
        }
        Ok(output)
    }

    /// Returns the paths the template substitutes, in order of appearance.
    pub fn paths(&self) -> impl Iterator<Item = &[String]> {
        self.parts.iter().filter_map(|part| match part {
            Part::Var { path, .. } => Some(path.as_slice()),
            Part::Text(_) => None,
        })
    }

    /// Returns the input schema the template implies: an open object
    /// requiring each substituted path. Leaves are strings, arrays when
    /// joined, or any value when written as JSON; a path used both as a leaf
    /// and as a prefix of another path, or both as a string and as an array,
    /// accepts any value. A template that substitutes only `{{.}}` takes
    /// what that leaf does.
    pub fn schema(&self) -> Schema {
        schema_of([self])
    }
}

/// Returns the input schema that `templates`, rendered over the same input,
/// imply together; see [`Template::schema`].
pub fn schema_of<'t>(templates: impl IntoIterator<Item = &'t Template>) -> Schema {
    let mut root = Shape::Branch(IndexMap::new());
    for template in templates {
        for part in &template.parts {
            if let Part::Var { path, filters } = part {
                // `code` keeps arrays arrays, so the first other filter
                // decides.
                let leaf = match filters.iter().find(|filter| **filter != Filter::Code) {
                    Some(Filter::Join) => Schema::array(Schema::any()),
                    Some(Filter::Json) => Schema::any(),
                    _ => Schema::string(),
                };
                root.insert(path, leaf);
            }
        }
    }
    root.into_schema()
}

impl Filter {
    /// Returns `value` transformed, or `None` if the filter doesn't apply to
    /// it.
    fn apply(self, value: Value) -> Option<Value> {
        match (self, value) {
            (Filter::Code, Value::Array(items)) => Some(Value::Array(
                items
                    .into_iter()
                    .map(|item| Value::String(format!("`{}`", text(item))))
                    .collect(),
            )),
            (Filter::Code, value) => Some(Value::String(format!("`{}`", text(value)))),
            (Filter::Join, Value::Array(items)) => Some(Value::String(
                items.into_iter().map(text).collect::<Vec<_>>().join(", "),
            )),
            (Filter::Join, _) => None,
            (Filter::Json, value) => Some(Value::String(value.to_string())),
        }
    }
}

/// Returns a string verbatim and any other value as JSON.
fn text(value: Value) -> String {
    match value {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

enum Shape {
    Leaf(Schema),
    Branch(IndexMap<String, Shape>),
    Conflict,
}

impl Shape {
    fn insert(&mut self, path: &[String], leaf: Schema) {
        // Only the root is given an empty path: `{{.}}`.
        let Some((head, tail)) = path.split_first() else {
            *self = match self {
                Shape::Branch(children) if children.is_empty() => Shape::Leaf(leaf),
                Shape::Leaf(existing) => Shape::meet(existing, leaf),
                _ => Shape::Conflict,
            };
            return;
        };
        let Shape::Branch(children) = self else {
            // A root substituted whole and by path.
            *self = Shape::Conflict;
            return;
        };
        let child = children.entry(head.clone()).or_insert_with(|| {
            if tail.is_empty() {
                Shape::Leaf(leaf.clone())
            } else {
                Shape::Branch(IndexMap::new())
            }
        });
        match (&*child, tail.is_empty()) {
            (Shape::Leaf(existing), true) => *child = Shape::meet(existing, leaf),
            (Shape::Leaf(_), false) | (Shape::Branch(_), true) => *child = Shape::Conflict,
            _ => child.insert(tail, leaf),
        }
    }

    /// Returns the shape of a path substituted as both `a` and `b`. A leaf
    /// that takes any value gives way to a stricter one.
    fn meet(a: &Schema, b: Schema) -> Self {
        if *a == b || b == Schema::any() {
            Shape::Leaf(a.clone())
        } else if *a == Schema::any() {
            Shape::Leaf(b)
        } else {
            Shape::Conflict
        }
    }

    fn into_schema(self) -> Schema {
        match self {
            Shape::Leaf(schema) => schema,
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

    use ivcore::Schema;

    use super::{Filter, Template, TemplateError};

    #[test]
    fn test_renders_nested_paths() {
        let template: Template = "Hi {{ user.name }}, you are {{age}}.".parse().unwrap();
        let rendered = template
            .render(&json!({"user": {"name": "Ada"}, "age": 36}))
            .unwrap();
        assert_eq!(rendered, "Hi Ada, you are 36.");
    }

    #[test]
    fn test_dot_substitutes_the_whole_input() {
        let template: Template = "Review:\n{{ . }}".parse().unwrap();
        assert_eq!(
            template.render(&json!("fn main() {}")).unwrap(),
            "Review:\nfn main() {}"
        );
        assert_eq!(template.schema(), Schema::string());
        assert_eq!(template.to_string(), "Review:\n{{.}}");
        let mixed: Template = "{{.}} {{name}}".parse().unwrap();
        assert_eq!(mixed.schema(), Schema::any());
        assert_eq!(
            "{{}}".parse::<Template>().unwrap_err(),
            TemplateError::Empty(0)
        );
    }

    #[test]
    fn test_schema_of_merges_templates() {
        let a: Template = "{{name}}".parse().unwrap();
        let b: Template = "{{tags | join}}".parse().unwrap();
        assert_eq!(
            super::schema_of([&a, &b]),
            "{{name}}{{tags | join}}"
                .parse::<Template>()
                .unwrap()
                .schema()
        );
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
    fn test_round_trips_through_its_source() {
        let template: Template = "Use {{ allow | code | join }} on {{a.b}} }} {"
            .parse()
            .unwrap();
        assert_eq!(
            template.to_string(),
            "Use {{allow | code | join}} on {{a.b}} }} {"
        );
        assert_eq!(template.to_string().parse::<Template>().unwrap(), template);
    }

    #[test]
    fn test_rejects_unclosed_substitution() {
        assert_eq!(
            "abc {{ name".parse::<Template>(),
            Err(TemplateError::Unclosed(4))
        );
    }

    // MARK: Filters

    #[test]
    fn test_code_and_join_render_a_list() {
        let template: Template = "One of: {{ allow | code | join }}.".parse().unwrap();
        let rendered = template
            .render(&json!({"allow": ["cargo check", "cargo test"]}))
            .unwrap();
        assert_eq!(rendered, "One of: `cargo check`, `cargo test`.");
    }

    #[test]
    fn test_join_rejects_a_scalar() {
        let template: Template = "{{ allow | join }}".parse().unwrap();
        assert_eq!(
            template.render(&json!({"allow": "cargo"})),
            Err(TemplateError::NotArray {
                filter: Filter::Join,
                path: "allow".to_owned(),
            })
        );
    }

    #[test]
    fn test_rejects_unknown_filter() {
        assert_eq!(
            "x {{ a | upper }}".parse::<Template>(),
            Err(TemplateError::UnknownFilter {
                name: "upper".to_owned(),
                offset: 2,
            })
        );
    }

    #[test]
    fn test_json_writes_any_value() {
        let template: Template = "{{ all | json }} {{ name | json }}".parse().unwrap();
        let rendered = template
            .render(&json!({"all": [{"edge": "a.out", "data": 1}], "name": "Ada"}))
            .unwrap();
        assert_eq!(rendered, r#"[{"edge":"a.out","data":1}] "Ada""#);
        assert_eq!(template.to_string(), "{{all | json}} {{name | json}}");
    }

    // MARK: Schema inference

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
    fn test_infers_array_for_joined_path() {
        let template: Template = "{{ items | join }}".parse().unwrap();
        assert_eq!(
            serde_json::to_value(template.schema()).unwrap(),
            json!({
                "type": "object",
                "properties": {"items": {"type": "array", "items": {}}},
                "required": ["items"],
            })
        );
    }

    #[test]
    fn test_infers_any_for_json_path() {
        let template: Template = "{{ items | json }} {{ code | code | json }}"
            .parse()
            .unwrap();
        assert_eq!(
            serde_json::to_value(template.schema()).unwrap(),
            json!({
                "type": "object",
                "properties": {"items": {}, "code": {}},
                "required": ["items", "code"],
            })
        );
        let whole: Template = "{{ . | json }}".parse().unwrap();
        assert_eq!(whole.schema(), Schema::any());
    }

    #[test]
    fn test_json_leaves_a_stricter_use_of_its_path() {
        for source in ["{{a}} {{a | json}}", "{{a | json}} {{a}}"] {
            let template: Template = source.parse().unwrap();
            assert_eq!(
                template.schema(),
                "{{a}}".parse::<Template>().unwrap().schema(),
                "{source}"
            );
        }
        for source in ["{{.}} {{. | json}}", "{{. | json}} {{.}}"] {
            let template: Template = source.parse().unwrap();
            assert_eq!(template.schema(), Schema::string(), "{source}");
        }
    }

    #[test]
    fn test_infers_any_for_conflicting_paths() {
        let template: Template = "{{a}} {{a.b}} {{c}} {{c | join}}".parse().unwrap();
        assert_eq!(
            serde_json::to_value(template.schema()).unwrap(),
            json!({
                "type": "object",
                "properties": {"a": {}, "c": {}},
                "required": ["a", "c"],
            })
        );
    }
}
