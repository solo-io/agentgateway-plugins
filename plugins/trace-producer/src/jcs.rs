//! RFC 8785 (JCS) canonical JSON, for the values a TRACE record holds.
//!
//! A record's signature and digest are computed over this form, so it must be
//! byte-identical to what the collector computes. Records hold strings,
//! integers, booleans, null, arrays and objects. A number that is not an
//! integer within ±(2^53 − 1) is refused rather than formatted, because JCS
//! number formatting is the one part of the scheme where implementations
//! disagree.

use serde_json::Value;

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Returns the canonical text of `value`.
pub fn canonicalize(value: &Value) -> Result<String, String> {
	let mut out = String::new();
	write(value, &mut out)?;
	Ok(out)
}

fn write(value: &Value, out: &mut String) -> Result<(), String> {
	match value {
		Value::Null => out.push_str("null"),
		Value::Bool(true) => out.push_str("true"),
		Value::Bool(false) => out.push_str("false"),
		Value::Number(n) => {
			let in_range = match (n.as_u64(), n.as_i64()) {
				(Some(u), _) => u <= MAX_SAFE_INTEGER,
				(None, Some(i)) => i.unsigned_abs() <= MAX_SAFE_INTEGER,
				(None, None) => false,
			};
			if !in_range {
				return Err(format!("number {n} is not an integer within ±(2^53 − 1)"));
			}
			out.push_str(&n.to_string());
		},
		Value::String(s) => write_string(s, out),
		Value::Array(items) => {
			out.push('[');
			for (i, item) in items.iter().enumerate() {
				if i > 0 {
					out.push(',');
				}
				write(item, out)?;
			}
			out.push(']');
		},
		Value::Object(members) => {
			// JCS orders member names by UTF-16 code unit, not by byte.
			let mut names: Vec<&String> = members.keys().collect();
			names.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
			out.push('{');
			for (i, name) in names.into_iter().enumerate() {
				if i > 0 {
					out.push(',');
				}
				write_string(name, out);
				out.push(':');
				write(&members[name], out)?;
			}
			out.push('}');
		},
	}
	Ok(())
}

/// ECMAScript `JSON.stringify` escaping, which is what JCS specifies.
fn write_string(s: &str, out: &mut String) {
	out.push('"');
	for c in s.chars() {
		match c {
			'"' => out.push_str("\\\""),
			'\\' => out.push_str("\\\\"),
			'\u{08}' => out.push_str("\\b"),
			'\u{09}' => out.push_str("\\t"),
			'\u{0a}' => out.push_str("\\n"),
			'\u{0c}' => out.push_str("\\f"),
			'\u{0d}' => out.push_str("\\r"),
			c if c < ' ' => out.push_str(&format!("\\u{:04x}", c as u32)),
			c => out.push(c),
		}
	}
	out.push('"');
}
