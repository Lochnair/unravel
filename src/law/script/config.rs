// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

//! The configuration a script declares, as plain values. Each option's
//! default is also its type: a table's fields are its options, and a list's
//! first element is the template for every element. An empty list takes any
//! elements.
//!
//! `describe` gives options metadata keywords, keyed like `config`. Inside
//! a table option, `properties` describes its fields; inside a list option,
//! `items` describes its elements.
//!
//! Both are read into one metadata tree in the vocabulary of the built-in
//! settings' schema, plus `default` and the describe keywords. Values are
//! checked against that tree, and frontends are given the same tree.

use anyhow::{bail, ensure};
use serde_json::{Map, Value, json};

/// Each bound, as the error words it and the test a value must pass.
type Bound = (&'static str, &'static str, fn(f64, f64) -> bool);
const BOUNDS: [Bound; 4] = [
    ("minimum", "at least", |n, bound| n >= bound),
    ("maximum", "at most", |n, bound| n <= bound),
    ("exclusiveMinimum", "above", |n, bound| n > bound),
    ("exclusiveMaximum", "below", |n, bound| n < bound),
];

#[derive(Clone, Debug)]
pub(crate) struct ScriptConfig {
    /// Always a table's node.
    node: Map<String, Value>,
}

impl ScriptConfig {
    pub fn new(defaults: Map<String, Value>, describe: Map<String, Value>) -> anyhow::Result<Self> {
        ensure!(
            !defaults.contains_key("path"),
            "config.path is reserved for the script path"
        );
        let describe = Map::from_iter([("properties".to_owned(), Value::Object(describe))]);
        let defaults = Value::Object(defaults);
        // The defaults must pass their own rules, and a list's elements must
        // fit its first, which fills the fields they leave out. The node is
        // built again with the filled defaults.
        let mut errors = Vec::new();
        let defaults = conform(
            &node(Some(&defaults), Some(&describe), "")?,
            defaults,
            "config",
            &mut errors,
        );
        ensure!(
            errors.is_empty(),
            "invalid script config:\n  {}",
            errors.join("\n  ")
        );
        let node = node(Some(&defaults), Some(&describe), "")?;
        Ok(Self { node })
    }

    /// The configured values over the defaults. Nothing is coerced: `"6"` is
    /// not a number.
    pub fn apply(&self, given: Map<String, Value>) -> anyhow::Result<Value> {
        let mut errors = Vec::new();
        let config = conform(&self.node, Value::Object(given), "law.script", &mut errors);
        ensure!(
            errors.is_empty(),
            "script config validation failed:\n  {}",
            errors.join("\n  ")
        );
        Ok(config)
    }

    /// The `law.script` table's metadata: `path` and the declared options.
    pub fn json_schema(&self) -> Value {
        let mut node = Value::Object(self.node.clone());
        node["properties"]["path"] =
            json!({ "type": "string", "description": "The script to run." });
        node
    }
}

/// The node for a value with this default, or for a list element of any
/// type when there is none: its type, its keywords from `describe`, and for
/// a table each field's node with its `default`. `at` is the option's
/// path, as `.download.delay_ms`.
fn node(
    default: Option<&Value>,
    describe: Option<&Map<String, Value>>,
    at: &str,
) -> anyhow::Result<Map<String, Value>> {
    let mut meta = Map::new();
    for (keyword, value) in describe.into_iter().flatten() {
        let problem = match (keyword.as_str(), value, default) {
            ("title" | "description" | "unit", Value::String(_), _) => None,
            ("title" | "description" | "unit", _, _) => Some("must be a string"),
            (bound, _, _) if BOUNDS.iter().any(|(name, ..)| *name == bound) => {
                match (value, default) {
                    (Value::Number(_), None | Some(Value::Number(_))) => None,
                    (Value::Number(_), _) => Some("applies only to numbers"),
                    _ => Some("must be a number"),
                }
            }
            ("enum", Value::Array(choices), _) if !choices.is_empty() => None,
            ("enum", _, _) => Some("must be a list of the allowed values"),
            ("properties", Value::Object(_), Some(Value::Object(_))) => continue,
            ("properties", Value::Object(_), _) => Some("applies only to tables"),
            ("properties", _, _) => Some("must be a table"),
            ("items", _, Some(Value::Array(_))) => continue,
            ("items", _, _) => Some("applies only to lists"),
            _ => Some("is not a supported keyword"),
        };
        if let Some(problem) = problem {
            bail!("describe{at}.{keyword} {problem}");
        }
        meta.insert(keyword.clone(), value.clone());
    }
    let kind = match default {
        None => return Ok(meta),
        Some(Value::Null) => bail!("config{at}: needs a default"),
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(template)) => {
            let at = format!("{at}.items");
            let describe = keywords(describe.and_then(|d| d.get("items")), &at)?;
            let items = node(template.first(), describe, &at)?;
            if !items.is_empty() {
                meta.insert("items".to_owned(), Value::Object(items));
            }
            "array"
        }
        Some(Value::Object(fields)) => {
            let described = describe.and_then(|d| d.get("properties")?.as_object());
            if let Some(key) = described
                .into_iter()
                .flat_map(Map::keys)
                .find(|key| !fields.contains_key(*key))
            {
                bail!("describe{at}.{key}: not an option in config");
            }
            let mut properties = Map::new();
            for (key, default) in fields {
                let at = format!("{at}.{key}");
                let describe = keywords(described.and_then(|d| d.get(key)), &at)?;
                let mut field = node(Some(default), describe, &at)?;
                field.insert("default".to_owned(), default.clone());
                properties.insert(key.clone(), Value::Object(field));
            }
            meta.insert("properties".to_owned(), Value::Object(properties));
            "object"
        }
    };
    meta.insert("type".to_owned(), kind.into());
    Ok(meta)
}

/// The keywords describing one value, if it is described.
fn keywords<'a>(
    describe: Option<&'a Value>,
    at: &str,
) -> anyhow::Result<Option<&'a Map<String, Value>>> {
    match describe {
        None => Ok(None),
        Some(Value::Object(keywords)) => Ok(Some(keywords)),
        Some(_) => bail!("describe{at} must be a table of keywords"),
    }
}

/// `given` checked against `node`, with omitted fields filled from their
/// defaults. Each problem is pushed to `errors`.
fn conform(node: &Map<String, Value>, given: Value, at: &str, errors: &mut Vec<String>) -> Value {
    let value = match (node.get("type").and_then(Value::as_str), given) {
        (Some("object"), Value::Object(mut given)) => {
            let empty = Map::new();
            let properties = node.get("properties").and_then(Value::as_object);
            let properties = properties.unwrap_or(&empty);
            for key in given.keys().filter(|key| !properties.contains_key(*key)) {
                errors.push(format!("{at}.{key}: not an option"));
            }
            let fields = properties.iter().map(|(key, field)| {
                let value = match (given.remove(key), field.as_object()) {
                    (Some(value), Some(field)) => {
                        conform(field, value, &format!("{at}.{key}"), errors)
                    }
                    _ => field["default"].clone(),
                };
                (key.clone(), value)
            });
            Value::Object(fields.collect())
        }
        (Some("array"), Value::Array(items)) => {
            let item = node.get("items").and_then(Value::as_object);
            let items = items.into_iter().enumerate().map(|(i, value)| match item {
                Some(item) => conform(item, value, &format!("{at}[{i}]"), errors),
                None => value,
            });
            Value::Array(items.collect())
        }
        (None, value)
        | (Some("boolean"), value @ Value::Bool(_))
        | (Some("number"), value @ Value::Number(_))
        | (Some("string"), value @ Value::String(_)) => value,
        (Some(kind), _) => {
            errors.push(format!("{at}: expected {}", type_name(kind)));
            return node.get("default").cloned().unwrap_or_default();
        }
    };
    errors.extend(violation(&value, node).map(|p| format!("{at}: {p}")));
    value
}

/// How `value` breaks the bounds or `enum` in `node`, if it does.
fn violation(value: &Value, node: &Map<String, Value>) -> Option<String> {
    if let Some(n) = value.as_f64() {
        for (keyword, words, holds) in BOUNDS {
            if let Some(bound) = node.get(keyword)
                && !holds(n, bound.as_f64()?)
            {
                return Some(format!("must be {words} {bound}"));
            }
        }
    }
    let choices = node.get("enum")?.as_array()?;
    // As in JSON Schema, 1 and 1.0 are the same number.
    let same = |choice: &Value| match (choice.as_f64(), value.as_f64()) {
        (Some(a), Some(b)) => a == b,
        _ => choice == value,
    };
    (!choices.iter().any(same)).then(|| format!("must be one of {}", Value::Array(choices.clone())))
}

fn type_name(kind: &str) -> &'static str {
    match kind {
        "boolean" => "a boolean",
        "number" => "a number",
        "string" => "a string",
        "array" => "a list",
        _ => "a table",
    }
}
