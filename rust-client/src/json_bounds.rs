//! Cheap upper bounds on a JSON value's encoded size, so size limits can be
//! checked without formatting every number and string of a large value.
use serde_json::Value;

/// Whether serde_json's compact encoding of `value` is surely at most `limit`
/// bytes. False means only "not proven": encode it to know.
pub(crate) fn surely_within(value: &Value, limit: usize) -> bool {
    upper_bound(value, limit).is_some()
}

/// An upper bound on the encoded size of `value`, when it is at most `limit`.
pub(crate) fn upper_bound(value: &Value, limit: usize) -> Option<usize> {
    let mut used = 0usize;
    bound(value, &mut used, limit).then_some(used)
}

/// Exact check, with the bound as a fast path.
pub(crate) fn encoded_within(value: &Value, limit: usize) -> bool {
    surely_within(value, limit) || exact_within(value, limit)
}

/// The exact length of serde_json's compact encoding, counted without building it.
pub(crate) fn encoded_len(value: &Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    // Writing a `Value` to a counter cannot fail.
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

fn exact_within(value: &Value, limit: usize) -> bool {
    struct Counter {
        used: usize,
        limit: usize,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.used = self
                .used
                .checked_add(bytes.len())
                .filter(|used| *used <= self.limit)
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "JSON byte limit exceeded"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Counter { used: 0, limit }, value).is_ok()
}

/// Longest text of a JSON number (`-1.2345678901234567e-308` is 24) or
/// literal, with room to spare.
const SCALAR: usize = 32;

fn add(used: &mut usize, bytes: usize, limit: usize) -> bool {
    *used = used.saturating_add(bytes);
    *used <= limit
}

/// A string encodes to at most six bytes per input byte (`\u001f`) plus quotes.
fn string_bound(text: &str) -> usize {
    text.len().saturating_mul(6).saturating_add(2)
}

fn bound(value: &Value, used: &mut usize, limit: usize) -> bool {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => add(used, SCALAR, limit),
        Value::String(text) => add(used, string_bound(text), limit),
        Value::Array(values) => {
            add(used, 2 + values.len(), limit) && values.iter().all(|v| bound(v, used, limit))
        }
        Value::Object(entries) => {
            add(used, 2 + entries.len(), limit)
                && entries
                    .iter()
                    .all(|(k, v)| add(used, string_bound(k) + 1, limit) && bound(v, used, limit))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn bound_is_never_below_the_encoding() {
        for value in [
            json!(null),
            json!(-1.2345678901234567e-308),
            json!(u64::MAX),
            json!(i64::MIN),
            json!("\u{1}\u{1f}\"\\x"),
            json!({"a":[1,2.5,{"\u{0}":"y"}],"b":{}}),
            json!([[], {}, "", [null, true, false]]),
        ] {
            let exact = serde_json::to_vec(&value).unwrap().len();
            assert!(!surely_within(&value, exact - 1), "{value}");
            assert!(encoded_within(&value, exact) && !encoded_within(&value, exact - 1), "{value}");
        }
    }
}
