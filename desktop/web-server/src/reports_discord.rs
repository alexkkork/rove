//! Discord sign-in for reports.
//!
//! The owner enters a Discord application's client id and secret on the
//! reports page (kept in `settings.json` in the reports folder, readable only
//! by this service's user, and never sent back out). People can then sign in
//! with Discord before reporting: their tickets carry their Discord id and
//! name, follow them to any device, and the owner sees who wrote. Discord ids
//! listed as admins may open the reports page with Discord instead of the
//! password.
//!
//! Only the `identify` scope is asked for, the access token is used once (to
//! read the id and name) and dropped, and what the browser keeps is a token
//! signed by this server: `{id, name, avatar, via, exp}`. The signing key is
//! random and has nothing to do with the reports password.
//!
//! Two ways back from Discord:
//! - web: the browser returns to the page it came from (an allowed origin)
//!   with the token in the URL fragment, next to the random value that page
//!   made up before leaving. The page takes a token only with its own value,
//!   so a link somebody else prepared can't sign a person in as them;
//! - desktop app: the app shows a short code and polls; the browser page asks
//!   the person to confirm that code before the app gets its token. A token
//!   obtained this way never grants admin access.
use super::*;
use base64::Engine;

/// Discord itself; ROVE_DISCORD_BASE points a test run at a stand-in.
pub(crate) fn discord_base() -> String {
    #[cfg(test)]
    if let Some(base) = TEST_BASE.with(|b| b.borrow().clone()) {
        return base;
    }
    std::env::var("ROVE_DISCORD_BASE").ok().filter(|v| !v.is_empty()).unwrap_or_else(|| "https://discord.com".to_owned())
}

// Unit tests point only their own thread at their own stand-in (a
// `#[tokio::test]` runs every task it spawns on its thread), so tests running
// side by side never see each other's Discord.
#[cfg(test)]
thread_local! {
    static TEST_BASE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_test_base(base: Option<String>) {
    TEST_BASE.with(|b| *b.borrow_mut() = base);
}

const SESSION_DAYS: u64 = 30;
const STATE_MINUTES: u64 = 15;
const POLL_MINUTES: u64 = 10;

#[derive(Default, Clone)]
pub struct Settings {
    pub client_id: String,
    pub client_secret: String,
    pub admin_ids: Vec<String>,
    pub require_login: bool,
    /// The bot (see reports_bot.rs): its token, and what Discord said about
    /// the application when the token was saved.
    pub bot_token: String,
    pub bot_app_id: String,
    pub bot_public_key: String,
    pub bot_name: String,
    /// The channel new reports are posted to, if any.
    pub feed_channel: String,
    /// Discord accepted this server as the bot's interactions address.
    pub bot_endpoint_set: bool,
}

impl Settings {
    pub fn bot_enabled(&self) -> bool {
        !self.bot_token.is_empty() && !self.bot_app_id.is_empty() && self.bot_public_key.len() == 64
    }

    pub fn enabled(&self) -> bool {
        !self.client_id.is_empty() && !self.client_secret.is_empty()
    }
}

/// Where Discord sends the browser back to after sign-in.
pub enum After {
    /// A page of the web app (an allowed origin, checked by the caller) and
    /// the random value that page made up.
    Return { url: String, nonce: String },
    /// The desktop app polling with this id; `code` is what it shows.
    Poll { id: String, code: String },
}

pub struct DiscordUser {
    pub id: String,
    pub name: String,
    pub avatar: String,
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn unb64(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(text).ok()
}

pub(crate) fn snowflake(text: &str) -> bool {
    (15..=22).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_digit())
}

/// A random value a page or app made up: letters, digits and dashes.
pub fn nonce_ok(id: &str) -> bool {
    poll_id_ok(id)
}

fn poll_id_ok(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn html(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// A small page shown in the browser tab that went to Discord.
pub fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=en><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><meta name=robots content=noindex><title>{}</title>\
<style>body{{margin:0;min-height:100vh;display:grid;place-items:center;background:#0f0e14;color:#ebe8f5;font:16px/1.5 system-ui,sans-serif}}\
main{{max-width:420px;padding:28px;border:1px solid #2c2838;border-radius:16px;background:#17151f}}h1{{margin:0 0 10px;font-size:22px}}\
p{{margin:8px 0;color:#b5b0c6}}b{{color:#ebe8f5}}code{{font:600 22px ui-monospace,monospace;letter-spacing:.12em;color:#c4a7ff}}\
button{{margin-top:14px;height:42px;padding:0 18px;border:0;border-radius:10px;background:#b79cff;color:#17151f;font:600 15px system-ui;cursor:pointer}}</style>\
<main><h1>{}</h1>{}</main></html>",
        html(title),
        html(title),
        body
    )
}

impl Reports {
    /// The key everything here is signed with: 32 random bytes in
    /// `discord.key`, made on first use and shared by every running copy.
    fn discord_key(&self) -> [u8; 32] {
        *self.discord_key.get_or_init(|| {
            let path = self.dir.join("discord.key");
            let read = || std::fs::read(&path).ok().and_then(|bytes| <[u8; 32]>::try_from(bytes.as_slice()).ok());
            if let Some(key) = read() {
                return key;
            }
            let mut key = [0u8; 32];
            key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
            // Written whole under another name, then linked into place: the
            // link fails if another copy got there first, and its key is used.
            let tmp = self.dir.join(format!("discord.key.{}", uuid::Uuid::new_v4().simple()));
            {
                use std::os::unix::fs::OpenOptionsExt;
                if let Ok(mut file) = std::fs::OpenOptions::new().create_new(true).write(true).mode(0o600).open(&tmp) {
                    let _ = file.write_all(&key);
                }
            }
            let _ = std::fs::hard_link(&tmp, &path);
            let _ = std::fs::remove_file(&tmp);
            read().unwrap_or(key)
        })
    }

    /// HMAC-SHA256 under that key, separated by purpose.
    fn mac(&self, purpose: &str, message: &[u8]) -> String {
        let (mut inner_pad, mut outer_pad) = ([0x36u8; 64], [0x5cu8; 64]);
        for (i, k) in self.discord_key().iter().enumerate() {
            inner_pad[i] ^= k;
            outer_pad[i] ^= k;
        }
        let inner = Sha256::new().chain_update(inner_pad).chain_update(purpose.as_bytes()).chain_update([0]).chain_update(message).finalize();
        hex(&Sha256::new().chain_update(outer_pad).chain_update(inner).finalize())
    }

    /// A value only this server can have written, good until its `exp`.
    fn seal(&self, purpose: &str, mut value: Value, seconds: u64) -> String {
        value["exp"] = json!(now_s() + seconds);
        let body = b64(value.to_string().as_bytes());
        format!("{body}.{}", self.mac(purpose, body.as_bytes()))
    }

    fn unseal(&self, purpose: &str, text: &str) -> Option<Value> {
        let (body, mac) = text.split_once('.')?;
        if text.len() > 4096 || !same(mac, &self.mac(purpose, body.as_bytes())) {
            return None;
        }
        let value: Value = serde_json::from_slice(&unb64(body)?).ok()?;
        (value["exp"].as_u64()? > now_s()).then_some(value)
    }

    fn settings_path(&self) -> PathBuf {
        self.dir.join("settings.json")
    }

    pub fn settings(&self) -> Settings {
        let Some(v) = read_json(&self.settings_path()) else { return Settings::default() };
        let text = |key: &str| v[key].as_str().unwrap_or("").to_owned();
        Settings {
            client_id: text("discord_client_id"),
            client_secret: text("discord_client_secret"),
            admin_ids: v["admin_ids"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect()).unwrap_or_default(),
            require_login: v["require_login"].as_bool().unwrap_or(false),
            bot_token: text("bot_token"),
            bot_app_id: text("bot_app_id"),
            bot_public_key: text("bot_public_key"),
            bot_name: text("bot_name"),
            feed_channel: text("feed_channel"),
            bot_endpoint_set: v["bot_endpoint_set"].as_bool().unwrap_or(false),
        }
    }

    /// What anyone may know: whether Discord sign-in exists and is required.
    pub fn discord_config(&self) -> Value {
        let s = self.settings();
        json!({"enabled": s.enabled(), "required": s.enabled() && s.require_login, "bot": s.bot_enabled().then(|| bot::invite_url(&s.bot_app_id))})
    }

    /// The owner's view of the settings. The secret is never sent back.
    pub fn settings_view(&self, callback: &str) -> Value {
        let s = self.settings();
        json!({
            "discord_client_id": s.client_id,
            "discord_secret_set": !s.client_secret.is_empty(),
            "admin_ids": s.admin_ids,
            "require_login": s.require_login,
            "enabled": s.enabled(),
            "redirect_uri": callback,
            "bot": bot::view(&s),
        })
    }

    /// Saves the owner's settings. An empty secret keeps the stored one.
    pub fn settings_save(&self, body: &Value) -> Result<(), String> {
        let mut s = self.settings();
        if let Some(id) = body["discord_client_id"].as_str() {
            let id = id.trim();
            if !id.is_empty() && !snowflake(id) {
                return Err("The client id is the long number on your Discord application's OAuth2 page".into());
            }
            s.client_id = id.to_owned();
        }
        if let Some(secret) = body["discord_client_secret"].as_str() {
            let secret = secret.trim();
            if !secret.is_empty() {
                if !(16..=128).contains(&secret.len()) || !secret.bytes().all(|b| b.is_ascii_graphic()) {
                    return Err("That doesn't look like a Discord client secret".into());
                }
                s.client_secret = secret.to_owned();
            }
        }
        if body["discord_clear"] == true {
            s.client_id.clear();
            s.client_secret.clear();
        }
        if let Some(list) = body["admin_ids"].as_array() {
            let ids: Vec<String> = list.iter().filter_map(|x| x.as_str()).map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()).collect();
            if ids.len() > 20 || ids.iter().any(|id| !snowflake(id)) {
                return Err("Admin ids are Discord user ids: long numbers (Discord: Settings, Advanced, Developer Mode, then right-click yourself, Copy User ID)".into());
            }
            s.admin_ids = ids;
        }
        if let Some(require) = body["require_login"].as_bool() {
            s.require_login = require;
        }
        self.settings_write(&s)
    }

    /// Writes the settings file whole, readable only by this service's user.
    pub(super) fn settings_write(&self, s: &Settings) -> Result<(), String> {
        let value = json!({
            "discord_client_id": s.client_id,
            "discord_client_secret": s.client_secret,
            "admin_ids": s.admin_ids,
            "require_login": s.require_login,
            "bot_token": s.bot_token,
            "bot_app_id": s.bot_app_id,
            "bot_public_key": s.bot_public_key,
            "bot_name": s.bot_name,
            "feed_channel": s.feed_channel,
            "bot_endpoint_set": s.bot_endpoint_set,
        });
        let _guard = self.files.lock().unwrap();
        let tmp = self.dir.join("settings.json.tmp");
        {
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp).map_err(|_| "Couldn't save the settings".to_owned())?;
            file.write_all(&serde_json::to_vec_pretty(&value).map_err(|e| e.to_string())?).map_err(|_| "Couldn't save the settings".to_owned())?;
        }
        std::fs::rename(&tmp, self.settings_path()).map_err(|_| "Couldn't save the settings".to_owned())
    }

    /// The Discord page to send a browser to. `callback` is this server's
    /// own /api/discord/callback address as the browser reaches it.
    pub fn discord_login_url(&self, ip: IpAddr, callback: &str, after: After) -> Result<String, String> {
        let s = self.settings();
        if !s.enabled() {
            return Err("Discord sign-in isn't set up".into());
        }
        self.discord_attempt(ip)?;
        let state = match after {
            After::Return { url, nonce } => {
                if !nonce_ok(&nonce) {
                    return Err("Bad sign-in request".into());
                }
                json!({"r": url, "n": nonce, "cb": callback})
            }
            After::Poll { id, code } => {
                if !poll_id_ok(&id) || !(4..=8).contains(&code.len()) || !code.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return Err("Bad sign-in request".into());
                }
                json!({"p": id, "c": code, "cb": callback})
            }
        };
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("response_type", "code")
            .append_pair("client_id", &s.client_id)
            .append_pair("scope", "identify")
            .append_pair("prompt", "none")
            .append_pair("redirect_uri", callback)
            .append_pair("state", &self.seal("discord-state", state, STATE_MINUTES * 60))
            .finish();
        Ok(format!("{}/oauth2/authorize?{query}", discord_base()))
    }

    /// Counts one step of a sign-in against its IP: 30 per 10 minutes.
    pub fn discord_attempt(&self, ip: IpAddr) -> Result<(), String> {
        if recent(&self.logins, ip, Duration::from_secs(600)) >= 30 {
            return Err("Too many sign-in tries; wait a few minutes".into());
        }
        note(&self.logins, ip);
        Ok(())
    }

    /// The `state` Discord handed back, if this server issued it.
    pub fn discord_state(&self, state: &str) -> Option<Value> {
        self.unseal("discord-state", state)
    }

    /// The token a signed-in browser keeps.
    pub fn discord_session(&self, user: &DiscordUser, via: &str) -> String {
        self.seal("discord-session", json!({"id": user.id, "name": user.name, "avatar": user.avatar, "via": via}), SESSION_DAYS * 86400)
    }

    /// Who a session token belongs to: `{id, name, avatar, via}`.
    pub fn discord_user(&self, token: &str) -> Option<Value> {
        let user = self.unseal("discord-session", token)?;
        snowflake(user["id"].as_str()?).then_some(user)
    }

    /// Desktop sign-in, step 1 (in the browser, after Discord): what the page
    /// says to ask the person to confirm the code their app shows.
    pub fn discord_confirm_body(&self, state: &Value, user: &DiscordUser) -> String {
        let ticket = self.seal(
            "discord-confirm",
            json!({"p": state["p"], "t": self.discord_session(user, "app")}),
            300,
        );
        format!(
            "<p>You are signing in as <b>{}</b>.</p><p>Your Rove app should be showing this code:</p><p><code>{}</code></p>\
<p>Only continue if you started this from your own Rove app and the code matches.</p>\
<form method=post action=\"/api/discord/confirm\"><input type=hidden name=ticket value=\"{}\"><button>Yes, sign in my app</button></form>",
            html(&user.name),
            html(state["c"].as_str().unwrap_or("")),
            html(&ticket)
        )
    }

    /// Desktop sign-in, step 2: the person confirmed; the app's next poll gets the token.
    pub fn discord_confirm(&self, ticket: &str) -> Result<(), String> {
        let value = self.unseal("discord-confirm", ticket).ok_or("That sign-in expired. Start again from the app.")?;
        let (Some(poll), Some(token)) = (value["p"].as_str(), value["t"].as_str()) else { return Err("Bad sign-in".into()) };
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|_, (at, _)| at.elapsed() < Duration::from_secs(POLL_MINUTES * 60));
        if pending.len() >= 2000 {
            return Err("Too many sign-ins in progress; try again shortly".into());
        }
        pending.insert(poll.to_owned(), (Instant::now(), token.to_owned()));
        Ok(())
    }

    /// The desktop app asks whether its sign-in finished.
    pub fn discord_poll(&self, ip: IpAddr, poll: &str) -> Result<Value, String> {
        if !poll_id_ok(poll) {
            return Err("Bad sign-in request".into());
        }
        if recent(&self.reads, ip, Duration::from_secs(60)) >= 60 {
            return Err("Slow down a little".into());
        }
        note(&self.reads, ip);
        let token = self.pending.lock().unwrap().remove(poll).map(|(_, token)| token);
        Ok(match token.as_deref().and_then(|t| self.discord_user(t).map(|u| (t, u))) {
            Some((token, user)) => json!({"token": token, "user": {"id": user["id"], "name": user["name"], "avatar": user["avatar"]}}),
            None => json!({"pending": true}),
        })
    }

    /// The signed-in person, for the app to show ("signed in as ...").
    pub fn discord_me(&self, token: &str) -> Result<Value, String> {
        let user = self.discord_user(token).ok_or("signed-out")?;
        // `via` lets rove.wtf tell the bot's own requests (one Discord
        // account each) from a browser's.
        Ok(json!({"id": user["id"], "name": user["name"], "avatar": user["avatar"], "via": user["via"]}))
    }

    /// Reports-page sign-in with Discord: only for the admin ids, and only
    /// with a token from the web flow (never one confirmed for an app).
    pub fn login_discord(&self, token: &str) -> Result<Value, String> {
        let user = self.discord_user(token).ok_or("Sign in with Discord first")?;
        let id = user["id"].as_str().unwrap_or("");
        if user["via"] != "web" || !self.settings().admin_ids.iter().any(|admin| admin == id) {
            return Err("That Discord account isn't an admin here".into());
        }
        let expires = now_s() + TOKEN_HOURS * 3600;
        Ok(json!({"token": format!("d.{}", self.seal("discord-admin", json!({"id": id}), TOKEN_HOURS * 3600)), "expires": expires, "name": user["name"]}))
    }

    /// A reports-page token that came from Discord, for an account that is
    /// still an admin: taking an id off the list ends its access at once.
    pub(super) fn admin_token_ok(&self, token: &str) -> bool {
        let Some(admin) = token.strip_prefix("d.").and_then(|sealed| self.unseal("discord-admin", sealed)) else { return false };
        let id = admin["id"].as_str().unwrap_or("");
        !id.is_empty() && self.settings().admin_ids.iter().any(|listed| listed == id)
    }
}

/// Swaps Discord's one-time code for the account's id and name. The access
/// token is used for that one request and dropped.
pub async fn fetch_user(settings: &Settings, code: &str, callback: &str) -> Result<DiscordUser, String> {
    let client = reqwest::Client::new();
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", &settings.client_id)
        .append_pair("client_secret", &settings.client_secret)
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("redirect_uri", callback)
        .finish();
    let token: Value = client
        .post(format!("{}/api/oauth2/token", discord_base()))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| "Couldn't reach Discord".to_owned())?
        .json()
        .await
        .map_err(|_| "Discord sent an unreadable reply".to_owned())?;
    let Some(access) = token["access_token"].as_str() else {
        // Usually a wrong client secret or a redirect address that isn't registered.
        return Err(match token["error"].as_str() {
            Some("invalid_client") => "Discord refused the client id or secret saved on the reports page".to_owned(),
            Some("invalid_grant") => "Discord refused the sign-in (it may have expired, or the redirect address isn't registered on the Discord application)".to_owned(),
            _ => "Discord refused the sign-in".to_owned(),
        });
    };
    let me: Value = client
        .get(format!("{}/api/users/@me", discord_base()))
        .bearer_auth(access)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|_| "Couldn't reach Discord".to_owned())?
        .json()
        .await
        .map_err(|_| "Discord sent an unreadable reply".to_owned())?;
    let id = me["id"].as_str().filter(|id| snowflake(id)).ok_or("Discord didn't say who signed in")?.to_owned();
    let name = me["global_name"].as_str().filter(|n| !n.is_empty()).or(me["username"].as_str()).unwrap_or("someone");
    Ok(DiscordUser {
        id,
        name: name.chars().take(64).collect(),
        avatar: me["avatar"].as_str().unwrap_or("").chars().take(64).collect(),
    })
}
