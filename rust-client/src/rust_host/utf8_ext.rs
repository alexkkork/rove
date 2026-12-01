//! Roblox's additions to Luau's utf8 library: utf8.nfcnormalize,
//! utf8.nfdnormalize and utf8.graphemes.
use mlua::{Lua, MultiValue, Result, Value};
use std::collections::HashMap;
use std::sync::OnceLock;
use unicode_segmentation::UnicodeSegmentation;

fn utf8_arg(value: &mlua::LuaString, function: &str) -> Result<String> {
    match std::str::from_utf8(&value.as_bytes()) {
        Ok(text) => Ok(text.to_owned()),
        Err(_) => Err(mlua::Error::RuntimeError(format!(
            "invalid argument #1 to '{function}' (invalid UTF-8 string)"
        ))),
    }
}

// Roblox's normalization is not standard Unicode NFC/NFD, and detection
// scripts (Luraph) compare it on random strings, so Rove reproduces it from
// data taken from a live Roblox server:
// - nfdnormalize maps each code point on its own (no canonical reordering);
//   a singleton decomposition is followed by a NUL byte, as Roblox does.
// - nfcnormalize never decomposes; it composes a character with the one just
//   before it (canonical pairs minus exclusions, and Hangul), so anything in
//   between blocks composition.
fn nfd_table() -> &'static HashMap<u32, Vec<u8>> {
    static TABLE: OnceLock<HashMap<u32, Vec<u8>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut map = HashMap::new();
        for line in include_str!("roblox_nfd.txt").lines() {
            if line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(cp), Some(hex)) = (parts.next(), parts.next()) else { continue };
            let Ok(cp) = u32::from_str_radix(cp, 16) else { continue };
            let bytes = (0..hex.len() / 2)
                .filter_map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok())
                .collect();
            map.insert(cp, bytes);
        }
        map
    })
}
fn nfc_pairs() -> &'static HashMap<(u32, u32), u32> {
    static TABLE: OnceLock<HashMap<(u32, u32), u32>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut map = HashMap::new();
        for line in include_str!("roblox_nfc_pairs.txt").lines() {
            if line.starts_with('#') {
                continue;
            }
            let v: Vec<u32> = line.split_whitespace().filter_map(|x| u32::from_str_radix(x, 16).ok()).collect();
            if let [a, b, c] = v[..] {
                map.insert((a, b), c);
            }
        }
        map
    })
}
fn roblox_nfd(text: &str) -> Vec<u8> {
    let table = nfd_table();
    let mut out = Vec::with_capacity(text.len());
    for ch in text.chars() {
        match table.get(&(ch as u32)) {
            Some(bytes) => out.extend_from_slice(bytes),
            None => {
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
        }
    }
    out
}
fn compose(a: u32, b: u32) -> Option<u32> {
    const S_BASE: u32 = 0xAC00;
    const L_BASE: u32 = 0x1100;
    const V_BASE: u32 = 0x1161;
    const T_BASE: u32 = 0x11A7;
    const L_COUNT: u32 = 19;
    const V_COUNT: u32 = 21;
    const T_COUNT: u32 = 28;
    const N_COUNT: u32 = V_COUNT * T_COUNT;
    if (L_BASE..L_BASE + L_COUNT).contains(&a) && (V_BASE..V_BASE + V_COUNT).contains(&b) {
        return Some(S_BASE + ((a - L_BASE) * V_COUNT + (b - V_BASE)) * T_COUNT);
    }
    if (S_BASE..S_BASE + L_COUNT * N_COUNT).contains(&a)
        && (a - S_BASE) % T_COUNT == 0
        && (T_BASE + 1..T_BASE + T_COUNT).contains(&b)
    {
        return Some(a + (b - T_BASE));
    }
    nfc_pairs().get(&(a, b)).copied()
}
fn roblox_nfc(text: &str) -> String {
    let mut out: Vec<char> = Vec::with_capacity(text.len());
    for ch in text.chars() {
        if let Some(&last) = out.last() {
            if let Some(c) = compose(last as u32, ch as u32).and_then(char::from_u32) {
                *out.last_mut().unwrap() = c;
                continue;
            }
        }
        out.push(ch);
    }
    out.into_iter().collect()
}

/// Byte ranges (1-based, inclusive) of the grapheme clusters of `text`
/// that start inside [i, j].
fn grapheme_ranges(text: &str, i: usize, j: usize) -> Vec<(usize, usize)> {
    text.grapheme_indices(true)
        .map(|(start, g)| (start + 1, start + g.len()))
        .filter(|(start, _)| *start >= i && *start <= j)
        .collect()
}

pub fn install(lua: &Lua) -> Result<()> {
    let utf8: mlua::Table = match lua.globals().raw_get::<Option<mlua::Table>>("utf8")? {
        Some(table) => table,
        None => return Ok(()),
    };
    let readonly = utf8.is_readonly();
    utf8.set_readonly(false);
    utf8.raw_set(
        "nfcnormalize",
        lua.create_function(|lua, value: mlua::LuaString| {
            let text = utf8_arg(&value, "nfcnormalize")?;
            lua.create_string(roblox_nfc(&text))
        })?,
    )?;
    utf8.raw_set(
        "nfdnormalize",
        lua.create_function(|lua, value: mlua::LuaString| {
            let text = utf8_arg(&value, "nfdnormalize")?;
            lua.create_string(roblox_nfd(&text))
        })?,
    )?;
    // utf8.graphemes(s [, i [, j]]) -> iterator of (first, last) byte
    // positions of each grapheme cluster.
    utf8.raw_set(
        "graphemes",
        lua.create_function(|lua, (value, i, j): (mlua::LuaString, Option<i64>, Option<i64>)| {
            let text = utf8_arg(&value, "graphemes")?;
            let len = text.len() as i64;
            let norm = |n: i64| if n < 0 { (len + n + 1).max(1) } else { n.max(1) };
            let i = norm(i.unwrap_or(1)) as usize;
            let j = norm(j.unwrap_or(len)).min(len.max(0)) as usize;
            let ranges = grapheme_ranges(&text, i, j);
            let next = std::cell::Cell::new(0usize);
            lua.create_function(move |_, _: MultiValue| {
                let k = next.get();
                next.set(k + 1);
                Ok(match ranges.get(k) {
                    Some(&(a, b)) => MultiValue::from_vec(vec![Value::Integer(a as i64), Value::Integer(b as i64)]),
                    None => MultiValue::new(),
                })
            })
        })?,
    )?;
    utf8.set_readonly(readonly);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::grapheme_ranges;

    #[test]
    fn graphemes_cover_combining_marks() {
        assert_eq!(grapheme_ranges("ak\u{328}b", 1, 10), vec![(1, 1), (2, 4), (5, 5)]);
    }
}
