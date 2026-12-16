//! Limited output-reference resolution for dependent operation inputs.
//!
//! Supported syntax inside strings: `{{op_id.output}}` or
//! `{{op_id.output.path.to.value}}` (dot path over JSON object/array indexes).
//! - If the entire string is a single placeholder, the referenced JSON value is
//!   substituted with its original type.
//! - If placeholders are embedded in a larger string, each referenced value is
//!   stringified and interpolated.
//!
//! References are only resolved from successful dependency outputs.

use forge_core::ForgeError;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub fn resolve_input(
    operation_id: &str,
    input: &Value,
    outputs: &HashMap<String, Value>,
    known_ops: &HashSet<String>,
) -> Result<Value, ForgeError> {
    resolve_value(operation_id, input, outputs, known_ops)
}

fn resolve_value(
    op: &str,
    value: &Value,
    outputs: &HashMap<String, Value>,
    known_ops: &HashSet<String>,
) -> Result<Value, ForgeError> {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, v) in map {
                out.insert(k.clone(), resolve_value(op, v, outputs, known_ops)?);
            }
            Ok(Value::Object(out))
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(resolve_value(op, item, outputs, known_ops)?);
            }
            Ok(Value::Array(out))
        }
        Value::String(s) => resolve_string(op, s, outputs, known_ops),
        _ => Ok(value.clone()),
    }
}

fn resolve_string(
    op: &str,
    s: &str,
    outputs: &HashMap<String, Value>,
    known_ops: &HashSet<String>,
) -> Result<Value, ForgeError> {
    let Some(first) = s.find("{{") else {
        return Ok(Value::String(s.to_string()));
    };
    let Some(first_end_rel) = s[first + 2..].find("}}") else {
        return Err(ForgeError::InvalidTask(format!(
            "operation '{op}' input contains malformed reference placeholder"
        )));
    };
    let first_end = first + 2 + first_end_rel;

    // Exact single-placeholder string preserves JSON type.
    if first == 0 && first_end + 2 == s.len() {
        let inner = &s[2..s.len() - 2];
        return lookup_ref(op, inner, outputs, known_ops);
    }

    // Embedded placeholders: string interpolation.
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return Err(ForgeError::InvalidTask(format!(
                "operation '{op}' input contains malformed reference placeholder"
            )));
        };
        let inner = &after[..end];
        let v = lookup_ref(op, inner, outputs, known_ops)?;
        out.push_str(&stringify_for_interp(&v));
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(Value::String(out))
}

fn stringify_for_interp(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn lookup_ref(
    op: &str,
    inner: &str,
    outputs: &HashMap<String, Value>,
    known_ops: &HashSet<String>,
) -> Result<Value, ForgeError> {
    let parts: Vec<&str> = inner.trim().split('.').collect();
    if parts.len() < 2 || parts[1] != "output" {
        return Err(ForgeError::InvalidTask(format!(
            "operation '{op}' has invalid reference '{{{{{inner}}}}}': expected '{{{{op_id.output}}}}' or '{{{{op_id.output.path}}}}'"
        )));
    }
    let ref_op = parts[0];
    if ref_op.is_empty() || !known_ops.contains(ref_op) {
        return Err(ForgeError::InvalidTask(format!(
            "operation '{op}' references unknown operation '{ref_op}'"
        )));
    }
    let Some(root) = outputs.get(ref_op) else {
        return Err(ForgeError::InvalidTask(format!(
            "operation '{op}' references output of '{ref_op}' but it is not available (dependency did not succeed or was not executed)"
        )));
    };
    let mut cur = root;
    for seg in parts.iter().skip(2) {
        if seg.is_empty() {
            return Err(ForgeError::InvalidTask(format!(
                "operation '{op}' has invalid reference '{{{{{inner}}}}}'"
            )));
        }
        match cur {
            Value::Object(map) => {
                cur = map.get(*seg).ok_or_else(|| {
                    ForgeError::InvalidTask(format!(
                        "operation '{op}' reference '{{{{{inner}}}}}' missing field '{seg}'"
                    ))
                })?;
            }
            Value::Array(arr) => {
                let idx: usize = seg.parse().map_err(|_| {
                    ForgeError::InvalidTask(format!(
                        "operation '{op}' reference '{{{{{inner}}}}}' uses non-numeric array index '{seg}'"
                    ))
                })?;
                cur = arr.get(idx).ok_or_else(|| {
                    ForgeError::InvalidTask(format!(
                        "operation '{op}' reference '{{{{{inner}}}}}' index {idx} is out of bounds"
                    ))
                })?;
            }
            _ => {
                return Err(ForgeError::InvalidTask(format!(
                    "operation '{op}' reference '{{{{{inner}}}}}' cannot traverse into non-container value at '{seg}'"
                )));
            }
        }
    }
    Ok(cur.clone())
}

pub fn input_has_references(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains("{{") && s.contains("}}"),
        Value::Array(items) => items.iter().any(input_has_references),
        Value::Object(map) => map.values().any(input_has_references),
        _ => false,
    }
}

pub fn referenced_op_ids(value: &Value) -> Vec<String> {
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => {
                let mut rest = s.as_str();
                while let Some(start) = rest.find("{{") {
                    let after = &rest[start + 2..];
                    if let Some(end) = after.find("}}") {
                        let inner = after[..end].trim();
                        if let Some((id, _)) = inner.split_once('.') {
                            if !id.is_empty() {
                                out.push(id.to_string());
                            }
                        }
                        rest = &after[end + 2..];
                    } else {
                        break;
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|i| walk(i, out)),
            Value::Object(map) => map.values().for_each(|i| walk(i, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_exact_placeholder_preserving_type() {
        let mut outputs = HashMap::new();
        outputs.insert("a".into(), json!({"n": 42, "s":"hi"}));
        let known: HashSet<String> = ["a".to_string()].into();
        let got = resolve_input("b", &json!({"x":"{{a.output.n}}"}), &outputs, &known).unwrap();
        assert_eq!(got, json!({"x":42}));
    }

    #[test]
    fn resolves_interpolated_placeholder_as_string() {
        let mut outputs = HashMap::new();
        outputs.insert("a".into(), json!({"name":"world"}));
        let known: HashSet<String> = ["a".to_string()].into();
        let got = resolve_input("b", &json!("hello {{a.output.name}}"), &outputs, &known).unwrap();
        assert_eq!(got, json!("hello world"));
    }

    #[test]
    fn missing_output_is_error() {
        let outputs = HashMap::new();
        let known: HashSet<String> = ["a".to_string()].into();
        let err = resolve_input("b", &json!("{{a.output.x}}"), &outputs, &known).unwrap_err();
        assert!(err.to_string().contains("not available"));
    }
}
