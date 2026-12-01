//! The inline schema vocabulary of ecopods.workflow.v1. Every keyword in the
//! selected schema is checked, including properties absent from the fixture.
use super::json::child_path;
use serde_json::{Map, Number, Value};
use std::cmp::Ordering;
use std::collections::BTreeSet;

pub(super) struct Failure {
    pub schema_path: String,
    pub instance_path: Option<String>,
    pub message: String,
}

type Outcome = Result<(), Failure>;

impl Failure {
    fn schema(path: &str, message: &str) -> Self {
        Self {
            schema_path: path.to_owned(),
            instance_path: None,
            message: message.to_owned(),
        }
    }

    fn instance(schema_path: &str, instance_path: &str, message: String) -> Self {
        Self {
            schema_path: schema_path.to_owned(),
            instance_path: Some(instance_path.to_owned()),
            message,
        }
    }
}

pub(super) fn check(schema: &Value, instance: &Value) -> Outcome {
    inspect(schema, "", 0, &mut 256)?;
    validate(schema, instance, "", "", &mut 16_384)
}

fn inspect(schema: &Value, path: &str, depth: usize, remaining: &mut usize) -> Outcome {
    if depth > 24 || *remaining == 0 {
        return Err(Failure::schema(
            path,
            "schema nesting or node limit exceeded",
        ));
    }
    *remaining -= 1;
    if schema.is_boolean() {
        return Ok(());
    }
    let keywords = schema
        .as_object()
        .ok_or_else(|| Failure::schema(path, "expected an object or boolean schema"))?;
    for (key, value) in keywords {
        let at = child_path(path, key);
        let valid = match key.as_str() {
            "type" => matches!(
                value.as_str(),
                Some("object" | "array" | "string" | "number" | "integer" | "boolean" | "null")
            ),
            "title" | "description" => value.is_string(),
            "const" => true,
            "enum" => valid_enum(value),
            "minimum" | "maximum" => value.is_number(),
            "minLength" | "maxLength" | "minItems" | "maxItems" => value.as_u64().is_some(),
            "required" => valid_required(value),
            "additionalProperties" => value.is_boolean(),
            "properties" => {
                let props = value
                    .as_object()
                    .ok_or_else(|| Failure::schema(&at, "expected a property-to-schema map"))?;
                for (name, child) in props {
                    inspect(child, &child_path(&at, name), depth + 1, remaining)?;
                }
                true
            }
            "items" => {
                inspect(value, &at, depth + 1, remaining)?;
                true
            }
            _ => return Err(Failure::schema(&at, "unsupported schema keyword")),
        };
        if !valid {
            return Err(Failure::schema(&at, "invalid value for schema keyword"));
        }
    }
    Ok(())
}

fn valid_required(value: &Value) -> bool {
    let Some(required) = value.as_array() else {
        return false;
    };
    let mut names = BTreeSet::new();
    required.len() <= 256
        && required.iter().all(|v| {
            v.as_str().is_some_and(|name| {
                name.len() <= 256 && !name.chars().any(char::is_control) && names.insert(name)
            })
        })
}

fn valid_enum(value: &Value) -> bool {
    let Some(choices) = value.as_array() else {
        return false;
    };
    (1..=32).contains(&choices.len())
        && choices
            .iter()
            .enumerate()
            .all(|(i, item)| !choices[..i].iter().any(|other| equal(other, item)))
}

fn numeric_order(left: &Number, right: &Number) -> Ordering {
    fn integer(n: &Number) -> Option<i128> {
        n.as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from))
    }
    if let (Some(a), Some(b)) = (integer(left), integer(right)) {
        return a.cmp(&b);
    }
    // Decoded floats are finite and within the binary64 safe integer range.
    // Wider integer tokens retain their sign and order relative to that range.
    left.as_f64()
        .unwrap()
        .partial_cmp(&right.as_f64().unwrap())
        .unwrap()
}

pub(crate) fn equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => numeric_order(a, b).is_eq(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| equal(x, y))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, x)| b.get(key).is_some_and(|y| equal(x, y)))
        }
        _ => left == right,
    }
}

fn is_type(value: &Value, kind: &str) -> bool {
    match kind {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "integer" => {
            value.is_i64() || value.is_u64() || value.as_f64().is_some_and(|n| n.fract() == 0.0)
        }
        _ => false,
    }
}

fn validate(
    schema: &Value,
    value: &Value,
    schema_path: &str,
    instance_path: &str,
    remaining: &mut usize,
) -> Outcome {
    if *remaining == 0 {
        return Err(Failure::instance(
            schema_path,
            instance_path,
            "per-check evaluation limit exceeded".into(),
        ));
    }
    *remaining -= 1;
    if let Some(permitted) = schema.as_bool() {
        return if permitted {
            Ok(())
        } else {
            Err(Failure::instance(
                schema_path,
                instance_path,
                "boolean schema rejects the value".into(),
            ))
        };
    }
    validate_value_constraints(schema, value, schema_path, instance_path)?;
    match value {
        Value::Array(array) => validate_array(schema, array, schema_path, instance_path, remaining),
        Value::Object(object) => {
            validate_object(schema, object, schema_path, instance_path, remaining)
        }
        _ => Ok(()),
    }
}

fn validate_value_constraints(
    schema: &Value,
    value: &Value,
    schema_path: &str,
    instance_path: &str,
) -> Outcome {
    let fail = |key: &str, message: String| {
        Failure::instance(&child_path(schema_path, key), instance_path, message)
    };
    if let Some(kind) = schema["type"].as_str()
        && !is_type(value, kind)
    {
        return Err(fail("type", format!("expected {kind}")));
    }
    if schema
        .get("const")
        .is_some_and(|expected| !equal(value, expected))
    {
        return Err(fail(
            "const",
            "value differs from the required constant".into(),
        ));
    }
    if schema["enum"]
        .as_array()
        .is_some_and(|options| !options.iter().any(|v| equal(v, value)))
    {
        return Err(fail("enum", "value is outside the allowed choices".into()));
    }
    if let Some(number) = value.as_number() {
        for (key, refused) in [("minimum", Ordering::Less), ("maximum", Ordering::Greater)] {
            if let Some(limit) = schema[key].as_number()
                && numeric_order(number, limit) == refused
            {
                return Err(fail(key, format!("number violates {key} {limit}")));
            }
        }
    }
    if let Some(text) = value.as_str()
        && (schema.get("minLength").is_some() || schema.get("maxLength").is_some())
    {
        check_length(
            schema,
            text.chars().count(),
            "minLength",
            "maxLength",
            schema_path,
            instance_path,
        )?;
    }
    Ok(())
}

fn check_length(
    schema: &Value,
    count: usize,
    lower: &str,
    upper: &str,
    schema_path: &str,
    instance_path: &str,
) -> Outcome {
    for (key, refused) in [(lower, Ordering::Less), (upper, Ordering::Greater)] {
        if let Some(limit) = schema[key].as_u64()
            && (count as u64).cmp(&limit) == refused
        {
            return Err(Failure::instance(
                &child_path(schema_path, key),
                instance_path,
                format!("length {count} violates {key} {limit}"),
            ));
        }
    }
    Ok(())
}

fn validate_array(
    schema: &Value,
    array: &[Value],
    schema_path: &str,
    instance_path: &str,
    remaining: &mut usize,
) -> Outcome {
    check_length(
        schema,
        array.len(),
        "minItems",
        "maxItems",
        schema_path,
        instance_path,
    )?;
    if let Some(items) = schema.get("items") {
        let items_path = child_path(schema_path, "items");
        for (index, item) in array.iter().enumerate() {
            validate(
                items,
                item,
                &items_path,
                &child_path(instance_path, &index.to_string()),
                remaining,
            )?;
        }
    }
    Ok(())
}

fn validate_object(
    schema: &Value,
    object: &Map<String, Value>,
    schema_path: &str,
    instance_path: &str,
    remaining: &mut usize,
) -> Outcome {
    if let Some(required) = schema["required"].as_array() {
        for name in required.iter().filter_map(Value::as_str) {
            if !object.contains_key(name) {
                return Err(Failure::instance(
                    &child_path(schema_path, "required"),
                    &child_path(instance_path, name),
                    format!("missing required property {name:?}"),
                ));
            }
        }
    }
    let closed = schema["additionalProperties"].as_bool() == Some(false);
    let props = schema["properties"].as_object();
    if props.is_none() && !closed {
        return Ok(());
    }
    let prop_path = child_path(schema_path, "properties");
    for (name, member) in object {
        if let Some(child) = props.and_then(|p| p.get(name)) {
            validate(
                child,
                member,
                &child_path(&prop_path, name),
                &child_path(instance_path, name),
                remaining,
            )?;
        } else if closed {
            return Err(Failure::instance(
                &child_path(schema_path, "additionalProperties"),
                &child_path(instance_path, name),
                format!("unexpected property {name:?}"),
            ));
        }
    }
    Ok(())
}
