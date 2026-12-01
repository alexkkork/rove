//! What a live session's scripts ask of the session itself, shared between
//! the Luau engine thread and the network loop of this process.
use std::sync::Mutex;

static KICK: Mutex<Option<String>> = Mutex::new(None);
static CLIPS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether setclipboard is reported to the app that started this worker
/// (ROVE_CLIPBOARD_TO_HOST=1 from rove-web: the browser does the copying;
/// "both" from the desktop app: this machine's clipboard, plus the app's
/// clipboard history).
pub fn clipboard_to_host() -> bool {
    clipboard_mode() != 0
}

/// Whether setclipboard should also write this machine's clipboard.
pub fn clipboard_to_system() -> bool {
    clipboard_mode() != 1
}

fn clipboard_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("ROVE_CLIPBOARD_TO_HOST").as_deref() {
        Ok("1") => 1,
        Ok("both") => 2,
        _ => 0,
    })
}

/// Queues text for the host app's clipboard; only the newest 16 are kept.
pub fn push_clipboard(text: String) {
    let mut clips = CLIPS.lock().unwrap();
    clips.push(text);
    let excess = clips.len().saturating_sub(16);
    clips.drain(..excess);
}

/// The clipboard writes queued since the last call, oldest first.
pub fn take_clipboard() -> Vec<String> {
    std::mem::take(&mut *CLIPS.lock().unwrap())
}
static ROBLOX_HEADERS: Mutex<Option<(String, String)>> = Mutex::new(None);

/// `LocalPlayer:Kick(message)`: the session ends at its next tick.
pub fn request_kick(message: String) {
    *KICK.lock().unwrap() = Some(message);
}

/// The pending kick message, once.
pub fn take_kick() -> Option<String> {
    KICK.lock().unwrap().take()
}

/// The `Roblox-Session-Id` (the join's SessionId JSON, without its asset
/// decryption seeds) and `Roblox-Game-Id` (the server's JobId) that
/// game:HttpGet/HttpPost send, as on a real client.
pub fn set_roblox_session(session_json: Option<&str>, game_id: Option<&str>) {
    let mut session = session_json.and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
    // The join puts the JobId inside SessionId ("GameId").
    let game_id = game_id
        .map(str::to_owned)
        .or_else(|| session.as_ref()?.get("GameId")?.as_str().map(str::to_owned))
        .filter(|g| !g.is_empty() && header_safe(g));
    let Some(game_id) = game_id else { return };
    let session = session
        .as_mut()
        .and_then(|value| {
            value.as_object_mut()?.retain(|key, _| !key.starts_with("RandomSeed"));
            Some(value.to_string())
        })
        .filter(|text| header_safe(text))
        .unwrap_or_else(|| serde_json::json!({ "GameId": game_id }).to_string());
    *ROBLOX_HEADERS.lock().unwrap() = Some((session, game_id));
}

pub(crate) fn roblox_headers() -> Option<(String, String)> {
    ROBLOX_HEADERS.lock().unwrap().clone()
}

fn header_safe(text: &str) -> bool {
    text.len() <= 8192 && !text.contains(['\r', '\n'])
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_header_drops_seeds_and_falls_back_to_the_game_id() {
        super::set_roblox_session(Some(r#"{"GameId":"job-1","PlaceId":5,"RandomSeed2":"secret"}"#), Some("job-1"));
        let (session, game) = super::roblox_headers().unwrap();
        assert_eq!(game, "job-1");
        assert!(session.contains("\"GameId\":\"job-1\"") && session.contains("\"PlaceId\":5") && !session.contains("secret"));
        super::set_roblox_session(Some(r#"{"GameId":"job-3","RandomSeed2":"x"}"#), None);
        assert_eq!(super::roblox_headers().unwrap(), (r#"{"GameId":"job-3"}"#.to_owned(), "job-3".to_owned()));
        super::set_roblox_session(Some("not json"), Some("job-2"));
        assert_eq!(super::roblox_headers().unwrap().0, r#"{"GameId":"job-2"}"#);
        super::request_kick("bye".into());
        assert_eq!(super::take_kick().as_deref(), Some("bye"));
        assert_eq!(super::take_kick(), None);
    }
}
