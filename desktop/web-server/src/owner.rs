//! The owner's account vault (ROVE_WEB_OWNER_VAULT): a private rove-web that
//! serves one person (rovesource.vercel.app/play, behind its sign-in) keeps
//! every account on this machine instead of in the browser, sized for a
//! million accounts.
//!
//! Storage: SQLite (WAL) in `<dir>/vault.db`. Each cookie is sealed on its
//! own with AES-256-GCM (random nonce) under a key in `<dir>/vault.key`
//! (0600, made on first run, never logged). Labels, status and names are
//! plain columns so paging, search and filters run on indexes; a cookie is
//! only decrypted when something needs it (a launch, a check, an export),
//! so memory stays flat no matter how many accounts there are.
//!
//! Duplicates: one row per Roblox user id (when known) and per cookie (a
//! keyed hash, so the database alone doesn't reveal which cookies match).
//! Lines without a user id are matched up when a check learns it.

use crate::{util, vault::AccountView};
use aes_gcm::{
    aead::{Aead, KeyInit},
    Aes256Gcm, Nonce,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use rand::RngCore;
use rusqlite::{params, params_from_iter, types::Value as Sql, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicI64, Ordering},
        Mutex,
    },
};

type Res<T> = Result<T, String>;

/// Cookies made by the scale test carry this; they are never sent to Roblox.
pub const FAKE_MARKER: &str = "ROVE-FAKE-TEST-COOKIE";

/// Rows a page may hold, and explicit ids a selection may name.
pub const MAX_PAGE: usize = 500;
pub const MAX_IDS: usize = 200_000;

const COLS: &str = "id, user_id, name, display_name, alias, note, grp, color, favorite, ord, added_at, checked_at, status, robux";

fn db_err(e: rusqlite::Error) -> String {
    format!("Vault database: {e}")
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Filter {
    pub query: Option<String>,
    /// "valid", "expired", "unchecked", or "usable" (anything not expired).
    pub status: Option<String>,
    pub group: Option<String>,
    pub favorite: Option<bool>,
    /// "order" (default), "name", "added", "checked".
    pub sort: Option<String>,
    pub desc: Option<bool>,
}

/// Which accounts an action applies to: explicit ids, or everything that
/// matches a filter (optionally only the first N in its order), minus
/// `exclude`. The interface never has to send a million ids.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Selection {
    pub ids: Option<Vec<String>>,
    pub filter: Option<Filter>,
    pub first: Option<usize>,
    pub exclude: Option<Vec<String>>,
}

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct Patch {
    pub alias: Option<String>,
    pub note: Option<String>,
    pub group: Option<String>,
    pub color: Option<String>,
    pub favorite: Option<bool>,
}

/// One parsed import line.
#[derive(Debug, PartialEq)]
pub struct Line {
    pub user_id: Option<u64>,
    pub name: Option<String>,
    pub cookie: String,
}

/// Accepts `cookie`, `.ROBLOSECURITY=cookie`, `user:pass:cookie`,
/// `user_id:cookie`, `user_id:user:pass:cookie` and the like. A numeric field
/// before the cookie is the user id, the first other field the username;
/// anything else (passwords) is dropped, never stored.
pub fn parse_line(raw: &str) -> Option<Line> {
    let line = raw.trim().trim_start_matches('\u{feff}');
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let (prefix, cookie_part) = if let Some(i) = line.find(".ROBLOSECURITY=") {
        (&line[..i], &line[i..])
    } else if let Some(i) = line.find("_|WARNING") {
        (&line[..i], &line[i..])
    } else if let Some(i) = line.rfind(':') {
        (&line[..i + 1], &line[i + 1..])
    } else {
        ("", line)
    };
    let cookie = crate::vault::clean_cookie(cookie_part)?;
    let mut user_id = None;
    let mut name = None;
    for field in prefix.split([':', '\t', ',', ' ']).map(str::trim).filter(|f| !f.is_empty()) {
        if user_id.is_none() && field.len() <= 19 && field.bytes().all(|b| b.is_ascii_digit()) {
            user_id = field.parse::<u64>().ok().filter(|id| *id > 0);
        } else if name.is_none() && field.len() <= 32 {
            name = Some(field.to_owned());
        }
    }
    Some(Line { user_id, name, cookie })
}

fn escape_like(q: &str) -> String {
    let mut out = String::with_capacity(q.len() + 1);
    for c in q.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

fn parse_ids(ids: &[String]) -> Vec<i64> {
    ids.iter().filter_map(|s| s.trim().parse::<i64>().ok()).take(MAX_IDS).collect()
}

/// WHERE clause (and its arguments) for a filter.
fn where_sql(f: &Filter, args: &mut Vec<Sql>) -> String {
    let mut parts: Vec<String> = Vec::new();
    match f.status.as_deref().map(str::trim) {
        None | Some("") | Some("all") => {}
        Some("usable") => parts.push("status <> 'expired'".into()),
        Some(st) => {
            parts.push("status = ?".into());
            args.push(Sql::Text(st.to_owned()));
        }
    }
    if let Some(g) = &f.group {
        parts.push("grp = ?".into());
        args.push(Sql::Text(g.trim().to_owned()));
    }
    if f.favorite == Some(true) {
        parts.push("favorite = 1".into());
    }
    if let Some(q) = f.query.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
        let q = q.trim_start_matches('@');
        let like = escape_like(q);
        let mut ors = vec![
            "name LIKE ? ESCAPE '\\'".to_owned(),
            "display_name LIKE ? ESCAPE '\\'".to_owned(),
            "alias LIKE ? ESCAPE '\\'".to_owned(),
            "grp = ?".to_owned(),
        ];
        for _ in 0..3 {
            args.push(Sql::Text(like.clone()));
        }
        args.push(Sql::Text(q.to_owned()));
        if let Ok(n) = q.parse::<i64>() {
            ors.push("user_id = ?".into());
            args.push(Sql::Integer(n));
        }
        parts.push(format!("({})", ors.join(" OR ")));
    }
    if parts.is_empty() {
        "1".into()
    } else {
        parts.join(" AND ")
    }
}

fn order_sql(f: &Filter) -> String {
    let dir = if f.desc == Some(true) { "DESC" } else { "ASC" };
    match f.sort.as_deref() {
        Some("name") => format!("name {dir}, id {dir}"),
        Some("added") => format!("id {dir}"),
        Some("checked") => format!("checked_at {dir}, id {dir}"),
        _ => format!("ord {dir}, id {dir}"),
    }
}

fn row_view(r: &rusqlite::Row) -> rusqlite::Result<AccountView> {
    Ok(AccountView {
        id: r.get::<_, i64>(0)?.to_string(),
        user_id: r.get::<_, Option<i64>>(1)?.unwrap_or(0) as u64,
        name: r.get(2)?,
        display_name: r.get(3)?,
        alias: r.get(4)?,
        note: r.get(5)?,
        group: r.get(6)?,
        color: r.get(7)?,
        favorite: r.get::<_, i64>(8)? != 0,
        order: r.get(9)?,
        added_at: r.get::<_, i64>(10)? as u64,
        checked_at: r.get::<_, i64>(11)? as u64,
        status: r.get(12)?,
        robux: r.get(13)?,
    })
}

/// An account picked for a launch: its label and decrypted cookie.
pub struct Picked {
    pub id: String,
    pub label: String,
    #[allow(dead_code)]
    pub display_name: String,
    #[allow(dead_code)]
    pub status: String,
    #[allow(dead_code)]
    pub user_id: u64,
    pub cookie: String,
}

/// An upload in progress: bytes are taken in order; a resumed upload
/// continues from `received`.
#[derive(Default)]
pub struct ImportJob {
    pub received: u64,
    pub total: u64,
    carry: Vec<u8>,
    pub lines: u64,
    pub added: u64,
    pub updated: u64,
    pub duplicates: u64,
    pub invalid: u64,
    pub group: String,
    pub done: bool,
}

impl ImportJob {
    pub fn progress(&self, id: &str) -> Value {
        json!({"job": id, "received": self.received, "total": self.total, "lines": self.lines, "added": self.added,
            "updated": self.updated, "duplicates": self.duplicates, "invalid": self.invalid, "done": self.done})
    }
}

/// What a check found for one account.
pub enum CheckOutcome {
    Valid { user_id: u64, name: String, display_name: String, robux: Option<i64> },
    Expired,
    /// Leave it as it was (network trouble, or a test cookie never sent).
    Skipped,
}

pub struct OwnerVault {
    dir: PathBuf,
    write: Mutex<Connection>,
    read: Mutex<Connection>,
    cipher: Aes256Gcm,
    hkey: [u8; 32],
    next_ord: AtomicI64,
    stats: Mutex<Option<Value>>,
    pub imports: Mutex<HashMap<String, ImportJob>>,
    pub check: crate::owner_check::CheckState,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS accounts(
  id INTEGER PRIMARY KEY,
  user_id INTEGER,
  name TEXT NOT NULL DEFAULT '' COLLATE NOCASE,
  display_name TEXT NOT NULL DEFAULT '' COLLATE NOCASE,
  alias TEXT NOT NULL DEFAULT '' COLLATE NOCASE,
  note TEXT NOT NULL DEFAULT '',
  grp TEXT NOT NULL DEFAULT '',
  color TEXT NOT NULL DEFAULT '',
  favorite INTEGER NOT NULL DEFAULT 0,
  ord INTEGER NOT NULL,
  added_at INTEGER NOT NULL,
  checked_at INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL DEFAULT 'unchecked',
  robux INTEGER,
  chash BLOB NOT NULL,
  cookie BLOB NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS acc_user ON accounts(user_id) WHERE user_id IS NOT NULL;
CREATE UNIQUE INDEX IF NOT EXISTS acc_chash ON accounts(chash);
CREATE INDEX IF NOT EXISTS acc_ord ON accounts(ord);
CREATE INDEX IF NOT EXISTS acc_name ON accounts(name);
CREATE INDEX IF NOT EXISTS acc_display ON accounts(display_name);
CREATE INDEX IF NOT EXISTS acc_alias ON accounts(alias);
CREATE INDEX IF NOT EXISTS acc_grp ON accounts(grp, ord);
CREATE INDEX IF NOT EXISTS acc_status ON accounts(status, ord);
CREATE INDEX IF NOT EXISTS acc_fav ON accounts(favorite, ord);
CREATE INDEX IF NOT EXISTS acc_checked ON accounts(checked_at);
CREATE TABLE IF NOT EXISTS check_queue(id INTEGER PRIMARY KEY);
CREATE TABLE IF NOT EXISTS meta(k TEXT PRIMARY KEY, v TEXT);
";

fn open_conn(path: &Path) -> Res<Connection> {
    let conn = Connection::open(path).map_err(db_err)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA temp_store=MEMORY;
         PRAGMA cache_size=-16384; PRAGMA busy_timeout=10000;",
    )
    .map_err(db_err)?;
    Ok(conn)
}

fn protect(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
}

/// The vault key: 32 random bytes, base64, in an owner-only file.
fn load_key(path: &Path) -> Res<[u8; 32]> {
    if let Ok(text) = fs::read_to_string(path) {
        let bytes = B64.decode(text.trim()).map_err(|_| "The owner vault key file is damaged".to_owned())?;
        protect(path);
        return bytes.try_into().map_err(|_| "The owner vault key file is damaged".to_owned());
    }
    let mut key = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut key);
    util::write_private_atomic(path, B64.encode(key).as_bytes())?;
    Ok(key)
}

impl OwnerVault {
    pub fn open(dir: &Path) -> Res<Self> {
        let dir = util::private_dir(dir)?;
        let key = load_key(&dir.join("vault.key"))?;
        let cipher = Aes256Gcm::new_from_slice(&key).map_err(|e| e.to_string())?;
        let hkey: [u8; 32] = {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(b"rove-owner-vault-cookie-hash:");
            h.update(key);
            h.finalize().into()
        };
        let path = dir.join("vault.db");
        let write = open_conn(&path)?;
        write.execute_batch(SCHEMA).map_err(db_err)?;
        let read = open_conn(&path)?;
        for f in ["vault.db", "vault.db-wal", "vault.db-shm"] {
            protect(&dir.join(f));
        }
        let max_ord: i64 = write.query_row("SELECT coalesce(max(ord), 0) FROM accounts", [], |r| r.get(0)).map_err(db_err)?;
        Ok(Self {
            dir,
            write: Mutex::new(write),
            read: Mutex::new(read),
            cipher,
            hkey,
            next_ord: AtomicI64::new(max_ord + 1),
            stats: Mutex::new(None),
            imports: Mutex::new(HashMap::new()),
            check: Default::default(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    // ----- crypto -----

    pub fn seal(&self, cookie: &str) -> Res<Vec<u8>> {
        let mut nonce = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let sealed = self
            .cipher
            .encrypt(Nonce::from_slice(&nonce), cookie.as_bytes())
            .map_err(|_| "Could not encrypt a cookie".to_owned())?;
        let mut out = Vec::with_capacity(12 + sealed.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&sealed);
        Ok(out)
    }

    pub fn open_cookie(&self, blob: &[u8]) -> Res<String> {
        if blob.len() < 12 + 16 {
            return Err("A saved cookie is damaged".into());
        }
        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(&blob[..12]), &blob[12..])
            .map_err(|_| "A saved cookie could not be decrypted with this vault's key".to_owned())?;
        String::from_utf8(plain).map_err(|_| "A saved cookie is damaged".into())
    }

    pub fn cookie_hash(&self, cookie: &str) -> Vec<u8> {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(self.hkey);
        h.update(cookie.as_bytes());
        h.finalize()[..16].to_vec()
    }

    // ----- reads -----

    fn invalidate(&self) {
        *self.stats.lock().unwrap() = None;
    }

    /// Totals for the header and filter chips (cached until something changes).
    pub fn stats(&self) -> Res<Value> {
        if let Some(v) = self.stats.lock().unwrap().clone() {
            return Ok(v);
        }
        let conn = self.read.lock().unwrap();
        let mut by_status: HashMap<String, i64> = HashMap::new();
        let mut st = conn.prepare_cached("SELECT status, count(*) FROM accounts GROUP BY status").map_err(db_err)?;
        for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).map_err(db_err)? {
            let (k, v) = row.map_err(db_err)?;
            by_status.insert(k, v);
        }
        let favorites: i64 = conn.query_row("SELECT count(*) FROM accounts WHERE favorite = 1", [], |r| r.get(0)).map_err(db_err)?;
        let mut groups = Vec::new();
        let mut st = conn
            .prepare_cached("SELECT grp, count(*) FROM accounts WHERE grp <> '' GROUP BY grp ORDER BY 2 DESC LIMIT 200")
            .map_err(db_err)?;
        for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))).map_err(db_err)? {
            let (name, count) = row.map_err(db_err)?;
            groups.push(json!({"name": name, "count": count}));
        }
        let queued: i64 = conn.query_row("SELECT count(*) FROM check_queue", [], |r| r.get(0)).map_err(db_err)?;
        let total: i64 = by_status.values().sum();
        let v = json!({
            "total": total,
            "valid": by_status.get("valid").copied().unwrap_or(0),
            "expired": by_status.get("expired").copied().unwrap_or(0),
            "unchecked": by_status.get("unchecked").copied().unwrap_or(0),
            "favorites": favorites,
            "groups": groups,
            "check_queued": queued,
        });
        *self.stats.lock().unwrap() = Some(v.clone());
        Ok(v)
    }

    pub fn total(&self) -> Res<i64> {
        Ok(self.stats()?["total"].as_i64().unwrap_or(0))
    }

    /// Matching accounts, counted.
    pub fn count(&self, f: &Filter) -> Res<i64> {
        let mut args = Vec::new();
        let w = where_sql(f, &mut args);
        if w == "1" {
            return self.total();
        }
        // One plain filter (a status chip, favorites, a group): the cached
        // totals answer without scanning an index of a million rows.
        let plain_query = f.query.as_deref().map_or(true, |q| q.trim().is_empty());
        let status = f.status.as_deref().map(str::trim).filter(|s| !s.is_empty() && *s != "all");
        if plain_query {
            let stats = self.stats()?;
            let n = |k: &str| stats[k].as_i64().unwrap_or(0);
            match (status, f.group.as_deref(), f.favorite == Some(true)) {
                (Some("usable"), None, false) => return Ok(n("total") - n("expired")),
                (Some(st @ ("valid" | "expired" | "unchecked")), None, false) => return Ok(n(st)),
                (None, None, true) => return Ok(n("favorites")),
                (None, Some(g), false) => {
                    let g = g.trim();
                    if let Some(row) = stats["groups"].as_array().into_iter().flatten().find(|r| r["name"] == g) {
                        return Ok(row["count"].as_i64().unwrap_or(0));
                    }
                }
                _ => {}
            }
        }
        let conn = self.read.lock().unwrap();
        conn.query_row(&format!("SELECT count(*) FROM accounts WHERE {w}"), params_from_iter(args), |r| r.get(0)).map_err(db_err)
    }

    /// One page of accounts (no cookies) and how many match in all.
    pub fn page(&self, f: &Filter, offset: usize, limit: usize) -> Res<(i64, Vec<AccountView>)> {
        let total = self.count(f)?;
        let mut args = Vec::new();
        let w = where_sql(f, &mut args);
        args.push(Sql::Integer(limit.clamp(1, MAX_PAGE) as i64));
        args.push(Sql::Integer(offset as i64));
        let sql = format!("SELECT {COLS} FROM accounts WHERE {w} ORDER BY {} LIMIT ? OFFSET ?", order_sql(f));
        let conn = self.read.lock().unwrap();
        let mut st = conn.prepare_cached(&sql).map_err(db_err)?;
        let rows = st.query_map(params_from_iter(args), row_view).map_err(db_err)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
        Ok((total, rows))
    }

    /// Specific accounts by id (no cookies).
    pub fn views_by_ids(&self, ids: &[String]) -> Res<Vec<AccountView>> {
        let ids = parse_ids(ids);
        let conn = self.read.lock().unwrap();
        let mut out = Vec::new();
        for chunk in ids.chunks(500) {
            let marks = vec!["?"; chunk.len()].join(",");
            let mut st = conn.prepare(&format!("SELECT {COLS} FROM accounts WHERE id IN ({marks})")).map_err(db_err)?;
            out.extend(st.query_map(params_from_iter(chunk.iter()), row_view).map_err(db_err)?.filter_map(Result::ok));
        }
        Ok(out)
    }

    /// SQL for a selection, on the writer connection (explicit ids go into
    /// temporary tables there).
    fn selection_sql(conn: &Connection, sel: &Selection, args: &mut Vec<Sql>) -> Res<String> {
        let mut parts = Vec::new();
        if let Some(ids) = &sel.ids {
            conn.execute_batch("CREATE TEMP TABLE IF NOT EXISTS pick(id INTEGER PRIMARY KEY); DELETE FROM temp.pick;").map_err(db_err)?;
            let mut st = conn.prepare_cached("INSERT OR IGNORE INTO temp.pick(id) VALUES (?)").map_err(db_err)?;
            for id in parse_ids(ids) {
                st.execute([id]).map_err(db_err)?;
            }
            parts.push("id IN (SELECT id FROM temp.pick)".to_owned());
        } else {
            let f = sel.filter.clone().unwrap_or_default();
            let w = where_sql(&f, args);
            match sel.first {
                Some(n) => {
                    parts.push(format!("id IN (SELECT id FROM accounts WHERE {w} ORDER BY {} LIMIT {})", order_sql(&f), n.min(i64::MAX as usize)));
                }
                None => parts.push(w),
            }
        }
        if let Some(ex) = sel.exclude.as_ref().filter(|e| !e.is_empty()) {
            conn.execute_batch("CREATE TEMP TABLE IF NOT EXISTS skip(id INTEGER PRIMARY KEY); DELETE FROM temp.skip;").map_err(db_err)?;
            let mut st = conn.prepare_cached("INSERT OR IGNORE INTO temp.skip(id) VALUES (?)").map_err(db_err)?;
            for id in parse_ids(ex) {
                st.execute([id]).map_err(db_err)?;
            }
            parts.push("id NOT IN (SELECT id FROM temp.skip)".to_owned());
        }
        Ok(parts.join(" AND "))
    }

    /// How many accounts a selection covers.
    pub fn selection_count(&self, sel: &Selection) -> Res<i64> {
        let conn = self.write.lock().unwrap();
        let mut args = Vec::new();
        let w = Self::selection_sql(&conn, sel, &mut args)?;
        conn.query_row(&format!("SELECT count(*) FROM accounts WHERE {w}"), params_from_iter(args), |r| r.get(0)).map_err(db_err)
    }

    /// Up to `cap` accounts of a selection that can still sign in, in list
    /// order, with their cookies (for a launch).
    pub fn pick_for_launch(&self, sel: &Selection, cap: usize) -> Res<Vec<Picked>> {
        let conn = self.write.lock().unwrap();
        let mut args = Vec::new();
        let w = Self::selection_sql(&conn, sel, &mut args)?;
        let order = sel.filter.as_ref().map(order_sql).unwrap_or_else(|| "ord, id".into());
        args.push(Sql::Integer(cap as i64));
        let sql = format!(
            "SELECT id, user_id, name, display_name, alias, status, cookie FROM accounts WHERE {w} AND status <> 'expired' ORDER BY {order} LIMIT ?"
        );
        let mut st = conn.prepare(&sql).map_err(db_err)?;
        let rows = st
            .query_map(params_from_iter(args), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Vec<u8>>(6)?,
                ))
            })
            .map_err(db_err)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db_err)?;
        drop(st);
        drop(conn);
        rows.into_iter()
            .map(|(id, uid, name, display, alias, status, blob)| {
                let label = [alias, display.clone(), name.clone()].into_iter().find(|s| !s.is_empty()).unwrap_or_else(|| format!("account {id}"));
                Ok(Picked {
                    id: id.to_string(),
                    label,
                    display_name: if display.is_empty() { name } else { display },
                    status,
                    user_id: uid.unwrap_or(0) as u64,
                    cookie: self.open_cookie(&blob)?,
                })
            })
            .collect()
    }

    /// One account's user id and cookie (calls made as that account).
    pub fn cookie_of(&self, id: &str) -> Res<(u64, String, String, String)> {
        let id: i64 = id.parse().map_err(|_| "That account is gone".to_owned())?;
        let conn = self.read.lock().unwrap();
        let (uid, display, status, blob): (Option<i64>, String, String, Vec<u8>) = conn
            .query_row("SELECT user_id, CASE WHEN display_name <> '' THEN display_name ELSE name END, status, cookie FROM accounts WHERE id = ?", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()
            .map_err(db_err)?
            .ok_or("That account is gone")?;
        drop(conn);
        Ok((uid.unwrap_or(0) as u64, display, status, self.open_cookie(&blob)?))
    }

    /// Any account Roblox accepted last time (for presence lookups).
    pub fn any_valid_cookie(&self, among: Option<&[String]>) -> Option<String> {
        let blob: Option<Vec<u8>> = {
            let conn = self.read.lock().unwrap();
            let from_page = among.and_then(|ids| {
                let ids = parse_ids(ids);
                if ids.is_empty() {
                    return None;
                }
                let marks = vec!["?"; ids.len().min(500)].join(",");
                conn.query_row(
                    &format!("SELECT cookie FROM accounts WHERE status = 'valid' AND id IN ({marks}) LIMIT 1"),
                    params_from_iter(ids.iter().take(500)),
                    |r| r.get(0),
                )
                .ok()
            });
            from_page.or_else(|| conn.query_row("SELECT cookie FROM accounts WHERE status = 'valid' LIMIT 1", [], |r| r.get(0)).ok())
        };
        blob.and_then(|b| self.open_cookie(&b).ok())
    }

    // ----- writes -----

    /// One account checked with Roblox when it was added (the paste box).
    pub fn upsert_checked(&self, cookie: &str, user_id: u64, name: &str, display: &str, robux: Option<i64>, group: &str) -> Res<(String, bool)> {
        let sealed = self.seal(cookie)?;
        let chash = self.cookie_hash(cookie);
        let now = util::now_ms() as i64;
        let mut conn = self.write.lock().unwrap();
        let tx = conn.transaction().map_err(db_err)?;
        // Another row with this cookie but no user id yet: fold it in.
        tx.execute("DELETE FROM accounts WHERE chash = ? AND (user_id IS NULL OR user_id <> ?)", params![chash, user_id as i64]).map_err(db_err)?;
        let existing: Option<i64> = tx.query_row("SELECT id FROM accounts WHERE user_id = ?", [user_id as i64], |r| r.get(0)).optional().map_err(db_err)?;
        let (id, updated) = match existing {
            Some(id) => {
                tx.execute(
                    "UPDATE accounts SET cookie=?, chash=?, name=?, display_name=?, status='valid', checked_at=?, robux=coalesce(?, robux) WHERE id=?",
                    params![sealed, chash, name, display, now, robux, id],
                )
                .map_err(db_err)?;
                (id, true)
            }
            None => {
                let ord = self.next_ord.fetch_add(1, Ordering::Relaxed);
                tx.execute(
                    "INSERT INTO accounts(user_id, name, display_name, grp, ord, added_at, checked_at, status, robux, chash, cookie)
                     VALUES (?, ?, ?, ?, ?, ?, ?, 'valid', ?, ?, ?)",
                    params![user_id as i64, name, display, group, ord, now, now, robux, chash, sealed],
                )
                .map_err(db_err)?;
                (tx.last_insert_rowid(), false)
            }
        };
        tx.commit().map_err(db_err)?;
        drop(conn);
        self.invalidate();
        Ok((id.to_string(), updated))
    }

    /// Imports parsed lines in one transaction. Returns (added, updated, duplicates).
    pub fn import_lines(&self, lines: &[Line], group: &str, labels: Option<&Value>) -> Res<(u64, u64, u64)> {
        let now = util::now_ms() as i64;
        // Encrypt outside the database lock.
        let sealed: Vec<(Vec<u8>, Vec<u8>)> = lines
            .iter()
            .map(|l| Ok((self.cookie_hash(&l.cookie), self.seal(&l.cookie)?)))
            .collect::<Res<_>>()?;
        let (mut added, mut updated, mut dupes) = (0, 0, 0);
        let mut conn = self.write.lock().unwrap();
        let tx = conn.transaction().map_err(db_err)?;
        {
            let mut by_hash = tx.prepare_cached("SELECT id, user_id FROM accounts WHERE chash = ?").map_err(db_err)?;
            let mut by_user = tx.prepare_cached("SELECT id FROM accounts WHERE user_id = ?").map_err(db_err)?;
            let mut set_user = tx.prepare_cached("UPDATE accounts SET user_id = ?, name = CASE WHEN name = '' THEN ? ELSE name END WHERE id = ?").map_err(db_err)?;
            let mut replace = tx
                .prepare_cached("UPDATE accounts SET cookie = ?, chash = ?, status = 'unchecked', name = CASE WHEN ? <> '' THEN ? ELSE name END WHERE id = ?")
                .map_err(db_err)?;
            let mut insert = tx
                .prepare_cached(
                    "INSERT INTO accounts(user_id, name, alias, note, grp, color, favorite, ord, added_at, status, chash, cookie)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 'unchecked', ?, ?)",
                )
                .map_err(db_err)?;
            for (line, (chash, sealed)) in lines.iter().zip(sealed) {
                let name = line.name.clone().unwrap_or_default();
                let uid = line.user_id.map(|u| u as i64);
                if let Some((id, known)) = by_hash.query_row([&chash], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))).optional().map_err(db_err)? {
                    // Same cookie again; learn its user id if this line has one.
                    if let (None, Some(uid)) = (known, uid) {
                        let taken = by_user.query_row([uid], |r| r.get::<_, i64>(0)).optional().map_err(db_err)?;
                        if taken.is_none() {
                            set_user.execute(params![uid, name, id]).map_err(db_err)?;
                        }
                    }
                    dupes += 1;
                    continue;
                }
                if let Some(uid) = uid {
                    if let Some(id) = by_user.query_row([uid], |r| r.get::<_, i64>(0)).optional().map_err(db_err)? {
                        // Same account, newer cookie: keep the newest.
                        replace.execute(params![sealed, chash, name, name, id]).map_err(db_err)?;
                        updated += 1;
                        continue;
                    }
                }
                let label = uid.and_then(|u| labels.and_then(|l| l.get(u.to_string())));
                let text = |k: &str| label.and_then(|l| l.get(k)).and_then(Value::as_str).unwrap_or("").to_owned();
                let grp = if group.is_empty() { text("group") } else { group.to_owned() };
                let fav = label.and_then(|l| l.get("favorite")).and_then(Value::as_bool).unwrap_or(false);
                let ord = self.next_ord.fetch_add(1, Ordering::Relaxed);
                insert
                    .execute(params![uid, name, text("alias"), text("note"), grp, text("color"), fav as i64, ord, now, chash, sealed])
                    .map_err(db_err)?;
                added += 1;
            }
        }
        tx.commit().map_err(db_err)?;
        drop(conn);
        if added + updated > 0 {
            self.invalidate();
        }
        Ok((added, updated, dupes))
    }

    /// Feeds one uploaded chunk into an import job. `offset` must be where
    /// the job left off (so a retried chunk is never applied twice).
    pub fn import_chunk(&self, job_id: &str, offset: u64, total: u64, last: bool, group: &str, bytes: &[u8], labels: Option<&Value>) -> Res<Value> {
        let (mut data, group) = {
            let mut jobs = self.imports.lock().unwrap();
            if offset == 0 && !jobs.contains_key(job_id) {
                if jobs.len() > 16 {
                    jobs.retain(|_, j| !j.done);
                }
                jobs.insert(job_id.to_owned(), ImportJob { total, group: group.trim().chars().take(32).collect(), ..Default::default() });
            }
            let job = jobs.get_mut(job_id).ok_or("That upload has expired; start it again")?;
            if job.done {
                return Ok(job.progress(job_id));
            }
            if offset != job.received {
                // Out of step (a retry after a lost reply): say where to resume.
                let mut p = job.progress(job_id);
                p["resume_at"] = json!(job.received);
                return Ok(p);
            }
            job.received += bytes.len() as u64;
            let mut data = std::mem::take(&mut job.carry);
            data.extend_from_slice(bytes);
            (data, job.group.clone())
        };
        // Keep an unfinished last line for the next chunk.
        let cut = if last { data.len() } else { data.iter().rposition(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0) };
        let carry = data.split_off(cut);
        if carry.len() > 64 * 1024 {
            return Err("A line in that file is far too long to be a cookie".into());
        }
        let text = String::from_utf8_lossy(&data);
        let mut lines = Vec::new();
        let (mut count, mut invalid) = (0u64, 0u64);
        for raw in text.split('\n') {
            if raw.trim().is_empty() || raw.trim_start().starts_with('#') {
                continue;
            }
            count += 1;
            match parse_line(raw) {
                Some(l) => lines.push(l),
                None => invalid += 1,
            }
        }
        let (added, updated, dupes) = if lines.is_empty() { (0, 0, 0) } else { self.import_lines(&lines, &group, labels)? };
        let mut jobs = self.imports.lock().unwrap();
        let job = jobs.get_mut(job_id).ok_or("That upload has expired; start it again")?;
        job.carry = carry;
        job.lines += count;
        job.invalid += invalid;
        job.added += added;
        job.updated += updated;
        job.duplicates += dupes;
        job.done = last;
        Ok(job.progress(job_id))
    }

    /// Applies a label change to a selection; returns how many changed.
    pub fn update(&self, sel: &Selection, patch: &Patch) -> Res<usize> {
        let mut sets = Vec::new();
        let mut vals: Vec<Sql> = Vec::new();
        let mut text = |col: &str, v: &Option<String>, max: usize| {
            if let Some(v) = v {
                sets.push(format!("{col} = ?"));
                vals.push(Sql::Text(v.trim().chars().take(max).collect()));
            }
        };
        text("alias", &patch.alias, 40);
        text("note", &patch.note, 500);
        text("grp", &patch.group, 32);
        text("color", &patch.color, 16);
        if let Some(f) = patch.favorite {
            sets.push("favorite = ?".into());
            vals.push(Sql::Integer(f as i64));
        }
        if sets.is_empty() {
            return Ok(0);
        }
        let conn = self.write.lock().unwrap();
        let mut args = Vec::new();
        let w = Self::selection_sql(&conn, sel, &mut args)?;
        vals.extend(args);
        let n = conn.execute(&format!("UPDATE accounts SET {} WHERE {w}", sets.join(", ")), params_from_iter(vals)).map_err(db_err)?;
        drop(conn);
        self.invalidate();
        Ok(n)
    }

    pub fn remove(&self, sel: &Selection) -> Res<usize> {
        let mut conn = self.write.lock().unwrap();
        let mut args = Vec::new();
        let w = Self::selection_sql(&conn, sel, &mut args)?;
        let tx = conn.transaction().map_err(db_err)?;
        let n = tx.execute(&format!("DELETE FROM accounts WHERE {w}"), params_from_iter(args)).map_err(db_err)?;
        tx.execute("DELETE FROM check_queue WHERE id NOT IN (SELECT id FROM accounts)", []).map_err(db_err)?;
        tx.commit().map_err(db_err)?;
        drop(conn);
        self.invalidate();
        Ok(n)
    }

    /// Gives `ids` the same order slots they already use, in the new order.
    pub fn reorder(&self, ids: &[String]) -> Res<()> {
        let ids = parse_ids(ids);
        let mut conn = self.write.lock().unwrap();
        let tx = conn.transaction().map_err(db_err)?;
        let mut slots = Vec::new();
        for id in &ids {
            if let Some(o) = tx.query_row("SELECT ord FROM accounts WHERE id = ?", [id], |r| r.get::<_, i64>(0)).optional().map_err(db_err)? {
                slots.push((*id, o));
            }
        }
        let mut ords: Vec<i64> = slots.iter().map(|s| s.1).collect();
        ords.sort_unstable();
        for ((id, _), ord) in slots.iter().zip(ords) {
            tx.execute("UPDATE accounts SET ord = ? WHERE id = ?", params![ord, id]).map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        Ok(())
    }

    // ----- checks -----

    /// Queues a selection for checking; returns how many are queued in all.
    pub fn queue_checks(&self, sel: &Selection) -> Res<i64> {
        let conn = self.write.lock().unwrap();
        let mut args = Vec::new();
        let w = Self::selection_sql(&conn, sel, &mut args)?;
        conn.execute(&format!("INSERT OR IGNORE INTO check_queue(id) SELECT id FROM accounts WHERE {w}"), params_from_iter(args)).map_err(db_err)?;
        let n = conn.query_row("SELECT count(*) FROM check_queue", [], |r| r.get(0)).map_err(db_err)?;
        drop(conn);
        self.invalidate();
        Ok(n)
    }

    pub fn queued(&self) -> Res<i64> {
        self.read.lock().unwrap().query_row("SELECT count(*) FROM check_queue", [], |r| r.get(0)).map_err(db_err)
    }

    pub fn clear_queue(&self) -> Res<()> {
        self.write.lock().unwrap().execute("DELETE FROM check_queue", []).map_err(db_err)?;
        self.invalidate();
        Ok(())
    }

    /// The next accounts waiting for a check, with their cookies.
    pub fn next_checks(&self, n: usize) -> Res<Vec<(i64, String)>> {
        let rows: Vec<(i64, Option<Vec<u8>>)> = {
            let conn = self.read.lock().unwrap();
            let mut st = conn
                .prepare_cached("SELECT q.id, a.cookie FROM check_queue q LEFT JOIN accounts a ON a.id = q.id ORDER BY q.id LIMIT ?")
                .map_err(db_err)?;
            let rows = st.query_map([n as i64], |r| Ok((r.get(0)?, r.get(1)?))).map_err(db_err)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db_err)?;
            rows
        };
        let mut out = Vec::new();
        for (id, blob) in rows {
            match blob.map(|b| self.open_cookie(&b)) {
                Some(Ok(cookie)) => out.push((id, cookie)),
                // Removed meanwhile, or unreadable: drop it from the queue.
                _ => {
                    self.write.lock().unwrap().execute("DELETE FROM check_queue WHERE id = ?", [id]).map_err(db_err)?;
                }
            }
        }
        Ok(out)
    }

    /// Records check results; ids in `retry` stay queued.
    pub fn finish_checks(&self, results: &[(i64, CheckOutcome)]) -> Res<()> {
        let now = util::now_ms() as i64;
        let mut conn = self.write.lock().unwrap();
        let tx = conn.transaction().map_err(db_err)?;
        for (id, outcome) in results {
            match outcome {
                CheckOutcome::Valid { user_id, name, display_name, robux } => {
                    let uid = *user_id as i64;
                    let other: Option<i64> =
                        tx.query_row("SELECT id FROM accounts WHERE user_id = ? AND id <> ?", params![uid, id], |r| r.get(0)).optional().map_err(db_err)?;
                    if let Some(other) = other {
                        // The same Roblox account twice (lines without a user
                        // id): keep the older row and its labels, with this
                        // working cookie.
                        let moved: Option<(Vec<u8>, Vec<u8>)> =
                            tx.query_row("SELECT cookie, chash FROM accounts WHERE id = ?", [id], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(db_err)?;
                        tx.execute("DELETE FROM accounts WHERE id = ?", [id]).map_err(db_err)?;
                        if let Some((cookie, chash)) = moved {
                            tx.execute(
                                "UPDATE accounts SET cookie = ?, chash = ?, name = ?, display_name = ?, status = 'valid', checked_at = ?, robux = coalesce(?, robux) WHERE id = ?",
                                params![cookie, chash, name, display_name, now, robux, other],
                            )
                            .map_err(db_err)?;
                        }
                    } else {
                        tx.execute(
                            "UPDATE accounts SET user_id = ?, name = ?, display_name = ?, status = 'valid', checked_at = ?, robux = coalesce(?, robux) WHERE id = ?",
                            params![uid, name, display_name, now, robux, id],
                        )
                        .map_err(db_err)?;
                    }
                }
                CheckOutcome::Expired => {
                    tx.execute("UPDATE accounts SET status = 'expired', checked_at = ? WHERE id = ?", params![now, id]).map_err(db_err)?;
                }
                CheckOutcome::Skipped => {}
            }
            tx.execute("DELETE FROM check_queue WHERE id = ?", [id]).map_err(db_err)?;
        }
        tx.commit().map_err(db_err)?;
        drop(conn);
        self.invalidate();
        Ok(())
    }

    // ----- export -----

    /// Rows after `after_id`, as `user_id:username:cookie` lines.
    pub fn export_batch(&self, after_id: i64, n: usize) -> Res<(i64, String)> {
        let rows: Vec<(i64, Option<i64>, String, Vec<u8>)> = {
            let conn = self.read.lock().unwrap();
            let mut st = conn.prepare_cached("SELECT id, user_id, name, cookie FROM accounts WHERE id > ? ORDER BY id LIMIT ?").map_err(db_err)?;
            let rows = st
                .query_map(params![after_id, n as i64], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .map_err(db_err)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db_err)?;
            rows
        };
        let mut out = String::new();
        let mut last = after_id;
        for (id, uid, name, blob) in rows {
            last = id;
            let Ok(cookie) = self.open_cookie(&blob) else { continue };
            let name: String = name.chars().filter(|c| !matches!(c, ':' | '\n' | '\r')).collect();
            out.push_str(&format!("{}:{}:{}\n", uid.map(|u| u.to_string()).unwrap_or_default(), name, cookie));
        }
        Ok((last, out))
    }

    /// For the scale test and checks of the database file itself.
    #[allow(dead_code)]
    pub fn raw_cookie_blob(&self, id: i64) -> Option<Vec<u8>> {
        self.read.lock().unwrap().query_row("SELECT cookie FROM accounts WHERE id = ?", [id], |r| r.get(0)).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie(n: u64) -> String {
        format!("_|WARNING:-DO-NOT-SHARE-THIS.--{FAKE_MARKER}-{n:0>12}-{}", "Q".repeat(120))
    }

    fn temp() -> (PathBuf, OwnerVault) {
        let dir = std::env::temp_dir().join(format!("rove-owner-test-{}", uuid::Uuid::new_v4().simple()));
        let v = OwnerVault::open(&dir).unwrap();
        (dir, v)
    }

    #[test]
    fn parses_line_shapes() {
        let c = cookie(1);
        assert_eq!(parse_line(&c).unwrap(), Line { user_id: None, name: None, cookie: c.clone() });
        assert_eq!(parse_line(&format!("bob:hunter2:{c}")).unwrap(), Line { user_id: None, name: Some("bob".into()), cookie: c.clone() });
        assert_eq!(parse_line(&format!("12345:{c}")).unwrap(), Line { user_id: Some(12345), name: None, cookie: c.clone() });
        assert_eq!(parse_line(&format!("12345:bob:pw:{c}\r")).unwrap(), Line { user_id: Some(12345), name: Some("bob".into()), cookie: c.clone() });
        assert_eq!(parse_line(&format!("bob:pw:.ROBLOSECURITY={c}; path=/")).unwrap().cookie, c);
        // A cookie without the warning prefix after user:pass.
        let plain = "A".repeat(150);
        assert_eq!(parse_line(&format!("bob:pw:{plain}")).unwrap(), Line { user_id: None, name: Some("bob".into()), cookie: plain });
        assert!(parse_line("# comment").is_none());
        assert!(parse_line("bob:pw:short").is_none());
        assert!(parse_line("").is_none());
    }

    #[test]
    fn cookies_are_encrypted_at_rest() {
        let (dir, v) = temp();
        let c = cookie(7);
        v.import_lines(&[Line { user_id: Some(7), name: Some("seven".into()), cookie: c.clone() }], "", None).unwrap();
        let blob = v.raw_cookie_blob(1).unwrap();
        assert!(!blob.windows(20).any(|w| c.as_bytes().windows(20).any(|x| x == w)), "plaintext in the blob");
        assert_eq!(v.open_cookie(&blob).unwrap(), c);
        // Nonces differ: the same cookie seals differently each time.
        assert_ne!(v.seal(&c).unwrap(), v.seal(&c).unwrap());
        // Tampering is caught.
        let mut bad = blob.clone();
        *bad.last_mut().unwrap() ^= 1;
        assert!(v.open_cookie(&bad).is_err());
        // The database file never holds the cookie text.
        drop(v);
        let db = fs::read(dir.join("vault.db")).unwrap();
        let wal = fs::read(dir.join("vault.db-wal")).unwrap_or_default();
        let needle = &c.as_bytes()[40..80];
        assert!(!db.windows(needle.len()).any(|w| w == needle));
        assert!(!wal.windows(needle.len()).any(|w| w == needle));
        // The key file is owner-only, and reopening uses the same key.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(dir.join("vault.key")).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let v = OwnerVault::open(&dir).unwrap();
        assert_eq!(v.cookie_of("1").unwrap().3, c);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dedupes_by_user_id_and_cookie() {
        let (dir, v) = temp();
        let lines = vec![
            Line { user_id: Some(1), name: Some("a".into()), cookie: cookie(1) },
            Line { user_id: Some(1), name: Some("a".into()), cookie: cookie(1) }, // exact repeat
            Line { user_id: Some(1), name: Some("a".into()), cookie: cookie(100) }, // newer cookie, same user
            Line { user_id: None, name: None, cookie: cookie(2) },
            Line { user_id: None, name: None, cookie: cookie(2) },
            Line { user_id: Some(2), name: Some("b".into()), cookie: cookie(2) }, // learns the user id
        ];
        let (added, updated, dupes) = v.import_lines(&lines, "g", None).unwrap();
        assert_eq!((added, updated, dupes), (2, 1, 3));
        assert_eq!(v.total().unwrap(), 2);
        assert_eq!(v.cookie_of("1").unwrap().3, cookie(100));
        let (_, rows) = v.page(&Filter::default(), 0, 10).unwrap();
        assert_eq!(rows[1].user_id, 2);
        assert_eq!(rows[1].name, "b");
        // A check that finds two rows are one Roblox account merges them.
        v.import_lines(&[Line { user_id: None, name: None, cookie: cookie(3) }], "", None).unwrap();
        assert_eq!(v.total().unwrap(), 3);
        v.finish_checks(&[(3, CheckOutcome::Valid { user_id: 1, name: "a".into(), display_name: "A".into(), robux: None })]).unwrap();
        assert_eq!(v.total().unwrap(), 2);
        assert_eq!(v.cookie_of("1").unwrap().3, cookie(3));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn pages_filters_and_selections() {
        let (dir, v) = temp();
        let lines: Vec<Line> = (1..=1000).map(|n| Line { user_id: Some(n), name: Some(format!("user{n:04}")), cookie: cookie(n) }).collect();
        v.import_lines(&lines, "", None).unwrap();
        let all = Filter::default();
        let (total, rows) = v.page(&all, 990, 50).unwrap();
        assert_eq!((total, rows.len()), (1000, 10));
        assert_eq!(rows[0].name, "user0991");
        // Search: name prefix (any case), user id, group.
        let q = |s: &str| Filter { query: Some(s.into()), ..Default::default() };
        assert_eq!(v.count(&q("USER00")).unwrap(), 99);
        assert_eq!(v.count(&q("@user0005")).unwrap(), 1);
        assert_eq!(v.page(&q("777"), 0, 5).unwrap().1[0].user_id, 777);
        assert_eq!(v.count(&q("50%")).unwrap(), 0, "wildcards are literal");
        // Bulk edits by filter + first N.
        let first = Selection { filter: Some(all.clone()), first: Some(100), ..Default::default() };
        assert_eq!(v.update(&first, &Patch { group: Some("alts".into()), ..Default::default() }).unwrap(), 100);
        let alts = Filter { group: Some("alts".into()), ..Default::default() };
        assert_eq!(v.count(&alts).unwrap(), 100);
        assert_eq!(v.page(&alts, 0, 1).unwrap().1[0].user_id, 1);
        let fav = Selection { ids: Some(vec!["5".into(), "6".into(), "bogus".into()]), ..Default::default() };
        assert_eq!(v.update(&fav, &Patch { favorite: Some(true), ..Default::default() }).unwrap(), 2);
        assert_eq!(v.count(&Filter { favorite: Some(true), ..Default::default() }).unwrap(), 2);
        let stats = v.stats().unwrap();
        assert_eq!(stats["favorites"], 2);
        assert_eq!(stats["groups"][0]["count"], 100);
        // Status filters.
        v.finish_checks(&[(10, CheckOutcome::Expired), (11, CheckOutcome::Valid { user_id: 11, name: "x".into(), display_name: "X".into(), robux: Some(5) })]).unwrap();
        assert_eq!(v.count(&Filter { status: Some("expired".into()), ..Default::default() }).unwrap(), 1);
        assert_eq!(v.count(&Filter { status: Some("usable".into()), ..Default::default() }).unwrap(), 999);
        // Launch picks skip expired ones and respect the cap and order.
        let picks = v.pick_for_launch(&Selection { filter: Some(all.clone()), first: Some(12), ..Default::default() }, 5).unwrap();
        assert_eq!(picks.iter().map(|p| p.user_id).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
        let picks = v.pick_for_launch(&Selection { filter: Some(all.clone()), first: Some(12), ..Default::default() }, 50).unwrap();
        assert_eq!(picks.len(), 11);
        assert_eq!(picks[0].cookie, cookie(1));
        // Sorting.
        let by_name_desc = Filter { sort: Some("name".into()), desc: Some(true), ..Default::default() };
        assert_eq!(v.page(&by_name_desc, 0, 1).unwrap().1[0].name, "x"); // account 11 was renamed by its check
        // Exclusions and removal by filter.
        let sel = Selection { filter: Some(alts.clone()), exclude: Some(vec!["1".into()]), ..Default::default() };
        assert_eq!(v.selection_count(&sel).unwrap(), 99);
        assert_eq!(v.remove(&sel).unwrap(), 99);
        assert_eq!(v.total().unwrap(), 901);
        // Check queue round trip.
        assert_eq!(v.queue_checks(&Selection { filter: Some(all.clone()), first: Some(3), ..Default::default() }).unwrap(), 3);
        assert_eq!(v.next_checks(10).unwrap().len(), 3);
        v.finish_checks(&[(1, CheckOutcome::Skipped)]).unwrap();
        assert_eq!(v.queued().unwrap(), 2);
        // Export holds every account.
        let (_, text) = v.export_batch(0, 5000).unwrap();
        assert_eq!(text.lines().count(), 901);
        assert_eq!(parse_line(text.lines().next().unwrap()).unwrap().cookie, cookie(1));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn chunked_import_handles_split_lines_and_retries() {
        let (dir, v) = temp();
        let text: String = (1..=50).map(|n| format!("{n}:name{n}:pw:{}\n", cookie(n))).collect::<String>() + "garbage line\n";
        let bytes = text.as_bytes();
        let mut off = 0u64;
        for chunk in bytes.chunks(333) {
            let last = off as usize + chunk.len() == bytes.len();
            let p = v.import_chunk("job", off, bytes.len() as u64, last, "", chunk, None).unwrap();
            // A retried chunk is refused with where to resume.
            let again = v.import_chunk("job", off, bytes.len() as u64, last, "", chunk, None).unwrap();
            assert!(again.get("resume_at").is_some() || again["done"] == true);
            off += chunk.len() as u64;
            if last {
                assert_eq!(p["added"], 50);
                assert_eq!(p["invalid"], 1);
                assert_eq!(p["done"], true);
            }
        }
        assert_eq!(v.total().unwrap(), 50);
        let _ = fs::remove_dir_all(dir);
    }
}
