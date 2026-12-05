//! Calls to Discord's HTTP API, as the bot (with its token) or on an
//! interaction's own webhook (no token: the interaction token is in the path).
//!
//! Rate limits: a 429 says how long to wait (`retry_after`, or the
//! Retry-After header); short waits are waited out and the call is made
//! again, up to four tries. Discord being briefly unreachable or answering
//! 5xx gets one more try a second later. Anything else is the caller's.
use super::*;

/// The longest single wait for a rate limit before giving up on a call.
const MAX_WAIT: Duration = Duration::from_secs(20);

/// One client (and connection pool) for the server's life. Tests each run
/// their own runtime, and a pooled connection dies with the runtime that
/// opened it, so there every call gets a fresh client.
#[cfg(not(test))]
fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| reqwest::Client::builder().timeout(Duration::from_secs(20)).build().unwrap_or_default())
}

#[cfg(test)]
fn client() -> reqwest::Client {
    reqwest::Client::builder().timeout(Duration::from_secs(20)).build().unwrap_or_default()
}

#[cfg(not(test))]
use std::sync::OnceLock;

/// `path` starts with "/" and goes after `/api/v10`. `Err((status, text))`;
/// status 0 means Discord couldn't be reached.
pub async fn call(token: Option<&str>, method: reqwest::Method, path: &str, body: Option<&Value>) -> Result<Value, (u16, String)> {
    let url = format!("{}/api/v10{path}", reports::discord::discord_base());
    let mut server_errors = 0;
    for _attempt in 0..4 {
        let mut request = client().request(method.clone(), &url).header("user-agent", "DiscordBot (https://rove.wtf, 2)");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bot {token}"));
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let reply = match request.send().await {
            Ok(reply) => reply,
            Err(_) => {
                server_errors += 1;
                if server_errors > 1 {
                    return Err((0, String::new()));
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        let status = reply.status().as_u16();
        let header_wait = reply.headers().get("retry-after").and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<f64>().ok());
        let text = reply.text().await.unwrap_or_default();
        if (200..300).contains(&status) {
            return Ok(if text.is_empty() { Value::Null } else { serde_json::from_str(&text).unwrap_or(Value::Null) });
        }
        if status == 429 {
            let body_wait = serde_json::from_str::<Value>(&text).ok().and_then(|v| v["retry_after"].as_f64());
            let wait = Duration::from_secs_f64(body_wait.or(header_wait).unwrap_or(1.0).clamp(0.05, 3600.0));
            if wait > MAX_WAIT {
                return Err((429, text.chars().take(300).collect()));
            }
            tokio::time::sleep(wait).await;
            continue;
        }
        if status >= 500 && server_errors == 0 {
            server_errors += 1;
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        return Err((status, text.chars().take(300).collect()));
    }
    Err((429, "rate limited".into()))
}

/// A message in a channel, as the bot. Returns the new message's id.
pub async fn post(token: &str, channel: &str, message: &Value) -> Result<String, (u16, String)> {
    let sent = call(Some(token), reqwest::Method::POST, &format!("/channels/{channel}/messages"), Some(message)).await?;
    Ok(sent["id"].as_str().unwrap_or("").to_owned())
}

pub async fn edit(token: &str, channel: &str, message_id: &str, message: &Value) -> Result<(), (u16, String)> {
    call(Some(token), reqwest::Method::PATCH, &format!("/channels/{channel}/messages/{message_id}"), Some(message)).await.map(|_| ())
}

/// The DM channel with a person (Discord makes it on first use).
pub async fn dm_channel(token: &str, user: &str) -> Result<String, (u16, String)> {
    let channel = call(Some(token), reqwest::Method::POST, "/users/@me/channels", Some(&json!({"recipient_id": user}))).await?;
    channel["id"].as_str().filter(|id| bot::snowflake(id)).map(str::to_owned).ok_or((400, String::new()))
}

pub async fn dm(token: &str, user: &str, message: &Value) -> Result<(String, String), (u16, String)> {
    let channel = dm_channel(token, user).await?;
    let id = post(token, &channel, message).await?;
    Ok((channel, id))
}

/// The reply an interaction is waiting for (after a deferred answer).
pub async fn edit_original(app_id: &str, token: &str, message: &Value) -> Result<Value, (u16, String)> {
    call(None, reqwest::Method::PATCH, &format!("/webhooks/{app_id}/{token}/messages/@original"), Some(message)).await
}

/// Another message on an interaction (while its token lasts: 15 minutes).
pub async fn followup(app_id: &str, token: &str, message: &Value) -> Result<Value, (u16, String)> {
    call(None, reqwest::Method::POST, &format!("/webhooks/{app_id}/{token}"), Some(message)).await
}

/// An interaction's token as it may appear in a path.
pub fn token_ok(t: &str) -> bool {
    !t.is_empty() && t.len() <= 400 && t.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}
