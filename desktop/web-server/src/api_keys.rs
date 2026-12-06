//! API keys: making, checking and revoking them, when each was last used,
//! and each key's audit log.
//!
//! On disk, in `<reports dir>/api/` (0700 folders, 0600 files):
//! - `keys/<id>.json`: the key's owner (a Discord id), name, scopes, when it
//!   was made, and `hash`, an HMAC-SHA256 of the whole key under the pepper.
//!   Never the key itself.
//! - `keys/<id>.used.json`: when it was last used and for what (written at
//!   most once a minute per key, apart from the key so a write can never
//!   bring back a key revoked at the same moment).
//! - `audit/<id>/<day>.jsonl`: one line per request (time, endpoint, status,
//!   ok), a file per UTC day, deleted after seven days.
//! - `pepper.key`: 32 random bytes, unless ROVE_API_PEPPER is set.
use super::*;
use base64::Engine as _;
use std::io::Write as _;

/// Keys one person may have.
pub const MAX_KEYS: usize = 5;
/// Days an audit log is kept.
pub const AUDIT_DAYS: u64 = 7;
const DAY_MS: u64 = 86_400_000;

#[derive(Clone, Debug)]
pub struct Key {
    pub id: String,
    /// The Discord account it belongs to.
    pub owner: String,
    pub owner_name: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub created: u64,
    hash: String,
}

impl Key {
    pub fn has(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| s == scope)
    }

    /// What the owner sees about a key: never its hash.
    pub fn public(&self) -> Value {
        json!({"id": self.id, "name": self.name, "scopes": self.scopes, "created": self.created,
            "hint": format!("rove_{}_…", self.id)})
    }

    fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            id: v["id"].as_str()?.to_owned(),
            owner: v["owner"].as_str()?.to_owned(),
            owner_name: v["owner_name"].as_str().unwrap_or("").to_owned(),
            name: v["name"].as_str().unwrap_or("").to_owned(),
            scopes: v["scopes"].as_array()?.iter().filter_map(|s| s.as_str().map(str::to_owned)).collect(),
            created: v["created"].as_u64().unwrap_or(0),
            hash: v["hash"].as_str()?.to_owned(),
        })
    }

    fn to_json(&self) -> Value {
        json!({"id": self.id, "owner": self.owner, "owner_name": self.owner_name, "name": self.name,
            "scopes": self.scopes, "created": self.created, "hash": self.hash})
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `rove_<12 hex id>_<43 base64url characters>` -> the id.
pub fn parse(token: &str) -> Option<&str> {
    let rest = token.strip_prefix("rove_")?;
    let (id, secret) = rest.split_once('_')?;
    (valid_id(id) && secret.len() == 43 && secret.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')).then_some(id)
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

impl Api {
    fn keys_dir(&self) -> PathBuf {
        let dir = self.dir.join("keys");
        let _ = util::private_dir(&dir);
        dir
    }

    /// The pepper: ROVE_API_PEPPER (kept out of the folder with the hashes),
    /// else 32 random bytes in `pepper.key`, made once and shared by every
    /// running copy (written whole, then linked into place: the first copy wins).
    fn pepper(&self) -> [u8; 32] {
        *self.pepper.get_or_init(|| {
            if let Some(p) = std::env::var("ROVE_API_PEPPER").ok().filter(|p| p.len() >= 32) {
                use sha2::{Digest, Sha256};
                return Sha256::digest(p.as_bytes()).into();
            }
            let path = self.dir.join("pepper.key");
            let read = || std::fs::read(&path).ok().and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok());
            if let Some(p) = read() {
                return p;
            }
            let mut fresh = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut fresh);
            let tmp = self.dir.join(format!("pepper.key.{}", uuid::Uuid::new_v4().simple()));
            if util::create_private_file(&tmp, &fresh).is_ok() {
                let _ = std::fs::hard_link(&tmp, &path);
            }
            let _ = std::fs::remove_file(&tmp);
            read().unwrap_or(fresh)
        })
    }

    /// HMAC-SHA256 of a whole key under the pepper, hex.
    pub fn hash_key(&self, token: &str) -> String {
        let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &self.pepper());
        ring::hmac::sign(&key, format!("rove-api-key:{token}").as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Every key of one person, oldest first.
    pub fn keys_of(&self, owner: &str) -> Vec<Key> {
        let Ok(entries) = std::fs::read_dir(self.keys_dir()) else { return vec![] };
        let mut keys: Vec<Key> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_str()?.to_owned();
                valid_id(name.strip_suffix(".json")?).then_some(())?;
                Key::from_json(&util::read_json(&e.path())?)
            })
            .filter(|k| k.owner == owner)
            .collect();
        keys.sort_by_key(|k| k.created);
        keys
    }

    /// A new key. The whole key is returned once, here, and never kept.
    pub fn create_key(&self, owner: &str, owner_name: &str, name: &str, scopes: &[String]) -> Result<(String, Key), String> {
        if !bot::snowflake(owner) {
            return Err("Bad Discord account".into());
        }
        let name = name.trim();
        if name.is_empty() || name.chars().count() > 40 || name.chars().any(char::is_control) {
            return Err("Give the key a name (up to 40 characters)".into());
        }
        let mut scopes: Vec<String> = scopes.iter().map(|s| s.trim().to_owned()).collect();
        scopes.sort_by_key(|s| SCOPES.iter().position(|(k, _)| k == s).unwrap_or(usize::MAX));
        scopes.dedup();
        if scopes.is_empty() {
            return Err("Pick at least one scope".into());
        }
        if let Some(bad) = scopes.iter().find(|s| !SCOPES.iter().any(|(k, _)| k == s)) {
            return Err(format!("There is no scope called {bad}"));
        }
        if self.keys_of(owner).len() >= MAX_KEYS {
            return Err(format!("You have {MAX_KEYS} keys already; revoke one first"));
        }
        let mut raw = [0u8; 38];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut raw);
        let id: String = raw[..6].iter().map(|b| format!("{b:02x}")).collect();
        let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&raw[6..]);
        let token = format!("rove_{id}_{secret}");
        let key = Key {
            id: id.clone(),
            owner: owner.to_owned(),
            owner_name: owner_name.chars().take(64).collect(),
            name: name.to_owned(),
            scopes,
            created: util::now_ms(),
            hash: self.hash_key(&token),
        };
        let path = self.keys_dir().join(format!("{id}.json"));
        let bytes = serde_json::to_vec_pretty(&key.to_json()).map_err(|e| e.to_string())?;
        // create_new: an id can never replace another key.
        util::create_private_file(&path, &bytes).map_err(|_| "Couldn't save the key; try again".to_owned())?;
        Ok((token, key))
    }

    /// The key a request carries, if it is one of ours and not revoked.
    pub fn lookup(&self, token: &str) -> Option<Key> {
        let id = parse(token)?;
        let key = Key::from_json(&util::read_json(&self.keys_dir().join(format!("{id}.json")))?)?;
        (key.id == id && same(&key.hash, &self.hash_key(token))).then_some(key)
    }

    /// Is key `id` still there (an open event socket checks now and then).
    pub fn still_valid(&self, id: &str) -> bool {
        valid_id(id) && self.keys_dir().join(format!("{id}.json")).is_file()
    }

    pub fn revoke(&self, owner: &str, id: &str) -> Result<(), String> {
        if !valid_id(id) || !self.keys_of(owner).iter().any(|k| k.id == id) {
            return Err("That key isn't yours, or it's already gone".into());
        }
        let dir = self.keys_dir();
        std::fs::remove_file(dir.join(format!("{id}.json"))).map_err(|_| "Couldn't revoke the key; try again".to_owned())?;
        let _ = std::fs::remove_file(dir.join(format!("{id}.used.json")));
        let _ = std::fs::remove_dir_all(self.dir.join("audit").join(id));
        Ok(())
    }

    /// When a key was last used, and for what.
    pub fn last_used(&self, id: &str) -> Value {
        util::read_json(&self.keys_dir().join(format!("{id}.used.json"))).unwrap_or(Value::Null)
    }

    /// After every authenticated request: the audit line, and (once a
    /// minute) the key's "last used".
    pub fn record_use(&self, key: &Key, route: &str, status: u16) {
        self.audit(&key.id, route, status);
        let due = {
            let mut saved = self.used_saved.lock().unwrap();
            if saved.len() > 10_000 {
                saved.clear();
            }
            match saved.get(&key.id) {
                Some(at) if at.elapsed() < Duration::from_secs(60) => false,
                _ => {
                    saved.insert(key.id.clone(), Instant::now());
                    true
                }
            }
        };
        if due {
            let _ = util::write_json(&self.keys_dir().join(format!("{}.used.json", key.id)), &json!({"at": util::now_ms(), "endpoint": route}));
        }
    }

    fn audit(&self, id: &str, route: &str, status: u16) {
        if !valid_id(id) {
            return;
        }
        let now = util::now_ms();
        let Ok(dir) = util::private_dir(&self.dir.join("audit").join(id)) else { return };
        let line = json!({"t": now, "e": route, "s": status, "ok": status < 400}).to_string();
        let mut options = std::fs::OpenOptions::new();
        options.create(true).append(true);
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        if let Ok(mut f) = options.open(dir.join(format!("{}.jsonl", now / DAY_MS))) {
            let _ = f.write_all(format!("{line}\n").as_bytes());
        }
    }

    /// A key's newest audit lines, newest first.
    pub fn audit_of(&self, id: &str, limit: usize) -> Vec<Value> {
        if !valid_id(id) {
            return vec![];
        }
        let Ok(entries) = std::fs::read_dir(self.dir.join("audit").join(id)) else { return vec![] };
        let mut days: Vec<u64> = entries.flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(".jsonl")?.parse().ok()).collect();
        days.sort_unstable_by(|a, b| b.cmp(a));
        let oldest = util::now_ms().saturating_sub(AUDIT_DAYS * DAY_MS);
        let mut out = Vec::new();
        for day in days {
            let text = std::fs::read_to_string(self.dir.join("audit").join(id).join(format!("{day}.jsonl"))).unwrap_or_default();
            for line in text.lines().rev() {
                if let Ok(v) = serde_json::from_str::<Value>(line) {
                    if v["t"].as_u64().unwrap_or(0) >= oldest {
                        out.push(v);
                    }
                }
                if out.len() >= limit {
                    return out;
                }
            }
        }
        out
    }

    /// Deletes audit days older than seven days, the logs and usage notes
    /// of keys that are gone, and leftovers of interrupted writes.
    pub fn prune_audit(&self) {
        let today = util::now_ms() / DAY_MS;
        let keys = self.keys_dir();
        let alive = |id: &str| keys.join(format!("{id}.json")).is_file();
        if let Ok(entries) = std::fs::read_dir(self.dir.join("audit")) {
            for e in entries.flatten() {
                let id = e.file_name().to_string_lossy().into_owned();
                if !alive(&id) {
                    let _ = std::fs::remove_dir_all(e.path());
                    continue;
                }
                for f in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
                    let day = f.file_name().to_str().and_then(|n| n.strip_suffix(".jsonl")).and_then(|d| d.parse::<u64>().ok());
                    if day.is_none_or(|d| d + AUDIT_DAYS <= today) {
                        let _ = std::fs::remove_file(f.path());
                    }
                }
            }
        }
        for e in std::fs::read_dir(&keys).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let orphan_use = name.strip_suffix(".used.json").is_some_and(|id| !alive(id));
            if orphan_use || name.contains(".tmp-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

// ---------- the web app's Settings ----------

/// POST /api/keys/<action> `{token, ...}`: the API keys section of Settings.
/// `token` is the browser's Discord sign-in (web sign-ins only). Actions:
/// `list`, `create {name, scopes}`, `revoke {id}`, `audit {id}`.
pub async fn settings_rpc(AxState(app): AxState<Arc<App>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, UrlPath(action): UrlPath<String>, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let mut r = match settings_action(&app, client_ip(&headers, peer), &action, &body) {
        Ok(v) => ok(v),
        Err((status, e)) => fail(status, e),
    };
    r.headers_mut().insert("cache-control", HeaderValue::from_static("no-store"));
    r
}

fn settings_action(app: &Arc<App>, ip: IpAddr, action: &str, body: &Value) -> Result<Value, (StatusCode, String)> {
    let refuse = |status: StatusCode, why: &str| (status, why.to_owned());
    if !Api::enabled() {
        return Err(refuse(StatusCode::SERVICE_UNAVAILABLE, "Rove's API is switched off right now"));
    }
    let api = &app.api;
    api.take(&format!("settings:{}", PublicLimit::key(ip)), 2.0, 20.0).map_err(|_| refuse(StatusCode::TOO_MANY_REQUESTS, "Slow down a little"))?;
    let user = app.reports.discord_user(body["token"].as_str().unwrap_or("")).ok_or_else(|| refuse(StatusCode::UNAUTHORIZED, "signed-out"))?;
    if user["via"] != "web" {
        return Err(refuse(StatusCode::FORBIDDEN, "API keys are made on play.rove.wtf, signed in with Discord"));
    }
    let owner = user["id"].as_str().unwrap_or("").to_owned();
    let list = |api: &Api| {
        let keys: Vec<Value> = api
            .keys_of(&owner)
            .iter()
            .map(|k| {
                let mut v = k.public();
                v["last_used"] = api.last_used(&k.id);
                v
            })
            .collect();
        json!({"keys": keys, "max": MAX_KEYS, "linked": app.bot.linked(&owner).is_some(),
            "scopes": SCOPES.iter().map(|(k, d)| json!({"id": k, "label": d})).collect::<Vec<_>>()})
    };
    match action {
        "list" => Ok(list(api)),
        "create" => {
            api.take(&format!("create:{owner}"), 10.0 / 3600.0, 10.0).map_err(|_| refuse(StatusCode::TOO_MANY_REQUESTS, "You've made a lot of keys in the last hour; wait a while"))?;
            let scopes: Vec<String> = body["scopes"].as_array().into_iter().flatten().filter_map(|s| s.as_str().map(str::to_owned)).collect();
            let (token, key) = api
                .create_key(&owner, user["name"].as_str().unwrap_or(""), body["name"].as_str().unwrap_or(""), &scopes)
                .map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            let mut out = list(api);
            out["created"] = key.public();
            // Shown once. The server keeps only its hash.
            out["key"] = json!(token);
            Ok(out)
        }
        "revoke" => {
            api.revoke(&owner, body["id"].as_str().unwrap_or("")).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
            Ok(list(api))
        }
        "audit" => {
            let id = body["id"].as_str().unwrap_or("");
            if !api.keys_of(&owner).iter().any(|k| k.id == id) {
                return Err(refuse(StatusCode::NOT_FOUND, "That key isn't yours, or it's gone"));
            }
            Ok(json!({"entries": api.audit_of(id, 100), "days": AUDIT_DAYS}))
        }
        _ => Err(refuse(StatusCode::NOT_FOUND, "Unknown action")),
    }
}
