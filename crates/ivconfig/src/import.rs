//! Writes an interface for the tools an MCP server offers into iv.kdl, or
//! updates the one already there.
//!
//! The interface is what the server must implement, so each tool's
//! parameters are the widest the KDL param syntax can say that the server
//! still accepts, and its `returns` the narrowest that still allows what the
//! server returns. A parameter the syntax can't narrow to is left out if
//! it's optional, and its tool is skipped if it's required; a return shape
//! it can't widen to becomes `"any"`.
//!
//! Updating keeps what iv adds to a tool: its leading comments, its
//! `instructions`, and its description's provider variants. The server's
//! text replaces the description's fallback, and its schemas replace the
//! params and `returns`. Only the tools the interface lists are updated: the
//! others the server offers are noted, and added when asked for by name, so
//! deleting a tool from the interface is how iv does without it. Tools the
//! server no longer offers are removed, and the interface's other children
//! (`binding`, `config`, `instructions`) are left alone.

use std::fmt::Write as _;
use std::path::Path;

use ivagent::Offer;
use ivagent::interface::{Implemented, satisfies};
use ivcore::Schema;
use ivcore::schema::{Kind, Object};
use kdl::{KdlDocument, KdlIdentifier, KdlNode, KdlValue};
use serde_json::Value;

use crate::{Config, ConfigError, parse};

/// The indentation of a nesting level.
const INDENT: &str = "    ";

/// The outcome of [`import`].
#[derive(Debug)]
pub struct Import {
    /// The updated document.
    pub text: String,
    /// The interface node, as written.
    pub interface: String,
    /// Whether the interface is new to the document.
    pub created: bool,
    /// How many tools it has.
    pub tools: usize,
    /// What was skipped, left out, widened, or removed.
    pub notes: Vec<String>,
}

/// Writes interface `name`, for `offers`, into `text`, the iv.kdl at
/// `path`. `origin` describes the server, for a new interface's comment. The
/// interface gets the tools it already lists and those in `add`; with
/// neither, every tool offered. Fails if the server doesn't offer one of
/// `add`. The harness may use the interfaces `frontend` defines, as
/// [`Config::load_for`] says.
pub fn import(
    text: &str,
    path: &Path,
    frontend: &str,
    name: &str,
    origin: &str,
    offers: &[Offer],
    add: &[String],
) -> Result<Import, ConfigError> {
    if let Some(unknown) = add
        .iter()
        .find(|tool| !offers.iter().any(|offer| offer.name == **tool))
    {
        return Err(ConfigError::Parse {
            path: path.to_owned(),
            message: format!("{origin} offers no tool `{unknown}`"),
        });
    }
    let mut doc = parse::document(text, path)?;
    let existing = doc.nodes().iter().position(|node| {
        node.name().value() == "interface"
            && node
                .entries()
                .first()
                .and_then(|entry| entry.value().as_string())
                == Some(name)
    });
    let created = existing.is_none();
    let listed: Vec<&str> = existing
        .and_then(|index| doc.nodes()[index].children())
        .into_iter()
        .flat_map(KdlDocument::nodes)
        .filter(|child| child.name().value() == "tool")
        .filter_map(tool_name)
        .collect();
    let every = listed.is_empty() && add.is_empty();
    let (wanted, others): (Vec<&Offer>, Vec<&Offer>) = offers.iter().partition(|offer| {
        every || listed.contains(&offer.name.as_str()) || add.contains(&offer.name)
    });
    let mut notes = Vec::new();
    let mut tools = Vec::new();
    for offer in wanted {
        match tool(offer, &mut notes) {
            Some(tool) => tools.push((offer, tool)),
            None => continue,
        }
    }
    if !others.is_empty() {
        notes.push(format!(
            "not imported: {}; add one with `--tool <name>`",
            others
                .iter()
                .map(|offer| format!("`{}`", offer.name))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    let interface = match existing {
        Some(index) => {
            let node = &mut doc.nodes_mut()[index];
            update(node, &tools, &mut notes);
            node.clone()
        }
        None => {
            let mut source = format!(
                "\n// The tools of {origin}, from `ivcli import {name}`; run it again to update \
                 them.\ninterface {} {{\n",
                KdlIdentifier::from(name)
            );
            for (_, tool) in &tools {
                source.push_str(&reindent(tool, INDENT));
            }
            source.push_str("}\n");
            let node = parse_node(&source);
            // After the last interface, or else before what uses
            // interfaces.
            let nodes = doc.nodes_mut();
            let at = match nodes
                .iter()
                .rposition(|node| node.name().value() == "interface")
            {
                Some(last) => last + 1,
                None => nodes
                    .iter()
                    .position(|node| {
                        matches!(
                            node.name().value(),
                            "world" | "instance" | "agent" | "patch"
                        )
                    })
                    .unwrap_or(nodes.len()),
            };
            nodes.insert(at, node.clone());
            node
        }
    };

    let rendered = interface.to_string();
    verify(&rendered, path, frontend, name, offers)?;
    Ok(Import {
        text: doc.to_string(),
        interface: rendered.trim_matches('\n').to_owned(),
        created,
        tools: tools.len(),
        notes,
    })
}

/// Replaces `node`'s tools with `tools`, keeping what iv added to the ones
/// it already had.
fn update(node: &mut KdlNode, tools: &[(&Offer, String)], notes: &mut Vec<String>) {
    let children = node.ensure_children();
    // The line break after `{` belongs to the first child, whichever that is.
    if let Some(format) = children
        .nodes_mut()
        .first_mut()
        .and_then(KdlNode::format_mut)
        && let Some(rest) = format.leading.strip_prefix('\n')
    {
        format.leading = rest.to_owned();
    }
    let mut old: Vec<KdlNode> = Vec::new();
    children.nodes_mut().retain(|child| {
        if child.name().value() == "tool" {
            old.push(child.clone());
            false
        } else {
            true
        }
    });
    let indent = old
        .first()
        .or(children.nodes().first())
        .and_then(KdlNode::format)
        .and_then(|format| format.leading.rsplit('\n').next())
        .unwrap_or(INDENT)
        .to_owned();
    for (offer, source) in tools {
        let mut tool = parse_node(&reindent(source, &indent));
        if let Some(previous) = old.iter().find(|tool| tool_name(tool) == Some(&offer.name)) {
            keep_additions(previous, &mut tool);
        }
        children.nodes_mut().push(tool);
    }
    if let Some(format) = children
        .nodes_mut()
        .first_mut()
        .and_then(KdlNode::format_mut)
    {
        format.leading.insert(0, '\n');
    }
    for previous in &old {
        if let Some(name) = tool_name(previous)
            && !tools.iter().any(|(offer, _)| offer.name == name)
        {
            notes.push(format!("removed `{name}`: the server no longer offers it"));
        }
    }
}

/// Carries `previous`'s leading comments, `instructions`, and description
/// variants over to `tool`.
fn keep_additions(previous: &KdlNode, tool: &mut KdlNode) {
    if let (Some(from), Some(to)) = (previous.format(), tool.format_mut()) {
        from.leading.clone_into(&mut to.leading);
    }
    let Some(kept) = previous.children() else {
        return;
    };
    let children = tool.ensure_children();
    if let Some(variants) = kept
        .get("description")
        .and_then(KdlNode::children)
        .filter(|variants| !variants.nodes().is_empty())
    {
        let description = match children.get_mut("description") {
            Some(description) => description,
            None => {
                children.nodes_mut().insert(0, KdlNode::new("description"));
                &mut children.nodes_mut()[0]
            }
        };
        if description.entries().is_empty() {
            description.push(KdlValue::String(String::new()));
        }
        description.set_children(variants.clone());
        if let Some(format) = description.format_mut() {
            " ".clone_into(&mut format.before_children);
        }
    }
    let at = usize::from(children.get("description").is_some());
    for (offset, extra) in kept
        .nodes()
        .iter()
        .filter(|child| !matches!(child.name().value(), "description" | "param" | "returns"))
        .enumerate()
    {
        children.nodes_mut().insert(at + offset, extra.clone());
    }
}

fn tool_name(node: &KdlNode) -> Option<&str> {
    node.entries().first()?.value().as_string()
}

/// Parses the interface back and checks the server satisfies it, so an
/// import never writes an interface its own server fails.
fn verify(
    rendered: &str,
    path: &Path,
    frontend: &str,
    name: &str,
    offers: &[Offer],
) -> Result<(), ConfigError> {
    let config = Config::parse_for(rendered, path, frontend)?;
    let interface = &config.interfaces[name];
    let provided: Vec<Implemented<'_>> = offers
        .iter()
        .filter_map(|offer| {
            Some(Implemented {
                name: &offer.name,
                parameters: offer.parameters.as_ref().ok()?,
                returns: offer.returns.as_ref().ok()?,
            })
        })
        .collect();
    satisfies(&interface.tools, &provided).map_err(|mismatches| ConfigError::Parse {
        path: path.to_owned(),
        message: format!(
            "the server doesn't satisfy the imported interface `{name}`: {}",
            mismatches
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        ),
    })
}

fn parse_node(source: &str) -> KdlNode {
    let doc: KdlDocument = source.parse().expect("generated KDL parses");
    doc.nodes()[0].clone()
}

/// Indents every non-empty line of `source` by `indent`.
fn reindent(source: &str, indent: &str) -> String {
    source
        .split_inclusive('\n')
        .map(|line| {
            if line.trim().is_empty() {
                line.to_owned()
            } else {
                format!("{indent}{line}")
            }
        })
        .collect()
}

// MARK: Tools

/// Returns the KDL for `offer`, or `None` if it can't
/// be imported, noting why and what it leaves out.
fn tool(offer: &Offer, notes: &mut Vec<String>) -> Option<String> {
    let name = &offer.name;
    let parameters = match &offer.parameters {
        Ok(schema) => schema,
        Err(error) => {
            notes.push(format!(
                "skipped `{name}`: its input schema is unsupported: {error}"
            ));
            return None;
        }
    };
    let mut dropped = Vec::new();
    let params = match &parameters.kind {
        Kind::Object(object) => match narrow_fields(object, "", &mut dropped) {
            Ok(fields) => fields,
            Err(param) => {
                notes.push(format!(
                    "skipped `{name}`: its required parameter `{param}` has no KDL param type"
                ));
                return None;
            }
        },
        // Accepts anything, so it accepts no arguments.
        Kind::Any => Vec::new(),
        _ => {
            notes.push(format!(
                "skipped `{name}`: its input schema isn't an object"
            ));
            return None;
        }
    };
    for param in dropped {
        notes.push(format!(
            "`{name}`: left out optional parameter `{param}`, which has no KDL param type"
        ));
    }
    let returns = match &offer.returns {
        Ok(schema) => widen_returns(schema),
        Err(_) => None,
    };
    if returns.is_none() {
        notes.push(format!(
            "`{name}`: returns \"any\": its output schema has no KDL form"
        ));
    }

    let mut out = format!("tool {} {{\n", KdlIdentifier::from(name.as_str()));
    if let Some(description) = offer.description.as_deref().map(str::trim)
        && !description.is_empty()
    {
        out.push_str(INDENT);
        out.push_str("description ");
        out.push_str(&text(description, 1));
        out.push('\n');
    }
    for field in &params {
        field.render(1, &mut out);
    }
    match returns {
        Some(Returns { ty, open }) => {
            let field = Field {
                name: String::new(),
                ty,
                optional: false,
                description: None,
            };
            field.render_as("returns", open, 1, &mut out);
        }
        None => {
            let _ = writeln!(out, "{INDENT}returns \"any\"");
        }
    }
    out.push_str("}\n");
    Some(out)
}

/// A type the KDL param syntax can say.
#[derive(Debug)]
enum Ty {
    Scalar(&'static str),
    /// Scalar values.
    Enum(Vec<Value>),
    /// Items are a scalar, an enum, or an object.
    Array(Box<Ty>),
    Object(Vec<Field>),
}

/// What goes in a param's block.
enum Body<'a> {
    None,
    Values(&'a [Value]),
    Fields(&'a [Field]),
}

/// Returns `values` as an enum if KDL can write each of them.
fn enumerate(values: &[Value]) -> Option<Ty> {
    values
        .iter()
        .all(|value| !value.is_array() && !value.is_object())
        .then(|| Ty::Enum(values.to_vec()))
}

#[derive(Debug)]
struct Field {
    name: String,
    ty: Ty,
    optional: bool,
    description: Option<String>,
}

impl Field {
    fn render(&self, depth: usize, out: &mut String) {
        self.render_as("param", false, depth, out);
    }

    /// Writes `<node> [name] <type> [items=] [open=] [optional=]
    /// [description=] [{ fields }]`.
    fn render_as(&self, node: &str, open: bool, depth: usize, out: &mut String) {
        out.push_str(&INDENT.repeat(depth));
        out.push_str(node);
        if !self.name.is_empty() {
            let _ = write!(out, " {}", KdlValue::String(self.name.clone()));
        }
        let (type_name, items, body) = match &self.ty {
            Ty::Scalar(name) => (*name, None, Body::None),
            Ty::Enum(values) => ("enum", None, Body::Values(values)),
            Ty::Array(items) => match items.as_ref() {
                Ty::Scalar(name) => ("array", Some(*name), Body::None),
                Ty::Enum(values) => ("array", Some("enum"), Body::Values(values)),
                Ty::Object(fields) => ("array", Some("object"), Body::Fields(fields)),
                Ty::Array(_) => unreachable!("arrays of arrays aren't narrowed to"),
            },
            Ty::Object(fields) => ("object", None, Body::Fields(fields)),
        };
        let _ = write!(out, " \"{type_name}\"");
        if let Some(items) = items {
            let _ = write!(out, " items=\"{items}\"");
        }
        if open {
            out.push_str(" open=#true");
        }
        if self.optional {
            out.push_str(" optional=#true");
        }
        if let Some(description) = &self.description {
            let _ = write!(
                out,
                " description={}",
                KdlValue::String(description.clone())
            );
        }
        let inner = INDENT.repeat(depth + 1);
        match body {
            Body::Values(values) => {
                out.push_str(" {\n");
                for value in values {
                    let _ = writeln!(out, "{inner}value {}", kdl_value(value));
                }
            }
            Body::Fields(fields) if !fields.is_empty() => {
                out.push_str(" {\n");
                for field in fields {
                    field.render(depth + 1, out);
                }
            }
            _ => {
                out.push('\n');
                return;
            }
        }
        out.push_str(&INDENT.repeat(depth));
        out.push_str("}\n");
    }
}

/// Writes `text` as a KDL string: multi-line, indented past `depth`, when it
/// has several lines and nothing a multi-line string would change.
fn text(text: &str, depth: usize) -> String {
    if !text.contains('\n') || text.contains('\\') || text.contains("\"\"\"") {
        return KdlValue::String(text.to_owned()).to_string();
    }
    let indent = INDENT.repeat(depth + 1);
    let mut out = String::from("\"\"\"\n");
    for line in text.lines() {
        let line = line.trim_end();
        if !line.is_empty() {
            out.push_str(&indent);
            out.push_str(line);
        }
        out.push('\n');
    }
    out.push_str(&indent);
    out.push_str("\"\"\"");
    out
}

// MARK: Parameters

/// Returns the params for `object`'s properties, leaving out optional ones
/// with no KDL type (named in `dropped`, under `prefix`), or the path of a
/// required one with none.
fn narrow_fields(
    object: &Object,
    prefix: &str,
    dropped: &mut Vec<String>,
) -> Result<Vec<Field>, String> {
    let mut fields = Vec::new();
    for (key, schema) in &object.properties {
        let path = format!("{prefix}{key}");
        let optional = !object.required.contains(key);
        match narrow(schema, &path, dropped) {
            Ok(ty) => fields.push(Field {
                name: key.clone(),
                ty,
                optional,
                description: description(schema),
            }),
            Err(_) if optional => dropped.push(path),
            Err(path) => return Err(path),
        }
    }
    // A required key the server declares no property for accepts anything.
    match object
        .required
        .iter()
        .find(|key| !object.properties.contains_key(*key))
    {
        Some(key) => Err(format!("{prefix}{key}")),
        None => Ok(fields),
    }
}

/// Returns the widest KDL type `schema` accepts, or the path of the
/// required parameter that has none.
fn narrow(schema: &Schema, path: &str, dropped: &mut Vec<String>) -> Result<Ty, String> {
    match &schema.kind {
        Kind::Boolean => Ok(Ty::Scalar("boolean")),
        Kind::Integer => Ok(Ty::Scalar("integer")),
        Kind::Number => Ok(Ty::Scalar("number")),
        Kind::String => Ok(Ty::Scalar("string")),
        Kind::Array(items) => match narrow(items, &format!("{path}[]"), dropped)? {
            Ty::Array(_) => Err(path.to_owned()),
            items => Ok(Ty::Array(Box::new(items))),
        },
        Kind::Object(object) => Ok(Ty::Object(narrow_fields(
            object,
            &format!("{path}."),
            dropped,
        )?)),
        // The first variant that narrows; a nullable value is narrowed to
        // its non-null variant.
        Kind::AnyOf(variants) => variants
            .iter()
            .find_map(|variant| {
                let mut nested = Vec::new();
                let ty = narrow(variant, path, &mut nested).ok()?;
                dropped.append(&mut nested);
                Some(ty)
            })
            .ok_or_else(|| path.to_owned()),
        Kind::Enum(values) => enumerate(values).ok_or_else(|| path.to_owned()),
        Kind::Any | Kind::Null => Err(path.to_owned()),
    }
}

/// Writes a scalar JSON value as KDL, quoting strings as types are.
fn kdl_value(value: &Value) -> String {
    let value = match value {
        Value::String(text) => {
            let written = KdlValue::String(text.clone()).to_string();
            // A bare string is an identifier, which needs no escapes.
            return if written.starts_with('"') {
                written
            } else {
                format!("\"{written}\"")
            };
        }
        Value::Bool(boolean) => KdlValue::Bool(*boolean),
        Value::Number(number) => match (number.as_i64(), number.as_u64()) {
            (Some(integer), _) => KdlValue::Integer(integer.into()),
            (_, Some(integer)) => KdlValue::Integer(integer.into()),
            _ => KdlValue::Float(number.as_f64().unwrap_or_default()),
        },
        _ => KdlValue::Null,
    };
    value.to_string()
}

fn description(schema: &Schema) -> Option<String> {
    let description = schema.description.as_deref()?.trim();
    (!description.is_empty()).then(|| description.to_owned())
}

// MARK: Returns

struct Returns {
    ty: Ty,
    /// Whether the top-level object is open.
    open: bool,
}

/// Returns the narrowest KDL `returns` that allows everything `schema`
/// does, or `None` for `"any"`.
fn widen_returns(schema: &Schema) -> Option<Returns> {
    match &schema.kind {
        Kind::Any => None,
        Kind::Object(object) => Some(Returns {
            ty: Ty::Object(widen_fields(object)?),
            open: !object.closed,
        }),
        _ => Some(Returns {
            ty: widen(schema)?,
            open: false,
        }),
    }
}

/// Returns the KDL type allowing everything `schema` does. Nested objects
/// must be closed, since only the top-level `returns` may be open.
fn widen(schema: &Schema) -> Option<Ty> {
    match &schema.kind {
        Kind::Boolean => Some(Ty::Scalar("boolean")),
        Kind::Integer => Some(Ty::Scalar("integer")),
        Kind::Number => Some(Ty::Scalar("number")),
        Kind::String => Some(Ty::Scalar("string")),
        Kind::Enum(values) => enumerate(values),
        Kind::Array(items) => match widen(items)? {
            Ty::Array(_) => None,
            items => Some(Ty::Array(Box::new(items))),
        },
        Kind::Object(object) if object.closed => Some(Ty::Object(widen_fields(object)?)),
        Kind::Object(_) | Kind::Any | Kind::Null | Kind::AnyOf(_) => None,
    }
}

fn widen_fields(object: &Object) -> Option<Vec<Field>> {
    object
        .properties
        .iter()
        .map(|(key, schema)| {
            Some(Field {
                name: key.clone(),
                ty: widen(schema)?,
                optional: !object.required.contains(key),
                description: description(schema),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn offer(name: &str, description: &str, parameters: Value, returns: Option<Value>) -> Offer {
        let returns = returns.unwrap_or_else(|| json!({"type": "object"}));
        Offer {
            name: name.to_owned(),
            description: Some(description.to_owned()),
            parameters: Schema::try_from(parameters).map_err(|error| error.to_string()),
            returns: Schema::try_from(returns).map_err(|error| error.to_string()),
        }
    }

    fn offers() -> Vec<Offer> {
        vec![
            offer(
                "get-issue",
                "Gets an issue.\n\nReturns its title and state.",
                json!({
                    "type": "object",
                    "properties": {
                        "number": {"type": "integer", "description": "The issue's number."},
                        "fields": {"type": "array", "items": {"type": "string"}},
                        "state": {"enum": ["open", "closed"]},
                        "label": {"anyOf": [{"type": "string"}, {"type": "null"}]},
                        "grid": {
                            "type": "array",
                            "items": {"type": "array", "items": {"type": "string"}},
                        },
                    },
                    "required": ["number"],
                }),
                Some(json!({
                    "type": "object",
                    "properties": {
                        "title": {"type": "string"},
                        "state": {"enum": ["open", "closed"]},
                    },
                    "required": ["title"],
                    "additionalProperties": false,
                })),
            ),
            offer(
                "search",
                "Searches issues.",
                json!({
                    "type": "object",
                    "properties": {
                        "filters": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {"key": {"type": "string"}},
                                "required": ["key"],
                            },
                        },
                    },
                }),
                None,
            ),
            offer(
                "close",
                "Closes an issue.",
                json!({
                    "type": "object",
                    "properties": {
                        "reason": {"enum": ["done", "wontfix"]},
                        "notify": {"type": "array", "items": {"enum": [1, 2, true]}},
                    },
                    "required": ["reason"],
                }),
                None,
            ),
            offer(
                "raw",
                "Sends anything.",
                json!({
                    "type": "object",
                    "properties": {"payload": {}},
                    "required": ["payload"],
                }),
                None,
            ),
        ]
    }

    #[test]
    fn test_import_appends_new_interface() {
        let path = Path::new("iv.kdl");
        let before = "provider main\n\n// Agents.\npatch a {\n    hook start\n    agent a {\n        provider \"main\"\n    }\n}\n";
        let imported = import(before, path, "", "issues", "mcp `x`", &offers(), &[]).unwrap();
        assert!(imported.created);
        assert_eq!(imported.tools, 3);
        assert_eq!(
            imported.text,
            r#"provider main

// The tools of mcp `x`, from `ivcli import issues`; run it again to update them.
interface issues {
    tool get-issue {
        description """
            Gets an issue.

            Returns its title and state.
            """
        param number "integer" description="The issue's number."
        param fields "array" items="string" optional=#true
        param state "enum" optional=#true {
            value "open"
            value "closed"
        }
        param label "string" optional=#true
        returns "object" {
            param title "string"
            param state "enum" optional=#true {
                value "open"
                value "closed"
            }
        }
    }
    tool search {
        description "Searches issues."
        param filters "array" items="object" optional=#true {
            param key "string"
        }
        returns "object" open=#true
    }
    tool close {
        description "Closes an issue."
        param reason "enum" {
            value "done"
            value "wontfix"
        }
        param notify "array" items="enum" optional=#true {
            value 1
            value 2
            value #true
        }
        returns "object" open=#true
    }
}

// Agents.
patch a {
    hook start
    agent a {
        provider "main"
    }
}
"#
        );
        assert_eq!(
            imported.notes,
            [
                "`get-issue`: left out optional parameter `grid`, which has no KDL param type",
                "skipped `raw`: its required parameter `payload` has no KDL param type",
            ]
        );
        Config::parse(&imported.text, path).unwrap();
    }

    #[test]
    fn test_import_updates_interface_in_place() {
        let path = Path::new("iv.kdl");
        let before = r#"// Issues.
interface issues {
    binding {
        param repo "string"
    }
    instructions "Use `{{tool.search}}` first."

    // Hand-written.
    tool search {
        description "Old." {
            anthropic "Searches issues, tuned."
        }
        instructions "`{{tool.search}}` is slow."
        param q "string"
    }
    tool gone {
        description "Removed upstream."
    }
}

patch a {
    hook start
    agent a {
        provider "main"
        prompt "{{message}}"
    }
}
"#;
        let imported = import(before, path, "", "issues", "mcp `x`", &offers(), &[]).unwrap();
        assert!(!imported.created);
        assert!(
            imported
                .notes
                .contains(&"removed `gone`: the server no longer offers it".to_owned())
        );
        let after = &imported.text;
        assert!(
            after.starts_with("// Issues.\ninterface issues {\n    binding {"),
            "{after}"
        );
        assert!(
            after.contains("instructions \"Use `{{tool.search}}` first.\""),
            "{after}"
        );
        assert!(!after.contains("tool gone"), "{after}");
        assert!(!after.contains("param q"), "{after}");
        assert!(
            after.contains(
                r#"
    // Hand-written.
    tool search {
        description "Searches issues." {
            anthropic "Searches issues, tuned."
        }
        instructions "`{{tool.search}}` is slow."
        param filters "array" items="object" optional=#true {"#
            ),
            "{after}"
        );
        assert!(
            after.ends_with(
                "patch a {\n    hook start\n    agent a {\n        provider \"main\"\n        prompt \
                 \"{{message}}\"\n    }\n}\n"
            ),
            "{after}"
        );
        Config::parse(after, path).unwrap();

        // Importing again changes nothing.
        let again = import(after, path, "", "issues", "mcp `x`", &offers(), &[]).unwrap();
        assert_eq!(&again.text, after);
    }

    #[test]
    fn test_import_keeps_to_the_tools_listed() {
        let path = Path::new("iv.kdl");
        let import = |text: &str, add: &[&str]| {
            let add: Vec<String> = add.iter().map(|&tool| tool.to_owned()).collect();
            super::import(text, path, "", "issues", "mcp `x`", &offers(), &add)
        };
        let tools = |text: &str| -> Vec<String> {
            Config::parse(text, path).unwrap().interfaces["issues"]
                .tools
                .iter()
                .map(|tool| tool.name.clone())
                .collect()
        };

        // A new interface may start with only some.
        let one = import("", &["search"]).unwrap();
        assert_eq!(tools(&one.text), ["search"]);
        assert_eq!(
            one.notes,
            ["not imported: `get-issue`, `close`, `raw`; add one with `--tool <name>`"]
        );

        // What it doesn't list stays out, until it's asked for.
        let again = import(&one.text, &[]).unwrap();
        assert_eq!(again.text, one.text);
        assert_eq!(again.notes, one.notes);
        let two = import(&one.text, &["close"]).unwrap();
        assert_eq!(tools(&two.text), ["search", "close"]);

        // One the server lists before those already there goes first.
        let first = import(&one.text, &["get-issue"]).unwrap();
        assert_eq!(tools(&first.text), ["get-issue", "search"]);
        assert!(
            first
                .text
                .contains("interface issues {\n    tool get-issue {"),
            "{}",
            first.text
        );
        assert!(
            first.text.contains("    }\n    tool search {"),
            "{}",
            first.text
        );

        let error = import(&one.text, &["nope"]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "parsing `iv.kdl`: mcp `x` offers no tool `nope`"
        );
    }
}
