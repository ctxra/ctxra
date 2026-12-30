//! Cheap, deterministic token estimation and canonical JSON hashing helpers.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// Cheap, deterministic token estimate used for budgeting and metrics.
///
/// - ASCII text: ~4 characters per token (a common BPE rule of thumb).
/// - Non-ASCII text (CJK etc.): ~1 token per character (conservative).
///
/// It is intentionally not a real tokenizer: Ctxra runs with zero runtime
/// dependencies, and provider-reported usage is always preferred whenever it
/// is available.
pub fn estimate_tokens(text: &str) -> u64 {
    let mut counter = TokenCounter::default();
    counter.add(text);
    counter.tokens()
}

/// Same estimate for text that arrives in pieces (a stream), without keeping the text.
#[derive(Default)]
pub struct TokenCounter {
    ascii: u64,
    non_ascii: u64,
}

impl TokenCounter {
    pub fn add(&mut self, text: &str) {
        for ch in text.chars() {
            if ch.is_ascii() {
                self.ascii += 1;
            } else {
                self.non_ascii += 1;
            }
        }
    }

    pub fn tokens(&self) -> u64 {
        // ceil(ascii / 4 + non_ascii) without floating point.
        self.non_ascii + (self.ascii + 3) / 4
    }
}

/// JSON with object keys sorted recursively, so equal values always produce
/// byte-identical strings (used for hashing requests, prefixes, and steps).
pub fn canonical_json(value: &Value) -> String {
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
                    out.push_str(&(f as i64).to_string());
                } else if f.is_finite() {
                    // Same shape JSON.stringify produces for ordinary numbers.
                    out.push_str(&serde_json::to_string(&f).unwrap_or_else(|_| "null".to_string()));
                } else {
                    out.push_str("null");
                }
            } else {
                out.push_str("null");
            }
        }
        Value::String(s) => {
            out.push_str(&serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()));
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()));
                out.push(':');
                if let Some(v) = map.get(*key) {
                    write_canonical(v, out);
                }
            }
            out.push('}');
        }
    }
}

pub fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

/// Short, log-friendly hash prefix.
pub fn short_hash(hash: &str, length: usize) -> String {
    hash.chars().take(length).collect()
}

pub fn is_record(value: &Value) -> bool {
    value.is_object()
}

/// A rough mirror of JavaScript's `String(value)` for the scalar shapes that can
/// show up inside a message body.
pub fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js_number_string(n),
        Value::String(s) => s.clone(),
        Value::Array(items) => items.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

pub fn js_number_string(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else if let Some(f) = n.as_f64() {
        js_f64_string(f)
    } else {
        n.to_string()
    }
}

/// Formats an f64 the way JavaScript's `String(number)` does for ordinary values.
pub fn js_f64_string(f: f64) -> String {
    if !f.is_finite() {
        return if f.is_nan() {
            "NaN".to_string()
        } else if f > 0.0 {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        };
    }
    if f.fract() == 0.0 && f.abs() < 9.007_199_254_740_992e15 {
        return (f as i64).to_string();
    }
    format!("{}", f)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn estimate_tokens_matches_heuristic() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("abcd"), 1);
        assert_eq!(estimate_tokens("abcde"), 2);
        // non-ASCII counts 1 token per character: 4 ascii + 2 CJK => 1 + 2 = 3
        assert_eq!(estimate_tokens("abcd한글"), 3);
    }

    #[test]
    fn canonical_json_sorts_keys_recursively() {
        let a = json!({"b": 1, "a": {"z": true, "y": [1, 2, {"q": "x", "p": null}]}});
        let b = json!({"a": {"y": [1, 2, {"p": null, "q": "x"}], "z": true}, "b": 1});
        assert_eq!(canonical_json(&a), canonical_json(&b));
        assert_eq!(
            canonical_json(&a),
            r#"{"a":{"y":[1,2,{"p":null,"q":"x"}],"z":true},"b":1}"#
        );
    }

    #[test]
    fn canonical_json_renders_integral_floats_like_js() {
        assert_eq!(canonical_json(&json!({"x": 1.0})), r#"{"x":1}"#);
        assert_eq!(canonical_json(&json!({"x": 1.5})), r#"{"x":1.5}"#);
    }

    #[test]
    fn sha256_hex_and_short_hash() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(short_hash(&sha256_hex("abc"), 12), "ba7816bf8f01");
    }
}
