//! `jdix schema`: emit a JSON Schema (Draft 2020-12) for `jdix.toml` / `config.toml`.
use super::Result;
use super::settings::Settings;
use serde_json::{Map, Value, json};
use usage_config::{PropMeta, Ty, Value as ConfigValue};

/// Print the JSON Schema for jdix configuration files.
pub fn run() -> Result<()> {
    let schema = super::sorted(build_schema());
    println!("{}", serde_json::to_string_pretty(&schema)?);
    Ok(())
}

/// Build the JSON Schema document from [`Settings::SETTINGS_REGISTRY`].
pub fn build_schema() -> Value {
    let registry = Settings::SETTINGS_REGISTRY;
    let mut ids: Vec<_> = registry
        .ids()
        .filter(|id| !registry.get(*id).hide && registry.get(*id).renamed_to.is_none())
        .collect();
    ids.sort_by_key(|id| registry.get(*id).key);

    let mut properties = Map::new();
    for id in ids {
        let meta = registry.get(id);
        let prop_schema = property_schema(meta);
        properties.insert(meta.key.to_owned(), prop_schema.clone());
        for &alias in meta.aliases {
            let mut alias_obj = prop_schema.clone();
            if let Value::Object(ref mut map) = alias_obj {
                let note = format!("Alias for `{}`.", meta.key);
                let desc = match map.get("description").and_then(Value::as_str) {
                    Some(existing) => format!("{note} {existing}"),
                    None => note,
                };
                map.insert("description".to_owned(), Value::String(desc));
            }
            properties.insert(alias.to_owned(), alias_obj);
        }
    }

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "https://jdix.jdx.dev/schema/jdix.json",
        "title": "jdix configuration",
        "description": "Configuration schema for jdix.toml, jdix.local.toml, and config.toml.",
        "type": "object",
        "additionalProperties": false,
        "properties": Value::Object(properties),
    })
}

fn property_schema(meta: &PropMeta) -> Value {
    let mut obj = ty_schema(meta.ty);
    if let Some(help) = meta.long_help.or(meta.help) {
        obj.insert(
            "description".to_owned(),
            Value::String(help.trim().to_owned()),
        );
    }
    if let Some(default) = meta.default {
        obj.insert(
            "default".to_owned(),
            config_value_to_json(&default.to_value()),
        );
    }
    if !meta.choices.is_empty() {
        let choices: Vec<Value> = meta
            .choices
            .iter()
            .map(|c| config_value_to_json(&c.to_value()))
            .collect();
        if matches!(meta.ty, Ty::List(_)) {
            if let Some(Value::Object(items)) = obj.get_mut("items") {
                items.insert("enum".to_owned(), Value::Array(choices));
            }
        } else {
            obj.insert("enum".to_owned(), Value::Array(choices));
        }
    }
    if meta.deprecated.is_some() {
        obj.insert("deprecated".to_owned(), Value::Bool(true));
    }
    Value::Object(obj)
}

fn ty_schema(ty: Ty) -> Map<String, Value> {
    let mut map = Map::new();
    match ty {
        Ty::Bool => {
            map.insert("type".to_owned(), Value::String("boolean".to_owned()));
        }
        Ty::Int => {
            map.insert("type".to_owned(), Value::String("integer".to_owned()));
        }
        Ty::Uint => {
            map.insert("type".to_owned(), Value::String("integer".to_owned()));
            map.insert("minimum".to_owned(), Value::Number(0.into()));
        }
        Ty::Float => {
            map.insert("type".to_owned(), Value::String("number".to_owned()));
        }
        Ty::String | Ty::Path | Ty::Duration => {
            map.insert("type".to_owned(), Value::String("string".to_owned()));
        }
        Ty::Url => {
            map.insert("type".to_owned(), Value::String("string".to_owned()));
            map.insert("format".to_owned(), Value::String("uri".to_owned()));
        }
        Ty::Object => {
            map.insert("type".to_owned(), Value::String("object".to_owned()));
        }
        Ty::List(inner) => {
            map.insert("type".to_owned(), Value::String("array".to_owned()));
            map.insert("items".to_owned(), Value::Object(ty_schema(*inner)));
        }
        Ty::Set(inner) => {
            map.insert("type".to_owned(), Value::String("array".to_owned()));
            map.insert("items".to_owned(), Value::Object(ty_schema(*inner)));
            map.insert("uniqueItems".to_owned(), Value::Bool(true));
        }
        Ty::Map(inner) => {
            map.insert("type".to_owned(), Value::String("object".to_owned()));
            map.insert(
                "additionalProperties".to_owned(),
                Value::Object(ty_schema(*inner)),
            );
        }
        Ty::Option(inner) => {
            return ty_schema(*inner);
        }
        Ty::Any => {}
    }
    map
}

fn config_value_to_json(val: &ConfigValue) -> Value {
    match val {
        ConfigValue::Bool(b) => Value::Bool(*b),
        ConfigValue::Int(i) => Value::Number((*i).into()),
        ConfigValue::Float(f) => {
            serde_json::Number::from_f64(*f).map_or(Value::Null, Value::Number)
        }
        ConfigValue::String(s) => Value::String(s.clone()),
        ConfigValue::List(items) => Value::Array(items.iter().map(config_value_to_json).collect()),
        ConfigValue::Map(entries) => Value::Object(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), config_value_to_json(v)))
                .collect(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_contains_every_registered_setting() {
        let schema = build_schema();
        assert_eq!(
            schema["$schema"],
            "https://json-schema.org/draft/2020-12/schema"
        );
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["additionalProperties"], false);
        let props = schema["properties"].as_object().unwrap();
        for key in [
            "substituters",
            "extra-substituters",
            "trusted-public-keys",
            "extra-trusted-public-keys",
            "offline",
            "system",
            "connect-timeout",
            "warn-dirty",
            "root",
            "cache-dir",
            "auto-gc",
            "gc-grace-days",
            "gc-interval-hours",
            "min-free",
            "max-free",
            "strict-trust",
        ] {
            assert!(props.contains_key(key), "missing property '{key}'");
        }
        assert_eq!(props["offline"]["type"], "boolean");
        assert_eq!(props["connect-timeout"]["type"], "integer");
        assert_eq!(props["connect-timeout"]["default"], 10);
        assert_eq!(props["substituters"]["type"], "array");
        assert_eq!(props["substituters"]["items"]["type"], "string");
        // Aliases are also accepted by additionalProperties: false.
        assert!(props.contains_key("connect_timeout"));
    }
}
