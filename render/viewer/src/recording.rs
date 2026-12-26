//! Recorded scene streams (`.jsonl`, one JSON object per line), the hand-off
//! from the session worker's recorder to the renderer:
//!
//! ```text
//! {"v":1,"kind":"meta","place_id":1818,"format":1,"radius":384,"seconds":60,...}
//! {"kind":"frame","t":<ms since start>,"frame":"<base64 RSC1>","cursor":n,"more":bool,"stats":{...}}
//! {"kind":"mesh","t":<ms>,"id":<asset id>,"mesh":"<base64 RSM1>","vertices":n,"triangles":n}
//! {"kind":"mesh_failed","t":<ms>,"id":<asset id>,"error":"..."}
//! {"kind":"end","t":<ms>,"frames":n,"bytes":n,"meshes":n}
//! ```
//!
//! A small JSON reader and base64 codec live here so the crate needs no
//! other dependency (the web demo parses the same files with JSON.parse).

use std::fmt::Write as _;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Json::Num(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
}

struct Parser<'a> {
    s: &'a [u8],
    at: usize,
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while self.at < self.s.len() && matches!(self.s[self.at], b' ' | b'\t' | b'\n' | b'\r') {
            self.at += 1;
        }
    }
    fn err<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("{what} at byte {}", self.at))
    }
    fn eat(&mut self, b: u8) -> Result<(), String> {
        self.ws();
        if self.s.get(self.at) == Some(&b) {
            self.at += 1;
            Ok(())
        } else {
            self.err(&format!("expected '{}'", b as char))
        }
    }
    fn value(&mut self, depth: u32) -> Result<Json, String> {
        if depth > 64 {
            return self.err("nested too deep");
        }
        self.ws();
        match self.s.get(self.at) {
            None => self.err("unexpected end"),
            Some(b'{') => {
                self.at += 1;
                let mut fields = Vec::new();
                self.ws();
                if self.s.get(self.at) == Some(&b'}') {
                    self.at += 1;
                    return Ok(Json::Obj(fields));
                }
                loop {
                    self.ws();
                    let key = self.string()?;
                    self.eat(b':')?;
                    let v = self.value(depth + 1)?;
                    fields.push((key, v));
                    self.ws();
                    match self.s.get(self.at) {
                        Some(b',') => self.at += 1,
                        Some(b'}') => {
                            self.at += 1;
                            return Ok(Json::Obj(fields));
                        }
                        _ => return self.err("expected ',' or '}'"),
                    }
                }
            }
            Some(b'[') => {
                self.at += 1;
                let mut items = Vec::new();
                self.ws();
                if self.s.get(self.at) == Some(&b']') {
                    self.at += 1;
                    return Ok(Json::Arr(items));
                }
                loop {
                    items.push(self.value(depth + 1)?);
                    self.ws();
                    match self.s.get(self.at) {
                        Some(b',') => self.at += 1,
                        Some(b']') => {
                            self.at += 1;
                            return Ok(Json::Arr(items));
                        }
                        _ => return self.err("expected ',' or ']'"),
                    }
                }
            }
            Some(b'"') => Ok(Json::Str(self.string()?)),
            Some(b't') if self.s[self.at..].starts_with(b"true") => {
                self.at += 4;
                Ok(Json::Bool(true))
            }
            Some(b'f') if self.s[self.at..].starts_with(b"false") => {
                self.at += 5;
                Ok(Json::Bool(false))
            }
            Some(b'n') if self.s[self.at..].starts_with(b"null") => {
                self.at += 4;
                Ok(Json::Null)
            }
            Some(_) => {
                let start = self.at;
                while self.at < self.s.len() && matches!(self.s[self.at], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                    self.at += 1;
                }
                let text = std::str::from_utf8(&self.s[start..self.at]).unwrap_or("");
                text.parse::<f64>().map(Json::Num).or_else(|_| self.err("bad value"))
            }
        }
    }
    fn hex4(&mut self) -> Result<u32, String> {
        let h = self.s.get(self.at..self.at + 4).ok_or("truncated \\u escape")?;
        let v = u32::from_str_radix(std::str::from_utf8(h).map_err(|_| "bad \\u escape")?, 16).map_err(|_| "bad \\u escape")?;
        self.at += 4;
        Ok(v)
    }
    fn string(&mut self) -> Result<String, String> {
        if self.s.get(self.at) != Some(&b'"') {
            return self.err("expected a string");
        }
        self.at += 1;
        let mut out = Vec::new();
        loop {
            let Some(&b) = self.s.get(self.at) else { return self.err("unterminated string") };
            self.at += 1;
            match b {
                b'"' => return String::from_utf8(out).map_err(|_| "string is not UTF-8".to_string()),
                b'\\' => {
                    let Some(&e) = self.s.get(self.at) else { return self.err("unterminated escape") };
                    self.at += 1;
                    let c = match e {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = if (0xd800..0xdc00).contains(&hi) && self.s[self.at..].starts_with(b"\\u") {
                                self.at += 2;
                                let lo = self.hex4()?;
                                0x10000 + ((hi - 0xd800) << 10) + (lo.wrapping_sub(0xdc00) & 0x3ff)
                            } else {
                                hi
                            };
                            char::from_u32(code).unwrap_or('\u{fffd}')
                        }
                        _ => return self.err("bad escape"),
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                }
                _ => out.push(b),
            }
        }
    }
}

/// Parses one JSON document.
pub fn parse_json(text: &str) -> Result<Json, String> {
    let mut p = Parser { s: text.as_bytes(), at: 0 };
    let v = p.value(0)?;
    p.ws();
    if p.at != p.s.len() {
        return p.err("trailing data");
    }
    Ok(v)
}

/// A JSON string literal for `s`.
pub fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

pub fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for &c in text.as_bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' => continue,
            _ => return Err(format!("not base64: {:?}", c as char)),
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// One line of a recording.
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Frame { t: f64, bytes: Vec<u8>, more: bool },
    Mesh { t: f64, id: u64, bytes: Vec<u8> },
    MeshFailed { t: f64, id: u64, error: String },
    End { t: f64 },
}

impl Event {
    pub fn t(&self) -> f64 {
        match self {
            Event::Frame { t, .. } | Event::Mesh { t, .. } | Event::MeshFailed { t, .. } | Event::End { t } => *t,
        }
    }
}

/// The recording's first line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meta {
    pub place_id: u64,
    pub seconds: f64,
    pub radius: f64,
    pub lightweight: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recording {
    pub meta: Meta,
    pub events: Vec<Event>,
}

/// Where a recording is played into (the viewer, or a test).
pub trait Sink {
    fn frame(&mut self, bytes: &[u8], t: f64);
    fn mesh(&mut self, id: u64, bytes: &[u8]);
    fn mesh_failed(&mut self, id: u64);
}

impl Recording {
    pub fn parse(text: &str) -> Result<Recording, String> {
        let mut rec = Recording::default();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let v = parse_json(line).map_err(|e| format!("line {}: {e}", n + 1))?;
            let t = v.get("t").and_then(Json::as_f64).unwrap_or(0.0);
            let id = v.get("id").and_then(Json::as_f64).unwrap_or(0.0) as u64;
            let field = |name: &str| -> Result<Vec<u8>, String> {
                base64_decode(v.get(name).and_then(Json::as_str).ok_or_else(|| format!("line {}: no {name}", n + 1))?)
            };
            match v.get("kind").and_then(Json::as_str) {
                Some("meta") => {
                    rec.meta = Meta {
                        place_id: v.get("place_id").and_then(Json::as_f64).unwrap_or(0.0) as u64,
                        seconds: v.get("seconds").and_then(Json::as_f64).unwrap_or(0.0),
                        radius: v.get("radius").and_then(Json::as_f64).unwrap_or(0.0),
                        lightweight: v.get("lightweight").and_then(Json::as_bool).unwrap_or(false),
                    }
                }
                Some("frame") => rec.events.push(Event::Frame { t, bytes: field("frame")?, more: v.get("more").and_then(Json::as_bool).unwrap_or(false) }),
                Some("mesh") => rec.events.push(Event::Mesh { t, id, bytes: field("mesh")? }),
                Some("mesh_failed") => rec.events.push(Event::MeshFailed { t, id, error: v.get("error").and_then(Json::as_str).unwrap_or("").to_string() }),
                Some("end") => rec.events.push(Event::End { t }),
                _ => {}
            }
        }
        Ok(rec)
    }

    /// The recording's length, ms.
    pub fn duration(&self) -> f64 {
        self.events.iter().map(Event::t).fold(0.0, f64::max)
    }

    /// Plays events `from..` whose time is at most `until` into `sink`
    /// (frames stamped with their own time); returns the next index.
    pub fn play(&self, from: usize, until: f64, sink: &mut impl Sink) -> usize {
        let mut i = from;
        while let Some(e) = self.events.get(i) {
            if e.t() > until {
                break;
            }
            match e {
                Event::Frame { t, bytes, .. } => sink.frame(bytes, *t),
                Event::Mesh { id, bytes, .. } => sink.mesh(*id, bytes),
                Event::MeshFailed { id, .. } => sink.mesh_failed(*id),
                Event::End { .. } => {}
            }
            i += 1;
        }
        i
    }

    /// Writes the recording back as JSON lines (the synthetic fixtures).
    pub fn to_jsonl(&self, place_id: u64, name: &str) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "{{\"v\":1,\"kind\":\"meta\",\"place_id\":{place_id},\"job_id\":{},\"format\":1,\"radius\":{},\"max_parts\":6000,\"lightweight\":{},\"recorded_at\":0,\"seconds\":{},\"worker\":\"synthetic\"}}",
            json_string(name),
            self.meta.radius,
            self.meta.lightweight,
            self.meta.seconds
        );
        let (mut frames, mut bytes, mut meshes) = (0u64, 0u64, 0u64);
        for e in &self.events {
            match e {
                Event::Frame { t, bytes: b, more } => {
                    frames += 1;
                    bytes += b.len() as u64;
                    let cursor = rove_scene_format::decode(b).map(|f| f.cursor).unwrap_or(0);
                    let _ = writeln!(out, "{{\"kind\":\"frame\",\"t\":{t},\"frame\":\"{}\",\"cursor\":{cursor},\"more\":{more}}}", base64_encode(b));
                }
                Event::Mesh { t, id, bytes: b } => {
                    meshes += 1;
                    let (v, tris) = rove_scene_format::mesh::decode(b).map(|m| (m.positions.len(), m.triangles())).unwrap_or((0, 0));
                    let _ = writeln!(out, "{{\"kind\":\"mesh\",\"t\":{t},\"id\":{id},\"mesh\":\"{}\",\"vertices\":{v},\"triangles\":{tris}}}", base64_encode(b));
                }
                Event::MeshFailed { t, id, error } => {
                    let _ = writeln!(out, "{{\"kind\":\"mesh_failed\",\"t\":{t},\"id\":{id},\"error\":{}}}", json_string(error));
                }
                Event::End { t } => {
                    let _ = writeln!(out, "{{\"kind\":\"end\",\"t\":{t},\"frames\":{frames},\"bytes\":{bytes},\"meshes\":{meshes}}}");
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_values_parse() {
        let v = parse_json(r#"{"a":1.5,"b":[true,false,null],"c":"x\"yé😀","d":{"e":-2e3}}"#).unwrap();
        assert_eq!(v.get("a").and_then(Json::as_f64), Some(1.5));
        assert_eq!(v.get("b"), Some(&Json::Arr(vec![Json::Bool(true), Json::Bool(false), Json::Null])));
        assert_eq!(v.get("c").and_then(Json::as_str), Some("x\"yé😀"));
        assert_eq!(v.get("d").and_then(|d| d.get("e")).and_then(Json::as_f64), Some(-2000.0));
        assert!(parse_json("{\"a\":}").is_err());
        assert!(parse_json("[1,2").is_err());
        assert!(parse_json("{} x").is_err());
        assert_eq!(parse_json(&json_string("tab\tquote\"nl\n")).unwrap(), Json::Str("tab\tquote\"nl\n".into()));
    }

    #[test]
    fn base64_round_trips() {
        for n in 0..40usize {
            let bytes: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base64_decode(&base64_encode(&bytes)).unwrap(), bytes);
        }
        assert_eq!(base64_encode(b"Rove"), "Um92ZQ==");
        assert!(base64_decode("!!").is_err());
    }

    #[test]
    fn recordings_parse_and_play_in_time_order() {
        use rove_scene_format::{encode, Frame, Record, FLAG_RESET};
        let frame = encode(&Frame { flags: FLAG_RESET, generation: 1, cursor: 3, records: vec![Record::PartDel { id: 1 }] });
        let mut rec = Recording { meta: Meta { place_id: 1, seconds: 1.0, radius: 384.0, lightweight: false }, events: vec![] };
        rec.events.push(Event::Frame { t: 0.0, bytes: frame.clone(), more: false });
        rec.events.push(Event::MeshFailed { t: 50.0, id: 9, error: "too large".into() });
        rec.events.push(Event::Frame { t: 100.0, bytes: frame.clone(), more: false });
        rec.events.push(Event::End { t: 100.0 });
        let text = rec.to_jsonl(1, "test");
        let back = Recording::parse(&text).unwrap();
        assert_eq!(back.events, rec.events);
        assert_eq!(back.meta.place_id, 1);
        assert_eq!(back.duration(), 100.0);

        struct Log(Vec<String>);
        impl Sink for Log {
            fn frame(&mut self, b: &[u8], t: f64) {
                self.0.push(format!("frame {} @{t}", b.len()));
            }
            fn mesh(&mut self, id: u64, _: &[u8]) {
                self.0.push(format!("mesh {id}"));
            }
            fn mesh_failed(&mut self, id: u64) {
                self.0.push(format!("failed {id}"));
            }
        }
        let mut log = Log(vec![]);
        let next = back.play(0, 60.0, &mut log);
        assert_eq!((next, log.0.clone()), (2, vec![format!("frame {} @0", frame.len()), "failed 9".to_string()]));
        let next = back.play(next, f64::INFINITY, &mut log);
        assert_eq!(next, 4);
    }
}
