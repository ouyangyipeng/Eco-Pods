use anyhow::{Result, ensure};
use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};
use std::fmt;

// Charge during decoding so a small file full of tiny values cannot allocate an
// unbounded tree. Reject duplicates before a map can silently overwrite a key.
struct Node<'a> {
    remaining: &'a mut usize,
    depth: usize,
    max_depth: usize,
}

pub(crate) fn parse(bytes: &[u8], max_bytes: usize) -> Result<Value> {
    parse_limited(bytes, max_bytes, 48, 32_768)
}

pub(super) fn parse_limited(
    bytes: &[u8],
    max_bytes: usize,
    max_depth: usize,
    mut remaining: usize,
) -> Result<Value> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= max_bytes,
        "expected 1–{max_bytes} JSON bytes"
    );
    let mut parser = serde_json::Deserializer::from_slice(bytes);
    let document = Node {
        remaining: &mut remaining,
        depth: 0,
        max_depth,
    }
    .deserialize(&mut parser)?;
    parser.end()?;
    Ok(document)
}

impl<'de> DeserializeSeed<'de> for Node<'_> {
    type Value = Value;

    fn deserialize<D: de::Deserializer<'de>>(self, decoder: D) -> Result<Value, D::Error> {
        if self.depth > self.max_depth || *self.remaining == 0 {
            return Err(de::Error::custom("JSON nesting or node limit exceeded"));
        }
        *self.remaining -= 1;
        decoder.deserialize_any(self)
    }
}

impl Node<'_> {
    fn child(&mut self) -> Node<'_> {
        Node {
            remaining: self.remaining,
            depth: self.depth + 1,
            max_depth: self.max_depth,
        }
    }
}

impl<'de> Visitor<'de> for Node<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a bounded JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        // Wider integer tokens would otherwise fall back to a rounded float.
        if v.abs() > 9_007_199_254_740_991.0 {
            return Err(E::custom(
                "floating-point magnitude exceeds the supported range",
            ));
        }
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("non-finite number"))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        Ok(Value::String(v))
    }

    fn visit_seq<A: SeqAccess<'de>>(mut self, mut source: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = source.next_element_seed(self.child())? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }

    fn visit_map<A: MapAccess<'de>>(mut self, mut source: A) -> Result<Value, A::Error> {
        let mut values = Map::new();
        while let Some(key) = source.next_key::<String>()? {
            if key.len() > 256 || key.chars().any(char::is_control) {
                return Err(de::Error::custom("invalid JSON object key"));
            }
            if values.contains_key(&key) {
                return Err(de::Error::custom("duplicate JSON object key"));
            }
            values.insert(key, source.next_value_seed(self.child())?);
        }
        // Feature unification can enable serde_json's preserve_order in downstream crates.
        values.sort_keys();
        Ok(Value::Object(values))
    }
}

pub(super) fn child_path(prefix: &str, field: &str) -> String {
    format!("{prefix}/{}", field.replace('~', "~0").replace('/', "~1"))
}

pub(super) fn valid_pointer(path: &str) -> bool {
    if path.is_empty() {
        return true;
    }
    if path.len() > 512 || !path.starts_with('/') || path.chars().any(char::is_control) {
        return false;
    }
    let mut bytes = path.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'~' && !matches!(bytes.next(), Some(b'0' | b'1')) {
            return false;
        }
    }
    true
}
