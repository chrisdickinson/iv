//! A small subset of JSON Schema.
//!
//! One type serves three purposes: it is checked for compatibility along
//! edges when a patch is built, it validates untrusted data at runtime, and it
//! projects into the JSON Schema dialect providers accept for tool parameters.

use std::fmt;

use indexmap::{IndexMap, IndexSet};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A declaration of the shape of a JSON value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "Value", into = "Value")]
pub struct Schema {
    pub description: Option<String>,
    pub kind: Kind,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Kind {
    #[default]
    Any,
    Null,
    Boolean,
    Integer,
    Number,
    String,
    Array(Box<Schema>),
    Object(Object),
    Enum(Vec<Value>),
    AnyOf(Vec<Schema>),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Object {
    pub properties: IndexMap<String, Schema>,
    pub required: IndexSet<String>,
    /// Whether properties absent from `properties` are rejected. JSON Schema
    /// leaves objects open by default.
    pub closed: bool,
}

/// Describes where and why a value failed validation.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("at `{path}`: {message}")]
pub struct SchemaError {
    pub path: String,
    pub message: String,
}

/// Describes JSON Schema input that falls outside the supported subset.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("unsupported schema: {0}")]
pub struct SchemaParseError(String);

// MARK: Construction

impl Schema {
    pub fn any() -> Self {
        Kind::Any.into()
    }

    pub fn null() -> Self {
        Kind::Null.into()
    }

    pub fn boolean() -> Self {
        Kind::Boolean.into()
    }

    pub fn integer() -> Self {
        Kind::Integer.into()
    }

    pub fn number() -> Self {
        Kind::Number.into()
    }

    pub fn string() -> Self {
        Kind::String.into()
    }

    pub fn array(items: Schema) -> Self {
        Kind::Array(Box::new(items)).into()
    }

    /// Returns a closed object schema in which every listed property is
    /// required.
    pub fn object<'a>(properties: impl IntoIterator<Item = (&'a str, Schema)>) -> Self {
        let properties: IndexMap<String, Schema> = properties
            .into_iter()
            .map(|(name, schema)| (name.to_owned(), schema))
            .collect();
        let required = properties.keys().cloned().collect();
        Kind::Object(Object {
            properties,
            required,
            closed: true,
        })
        .into()
    }

    /// Returns a schema accepting any of `variants`, collapsing a single
    /// variant to itself.
    pub fn any_of(mut variants: Vec<Schema>) -> Self {
        variants.dedup();
        if variants.len() == 1 {
            variants.remove(0)
        } else {
            Kind::AnyOf(variants).into()
        }
    }

    pub fn describe(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }
}

impl From<Kind> for Schema {
    fn from(kind: Kind) -> Self {
        Self {
            description: None,
            kind,
        }
    }
}

// MARK: Validation

impl Schema {
    /// Returns `Ok` if `value` conforms to this schema.
    pub fn validate(&self, value: &Value) -> Result<(), SchemaError> {
        self.check(value, "$")
    }

    fn check(&self, value: &Value, path: &str) -> Result<(), SchemaError> {
        let error = |message: String| SchemaError {
            path: path.to_owned(),
            message,
        };
        match (&self.kind, value) {
            (Kind::Any, _)
            | (Kind::Null, Value::Null)
            | (Kind::Boolean, Value::Bool(_))
            | (Kind::Number, Value::Number(_))
            | (Kind::String, Value::String(_)) => Ok(()),
            (Kind::Integer, Value::Number(number))
                if number.is_i64()
                    || number.is_u64()
                    || number.as_f64().is_some_and(|float| float.fract() == 0.0) =>
            {
                Ok(())
            }
            (Kind::Array(items), Value::Array(values)) => values
                .iter()
                .enumerate()
                .try_for_each(|(index, value)| items.check(value, &format!("{path}[{index}]"))),
            (Kind::Object(object), Value::Object(map)) => object.check(map, path),
            (Kind::Enum(options), _) if options.contains(value) => Ok(()),
            (Kind::Enum(options), _) => Err(error(format!(
                "expected one of {}, found {value}",
                Value::Array(options.clone())
            ))),
            (Kind::AnyOf(variants), _) => {
                if variants
                    .iter()
                    .any(|variant| variant.check(value, path).is_ok())
                {
                    Ok(())
                } else {
                    Err(error(format!("expected {self}, found {value}")))
                }
            }
            (kind, _) => Err(error(format!(
                "expected {}, found {}",
                kind.label(),
                label(value)
            ))),
        }
    }
}

impl Object {
    fn check(&self, map: &Map<String, Value>, path: &str) -> Result<(), SchemaError> {
        if let Some(missing) = self.required.iter().find(|key| !map.contains_key(*key)) {
            return Err(SchemaError {
                path: path.to_owned(),
                message: format!("missing required property `{missing}`"),
            });
        }
        for (key, value) in map {
            match self.properties.get(key) {
                Some(schema) => schema.check(value, &format!("{path}.{key}"))?,
                None if self.closed => {
                    return Err(SchemaError {
                        path: path.to_owned(),
                        message: format!("unexpected property `{key}`"),
                    });
                }
                None => {}
            }
        }
        Ok(())
    }
}

impl Kind {
    fn label(&self) -> &'static str {
        match self {
            Kind::Any => "any value",
            Kind::Null => "null",
            Kind::Boolean => "a boolean",
            Kind::Integer => "an integer",
            Kind::Number => "a number",
            Kind::String => "a string",
            Kind::Array(_) => "an array",
            Kind::Object(_) => "an object",
            Kind::Enum(_) => "an enumerated value",
            Kind::AnyOf(_) => "one of several schemata",
        }
    }
}

fn label(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

// MARK: Compatibility

impl Schema {
    /// Returns whether every value valid against `other` is also valid
    /// against this schema. The check is conservative: it may reject schemata
    /// that are compatible in practice, but never accepts incompatible ones,
    /// except that properties an open object leaves undeclared are assumed
    /// absent.
    pub fn accepts(&self, other: &Schema) -> bool {
        match (&self.kind, &other.kind) {
            (Kind::Any, _) => true,
            (_, Kind::AnyOf(variants)) => variants.iter().all(|variant| self.accepts(variant)),
            (_, Kind::Enum(values)) => values.iter().all(|value| self.validate(value).is_ok()),
            (Kind::AnyOf(variants), _) => variants.iter().any(|variant| variant.accepts(other)),
            (Kind::Null, Kind::Null)
            | (Kind::Boolean, Kind::Boolean)
            | (Kind::Integer, Kind::Integer)
            | (Kind::Number, Kind::Number | Kind::Integer)
            | (Kind::String, Kind::String) => true,
            (Kind::Array(ours), Kind::Array(theirs)) => ours.accepts(theirs),
            (Kind::Object(ours), Kind::Object(theirs)) => ours.accepts(theirs),
            _ => false,
        }
    }
}

impl Object {
    fn accepts(&self, other: &Object) -> bool {
        let any = Schema::any();
        let required = self.required.iter().all(|key| other.required.contains(key));
        let properties =
            self.properties
                .iter()
                .all(|(key, ours)| match other.properties.get(key) {
                    Some(theirs) => ours.accepts(theirs),
                    None if self.required.contains(key) => ours.accepts(&any),
                    None => true,
                });
        let closed = !self.closed
            || (other.closed
                && other
                    .properties
                    .keys()
                    .all(|key| self.properties.contains_key(key)));
        required && properties && closed
    }
}

// MARK: Projection

impl From<Schema> for Value {
    fn from(schema: Schema) -> Self {
        let mut map = Map::new();
        let mut kind = |name: &str| {
            map.insert("type".to_owned(), Value::String(name.to_owned()));
        };
        match schema.kind {
            Kind::Any => {}
            Kind::Null => kind("null"),
            Kind::Boolean => kind("boolean"),
            Kind::Integer => kind("integer"),
            Kind::Number => kind("number"),
            Kind::String => kind("string"),
            Kind::Array(items) => {
                kind("array");
                map.insert("items".to_owned(), Value::from(*items));
            }
            Kind::Object(object) => {
                kind("object");
                let properties = object
                    .properties
                    .into_iter()
                    .map(|(key, schema)| (key, Value::from(schema)))
                    .collect();
                map.insert("properties".to_owned(), Value::Object(properties));
                if !object.required.is_empty() {
                    let required = object.required.into_iter().map(Value::String).collect();
                    map.insert("required".to_owned(), Value::Array(required));
                }
                if object.closed {
                    map.insert("additionalProperties".to_owned(), Value::Bool(false));
                }
            }
            Kind::Enum(values) => {
                map.insert("enum".to_owned(), Value::Array(values));
            }
            Kind::AnyOf(variants) => {
                let variants = variants.into_iter().map(Value::from).collect();
                map.insert("anyOf".to_owned(), Value::Array(variants));
            }
        }
        if let Some(description) = schema.description {
            map.insert("description".to_owned(), Value::String(description));
        }
        Value::Object(map)
    }
}

impl fmt::Display for Schema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Value::from(self.clone()).fmt(f)
    }
}

impl Schema {
    /// Returns a compact rendering of the schema's shape for diagnostics,
    /// without descriptions: `integer`, `array<string>`, or `{path, offset?}`.
    pub fn brief(&self) -> Brief<'_> {
        Brief(self)
    }
}

/// A schema's shape; see [`Schema::brief`].
#[derive(Clone, Copy, Debug)]
pub struct Brief<'a>(&'a Schema);

impl fmt::Display for Brief<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0.kind {
            Kind::Any => f.write_str("any"),
            Kind::Null => f.write_str("null"),
            Kind::Boolean => f.write_str("boolean"),
            Kind::Integer => f.write_str("integer"),
            Kind::Number => f.write_str("number"),
            Kind::String => f.write_str("string"),
            Kind::Array(items) => write!(f, "array<{}>", items.brief()),
            Kind::Object(object) => {
                f.write_str("{")?;
                for (index, key) in object.properties.keys().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    f.write_str(key)?;
                    if !object.required.contains(key) {
                        f.write_str("?")?;
                    }
                }
                if !object.closed {
                    f.write_str(if object.properties.is_empty() {
                        ".."
                    } else {
                        ", .."
                    })?;
                }
                f.write_str("}")
            }
            Kind::Enum(values) => Value::Array(values.clone()).fmt(f),
            Kind::AnyOf(variants) => {
                for (index, variant) in variants.iter().enumerate() {
                    if index > 0 {
                        f.write_str(" | ")?;
                    }
                    variant.brief().fmt(f)?;
                }
                Ok(())
            }
        }
    }
}

// MARK: Parsing

/// Keywords that carry no validation meaning and are discarded.
const ANNOTATIONS: &[&str] = &["$schema", "$comment", "title", "default", "examples"];

impl TryFrom<Value> for Schema {
    type Error = SchemaParseError;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        match value {
            Value::Bool(true) => Ok(Schema::any()),
            Value::Object(map) => parse(map),
            other => Err(SchemaParseError(format!(
                "expected an object or `true`, found {other}"
            ))),
        }
    }
}

fn parse(mut map: Map<String, Value>) -> Result<Schema, SchemaParseError> {
    let description = match map.remove("description") {
        None => None,
        Some(Value::String(description)) => Some(description),
        Some(other) => {
            return Err(SchemaParseError(format!(
                "`description` must be a string, found {other}"
            )));
        }
    };
    for key in ANNOTATIONS {
        map.remove(*key);
    }

    let kind = if let Some(values) = map.remove("enum") {
        // An enumeration is at least as strict as any accompanying `type`.
        map.remove("type");
        match values {
            Value::Array(values) => Kind::Enum(values),
            other => {
                return Err(SchemaParseError(format!(
                    "`enum` must be an array, found {other}"
                )));
            }
        }
    } else if let Some(value) = map.remove("const") {
        map.remove("type");
        Kind::Enum(vec![value])
    } else if let Some(variants) = map.remove("anyOf").or_else(|| map.remove("oneOf")) {
        let Value::Array(variants) = variants else {
            return Err(SchemaParseError("`anyOf` must be an array".to_owned()));
        };
        Kind::AnyOf(
            variants
                .into_iter()
                .map(Schema::try_from)
                .collect::<Result<_, _>>()?,
        )
    } else {
        match map.remove("type") {
            None => Kind::Any,
            Some(Value::String(name)) => parse_type(&name, &mut map)?,
            Some(Value::Array(names)) => {
                let mut variants = Vec::with_capacity(names.len());
                for name in names {
                    let Value::String(name) = name else {
                        return Err(SchemaParseError(
                            "`type` entries must be strings".to_owned(),
                        ));
                    };
                    variants.push(parse_type(&name, &mut map.clone())?.into());
                }
                map.clear();
                Kind::AnyOf(variants)
            }
            Some(other) => {
                return Err(SchemaParseError(format!(
                    "`type` must be a string or array, found {other}"
                )));
            }
        }
    };

    if let Some(key) = map.keys().next() {
        return Err(SchemaParseError(format!(
            "keyword `{key}` is not supported"
        )));
    }
    Ok(Schema { description, kind })
}

fn parse_type(name: &str, map: &mut Map<String, Value>) -> Result<Kind, SchemaParseError> {
    Ok(match name {
        "null" => Kind::Null,
        "boolean" => Kind::Boolean,
        "integer" => Kind::Integer,
        "number" => Kind::Number,
        "string" => Kind::String,
        "array" => {
            let items = match map.remove("items") {
                Some(items) => Schema::try_from(items)?,
                None => Schema::any(),
            };
            Kind::Array(Box::new(items))
        }
        "object" => {
            let properties = match map.remove("properties") {
                None => IndexMap::new(),
                Some(Value::Object(properties)) => properties
                    .into_iter()
                    .map(|(key, schema)| Ok((key, Schema::try_from(schema)?)))
                    .collect::<Result<_, SchemaParseError>>()?,
                Some(other) => {
                    return Err(SchemaParseError(format!(
                        "`properties` must be an object, found {other}"
                    )));
                }
            };
            let required = match map.remove("required") {
                None => IndexSet::new(),
                Some(Value::Array(keys)) => keys
                    .into_iter()
                    .map(|key| match key {
                        Value::String(key) => Ok(key),
                        other => Err(SchemaParseError(format!(
                            "`required` entries must be strings, found {other}"
                        ))),
                    })
                    .collect::<Result<_, _>>()?,
                Some(other) => {
                    return Err(SchemaParseError(format!(
                        "`required` must be an array, found {other}"
                    )));
                }
            };
            let closed = match map.remove("additionalProperties") {
                None | Some(Value::Bool(true)) => false,
                Some(Value::Bool(false)) => true,
                Some(other) => {
                    return Err(SchemaParseError(format!(
                        "`additionalProperties` must be a boolean, found {other}"
                    )));
                }
            };
            Kind::Object(Object {
                properties,
                required,
                closed,
            })
        }
        other => return Err(SchemaParseError(format!("unknown type `{other}`"))),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Schema, SchemaError};

    // MARK: Validation

    #[test]
    fn test_validates_nested_object() {
        let schema = Schema::object([("tags", Schema::array(Schema::string()))]);
        assert_eq!(schema.validate(&json!({"tags": ["a", "b"]})), Ok(()));
        assert_eq!(
            schema.validate(&json!({"tags": ["a", 1]})),
            Err(SchemaError {
                path: "$.tags[1]".to_owned(),
                message: "expected a string, found a number".to_owned(),
            })
        );
    }

    #[test]
    fn test_rejects_missing_required_property() {
        let schema = Schema::object([("name", Schema::string())]);
        let error = schema.validate(&json!({})).unwrap_err();
        assert_eq!(error.message, "missing required property `name`");
    }

    #[test]
    fn test_rejects_unexpected_property_when_closed() {
        let schema = Schema::object([("name", Schema::string())]);
        let error = schema
            .validate(&json!({"name": "a", "extra": true}))
            .unwrap_err();
        assert_eq!(error.message, "unexpected property `extra`");
    }

    #[test]
    fn test_accepts_integral_float_as_integer() {
        assert_eq!(Schema::integer().validate(&json!(3.0)), Ok(()));
        assert!(Schema::integer().validate(&json!(3.5)).is_err());
    }

    // MARK: Compatibility

    #[test]
    fn test_number_accepts_integer() {
        assert!(Schema::number().accepts(&Schema::integer()));
        assert!(!Schema::integer().accepts(&Schema::number()));
    }

    #[test]
    fn test_object_accepts_subtype_with_extra_required_property() {
        let input: Schema = serde_json::from_value(json!({
            "type": "object",
            "properties": {"a": {"type": "string"}},
            "required": ["a"],
        }))
        .unwrap();
        let output = Schema::object([("a", Schema::string()), ("b", Schema::integer())]);
        assert!(input.accepts(&output));
        assert!(!output.accepts(&input));
    }

    #[test]
    fn test_any_of_accepts_each_variant() {
        let input = Schema::any_of(vec![Schema::string(), Schema::null()]);
        assert!(input.accepts(&Schema::string()));
        assert!(input.accepts(&Schema::null()));
        assert!(!input.accepts(&Schema::integer()));
    }

    #[test]
    fn test_string_accepts_string_enum() {
        let output: Schema = serde_json::from_value(json!({"enum": ["a", "b"]})).unwrap();
        assert!(Schema::string().accepts(&output));
        assert!(!Schema::integer().accepts(&output));
    }

    // MARK: Projection

    #[test]
    fn test_brief_renders_shape_without_descriptions() {
        let schema: Schema = serde_json::from_value(json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "A path."},
                "tags": {"type": "array", "items": {"type": ["integer", "null"]}},
            },
            "required": ["path"],
        }))
        .unwrap();
        assert_eq!(schema.brief().to_string(), "{path, tags?, ..}");
        let tags = match &schema.kind {
            super::Kind::Object(object) => &object.properties["tags"],
            other => panic!("expected an object schema, found {other:?}"),
        };
        assert_eq!(tags.brief().to_string(), "array<integer | null>");
    }

    // MARK: Parsing

    #[test]
    fn test_round_trips_through_json_schema() {
        let source = json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "A name."},
                "size": {"type": ["integer", "null"]},
            },
            "required": ["name"],
            "additionalProperties": false,
        });
        let schema: Schema = serde_json::from_value(source).unwrap();
        let projected = serde_json::to_value(&schema).unwrap();
        assert_eq!(
            projected,
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "A name."},
                    "size": {"anyOf": [{"type": "integer"}, {"type": "null"}]},
                },
                "required": ["name"],
                "additionalProperties": false,
            })
        );
    }

    #[test]
    fn test_rejects_unsupported_keyword() {
        let error = serde_json::from_value::<Schema>(json!({"type": "string", "pattern": "^a"}))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("keyword `pattern` is not supported")
        );
    }
}
