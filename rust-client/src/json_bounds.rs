//! Cheap upper bounds on a JSON value's encoded size, so size limits can be
//! checked without formatting every number and string of a large value.
use serde_json::Value;

/// Retained keys, values and buffers, excluding map-node allocator overhead.
pub(crate) fn field_storage(map: &serde_json::Map<String, Value>) -> usize {
    map.len() * std::mem::size_of::<(String, Value)>()
        + map.iter().map(|(k, v)| k.capacity() + nested_storage(v)).sum::<usize>()
}

/// Heap storage below a value whose inline size is already accounted for.
pub(crate) fn nested_storage(value: &Value) -> usize {
    match value {
        Value::String(s) => s.capacity(),
        Value::Array(a) => a.capacity() * std::mem::size_of::<Value>()
            + a.iter().map(nested_storage).sum::<usize>(),
        Value::Object(map) => field_storage(map),
        _ => 0,
    }
}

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

/// Exact check, with the bounds as fast paths: a value surely over the
/// limit (a 4 MiB string against 16 KiB) is refused without encoding any of it.
pub(crate) fn encoded_within(value: &Value, limit: usize) -> bool {
    !surely_over(value, limit) && (surely_within(value, limit) || exact_within(value, limit))
}

/// Whether serde_json's compact encoding of `value` is surely more than
/// `limit` bytes: a lower bound on its size (text and keys count their bytes
/// and quotes, escapes only add), counted with an early stop, so the answer
/// costs at most a look at what fits in the limit.
pub(crate) fn surely_over(value: &Value, limit: usize) -> bool {
    let mut used = 0usize;
    !lower(value, &mut used, limit)
}

/// Adds a lower bound of `value`'s encoded size to `used`; false once it passes `limit`.
fn lower(value: &Value, used: &mut usize, limit: usize) -> bool {
    match value {
        Value::Null | Value::Bool(_) => add(used, 4, limit),
        Value::Number(_) => add(used, 1, limit),
        Value::String(text) => add(used, text.len().saturating_add(2), limit),
        Value::Array(values) => {
            add(used, 2 + values.len().saturating_sub(1), limit) && values.iter().all(|v| lower(v, used, limit))
        }
        Value::Object(entries) => {
            add(used, 2 + entries.len().saturating_sub(1), limit)
                && entries.iter().all(|(k, v)| add(used, k.len() + 3, limit) && lower(v, used, limit))
        }
    }
}

/// The exact length of serde_json's compact encoding, counted without building it.
pub(crate) fn encoded_len(value: &Value) -> usize {
    serialized_len(value).expect("JSON values serialize to a byte counter")
}

pub(crate) fn serialized_len(value: &impl serde::Serialize) -> serde_json::Result<usize> {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

/// Count brackets and separators without constructing an owned JSON array.
pub(crate) fn array_within(values: &[Value], limit: usize) -> bool {
    appended_within(&[], values, limit)
}

/// Pending and appended rows share one pair of brackets during replay.
pub(crate) fn appended_within(pending: &[Value], rows: &[Value], limit: usize) -> bool {
    struct Joined<'a>(&'a [Value], &'a [Value]);
    impl serde::Serialize for Joined<'_> {
        fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            serializer.collect_seq(self.0.iter().chain(self.1))
        }
    }
    let mut used = (pending.len() + rows.len()).saturating_sub(1) + 2;
    let mut least = used;
    used <= limit
        && pending.iter().chain(rows).all(|v| lower(v, &mut least, limit))
        && (pending.iter().chain(rows).all(|v| bound(v, &mut used, limit))
            || exact_within(&Joined(pending, rows), limit))
}

pub(crate) fn exact_within<T: serde::Serialize + ?Sized>(value: &T, limit: usize) -> bool {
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
    fn split_arrays_use_one_set_of_brackets() {
        let rows = [json!("🙂\n\""), json!({"nested":[1,2]}), json!(true)];
        for len in 0..=rows.len() {
            let exact = serde_json::to_vec(&rows[..len]).unwrap().len();
            for split in 0..=len {
                let (pending, next) = rows[..len].split_at(split);
                assert!(appended_within(pending, next, exact));
                assert!(!appended_within(pending, next, exact - 1));
            }
        }
    }

    #[test]
    fn the_lower_bound_is_never_above_the_encoding() {
        for value in [
            json!(null),
            json!(true),
            json!(false),
            json!(0),
            json!(-1.2345678901234567e-308),
            json!(""),
            json!("\u{1}\u{1f}\"\\x"),
            json!("é漢"),
            json!({"a":[1,2.5,{"\u{0}":"y"}],"b":{}}),
            json!([[], {}, "", [null, true, false]]),
        ] {
            let exact = serde_json::to_vec(&value).unwrap().len();
            assert!(!surely_over(&value, exact), "{value}: {exact}");
            assert!(encoded_within(&value, exact) && !encoded_within(&value, exact - 1), "{value}");
        }
        // A big string is refused by its length alone.
        let big = json!("x".repeat(1 << 22));
        assert!(surely_over(&big, 16 * 1024) && !encoded_within(&big, 16 * 1024));
        assert!(!array_within(std::slice::from_ref(&big), 16 * 1024));
    }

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
