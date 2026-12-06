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
/// (PlaceId, UniverseId) of the joined server, for game.PlaceId / game.GameId.
static PLACE: Mutex<Option<(i64, i64)>> = Mutex::new(None);

pub(crate) fn place_ids() -> Option<(i64, i64)> {
    *PLACE.lock().unwrap()
}

/// `LocalPlayer:Kick(message)`: the session ends at its next tick.
pub fn request_kick(message: String) {
    *KICK.lock().unwrap() = Some(message);
}

/// The pending kick message, once.
pub fn take_kick() -> Option<String> {
    KICK.lock().unwrap().take()
}

static SEND_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// A FireServer/InvokeServer whose arguments a Roblox client's replicator
/// refuses to write (`message` is the exception it throws): Roblox's send job
/// catches it and disconnects with DisconnectSendPacketError (262), so the
/// session ends at its next tick. The first error is kept.
pub fn request_send_error(message: String) {
    let mut pending = SEND_ERROR.lock().unwrap();
    if pending.is_none() {
        *pending = Some(message);
    }
}

/// The pending send error, once.
pub fn take_send_error() -> Option<String> {
    SEND_ERROR.lock().unwrap().take()
}

/// The `Roblox-Session-Id` and `Roblox-Game-Id` (the server's JobId) that
/// game:HttpGet/HttpPost and request() send. The session header carries only
/// GameId and PlaceId: the join's full SessionId JSON also holds the player's
/// IP address, location and age, which every site a script calls would get.
/// (Luarmor's executor guide asks for `{"GameId": game.JobId, ...}`.)
pub fn set_roblox_session(session_json: Option<&str>, game_id: Option<&str>) {
    let session = session_json.and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
    if let Some(s) = &session {
        let place = s.get("PlaceId").and_then(serde_json::Value::as_i64);
        let universe = s.get("UniverseId").and_then(serde_json::Value::as_i64);
        if let Some(place) = place {
            *PLACE.lock().unwrap() = Some((place, universe.unwrap_or(0)));
        }
    }
    // The join puts the JobId inside SessionId ("GameId").
    let game_id = game_id
        .map(str::to_owned)
        .or_else(|| session.as_ref()?.get("GameId")?.as_str().map(str::to_owned))
        .filter(|g| !g.is_empty() && header_safe(g));
    let Some(game_id) = game_id else { return };
    let mut header = serde_json::json!({ "GameId": game_id });
    if let Some(place) = session.as_ref().and_then(|s| s.get("PlaceId")).filter(|p| p.is_number()) {
        header["PlaceId"] = place.clone();
    }
    *ROBLOX_HEADERS.lock().unwrap() = Some((header.to_string(), game_id));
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
    fn session_header_keeps_only_game_and_place() {
        super::set_roblox_session(Some(r#"{"GameId":"job-1","PlaceId":5,"RandomSeed2":"secret","ClientIpAddress":"1.2.3.4","Latitude":1.5}"#), Some("job-1"));
        let (session, game) = super::roblox_headers().unwrap();
        assert_eq!(game, "job-1");
        assert_eq!(session, r#"{"GameId":"job-1","PlaceId":5}"#);
        super::set_roblox_session(Some(r#"{"GameId":"job-3"}"#), None);
        assert_eq!(super::roblox_headers().unwrap(), (r#"{"GameId":"job-3"}"#.to_owned(), "job-3".to_owned()));
        super::set_roblox_session(Some("not json"), Some("job-2"));
        assert_eq!(super::roblox_headers().unwrap().0, r#"{"GameId":"job-2"}"#);
        super::request_kick("bye".into());
        assert_eq!(super::take_kick().as_deref(), Some("bye"));
        assert_eq!(super::take_kick(), None);
        super::request_send_error("first".into());
        super::request_send_error("second".into());
        assert_eq!(super::take_send_error().as_deref(), Some("first"));
        assert_eq!(super::take_send_error(), None);
    }
}

/// A teleport the game server asked this client to make: the server fires
/// `Player.OnTeleportInternal(RequestedFromServer, info)` on the local player
/// (after `Player.OnTeleport(RequestedFromServer, placeId, spawnName)`), and
/// the client then joins the destination itself. `info` holds the
/// destination server's credentials (a reserved server's access code), so
/// they never appear in reports or logs.
#[derive(Clone)]
pub struct TeleportRequest {
    pub place_id: u64,
    access_code: Option<String>,
    /// The server's signed permission for this teleport; gamejoin refuses a
    /// teleport join without it ("Teleport validation failed").
    teleport_token: Option<String>,
    /// The kind the server named (`TeleportToPrivateServer`, ...), if any.
    pub teleport_type: Option<String>,
    /// The keys the server sent, without their values (diagnostics).
    pub keys: Vec<String>,
}

impl std::fmt::Debug for TeleportRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TeleportRequest")
            .field("place_id", &self.place_id)
            .field("reserved", &self.access_code.is_some())
            .field("teleport_type", &self.teleport_type)
            .finish()
    }
}

impl TeleportRequest {
    /// Read the server's `OnTeleportInternal` info list (`[[key, value], ...]`).
    pub fn from_info(place_id: u64, info: &serde_json::Value) -> Option<Self> {
        if place_id == 0 {
            return None;
        }
        let mut request = Self { place_id, access_code: None, teleport_token: None, teleport_type: None, keys: Vec::new() };
        for pair in info.as_array()?.iter().take(64) {
            let (Some(key), Some(value)) = (pair.get(0).and_then(|v| v.as_str()), pair.get(1)) else {
                continue;
            };
            if request.keys.len() < 32 {
                request.keys.push(key.chars().take(64).collect());
            }
            match key {
                "reservedServerAccessCode" => {
                    request.access_code = value.as_str().filter(|code| !code.is_empty()).map(str::to_owned);
                }
                "teleportToken" => {
                    request.teleport_token = value.as_str().filter(|token| !token.is_empty() && token.len() <= 16384).map(str::to_owned);
                }
                "placeId" => {
                    if let Some(place) = value.as_u64().or_else(|| value.as_str().and_then(|t| t.parse().ok())).filter(|p| *p > 0) {
                        request.place_id = place;
                    }
                }
                "joinData" => {
                    request.teleport_type = value
                        .as_str()
                        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                        .and_then(|data| data["internalData"]["teleportType"].as_str().map(|t| t.chars().take(64).collect()));
                }
                _ => {}
            }
        }
        Some(request)
    }

    pub fn access_code(&self) -> Option<&str> {
        self.access_code.as_deref()
    }

    pub fn teleport_token(&self) -> Option<&str> {
        self.teleport_token.as_deref()
    }

    /// The names of the claims in the teleport token (a JWT), never their values.
    fn token_claims(&self) -> Vec<String> {
        use base64::Engine;
        let Some(payload) = self.teleport_token.as_deref().and_then(|t| t.split('.').nth(1)) else {
            return Vec::new();
        };
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload.trim_end_matches('='))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|claims| claims.as_object().map(|o| o.keys().take(32).cloned().collect()))
            .unwrap_or_default()
    }

    /// What may be reported: no credentials.
    pub fn summary(&self) -> serde_json::Value {
        serde_json::json!({"place_id": self.place_id, "reserved_server": self.access_code.is_some(),
            "teleport_token": self.teleport_token.is_some(), "token_claims": self.token_claims(),
            "teleport_type": self.teleport_type, "keys": self.keys})
    }
}

static TELEPORT: Mutex<Option<TeleportRequest>> = Mutex::new(None);
static TELEPORT_PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The game server asked for a teleport: the session ends at its next tick
/// and the caller joins the destination (`take_teleport`).
pub fn request_teleport(request: TeleportRequest) {
    *TELEPORT.lock().unwrap() = Some(request);
    TELEPORT_PENDING.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Whether a teleport is waiting for the session to end.
pub fn teleport_pending() -> bool {
    TELEPORT_PENDING.load(std::sync::atomic::Ordering::SeqCst)
}

/// The requested teleport, once.
pub fn take_teleport() -> Option<TeleportRequest> {
    TELEPORT_PENDING.store(false, std::sync::atomic::Ordering::SeqCst);
    TELEPORT.lock().unwrap().take()
}

/// The requested teleport, left in place.
pub fn peek_teleport() -> Option<TeleportRequest> {
    TELEPORT.lock().unwrap().clone()
}

/// A Roblox client asks gamejoin for the destination while it is still in the
/// source server and leaves only once the join is ready (gamejoin refused a
/// teleport join made after the client had left: "Teleport validation
/// failed"). With a resolver running (`join_coordinator::TeleportResolver`),
/// the session stays until the resolver has an answer.
static TELEPORT_RESOLVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static TELEPORT_OUTCOME: Mutex<Option<Result<crate::join_coordinator::JoinOutcome, String>>> = Mutex::new(None);

pub(crate) fn set_teleport_resolver(on: bool) {
    TELEPORT_RESOLVER.store(on, std::sync::atomic::Ordering::SeqCst);
}

/// What the session does about a requested teleport this tick.
#[derive(Debug, PartialEq, Eq)]
pub enum TeleportStep {
    /// The destination's join is still being requested: stay.
    Wait,
    /// Leave; the caller joins the destination.
    Leave,
    /// The join was refused: stay in this server, as a Roblox client does
    /// when a teleport fails. Carries why (no credentials).
    Stay(String),
}

pub fn teleport_step() -> TeleportStep {
    if !TELEPORT_RESOLVER.load(std::sync::atomic::Ordering::SeqCst) {
        return TeleportStep::Leave;
    }
    let mut outcome = TELEPORT_OUTCOME.lock().unwrap();
    match outcome.as_ref() {
        None => TeleportStep::Wait,
        Some(Ok(crate::join_coordinator::JoinOutcome::Ready { .. })) => TeleportStep::Leave,
        Some(other) => {
            let why = match other {
                Ok(outcome) => format!("{outcome:?}"),
                Err(error) => error.clone(),
            };
            *outcome = None;
            drop(outcome);
            let _ = take_teleport();
            TeleportStep::Stay(why.chars().take(300).collect())
        }
    }
}

pub(crate) fn set_teleport_outcome(outcome: Result<crate::join_coordinator::JoinOutcome, String>) {
    *TELEPORT_OUTCOME.lock().unwrap() = Some(outcome);
}

/// The resolver's answer for the last teleport, once.
pub fn take_teleport_outcome() -> Option<Result<crate::join_coordinator::JoinOutcome, String>> {
    TELEPORT_OUTCOME.lock().unwrap().take()
}

static CHARACTER_PHYSICS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this process runs a live session whose predictor simulates the
/// local character (`--physics`). The Luau engine's own bounded physics then
/// leaves that character alone from the first frame: two simulators moving
/// one character fought, and the engine's copy (which took the character
/// before the first prediction arrived) kept it for the whole session.
pub fn set_character_physics(on: bool) {
    CHARACTER_PHYSICS.store(on, std::sync::atomic::Ordering::SeqCst);
}

pub fn character_physics() -> bool {
    CHARACTER_PHYSICS.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
mod teleport_tests {
    use super::TeleportRequest;
    use serde_json::json;

    #[test]
    fn a_server_teleport_request_keeps_its_credentials_out_of_reports() {
        // Player.OnTeleportInternal(RequestedFromServer, info), as a lobby's
        // TeleportToPrivateServer sends it (values made up).
        let info = json!([
            ["joinData", "{\"internalData\":{\"teleportType\":\"TeleportToPrivateServer\"}}"],
            ["auth", "{\"mac\":\"m\",\"ver\":5}"],
            ["reservedServerAccessCode", "11111111-2222-4333-8444-555555555555"],
            ["teleportToken", "secret.token.sig"],
            ["placeId", 89509567818589u64]
        ]);
        let request = TeleportRequest::from_info(14787381917, &info).unwrap();
        assert_eq!(request.place_id, 89509567818589);
        assert_eq!(request.access_code(), Some("11111111-2222-4333-8444-555555555555"));
        assert_eq!(request.teleport_token(), Some("secret.token.sig"));
        assert_eq!(request.teleport_type.as_deref(), Some("TeleportToPrivateServer"));
        let shown = format!("{} {:?}", request.summary(), request);
        for secret in ["11111111-2222", "secret.token", "\"m\""] {
            assert!(!shown.contains(secret), "{shown}");
        }
        assert!(TeleportRequest::from_info(0, &json!([])).is_none());
    }
}
