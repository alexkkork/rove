//! Client output: what scripts print, on its way to the app and kept for
//! searching. Shared by the desktop app and rove-web (included by path).
//!
//! A script that prints in a tight loop must not lag the app, grow memory or
//! flood the event socket, so every line goes through, in order:
//! - a length cap (`MAX_LINE` bytes, then " …");
//! - collapsing: the same line again from the same client raises the earlier
//!   line's repeat count ("×123") instead of adding a line;
//! - the full history on disk (`History`), append-only, per client, trimmed
//!   oldest first, so search covers everything the client printed;
//! - rate caps per client and per session (`Bucket`): lines over them are not
//!   streamed or kept in memory, and one "… N lines skipped" marker says so;
//! - a small ring per client (`RING_LINES`) that `logs_get` serves and that
//!   is flushed to the app in batches every `FLUSH_MS`.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, VecDeque},
    fs::{self, File, OpenOptions},
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    time::Instant,
};

/// Longest line kept, in bytes; longer ones are cut and end in " …".
pub const MAX_LINE: usize = 4 * 1024;
/// Recent lines kept in memory per client (what `logs_get` serves).
pub const RING_LINES: usize = 2000;
/// How often batches go to the app.
pub const FLUSH_MS: u64 = 100;
/// Per client: lines a second streamed, and the burst allowed (a script
/// dumping a 1,000-line table shows all of it; a print loop gets capped).
const CLIENT_LINES: (f64, f64) = (500.0, 1000.0);
/// Per client: bytes a second streamed, and the burst allowed.
const CLIENT_BYTES: (f64, f64) = (256.0 * 1024.0, 512.0 * 1024.0);
/// Per session (every client together).
const SESSION_LINES: (f64, f64) = (1500.0, 3000.0);
const SESSION_BYTES: (f64, f64) = (512.0 * 1024.0, 1024.0 * 1024.0);
/// While a client keeps going over its cap, one marker a second at most.
const MARKER_EVERY_MS: u64 = 1000;
/// Rove's own lines (what was run, joins, results) are never rate capped.
const EXEMPT: [&str; 3] = ["input", "notice", "result"];

/// The history on disk: each client's file is split in segments of this size.
const SEGMENT_BYTES: u64 = 8 * 1024 * 1024;
/// Per client, the oldest segments go past either of these.
const CLIENT_DISK_BYTES: u64 = 100 * 1024 * 1024;
const CLIENT_DISK_LINES: u64 = 1_000_000;
/// Every client of one session (or the desktop app) together.
const TOTAL_DISK_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Serialize, Deserialize, Debug, PartialEq)]
pub struct LogLine {
    pub seq: u64,
    pub instance: u32,
    pub ts: u64,
    pub level: String,
    pub text: String,
    /// How many times this line came in a row (shown as "×N"); 1 is left out.
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub repeat: u64,
    /// For `level == "skipped"` markers: how many lines were left out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub skipped: u64,
}

fn one() -> u64 {
    1
}
fn is_one(n: &u64) -> bool {
    *n == 1
}
fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl LogLine {
    pub fn new(seq: u64, instance: u32, ts: u64, level: &str, text: String) -> Self {
        Self { seq, instance, ts, level: level.to_owned(), text, repeat: 1, skipped: 0 }
    }
}

/// Cuts `text` to `MAX_LINE` bytes (on a character boundary) plus " …".
pub fn cap_text(text: &str) -> std::borrow::Cow<'_, str> {
    if text.len() <= MAX_LINE {
        return text.into();
    }
    let mut cut = MAX_LINE;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{} …", &text[..cut]).into()
}

/// A token bucket: `rate` a second, at most `burst` saved up.
#[derive(Clone, Copy)]
pub struct Bucket {
    tokens: f64,
    rate: f64,
    burst: f64,
    at: Option<Instant>,
}

impl Bucket {
    pub fn new((rate, burst): (f64, f64)) -> Self {
        Self { tokens: burst, rate, burst, at: None }
    }

    fn refill(&mut self, now: Instant) {
        if let Some(at) = self.at {
            self.tokens = (self.tokens + now.duration_since(at).as_secs_f64() * self.rate).min(self.burst);
        }
        self.at = Some(now);
    }

    fn has(&mut self, now: Instant, cost: f64) -> bool {
        self.refill(now);
        self.tokens >= cost.min(self.burst)
    }

    fn take(&mut self, cost: f64) {
        self.tokens -= cost.min(self.burst);
    }
}

/// The caps every client of one session shares.
pub struct SessionBudget {
    lines: Bucket,
    bytes: Bucket,
}

impl Default for SessionBudget {
    fn default() -> Self {
        Self { lines: Bucket::new(SESSION_LINES), bytes: Bucket::new(SESSION_BYTES) }
    }
}

/// The line a client printed last, for collapsing repeats.
struct Last {
    seq: u64,
    level: String,
    text: String,
    repeat: u64,
    /// In the ring (streamed); otherwise it was over the rate cap.
    shown: bool,
}

/// One client's output: its recent lines, caps and streaming state.
pub struct ClientFeed {
    pub ring: VecDeque<LogLine>,
    last: Option<Last>,
    lines: Bucket,
    bytes: Bucket,
    /// Lines left out since the last marker.
    skipped: u64,
    /// Some were left out since the last flush.
    dropped_recently: bool,
    last_marker: u64,
    /// The newest seq already sent to the app.
    sent_seq: u64,
    /// A sent line's repeat count went up: send it again.
    resend: Option<u64>,
}

impl Default for ClientFeed {
    fn default() -> Self {
        Self {
            ring: VecDeque::new(),
            last: None,
            lines: Bucket::new(CLIENT_LINES),
            bytes: Bucket::new(CLIENT_BYTES),
            skipped: 0,
            dropped_recently: false,
            last_marker: 0,
            sent_seq: 0,
            resend: None,
        }
    }
}

/// What happened to one line (for the disk history).
#[derive(Debug, PartialEq)]
pub enum Took {
    /// A new line with this seq.
    New(u64),
    /// The same as the line before: that line's count is now `repeat`.
    Repeat { seq: u64, repeat: u64 },
}

impl ClientFeed {
    /// Takes one line. `next_seq` hands out sequence numbers. Returns what to
    /// record in the history.
    pub fn push(
        &mut self,
        budget: &mut SessionBudget,
        next_seq: &mut u64,
        instance: u32,
        ts: u64,
        level: &str,
        text: &str,
        now: Instant,
    ) -> Took {
        let text = cap_text(text);
        if let Some(last) = self.last.as_mut().filter(|l| l.level == level && l.text == text) {
            last.repeat += 1;
            let (seq, repeat) = (last.seq, last.repeat);
            if last.shown {
                if let Some(line) = self.ring.iter_mut().rev().take(4).find(|l| l.seq == seq) {
                    line.repeat = repeat;
                    line.ts = ts;
                    if seq <= self.sent_seq {
                        self.resend = Some(seq);
                    }
                }
            } else {
                self.skip();
            }
            return Took::Repeat { seq, repeat };
        }
        let seq = *next_seq;
        *next_seq += 1;
        let cost = text.len() as f64;
        let shown = EXEMPT.contains(&level)
            || (self.lines.has(now, 1.0)
                && self.bytes.has(now, cost)
                && budget.lines.has(now, 1.0)
                && budget.bytes.has(now, cost));
        if shown {
            if !EXEMPT.contains(&level) {
                self.lines.take(1.0);
                self.bytes.take(cost);
                budget.lines.take(1.0);
                budget.bytes.take(cost);
            }
            self.keep(LogLine::new(seq, instance, ts, level, text.to_string()));
        } else {
            self.skip();
        }
        self.last = Some(Last { seq, level: level.to_owned(), text: text.into_owned(), repeat: 1, shown });
        Took::New(seq)
    }

    fn skip(&mut self) {
        self.skipped += 1;
        self.dropped_recently = true;
    }

    fn keep(&mut self, line: LogLine) {
        if self.ring.len() >= RING_LINES {
            self.ring.pop_front();
        }
        self.ring.push_back(line);
    }

    /// What to send to the app now: lines not sent yet (plus a "skipped"
    /// marker when output was left out), and lines whose count went up.
    pub fn flush(&mut self, next_seq: &mut u64, instance: u32, now_ms: u64, out: &mut Vec<LogLine>) {
        // Mark skipped output once a second while it lasts, and once more when it stops.
        if self.skipped > 0 && (!self.dropped_recently || now_ms.saturating_sub(self.last_marker) >= MARKER_EVERY_MS) {
            let n = self.skipped;
            let mut marker = LogLine::new(*next_seq, instance, now_ms, "skipped", format!("… {n} line{} skipped (output too fast)", if n == 1 { "" } else { "s" }));
            marker.skipped = n;
            *next_seq += 1;
            self.keep(marker);
            self.skipped = 0;
            self.last_marker = now_ms;
            // A repeat after the marker is a new line, not one above it.
            self.last = None;
        }
        self.dropped_recently = false;
        if let Some(seq) = self.resend.take() {
            if let Some(line) = self.ring.iter().rev().find(|l| l.seq == seq) {
                out.push(line.clone());
            }
        }
        let fresh = self.ring.iter().rev().take_while(|l| l.seq > self.sent_seq).count();
        out.extend(self.ring.iter().skip(self.ring.len() - fresh).cloned());
        if let Some(line) = self.ring.back() {
            self.sent_seq = self.sent_seq.max(line.seq);
        }
    }
}

// ---------- the history on disk ----------
//
// One file per segment, `<client>-<first seq>.log`, one record per line:
// `seq \t ts \t level \t repeat \t text \n`. A newline inside the text is
// stored as \x1f (and a \x1f as a space). A record with level "=" updates
// the count of the line right before it (a repeat).

struct Segment {
    path: PathBuf,
    first_seq: u64,
    bytes: u64,
    lines: u64,
}

#[derive(Default)]
struct ClientLog {
    segments: VecDeque<Segment>,
    writer: Option<BufWriter<File>>,
    /// A repeat count to write (seq, ts, repeat), coalesced per flush.
    update: Option<(u64, u64, u64)>,
    bytes: u64,
    lines: u64,
}

/// Every client's full history, on disk. Without a folder it keeps nothing
/// and search covers the in-memory rings.
#[derive(Default)]
pub struct History {
    dir: Option<PathBuf>,
    clients: BTreeMap<u32, ClientLog>,
    total: u64,
}

fn encode_text(text: &str, out: &mut Vec<u8>) {
    for b in text.bytes() {
        out.push(match b {
            b'\n' => 0x1f,
            0x1f => b' ',
            b => b,
        });
    }
}

fn decode_text(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw).replace('\x1f', "\n")
}

impl History {
    /// Keep history in `dir` (emptied first: it belongs to this run).
    pub fn open(dir: Option<PathBuf>) -> Self {
        let dir = dir.and_then(|d| {
            let _ = fs::remove_dir_all(&d);
            crate::util::private_dir(&d).ok()
        });
        Self { dir, clients: BTreeMap::new(), total: 0 }
    }

    pub fn enabled(&self) -> bool {
        self.dir.is_some()
    }

    pub fn record(&mut self, instance: u32, took: &Took, ts: u64, level: &str, text: &str) {
        if self.dir.is_none() {
            return;
        }
        match *took {
            Took::Repeat { seq, repeat } => {
                self.clients.entry(instance).or_default().update = Some((seq, ts, repeat));
            }
            Took::New(seq) => {
                let mut record = Vec::with_capacity(text.len().min(MAX_LINE) + 48);
                if let Some((useq, uts, rep)) = self.clients.get_mut(&instance).and_then(|c| c.update.take()) {
                    record.extend_from_slice(format!("{useq}\t{uts}\t=\t{rep}\t\n").as_bytes());
                }
                record.extend_from_slice(format!("{seq}\t{ts}\t{level}\t1\t").as_bytes());
                encode_text(&cap_text(text), &mut record);
                record.push(b'\n');
                self.append(instance, seq, &record, 1);
            }
        }
    }

    fn append(&mut self, instance: u32, seq: u64, record: &[u8], lines: u64) {
        let Some(dir) = self.dir.clone() else { return };
        let client = self.clients.entry(instance).or_default();
        let full = client.segments.back().is_none_or(|s| s.bytes >= SEGMENT_BYTES);
        if full || client.writer.is_none() {
            if let Some(mut w) = client.writer.take() {
                let _ = w.flush();
            }
            if full {
                let path = dir.join(format!("{instance}-{seq:012}.log"));
                client.segments.push_back(Segment { path, first_seq: seq, bytes: 0, lines: 0 });
            }
            let path = &client.segments.back().unwrap().path;
            client.writer = OpenOptions::new().create(true).append(true).open(path).ok().map(|f| BufWriter::with_capacity(64 * 1024, f));
        }
        let Some(writer) = client.writer.as_mut() else { return };
        if writer.write_all(record).is_err() {
            client.writer = None;
            return;
        }
        let n = record.len() as u64;
        let segment = client.segments.back_mut().unwrap();
        segment.bytes += n;
        segment.lines += lines;
        client.bytes += n;
        client.lines += lines;
        self.total += n;
        self.trim(instance);
    }

    /// Drops the oldest segments: this client's past its caps, anyone's past the total.
    fn trim(&mut self, instance: u32) {
        if let Some(client) = self.clients.get_mut(&instance) {
            while client.segments.len() > 1 && (client.bytes > CLIENT_DISK_BYTES || client.lines > CLIENT_DISK_LINES) {
                let old = client.segments.pop_front().unwrap();
                let _ = fs::remove_file(&old.path);
                client.bytes -= old.bytes;
                client.lines -= old.lines;
                self.total -= old.bytes;
            }
        }
        while self.total > TOTAL_DISK_BYTES {
            let oldest = self
                .clients
                .iter()
                .filter(|(_, c)| c.segments.len() > 1)
                .min_by_key(|(_, c)| c.segments[0].first_seq)
                .map(|(id, _)| *id);
            let Some(id) = oldest else { break };
            let client = self.clients.get_mut(&id).unwrap();
            let old = client.segments.pop_front().unwrap();
            let _ = fs::remove_file(&old.path);
            client.bytes -= old.bytes;
            client.lines -= old.lines;
            self.total -= old.bytes;
        }
    }

    /// Writes pending repeat counts and flushes every file, so a search sees
    /// everything so far.
    pub fn flush(&mut self) {
        let pending: Vec<(u32, (u64, u64, u64))> = self.clients.iter_mut().filter_map(|(id, c)| c.update.take().map(|u| (*id, u))).collect();
        for (id, (seq, ts, rep)) in pending {
            self.append(id, seq, format!("{seq}\t{ts}\t=\t{rep}\t\n").as_bytes(), 0);
        }
        for client in self.clients.values_mut() {
            if let Some(w) = client.writer.as_mut() {
                let _ = w.flush();
            }
        }
    }

    /// The segment files of these clients, oldest first (after a flush).
    pub fn snapshot(&mut self, instance: Option<u32>) -> Vec<(u32, Vec<(PathBuf, u64)>)> {
        self.flush();
        self.clients
            .iter()
            .filter(|(id, _)| instance.is_none_or(|i| i == **id))
            .map(|(id, c)| (*id, c.segments.iter().map(|s| (s.path.clone(), s.first_seq)).collect()))
            .collect()
    }

    #[cfg(test)]
    pub fn disk_bytes(&self) -> u64 {
        self.total
    }
}

// ---------- search ----------

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct SearchQuery {
    pub query: String,
    pub instance: Option<u32>,
    /// A level ("error"), a list of levels, or "all" (everything but debug
    /// lines), "output" or "errors" (the console's filters).
    pub level: Option<Value>,
    pub regex: bool,
    /// Match case (off by default).
    pub case: bool,
    pub limit: Option<usize>,
    /// Only matches older than this seq (the next page).
    pub before_seq: Option<u64>,
}

#[derive(Serialize, Debug, Clone)]
pub struct SearchHit {
    pub seq: u64,
    pub instance: u32,
    pub ts: u64,
    pub level: String,
    /// The line, or the part of a long line around the match.
    pub text: String,
    #[serde(skip_serializing_if = "is_one")]
    pub repeat: u64,
    /// Where the match is in `text`, in UTF-16 units (JavaScript string offsets).
    pub at: [usize; 2],
    /// The client's line before and after this one, if any (shortened).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
}

#[derive(Serialize, Debug)]
pub struct SearchPage {
    /// Newest first.
    pub hits: Vec<SearchHit>,
    /// Pass as `before_seq` for older matches; none when there are no more.
    pub next_before: Option<u64>,
    /// Lines the history holds for the clients searched.
    pub took_ms: u64,
    /// The whole history was searched (false: only the recent lines in memory).
    pub full_history: bool,
}

pub const MAX_QUERY: usize = 500;
const MAX_LIMIT: usize = 200;
/// Long lines come back as this much around the match.
const SNIPPET: usize = 360;
const CONTEXT: usize = 200;

pub struct Matcher {
    re: regex::bytes::Regex,
    /// Run per line (a regex), or find candidates in a whole block first (plain text).
    per_line: bool,
    levels: Option<Vec<String>>,
}

impl Matcher {
    pub fn new(q: &SearchQuery) -> Result<Self, String> {
        let query = q.query.replace('\n', "\x1f");
        if query.is_empty() {
            return Err("Type something to search for".into());
        }
        if query.len() > MAX_QUERY {
            return Err(format!("Searches are limited to {MAX_QUERY} characters"));
        }
        let pattern = if q.regex { query.clone() } else { regex::escape(&query) };
        let re = regex::bytes::RegexBuilder::new(&pattern)
            .case_insensitive(!q.case)
            .size_limit(2 * 1024 * 1024)
            .dfa_size_limit(4 * 1024 * 1024)
            .build()
            .map_err(|e| match e {
                regex::Error::CompiledTooBig(_) => "That pattern is too large".to_owned(),
                e => format!("Not a valid pattern: {}", e.to_string().lines().last().unwrap_or("").trim()),
            })?;
        let levels = match &q.level {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(match s.as_str() {
                "all" | "" => ["print", "warn", "error", "result", "input", "notice", "job", "skipped"].map(String::from).to_vec(),
                "output" => ["print", "warn", "result", "error", "input"].map(String::from).to_vec(),
                "errors" => vec!["error".into(), "warn".into()],
                other => vec![other.to_owned()],
            }),
            Some(Value::Array(list)) => Some(list.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()),
            Some(_) => return Err("level must be a level name or a list of them".into()),
        };
        Ok(Self { re, per_line: q.regex, levels })
    }

    fn level_ok(&self, level: &[u8]) -> bool {
        self.levels.as_ref().is_none_or(|l| l.iter().any(|x| x.as_bytes() == level))
    }

    fn find(&self, text: &[u8]) -> Option<(usize, usize)> {
        self.re.find(text).map(|m| (m.start(), m.end()))
    }
}

/// One record of a history file.
struct Record<'a> {
    seq: u64,
    ts: u64,
    level: &'a [u8],
    repeat: u64,
    text: &'a [u8],
}

fn parse_u64(b: &[u8]) -> Option<u64> {
    if b.is_empty() || b.len() > 20 {
        return None;
    }
    let mut n: u64 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(n)
}

fn parse(line: &[u8]) -> Option<Record<'_>> {
    let mut parts = line.splitn(5, |b| *b == b'\t');
    let seq = parse_u64(parts.next()?)?;
    let ts = parse_u64(parts.next()?)?;
    let level = parts.next()?;
    let repeat = parse_u64(parts.next()?)?;
    let text = parts.next()?;
    Some(Record { seq, ts, level, repeat, text })
}

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn shorten(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &text[..cut])
}

/// The hit for a matched line: the text (or a window of a long one) and the
/// match's place in it.
fn make_hit(instance: u32, seq: u64, ts: u64, level: &str, text: &str, m: (usize, usize), repeat: u64) -> SearchHit {
    let (mut start, mut end) = (0, text.len());
    if text.len() > SNIPPET {
        let room = SNIPPET.saturating_sub(m.1 - m.0) / 2;
        start = m.0.saturating_sub(room);
        end = (m.1 + room).min(text.len()).max(m.1);
        while !text.is_char_boundary(start) {
            start -= 1;
        }
        while !text.is_char_boundary(end) {
            end += 1;
        }
    }
    let lead = if start > 0 { "…" } else { "" };
    let tail = if end < text.len() { "…" } else { "" };
    let shown = format!("{lead}{}{tail}", &text[start..end]);
    let a = utf16_len(lead) + utf16_len(&text[start..m.0]);
    let b = a + utf16_len(&text[m.0..m.1]);
    SearchHit { seq, instance, ts, level: level.to_owned(), text: shown, repeat, at: [a, b], before: None, after: None }
}

/// Lines of `buf` (complete ones only), as (start, end) without the newline.
fn line_at(buf: &[u8], pos: usize, lo: usize, hi: usize) -> (usize, usize) {
    let start = memchr::memrchr(b'\n', &buf[lo..pos]).map_or(lo, |i| lo + i + 1);
    let end = memchr::memchr(b'\n', &buf[pos..hi]).map_or(hi, |i| pos + i);
    (start, end)
}

/// The normal record before `start` / after `end` in `buf`, for context.
fn neighbour(buf: &[u8], mut start: usize, mut end: usize, forward: bool) -> Option<String> {
    loop {
        let (s, e) = if forward {
            if end + 1 >= buf.len() {
                return None;
            }
            let s = end + 1;
            let e = memchr::memchr(b'\n', &buf[s..]).map_or(buf.len(), |i| s + i);
            (s, e)
        } else {
            if start == 0 {
                return None;
            }
            let e = start - 1;
            let s = memchr::memrchr(b'\n', &buf[..e]).map_or(0, |i| i + 1);
            (s, e)
        };
        let r = parse(&buf[s..e])?;
        if r.level != b"=" {
            return Some(shorten(&decode_text(r.text), CONTEXT));
        }
        start = s;
        end = e;
    }
}

/// The latest repeat count for the record ending at `end` (updates follow it).
fn final_repeat(buf: &[u8], seq: u64, mut repeat: u64, mut end: usize) -> u64 {
    while end + 1 < buf.len() {
        let s = end + 1;
        let e = memchr::memchr(b'\n', &buf[s..]).map_or(buf.len(), |i| s + i);
        match parse(&buf[s..e]) {
            Some(r) if r.level == b"=" && r.seq == seq => repeat = r.repeat,
            _ => break,
        }
        end = e;
    }
    repeat
}

/// Matches in one segment's bytes with seq < `before`, newest first, at most `limit`.
fn search_buf(m: &Matcher, instance: u32, buf: &[u8], before: u64, limit: usize, out: &mut Vec<SearchHit>) {
    // Only complete records (a writer may be mid-line).
    let Some(last_nl) = memchr::memrchr(b'\n', buf) else { return };
    let buf = &buf[..=last_nl];
    // Blocks of about 1 MiB from the end, so the newest matches come first.
    const BLOCK: usize = 1024 * 1024;
    let mut hi = buf.len();
    while hi > 0 && out.len() < limit {
        let mut lo = hi.saturating_sub(BLOCK);
        if lo > 0 {
            lo = memchr::memrchr(b'\n', &buf[..lo]).map_or(0, |i| i + 1);
        }
        let mut found = Vec::new();
        let consider = |s: usize, e: usize, found: &mut Vec<SearchHit>| {
            let line = &buf[s..e];
            let Some(r) = parse(line) else { return };
            if r.seq >= before || r.level == b"=" || !m.level_ok(r.level) {
                return;
            }
            let Some(hit) = m.find(r.text) else { return };
            let text = decode_text(r.text);
            // Offsets in the decoded text: decoding keeps lengths except for invalid UTF-8.
            let (a, b) = if text.len() == r.text.len() { hit } else { (0, 0) };
            let repeat = final_repeat(buf, r.seq, r.repeat, e);
            let mut h = make_hit(instance, r.seq, r.ts, &String::from_utf8_lossy(r.level), &text, (a, b), repeat);
            h.before = neighbour(buf, s, e, false);
            h.after = neighbour(buf, s, e, true);
            found.push(h);
        };
        if m.per_line {
            let mut s = lo;
            while s < hi {
                let e = memchr::memchr(b'\n', &buf[s..hi]).map_or(hi, |i| s + i);
                consider(s, e, &mut found);
                s = e + 1;
            }
        } else {
            let mut pos = lo;
            while pos < hi {
                let Some(hit) = m.re.find_at(&buf[..hi], pos) else { break };
                let (s, e) = line_at(buf, hit.start(), lo, hi);
                // The match may be in the record's numbers: `consider` looks
                // in the text only.
                consider(s, e, &mut found);
                pos = e + 1;
            }
        }
        for h in found.into_iter().rev() {
            if out.len() >= limit {
                break;
            }
            out.push(h);
        }
        hi = lo;
    }
}

/// Searches the history files of each client, newest first.
pub fn search_files(m: &Matcher, files: &[(u32, Vec<(PathBuf, u64)>)], before: u64, limit: usize) -> Vec<SearchHit> {
    let mut all = Vec::new();
    for (instance, segments) in files {
        let mut mine = Vec::new();
        for (path, first) in segments.iter().rev() {
            if *first >= before {
                continue;
            }
            let Ok(buf) = fs::read(path) else { continue };
            search_buf(m, *instance, &buf, before, limit, &mut mine);
            if mine.len() >= limit {
                break;
            }
        }
        all.extend(mine);
    }
    all.sort_by(|a, b| b.seq.cmp(&a.seq));
    all.truncate(limit);
    all
}

/// The same search over lines in memory (no history folder).
pub fn search_lines<'a>(m: &Matcher, lines: impl Iterator<Item = &'a LogLine>, before: u64, limit: usize) -> Vec<SearchHit> {
    let mut all: Vec<SearchHit> = lines
        .filter(|l| l.seq < before && m.level_ok(l.level.as_bytes()))
        .filter_map(|l| {
            let enc = l.text.replace('\n', "\x1f");
            m.find(enc.as_bytes()).map(|hit| make_hit(l.instance, l.seq, l.ts, &l.level, &l.text, hit, l.repeat))
        })
        .collect();
    all.sort_by(|a, b| b.seq.cmp(&a.seq));
    all.truncate(limit);
    all
}

pub fn page(hits: Vec<SearchHit>, limit: usize, started: Instant, full_history: bool) -> SearchPage {
    let next_before = (hits.len() >= limit).then(|| hits.last().map(|h| h.seq)).flatten();
    SearchPage { hits, next_before, took_ms: started.elapsed().as_millis() as u64, full_history }
}

pub fn clamp_limit(limit: Option<usize>) -> usize {
    limit.unwrap_or(50).clamp(1, MAX_LIMIT)
}

/// Reads every normal record of one segment file (repeat updates applied).
fn read_segment(path: &Path, instance: u32) -> Vec<LogLine> {
    let Ok(buf) = fs::read(path) else { return Vec::new() };
    let mut out: Vec<LogLine> = Vec::new();
    for line in buf.split(|b| *b == b'\n') {
        let Some(r) = parse(line) else { continue };
        if r.level == b"=" {
            if let Some(prev) = out.last_mut().filter(|p| p.seq == r.seq) {
                prev.repeat = r.repeat;
                prev.ts = r.ts;
            }
            continue;
        }
        let mut l = LogLine::new(r.seq, instance, r.ts, &String::from_utf8_lossy(r.level), decode_text(r.text));
        l.repeat = r.repeat;
        out.push(l);
    }
    out
}

/// `before` lines before seq `seq` of this client, that line, and `after` after it.
pub fn around_files(instance: u32, segments: &[(PathBuf, u64)], seq: u64, before: usize, after: usize) -> Vec<LogLine> {
    let Some(at) = segments.iter().rposition(|(_, first)| *first <= seq) else { return Vec::new() };
    let mut lines = read_segment(&segments[at].0, instance);
    let mut index = lines.iter().position(|l| l.seq >= seq).unwrap_or(lines.len());
    if index < before && at > 0 {
        let mut older = read_segment(&segments[at - 1].0, instance);
        index += older.len();
        older.append(&mut lines);
        lines = older;
    }
    if lines.len().saturating_sub(index) <= after && at + 1 < segments.len() {
        lines.extend(read_segment(&segments[at + 1].0, instance));
    }
    let start = index.saturating_sub(before);
    let end = (index + after + 1).min(lines.len());
    lines[start..end].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("rove-logbook-{name}-{}", uuid::Uuid::new_v4().simple()))
    }

    fn feed_lines(feed: &mut ClientFeed, budget: &mut SessionBudget, seq: &mut u64, now: Instant, lines: &[(&str, &str)]) {
        for (level, text) in lines {
            feed.push(budget, seq, 1, 0, level, text, now);
        }
    }

    #[test]
    fn long_lines_are_capped_on_a_char_boundary() {
        let text = "é".repeat(MAX_LINE);
        let capped = cap_text(&text);
        assert!(capped.len() <= MAX_LINE + " …".len());
        assert!(capped.ends_with(" …"));
        assert_eq!(cap_text("short"), "short");
        let mut feed = ClientFeed::default();
        let (mut budget, mut seq) = (SessionBudget::default(), 1);
        feed.push(&mut budget, &mut seq, 1, 0, "print", &"x".repeat(100_000), Instant::now());
        assert_eq!(feed.ring[0].text.len(), MAX_LINE + " …".len());
    }

    #[test]
    fn identical_lines_in_a_row_collapse_into_one_with_a_count() {
        let mut feed = ClientFeed::default();
        let (mut budget, mut seq) = (SessionBudget::default(), 1);
        let now = Instant::now();
        for _ in 0..10_000 {
            feed.push(&mut budget, &mut seq, 1, 0, "print", "hi", now);
        }
        feed_lines(&mut feed, &mut budget, &mut seq, now, &[("print", "other"), ("print", "hi"), ("warn", "hi")]);
        let got: Vec<(&str, &str, u64)> = feed.ring.iter().map(|l| (l.level.as_str(), l.text.as_str(), l.repeat)).collect();
        assert_eq!(got, vec![("print", "hi", 10_000), ("print", "other", 1), ("print", "hi", 1), ("warn", "hi", 1)]);
    }

    #[test]
    fn a_sent_line_whose_count_grows_is_sent_again() {
        let mut feed = ClientFeed::default();
        let (mut budget, mut seq) = (SessionBudget::default(), 1);
        let now = Instant::now();
        feed.push(&mut budget, &mut seq, 1, 0, "print", "tick", now);
        let mut out = Vec::new();
        feed.flush(&mut seq, 1, 0, &mut out);
        assert_eq!(out.len(), 1);
        for _ in 0..4 {
            feed.push(&mut budget, &mut seq, 1, 5, "print", "tick", now);
        }
        out.clear();
        feed.flush(&mut seq, 1, 0, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].seq, out[0].repeat, out[0].ts), (1, 5, 5));
        out.clear();
        feed.flush(&mut seq, 1, 0, &mut out);
        assert!(out.is_empty(), "nothing new: nothing sent");
    }

    #[test]
    fn a_flood_is_capped_and_marked_once() {
        let mut feed = ClientFeed::default();
        let (mut budget, mut seq) = (SessionBudget::default(), 1);
        let now = Instant::now();
        for i in 0..50_000 {
            feed.push(&mut budget, &mut seq, 1, 0, "print", &format!("line {i}"), now);
        }
        // The burst gets through, the rest is counted.
        assert_eq!(feed.ring.len(), CLIENT_LINES.1 as usize);
        let mut out = Vec::new();
        feed.flush(&mut seq, 1, 1000, &mut out);
        let markers: Vec<&LogLine> = out.iter().filter(|l| l.level == "skipped").collect();
        assert_eq!(markers.len(), 1);
        assert_eq!(markers[0].skipped, 50_000 - CLIENT_LINES.1 as u64);
        assert!(markers[0].text.contains("lines skipped (output too fast)"));
        assert_eq!(out.len(), CLIENT_LINES.1 as usize + 1);
        // Rove's own lines still get through while the cap is hit.
        feed.push(&mut budget, &mut seq, 1, 0, "input", "print('x')", now);
        assert_eq!(feed.ring.back().unwrap().level, "input");
        // The bucket refills.
        let later = now + Duration::from_secs(1);
        feed.push(&mut budget, &mut seq, 1, 0, "print", "after", later);
        assert_eq!(feed.ring.back().unwrap().text, "after");
    }

    #[test]
    fn markers_come_at_most_once_a_second_while_the_flood_lasts() {
        let mut feed = ClientFeed::default();
        let (mut budget, mut seq) = (SessionBudget::default(), 1);
        let start = Instant::now();
        let mut markers = 0;
        let mut streamed = 0;
        // 5,000 lines a second for 10 seconds, flushed every 100 ms.
        for tick in 0..100u64 {
            let now = start + Duration::from_millis(tick * 100);
            for i in 0..500 {
                feed.push(&mut budget, &mut seq, 1, 0, "print", &format!("{tick}:{i}"), now);
            }
            let mut out = Vec::new();
            feed.flush(&mut seq, 1, tick * 100 + 1000, &mut out);
            markers += out.iter().filter(|l| l.level == "skipped").count();
            streamed += out.iter().filter(|l| l.level == "print").count();
        }
        assert!(markers <= 11, "{markers} markers");
        // About the sustained rate for 10 s plus the first burst.
        let (rate, burst) = (CLIENT_LINES.0 as usize, CLIENT_LINES.1 as usize);
        assert!((rate * 9 + burst..=rate * 10 + burst).contains(&streamed), "{streamed} streamed");
    }

    #[test]
    fn the_session_cap_covers_every_client_together() {
        let mut budget = SessionBudget::default();
        let mut seq = 1;
        let now = Instant::now();
        let mut feeds: Vec<ClientFeed> = (0..8).map(|_| ClientFeed::default()).collect();
        for i in 0..5_000 {
            for (n, feed) in feeds.iter_mut().enumerate() {
                feed.push(&mut budget, &mut seq, n as u32, 0, "print", &format!("{i}"), now);
            }
        }
        let shown: usize = feeds.iter().map(|f| f.ring.len()).sum();
        assert_eq!(shown, SESSION_LINES.1 as usize);
    }

    #[test]
    fn the_ring_keeps_the_newest_lines() {
        let mut feed = ClientFeed::default();
        let mut budget = SessionBudget::default();
        let mut seq = 1;
        for i in 0..(RING_LINES + 500) {
            // Exempt lines skip the rate cap, so this fills the ring.
            feed.push(&mut budget, &mut seq, 1, 0, "notice", &format!("n{i}"), Instant::now());
        }
        assert_eq!(feed.ring.len(), RING_LINES);
        assert_eq!(feed.ring.front().unwrap().text, "n500");
        assert_eq!(feed.ring.back().unwrap().text, format!("n{}", RING_LINES + 499));
    }

    #[test]
    fn wire_format_leaves_out_defaults() {
        let line = LogLine::new(3, 1, 9, "print", "hi".into());
        assert_eq!(serde_json::to_string(&line).unwrap(), r#"{"seq":3,"instance":1,"ts":9,"level":"print","text":"hi"}"#);
        let mut rep = line.clone();
        rep.repeat = 4;
        assert!(serde_json::to_string(&rep).unwrap().ends_with(r#""repeat":4}"#));
    }

    fn history_with(lines: &[(u32, &str, &str)]) -> (History, PathBuf) {
        let dir = temp("hist");
        let mut h = History::open(Some(dir.clone()));
        let mut feeds: BTreeMap<u32, ClientFeed> = BTreeMap::new();
        let mut budget = SessionBudget::default();
        let mut seq = 1;
        for (i, (id, level, text)) in lines.iter().enumerate() {
            let took = feeds.entry(*id).or_default().push(&mut budget, &mut seq, *id, i as u64, level, text, Instant::now());
            h.record(*id, &took, i as u64, level, text);
        }
        (h, dir)
    }

    fn search(h: &mut History, q: SearchQuery) -> Vec<SearchHit> {
        let m = Matcher::new(&q).unwrap();
        let files = h.snapshot(q.instance);
        search_files(&m, &files, q.before_seq.unwrap_or(u64::MAX), clamp_limit(q.limit))
    }

    #[test]
    fn history_search_finds_lines_the_stream_skipped() {
        let mut lines: Vec<(u32, &str, String)> = (0..20_000).map(|i| (1, "print", format!("spam {i}"))).collect();
        lines.push((2, "error", "boom: needle here\nstack line".into()));
        lines.push((1, "print", "after".into()));
        let refs: Vec<(u32, &str, &str)> = lines.iter().map(|(a, b, c)| (*a, *b, c.as_str())).collect();
        let (mut h, dir) = history_with(&refs);
        // Line 7,777 was over the stream's rate cap, but the history has it.
        let hits = search(&mut h, SearchQuery { query: "SPAM 7777".into(), ..Default::default() });
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].text, "spam 7777");
        assert_eq!(hits[0].before.as_deref(), Some("spam 7776"));
        assert_eq!(hits[0].after.as_deref(), Some("spam 7778"));
        // Case, levels, newlines, regex.
        assert!(search(&mut h, SearchQuery { query: "SPAM 7777".into(), case: true, ..Default::default() }).is_empty());
        let hits = search(&mut h, SearchQuery { query: "needle".into(), level: Some(Value::String("errors".into())), ..Default::default() });
        assert_eq!((hits.len(), hits[0].instance, hits[0].text.as_str()), (1, 2, "boom: needle here\nstack line"));
        assert_eq!(hits[0].at, [6, 12]);
        let hits = search(&mut h, SearchQuery { query: r"^spam 1999\d$".into(), regex: true, ..Default::default() });
        assert_eq!(hits.iter().map(|h| h.text.as_str()).collect::<Vec<_>>(), (0..10).rev().map(|d| format!("spam 1999{d}")).collect::<Vec<_>>());
        // A number in the record's own fields (seq, time) is not a match.
        let hits = search(&mut h, SearchQuery { query: "\t".into(), ..Default::default() });
        assert!(hits.is_empty());
        assert!(Matcher::new(&SearchQuery { query: "(".into(), regex: true, ..Default::default() }).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn history_search_pages_newest_first_across_clients() {
        let lines: Vec<(u32, &str, String)> = (0..300).map(|i| ((i % 3) as u32 + 1, "print", format!("item {i}"))).collect();
        let refs: Vec<(u32, &str, &str)> = lines.iter().map(|(a, b, c)| (*a, *b, c.as_str())).collect();
        let (mut h, dir) = history_with(&refs);
        let mut seen = Vec::new();
        let mut before = None;
        loop {
            let q = SearchQuery { query: "item".into(), limit: Some(70), before_seq: before, ..Default::default() };
            let m = Matcher::new(&q).unwrap();
            let files = h.snapshot(None);
            let hits = search_files(&m, &files, before.unwrap_or(u64::MAX), 70);
            let p = page(hits, 70, Instant::now(), true);
            seen.extend(p.hits.iter().map(|h| h.seq));
            match p.next_before {
                Some(b) => before = Some(b),
                None => break,
            }
        }
        assert_eq!(seen, (1..=300).rev().collect::<Vec<u64>>());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn history_keeps_repeat_counts_and_context() {
        let mut lines = vec![(1u32, "print", "a"), (1, "print", "b")];
        lines.extend(std::iter::repeat_n((1u32, "print", "same"), 50));
        lines.push((1, "print", "c"));
        let (mut h, dir) = history_with(&lines);
        let hits = search(&mut h, SearchQuery { query: "same".into(), ..Default::default() });
        assert_eq!((hits.len(), hits[0].repeat), (1, 50));
        let files = h.snapshot(Some(1));
        let around = around_files(1, &files[0].1, hits[0].seq, 2, 2);
        assert_eq!(around.iter().map(|l| (l.text.as_str(), l.repeat)).collect::<Vec<_>>(), vec![("a", 1), ("b", 1), ("same", 50), ("c", 1)]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn history_is_trimmed_oldest_first() {
        let dir = temp("trim");
        let mut h = History::open(Some(dir.clone()));
        let big = "z".repeat(MAX_LINE);
        let mut seq = 1;
        // 130 MB of 4 KB lines for one client: past its 100 MB cap.
        for _ in 0..(130 * 1024 * 1024 / MAX_LINE) {
            h.record(1, &Took::New(seq), 0, "print", &big);
            seq += 1;
        }
        h.flush();
        let on_disk: u64 = fs::read_dir(&dir).unwrap().flatten().map(|e| e.metadata().unwrap().len()).sum();
        assert!(on_disk <= CLIENT_DISK_BYTES + SEGMENT_BYTES, "{on_disk}");
        assert!(on_disk >= CLIENT_DISK_BYTES - SEGMENT_BYTES, "{on_disk}");
        assert_eq!(on_disk, h.disk_bytes());
        // The newest is still there, the oldest is gone.
        let q = SearchQuery { query: "zzz".into(), limit: Some(1), ..Default::default() };
        let hits = search(&mut h, q);
        assert_eq!(hits[0].seq, seq - 1);
        let files = h.snapshot(Some(1));
        assert!(files[0].1[0].1 > 1);
        let _ = fs::remove_dir_all(dir);
    }

    /// `cargo test --release -- --ignored --nocapture search_speed`
    #[test]
    #[ignore]
    fn search_speed() {
        let dir = temp("speed");
        let mut h = History::open(Some(dir.clone()));
        let words = ["loading", "player", "remote", "fired", "humanoid", "part", "tween", "camera"];
        let mut seq = 1;
        let t = Instant::now();
        for i in 0..1_000_000u64 {
            let text = format!("[{}] {} {} changed to {} at step {i}", i % 97, words[(i % 8) as usize], words[(i / 8 % 8) as usize], i * 31 % 1000);
            h.record(1, &Took::New(seq), 1_700_000_000_000 + i, if i % 50 == 0 { "warn" } else { "print" }, &text);
            seq += 1;
        }
        h.flush();
        eprintln!("wrote 1M lines ({} MB) in {:?}", h.disk_bytes() / 1_048_576, t.elapsed());
        for (label, q) in [
            ("rare word, newest page", SearchQuery { query: "step 12345".into(), ..Default::default() }),
            ("absent word (scans everything)", SearchQuery { query: "no such text".into(), ..Default::default() }),
            ("in every record's time field only", SearchQuery { query: "17000".into(), ..Default::default() }),
            ("common word", SearchQuery { query: "camera".into(), ..Default::default() }),
            ("case-sensitive absent", SearchQuery { query: "NOPE".into(), case: true, ..Default::default() }),
            ("regex, scans everything", SearchQuery { query: r"step 99999\d$".into(), regex: true, ..Default::default() }),
            ("level filter + word", SearchQuery { query: "tween".into(), level: Some(Value::String("errors".into())), ..Default::default() }),
        ] {
            let t = Instant::now();
            let hits = search(&mut h, q);
            eprintln!("{label}: {} hits in {:?}", hits.len(), t.elapsed());
        }
        let _ = fs::remove_dir_all(dir);
    }
}
