// SPDX-FileCopyrightText: 2026-Present Nils Andreas Svee mailto:contact@lochnair.net (github @Lochnair)
//
// SPDX-License-Identifier: MPL-2.0

/// The configuration's types as a small subset of JSON Schema: `type`,
/// `properties`, `items`, `enum`, and `oneOf` with a `const` tag. Frontends
/// use it to type untyped values; validation stays with serde and garde.
/// The tests derive it from the types.
pub(crate) const SCHEMA: &str = include_str!("schema.json");

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value};

    /// A schemars schema cut down to the keywords `SCHEMA` keeps.
    fn project(node: &Value) -> Value {
        let Value::Object(node) = node else {
            return node.clone();
        };
        let mut kept = Map::new();
        for (key, value) in node {
            let value = match key.as_str() {
                // An unset Option is an absent key, so null adds nothing.
                "type" => match value {
                    Value::Array(types) => {
                        let types: Vec<_> = types.iter().filter(|t| *t != "null").collect();
                        match types[..] {
                            [single] => single.clone(),
                            _ => Value::Array(types.into_iter().cloned().collect()),
                        }
                    }
                    _ => value.clone(),
                },
                "properties" => Value::Object(
                    value
                        .as_object()
                        .unwrap()
                        .iter()
                        .map(|(key, value)| (key.clone(), project(value)))
                        .collect(),
                ),
                "items" => project(value),
                "oneOf" => Value::Array(value.as_array().unwrap().iter().map(project).collect()),
                "const" | "enum" => value.clone(),
                _ => continue,
            };
            kept.insert(key.clone(), value);
        }
        Value::Object(kept)
    }

    /// `UNRAVEL_BLESS=1 cargo test` rewrites schema.json from the types.
    #[test]
    fn schema_matches_the_types() {
        let derived = schemars::generate::SchemaSettings::draft2020_12()
            .with(|settings| settings.inline_subschemas = true)
            .into_generator()
            .into_root_schema_for::<crate::settings::Settings>();
        let derived = project(&serde_json::to_value(derived).unwrap());
        if std::env::var_os("UNRAVEL_BLESS").is_some() {
            let path = concat!(env!("CARGO_MANIFEST_DIR"), "/src/settings/schema.json");
            std::fs::write(path, serde_json::to_string_pretty(&derived).unwrap() + "\n").unwrap();
            return;
        }
        let shipped: Value = serde_json::from_str(super::SCHEMA).unwrap();
        assert!(
            shipped == derived,
            "src/settings/schema.json is out of date; run UNRAVEL_BLESS=1 cargo test"
        );
    }
}
