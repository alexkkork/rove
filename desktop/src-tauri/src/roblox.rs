//! Roblox web API calls. Public endpoints are called without a cookie; account
//! endpoints send only that account's own cookie, only to *.roblox.com.
use serde::Serialize;
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};

const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_SAFE_ID: u64 = 9_007_199_254_740_991;
/// Users per presence.roblox.com and users.roblox.com batch call.
const PRESENCE_BATCH: usize = 100;
/// Friends shown per page of the friends panel.
pub const FRIENDS_PAGE: usize = 50;
/// Most friends one listing reads (Roblox's own friend cap is 1000).
const FRIENDS_MAX: usize = 1000;

pub struct Rbx {
    http: reqwest::Client,
}

#[derive(Serialize, Clone)]
pub struct GameCard {
    pub place_id: u64,
    pub universe_id: Option<u64>,
    pub name: String,
    pub creator: String,
    pub verified: bool,
    pub players: Option<u64>,
    pub approval: Option<f64>,
    pub icon: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct GameDetails {
    pub place_id: u64,
    pub universe_id: u64,
    pub name: String,
    pub description: String,
    pub creator: String,
    pub verified: bool,
    pub playing: u64,
    pub visits: u64,
    pub max_players: u64,
    pub favorites: u64,
    pub approval: Option<f64>,
    pub genre: String,
    pub updated: String,
    pub icon: Option<String>,
    pub thumbnail: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct Server {
    pub id: String,
    pub playing: u64,
    pub max_players: u64,
    pub fps: Option<f64>,
    pub ping: Option<f64>,
}

#[derive(Serialize, Clone)]
pub struct Presence {
    pub user_id: u64,
    /// 0 offline, 1 online, 2 in game, 3 in Studio, 4 invisible.
    pub kind: u64,
    pub location: String,
    pub place_id: Option<u64>,
    pub job_id: Option<String>,
    pub universe_id: Option<u64>,
}

/// Why a request didn't reach Roblox, specific enough to act on (a DNS
/// failure, a refused or reset connection, a TLS/certificate problem, often a
/// proxy, VPN or filtered network). No cookies or query strings are included.
fn unreachable_reason(url: &str, e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "Roblox did not answer in time".to_owned();
    }
    let host = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "roblox.com".into());
    let mut chain = Vec::new();
    let mut source: Option<&dyn std::error::Error> = std::error::Error::source(e);
    while let Some(err) = source {
        chain.push(err.to_string());
        source = err.source();
    }
    let detail = chain.join(": ").to_lowercase();
    let why = if detail.contains("dns") || detail.contains("lookup") || detail.contains("resolve") || detail.contains("nodename") {
        "its address couldn't be looked up (DNS); a VPN, proxy or network filter may be blocking Roblox"
    } else if detail.contains("certificate") || detail.contains("tls") || detail.contains("ssl") || detail.contains("handshake") {
        "the secure connection failed (TLS/certificate); a proxy, antivirus or network filter may be intercepting it, or the computer's clock is wrong"
    } else if detail.contains("refused") {
        "the connection was refused; a firewall or network filter may be blocking Roblox"
    } else if detail.contains("reset") || detail.contains("broken pipe") || detail.contains("closed") {
        "the connection was cut off; a VPN, proxy or network filter may be interfering"
    } else {
        "the connection failed"
    };
    let raw: String = chain.last().cloned().unwrap_or_default().chars().take(160).collect();
    if raw.is_empty() {
        format!("Could not reach Roblox ({host}): {why}")
    } else {
        format!("Could not reach Roblox ({host}): {why} [{raw}]")
    }
}

impl Rbx {
    pub fn new() -> Self {
        let http = reqwest::Client::builder()
            .user_agent("Rove-Desktop/0.1")
            .timeout(Duration::from_secs(15))
            .connect_timeout(Duration::from_secs(8))
            .build()
            .expect("HTTP client");
        Self { http }
    }

    async fn call(
        &self,
        method: reqwest::Method,
        url: &str,
        cookie: Option<&str>,
        body: Option<&Value>,
    ) -> Result<Value, String> {
        let host_ok = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h == "roblox.com" || h.ends_with(".roblox.com")))
            .unwrap_or(false);
        if !host_ok {
            return Err("Refusing a request outside roblox.com".into());
        }
        let mut csrf: Option<String> = None;
        for _ in 0..2 {
            let mut request = self
                .http
                .request(method.clone(), url)
                .header("Accept", "application/json");
            if let Some(cookie) = cookie {
                request = request.header("Cookie", format!(".ROBLOSECURITY={cookie}"));
            }
            if let Some(token) = &csrf {
                request = request.header("x-csrf-token", token);
            }
            if let Some(body) = body {
                request = request.json(body);
            }
            // A failed connection never reached Roblox, so one retry is safe
            // for any method; it covers brief network or DNS hiccups.
            let retry = request.try_clone();
            let response = match request.send().await {
                Err(e) if e.is_connect() && retry.is_some() => {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    retry.unwrap().send().await
                }
                other => other,
            }
            .map_err(|e| unreachable_reason(url, &e))?;
            let status = response.status();
            if status.as_u16() == 403 && csrf.is_none() {
                if let Some(token) = response
                    .headers()
                    .get("x-csrf-token")
                    .and_then(|v| v.to_str().ok())
                {
                    csrf = Some(token.to_owned());
                    continue;
                }
            }
            let bytes = response.bytes().await.map_err(|_| "Roblox's reply was interrupted")?;
            if bytes.len() > MAX_BODY {
                return Err("Roblox's reply was too large".into());
            }
            if status.as_u16() == 401 {
                return Err("signed-out".into());
            }
            if status.as_u16() == 429 {
                return Err("Roblox is rate limiting; try again in a moment".into());
            }
            if !status.is_success() {
                return Err(roblox_error(&bytes)
                    .unwrap_or_else(|| format!("Roblox returned HTTP {}", status.as_u16())));
            }
            return serde_json::from_slice(&bytes).map_err(|_| "Roblox sent an unreadable reply".into());
        }
        Err("Roblox refused the request".into())
    }

    async fn get(&self, url: &str, cookie: Option<&str>) -> Result<Value, String> {
        self.call(reqwest::Method::GET, url, cookie, None).await
    }

    async fn post(&self, url: &str, cookie: Option<&str>, body: &Value) -> Result<Value, String> {
        self.call(reqwest::Method::POST, url, cookie, Some(body)).await
    }

    async fn patch(&self, url: &str, cookie: Option<&str>, body: &Value) -> Result<Value, String> {
        self.call(reqwest::Method::PATCH, url, cookie, Some(body)).await
    }

    /// Returns (user id, username, display name), or "signed-out".
    pub async fn authenticated(&self, cookie: &str) -> Result<(u64, String, String), String> {
        let v = self
            .get("https://users.roblox.com/v1/users/authenticated", Some(cookie))
            .await?;
        let id = v["id"].as_u64().filter(|id| *id > 0).ok_or("Roblox did not return an account")?;
        Ok((
            id,
            v["name"].as_str().unwrap_or_default().to_owned(),
            v["displayName"].as_str().unwrap_or_default().to_owned(),
        ))
    }

    pub async fn robux(&self, cookie: &str, user_id: u64) -> Option<i64> {
        self.get(
            &format!("https://economy.roblox.com/v1/users/{user_id}/currency"),
            Some(cookie),
        )
        .await
        .ok()?["robux"]
            .as_i64()
    }

    /// Presence for any number of users, in batches Roblox accepts (it
    /// refuses more than a few hundred ids per call; 100 is well inside).
    pub async fn presence(&self, cookie: &str, user_ids: &[u64]) -> Vec<Presence> {
        let mut out = Vec::new();
        for chunk in user_ids.chunks(PRESENCE_BATCH) {
            let Ok(v) = self
                .post(
                    "https://presence.roblox.com/v1/presence/users",
                    Some(cookie),
                    &json!({ "userIds": chunk }),
                )
                .await
            else {
                continue;
            };
            out.extend(v["userPresences"].as_array().into_iter().flatten().filter_map(parse_presence));
        }
        out
    }

    pub async fn headshots(&self, user_ids: &[u64]) -> HashMap<u64, String> {
        let mut out = HashMap::new();
        for chunk in user_ids.chunks(90) {
            let ids: Vec<String> = chunk.iter().map(u64::to_string).collect();
            let url = format!(
                "https://thumbnails.roblox.com/v1/users/avatar-headshot?userIds={}&size=150x150&format=Png&isCircular=false",
                ids.join(",")
            );
            if let Ok(v) = self.get(&url, None).await {
                for row in v["data"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(img)) = (row["targetId"].as_u64(), row["imageUrl"].as_str()) {
                        out.insert(id, img.to_owned());
                    }
                }
            }
        }
        out
    }

    async fn game_icons(&self, universe_ids: &[u64]) -> HashMap<u64, String> {
        let mut out = HashMap::new();
        for chunk in universe_ids.chunks(90) {
            let ids: Vec<String> = chunk.iter().map(u64::to_string).collect();
            let url = format!(
                "https://thumbnails.roblox.com/v1/games/icons?universeIds={}&size=256x256&format=Png&isCircular=false",
                ids.join(",")
            );
            if let Ok(v) = self.get(&url, None).await {
                for row in v["data"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(img)) = (row["targetId"].as_u64(), row["imageUrl"].as_str()) {
                        out.insert(id, img.to_owned());
                    }
                }
            }
        }
        out
    }

    /// Public game search (never sends a cookie).
    pub async fn search(&self, query: &str) -> Result<Vec<GameCard>, String> {
        let query = query.trim();
        if query.is_empty() || query.len() > 200 {
            return Err("Search needs 1–200 characters".into());
        }
        let session = uuid::Uuid::new_v4().to_string();
        let url = url::Url::parse_with_params(
            "https://apis.roblox.com/search-api/omni-search",
            &[("searchQuery", query), ("sessionId", session.as_str()), ("pageType", "all")],
        )
        .map_err(|e| e.to_string())?;
        let v = self.get(url.as_str(), None).await?;
        let mut seen = std::collections::HashSet::new();
        let mut results = Vec::new();
        for group in v["searchResults"].as_array().into_iter().flatten() {
            if group["contentGroupType"] != "Game" {
                continue;
            }
            for row in group["contents"].as_array().into_iter().flatten() {
                let Some(id) = row["rootPlaceId"].as_u64().filter(|id| *id > 0 && *id <= MAX_SAFE_ID) else {
                    continue;
                };
                if row["isSponsored"] == true || !seen.insert(id) {
                    continue;
                }
                let Some(name) = row["name"].as_str() else { continue };
                results.push(GameCard {
                    place_id: id,
                    universe_id: row["universeId"].as_u64().filter(|id| *id > 0),
                    name: name.trim().to_owned(),
                    creator: row["creatorName"].as_str().unwrap_or_default().to_owned(),
                    verified: row["creatorHasVerifiedBadge"] == true,
                    players: row["playerCount"].as_u64(),
                    approval: row["totalUpVotes"].as_u64().zip(row["totalDownVotes"].as_u64()).and_then(
                        |(up, down)| {
                            let total = up as f64 + down as f64;
                            (total > 0.0).then_some(up as f64 / total * 100.0)
                        },
                    ),
                    icon: None,
                });
                if results.len() == 36 {
                    break;
                }
            }
        }
        let universes: Vec<u64> = results.iter().filter_map(|g| g.universe_id).collect();
        let icons = self.game_icons(&universes).await;
        for game in &mut results {
            game.icon = game.universe_id.and_then(|u| icons.get(&u).cloned());
        }
        Ok(results)
    }

    pub async fn universe_of(&self, place_id: u64) -> Result<u64, String> {
        let v = self
            .get(&format!("https://apis.roblox.com/universes/v1/places/{place_id}/universe"), None)
            .await?;
        v["universeId"].as_u64().filter(|id| *id > 0).ok_or_else(|| "That place does not exist".into())
    }

    pub async fn game_details(&self, place_id: u64) -> Result<GameDetails, String> {
        if place_id == 0 || place_id > MAX_SAFE_ID {
            return Err("Place ID is invalid".into());
        }
        let universe = self.universe_of(place_id).await?;
        let games_url = format!("https://games.roblox.com/v1/games?universeIds={universe}");
        let votes_url = format!("https://games.roblox.com/v1/games/votes?universeIds={universe}");
        let thumbs_url = format!("https://thumbnails.roblox.com/v1/games/multiget/thumbnails?universeIds={universe}&countPerUniverse=1&defaults=true&size=768x432&format=Png&isCircular=false");
        let universes = [universe];
        let (games, votes, icons, thumbs) = tokio::join!(
            self.get(&games_url, None),
            self.get(&votes_url, None),
            self.game_icons(&universes),
            self.get(&thumbs_url, None),
        );
        let games = games?;
        let game = games["data"].get(0).ok_or("Roblox has no details for that place")?;
        let approval = votes.ok().and_then(|v| {
            let row = v["data"].get(0)?.clone();
            let up = row["upVotes"].as_f64()?;
            let down = row["downVotes"].as_f64()?;
            (up + down > 0.0).then_some(up / (up + down) * 100.0)
        });
        let thumbnail = thumbs.ok().and_then(|v| {
            v["data"].get(0)?["thumbnails"].get(0)?["imageUrl"].as_str().map(str::to_owned)
        });
        Ok(GameDetails {
            place_id,
            universe_id: universe,
            name: game["name"].as_str().unwrap_or("Untitled").trim().to_owned(),
            description: game["description"].as_str().unwrap_or_default().to_owned(),
            creator: game["creator"]["name"].as_str().unwrap_or_default().to_owned(),
            verified: game["creator"]["hasVerifiedBadge"] == true,
            playing: game["playing"].as_u64().unwrap_or(0),
            visits: game["visits"].as_u64().unwrap_or(0),
            max_players: game["maxPlayers"].as_u64().unwrap_or(0),
            favorites: game["favoritedCount"].as_u64().unwrap_or(0),
            approval,
            genre: game["genre"].as_str().unwrap_or_default().to_owned(),
            updated: game["updated"].as_str().unwrap_or_default().to_owned(),
            icon: icons.get(&universe).cloned(),
            thumbnail,
        })
    }

    pub async fn servers(&self, place_id: u64, cursor: Option<&str>) -> Result<(Vec<Server>, Option<String>), String> {
        self.servers_sorted(place_id, cursor, false).await
    }

    /// Public servers in Roblox's own order: `emptiest_first` asks Roblox for the
    /// emptiest servers (sortOrder=Asc, full ones left out) instead of the busiest.
    pub async fn servers_sorted(&self, place_id: u64, cursor: Option<&str>, emptiest_first: bool) -> Result<(Vec<Server>, Option<String>), String> {
        let (order, exclude_full) = if emptiest_first { ("Asc", true) } else { ("Desc", false) };
        let mut url = format!(
            "https://games.roblox.com/v1/games/{place_id}/servers/Public?sortOrder={order}&excludeFullGames={exclude_full}&limit=100"
        );
        if let Some(cursor) = cursor.filter(|c| !c.is_empty() && c.len() < 2048) {
            url.push_str("&cursor=");
            url.push_str(&url::form_urlencoded::byte_serialize(cursor.as_bytes()).collect::<String>());
        }
        let v = self.get(&url, None).await?;
        let servers = v["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| {
                Some(Server {
                    id: s["id"].as_str()?.to_owned(),
                    playing: s["playing"].as_u64().unwrap_or(0),
                    max_players: s["maxPlayers"].as_u64().unwrap_or(0),
                    fps: s["fps"].as_f64(),
                    ping: s["ping"].as_f64(),
                })
            })
            .collect();
        Ok((servers, v["nextPageCursor"].as_str().map(str::to_owned)))
    }

    pub async fn user_by_name(&self, name: &str) -> Result<(u64, String, String), String> {
        let v = self
            .post(
                "https://users.roblox.com/v1/usernames/users",
                None,
                &json!({"usernames": [name.trim_start_matches('@')], "excludeBannedUsers": true}),
            )
            .await?;
        let row = v["data"].get(0).ok_or("No Roblox user has that name")?;
        Ok((
            row["id"].as_u64().ok_or("No Roblox user has that name")?,
            row["name"].as_str().unwrap_or_default().to_owned(),
            row["displayName"].as_str().unwrap_or_default().to_owned(),
        ))
    }
}

/// Roblox's own message for a refused request, e.g. "You can not have more
/// free private servers on this experience." Bounded and single-line.
fn roblox_error(body: &[u8]) -> Option<String> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let e = v["errors"].get(0)?;
    let text = e["userFacingMessage"]
        .as_str()
        .filter(|t| !t.trim().is_empty() && *t != "Something went wrong")
        .or_else(|| e["message"].as_str())?
        .trim();
    (!text.is_empty()).then(|| text.chars().filter(|c| !c.is_control()).take(200).collect())
}

fn parse_presence(p: &Value) -> Option<Presence> {
    Some(Presence {
        user_id: p["userId"].as_u64()?,
        kind: p["userPresenceType"].as_u64().unwrap_or(0),
        location: p["lastLocation"].as_str().unwrap_or_default().to_owned(),
        place_id: p["placeId"].as_u64().filter(|id| *id > 0 && *id <= MAX_SAFE_ID),
        job_id: p["gameId"].as_str().filter(|j| !j.is_empty()).map(str::to_owned),
        universe_id: p["universeId"].as_u64().filter(|id| *id > 0),
    })
}

// ---------- friends ----------

#[derive(Serialize, Clone)]
pub struct Friend {
    pub user_id: u64,
    pub name: String,
    pub display_name: String,
    pub avatar: Option<String>,
    pub presence: Option<Presence>,
    /// The game they're in, when Roblox shows it.
    pub game: Option<String>,
    /// "joinable" (game and server visible), "game" (game visible, server
    /// hidden), "hidden" (in a game, nothing visible), "online", "studio",
    /// "offline".
    pub status: &'static str,
}

#[derive(Serialize, Clone)]
pub struct FriendsPage {
    pub total: usize,
    pub in_game: usize,
    pub online: usize,
    pub offset: usize,
    pub next: Option<usize>,
    pub friends: Vec<Friend>,
}

/// What Roblox lets this account see about a friend's whereabouts.
pub fn friend_status(p: Option<&Presence>) -> &'static str {
    match p {
        None => "offline",
        Some(p) => match p.kind {
            2 if p.place_id.is_some() && p.job_id.is_some() => "joinable",
            2 if p.place_id.is_some() => "game",
            2 => "hidden",
            1 => "online",
            3 => "studio",
            _ => "offline",
        },
    }
}

fn status_rank(status: &str) -> u8 {
    match status {
        "joinable" => 0,
        "game" => 1,
        "hidden" => 2,
        "online" => 3,
        "studio" => 4,
        _ => 5,
    }
}

/// In-game friends first (joinable ones first of all), then online, Studio,
/// offline. Ties keep Roblox's order (most recent friends first).
pub fn order_by_presence(ids: &[u64], presence: &HashMap<u64, Presence>) -> Vec<u64> {
    let mut ranked: Vec<(u8, usize, u64)> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| (status_rank(friend_status(presence.get(id))), i, *id))
        .collect();
    ranked.sort();
    ranked.into_iter().map(|(_, _, id)| id).collect()
}

// ---------- private servers ----------

#[derive(Serialize, Clone, Debug)]
pub struct OwnedPrivateServer {
    pub id: u64,
    pub name: String,
    pub playing: u64,
    pub max_players: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct PrivateServerInfo {
    pub universe_id: u64,
    pub root_place_id: u64,
    /// False when the game doesn't allow private servers.
    pub available: bool,
    /// Robux per month; 0 is free.
    pub price: u64,
    /// How many this account may own (free ones are usually limited to 1).
    pub limit: u64,
    /// The account's own, active private servers in this game.
    pub owned: Vec<OwnedPrivateServer>,
    pub robux: Option<i64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct PrivateServerLink {
    pub id: u64,
    pub name: String,
    pub place_id: u64,
    pub link: String,
}

/// The exact share-link shape the join path accepts.
pub fn valid_share_link(link: &str) -> bool {
    let Some(rest) = link.strip_prefix("https://www.roblox.com/share?code=") else { return false };
    let Some(code) = rest.strip_suffix("&type=Server") else { return false };
    code.len() == 32 && code.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Decide whether a create may go ahead, given what Roblox says now and the
/// price the user saw (and, for a paid server, confirmed).
pub fn check_create(info: &PrivateServerInfo, expected_price: u64) -> Result<(), String> {
    if !info.available {
        return Err("This game doesn't allow private servers".into());
    }
    if info.price != expected_price {
        return Err(format!(
            "The price changed to {} Robux; check it and confirm again",
            info.price
        ));
    }
    if info.owned.len() as u64 >= info.limit {
        return Err("This account already has as many private servers here as Roblox allows; use the existing one".into());
    }
    Ok(())
}

impl Rbx {
    /// Friend ids, most recent first. The legacy list returns every id in
    /// one call (names blank); fall back to the paged one if it goes away.
    async fn friend_ids(&self, cookie: &str, user_id: u64) -> Result<Vec<u64>, String> {
        let collect = |v: &Value, key: &str| -> Vec<u64> {
            v[key].as_array().into_iter().flatten().filter_map(|r| r["id"].as_u64()).collect()
        };
        if let Ok(v) = self
            .get(&format!("https://friends.roblox.com/v1/users/{user_id}/friends"), Some(cookie))
            .await
        {
            if v["data"].is_array() {
                let mut ids = collect(&v, "data");
                ids.truncate(FRIENDS_MAX);
                return Ok(ids);
            }
        }
        let mut ids = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..FRIENDS_MAX / 50 {
            let mut url = format!("https://friends.roblox.com/v1/users/{user_id}/friends/find?limit=50");
            if let Some(c) = &cursor {
                url.push_str("&cursor=");
                url.push_str(&url::form_urlencoded::byte_serialize(c.as_bytes()).collect::<String>());
            }
            let v = self.get(&url, Some(cookie)).await?;
            ids.extend(collect(&v, "PageItems"));
            match v["NextCursor"].as_str() {
                Some(next) if !next.is_empty() && next.len() < 1024 && ids.len() < FRIENDS_MAX => cursor = Some(next.to_owned()),
                _ => break,
            }
        }
        Ok(ids)
    }

    /// Names for up to any number of users (public, 100 per call).
    async fn user_names(&self, ids: &[u64]) -> HashMap<u64, (String, String)> {
        let mut out = HashMap::new();
        for chunk in ids.chunks(PRESENCE_BATCH) {
            if let Ok(v) = self
                .post(
                    "https://users.roblox.com/v1/users",
                    None,
                    &json!({"userIds": chunk, "excludeBannedUsers": false}),
                )
                .await
            {
                for row in v["data"].as_array().into_iter().flatten() {
                    if let Some(id) = row["id"].as_u64() {
                        out.insert(
                            id,
                            (
                                row["name"].as_str().unwrap_or_default().to_owned(),
                                row["displayName"].as_str().unwrap_or_default().to_owned(),
                            ),
                        );
                    }
                }
            }
        }
        out
    }

    async fn game_names(&self, universe_ids: &[u64]) -> HashMap<u64, String> {
        let mut out = HashMap::new();
        for chunk in universe_ids.chunks(50) {
            let ids: Vec<String> = chunk.iter().map(u64::to_string).collect();
            if let Ok(v) = self
                .get(&format!("https://games.roblox.com/v1/games?universeIds={}", ids.join(",")), None)
                .await
            {
                for row in v["data"].as_array().into_iter().flatten() {
                    if let (Some(id), Some(name)) = (row["id"].as_u64(), row["name"].as_str()) {
                        out.insert(id, name.trim().to_owned());
                    }
                }
            }
        }
        out
    }

    /// One page of an account's friends, in-game first, read with that
    /// account's own cookie (Roblox only shows a friend's game and server
    /// to their friends, and only if their privacy settings allow it).
    pub async fn friends_page(&self, cookie: &str, user_id: u64, offset: usize) -> Result<FriendsPage, String> {
        let ids = self.friend_ids(cookie, user_id).await?;
        let presence: HashMap<u64, Presence> =
            self.presence(cookie, &ids).await.into_iter().map(|p| (p.user_id, p)).collect();
        let ordered = order_by_presence(&ids, &presence);
        let count = |pred: fn(&str) -> bool| ids.iter().filter(|id| pred(friend_status(presence.get(id)))).count();
        let in_game = count(|s| matches!(s, "joinable" | "game" | "hidden"));
        let online = count(|s| s == "online");
        let offset = offset.min(ordered.len());
        let page: Vec<u64> = ordered.iter().skip(offset).take(FRIENDS_PAGE).copied().collect();
        let universes: Vec<u64> = page
            .iter()
            .filter_map(|id| presence.get(id))
            .filter(|p| p.kind == 2 && p.location.trim().is_empty())
            .filter_map(|p| p.universe_id)
            .collect();
        let (names, avatars, games) =
            tokio::join!(self.user_names(&page), self.headshots(&page), self.game_names(&universes));
        let friends = page
            .iter()
            .map(|id| {
                let p = presence.get(id).cloned();
                let (name, display) = names.get(id).cloned().unwrap_or_default();
                let game = p.as_ref().filter(|p| p.kind == 2).and_then(|p| {
                    let loc = p.location.trim();
                    if !loc.is_empty() && loc != "Website" {
                        Some(loc.to_owned())
                    } else {
                        p.universe_id.and_then(|u| games.get(&u).cloned())
                    }
                });
                Friend {
                    user_id: *id,
                    display_name: if display.is_empty() { name.clone() } else { display },
                    name,
                    avatar: avatars.get(id).cloned(),
                    status: friend_status(p.as_ref()),
                    presence: p,
                    game,
                }
            })
            .collect();
        let next = offset + FRIENDS_PAGE;
        Ok(FriendsPage {
            total: ids.len(),
            in_game,
            online,
            offset,
            next: (next < ordered.len()).then_some(next),
            friends,
        })
    }

    /// Whether the game sells private servers, for how much, and which ones
    /// this account already owns there.
    pub async fn private_server_info(&self, cookie: &str, user_id: u64, universe_id: u64) -> Result<PrivateServerInfo, String> {
        if universe_id == 0 || universe_id > MAX_SAFE_ID {
            return Err("That game is invalid".into());
        }
        let v = self
            .get(
                &format!("https://apis.roblox.com/private-servers-api/Universe-Private-Server-Settings?universeId={universe_id}"),
                Some(cookie),
            )
            .await?;
        let data = &v["privateServerData"];
        let root_place_id = v["rootPlaceId"].as_u64().filter(|id| *id > 0).ok_or("Roblox has no private server settings for that game")?;
        let available = data["isAvailable"] == true;
        let price = data["price"].as_u64().ok_or("Roblox didn't say what a private server costs here")?;
        let limit = data["privateServerLimit"].as_u64().unwrap_or(0);
        let (owned, robux) = tokio::join!(self.owned_private_servers(cookie, user_id, root_place_id), self.robux(cookie, user_id));
        Ok(PrivateServerInfo { universe_id, root_place_id, available, price, limit, owned: owned?, robux })
    }

    async fn owned_private_servers(&self, cookie: &str, user_id: u64, place_id: u64) -> Result<Vec<OwnedPrivateServer>, String> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..5 {
            let mut url = format!("https://games.roblox.com/v1/games/{place_id}/private-servers?limit=100&sortOrder=Asc");
            if let Some(c) = &cursor {
                url.push_str("&cursor=");
                url.push_str(&url::form_urlencoded::byte_serialize(c.as_bytes()).collect::<String>());
            }
            let v = self.get(&url, Some(cookie)).await?;
            for row in v["data"].as_array().into_iter().flatten() {
                if row["owner"]["id"].as_u64() != Some(user_id) {
                    continue;
                }
                let Some(id) = row["vipServerId"].as_u64().filter(|id| *id > 0) else { continue };
                out.push(OwnedPrivateServer {
                    id,
                    name: row["name"].as_str().unwrap_or_default().chars().take(60).collect(),
                    playing: row["playing"].as_u64().unwrap_or(0),
                    max_players: row["maxPlayers"].as_u64().unwrap_or(0),
                });
            }
            match v["nextPageCursor"].as_str() {
                Some(next) if !next.is_empty() && next.len() < 2048 => cursor = Some(next.to_owned()),
                _ => break,
            }
        }
        Ok(out)
    }

    /// A share link for a private server this account owns. Reuses the
    /// current link; only makes one when the server has none, so links
    /// already shared keep working.
    pub async fn private_server_link(&self, cookie: &str, server_id: u64) -> Result<PrivateServerLink, String> {
        if server_id == 0 || server_id > MAX_SAFE_ID {
            return Err("That private server is invalid".into());
        }
        let url = format!("https://games.roblox.com/v1/vip-servers/{server_id}");
        let mut v = self.get(&url, Some(cookie)).await.map_err(|e| {
            if e.starts_with("Roblox returned HTTP 403") { "Only the owner can share this private server".to_owned() } else { e }
        })?;
        if v["active"] != true {
            return Err("That private server isn't active (its subscription ended)".into());
        }
        if !v["link"].as_str().is_some_and(valid_share_link) {
            v = self.patch(&url, Some(cookie), &json!({"newJoinCode": true})).await?;
        }
        let link = v["link"].as_str().filter(|l| valid_share_link(l)).ok_or("Roblox didn't give a share link for that server")?;
        Ok(PrivateServerLink {
            id: server_id,
            name: v["name"].as_str().unwrap_or_default().chars().take(60).collect(),
            place_id: v["game"]["rootPlace"]["id"].as_u64().unwrap_or(0),
            link: link.to_owned(),
        })
    }

    /// Make a private server and return its share link. `expected_price`
    /// is the price the user saw; Roblox refuses the purchase if it differs,
    /// and this checks it first too.
    pub async fn private_server_create(
        &self,
        cookie: &str,
        user_id: u64,
        universe_id: u64,
        name: &str,
        expected_price: u64,
    ) -> Result<PrivateServerLink, String> {
        let info = self.private_server_info(cookie, user_id, universe_id).await?;
        check_create(&info, expected_price)?;
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(50).collect();
        let name = if name.is_empty() { "rove".to_owned() } else { name };
        let created = self
            .post(
                &format!("https://games.roblox.com/v1/games/vip-servers/{universe_id}"),
                Some(cookie),
                &json!({
                    "name": name,
                    "expectedPrice": expected_price,
                    "idempotencyKey": uuid::Uuid::new_v4().to_string(),
                }),
            )
            .await?;
        let id = created["vipServerId"].as_u64().filter(|id| *id > 0).ok_or("Roblox didn't confirm the new private server")?;
        self.private_server_link(cookie, id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pres(id: u64, kind: u64, place: Option<u64>, job: Option<&str>) -> Presence {
        Presence { user_id: id, kind, location: String::new(), place_id: place, job_id: job.map(str::to_owned), universe_id: None }
    }

    #[test]
    fn status_from_presence() {
        let job = "0b2c5f2e-9a2b-4c8e-9d43-3d3a0f5c6b7a";
        assert_eq!(friend_status(None), "offline");
        assert_eq!(friend_status(Some(&pres(1, 2, Some(5), Some(job)))), "joinable");
        assert_eq!(friend_status(Some(&pres(1, 2, Some(5), None))), "game");
        assert_eq!(friend_status(Some(&pres(1, 2, None, None))), "hidden");
        assert_eq!(friend_status(Some(&pres(1, 1, None, None))), "online");
        assert_eq!(friend_status(Some(&pres(1, 3, None, None))), "studio");
        assert_eq!(friend_status(Some(&pres(1, 0, None, None))), "offline");
        assert_eq!(friend_status(Some(&pres(1, 4, None, None))), "offline");
    }

    #[test]
    fn parses_presence_rows() {
        let row = json!({"userPresenceType":2,"lastLocation":"Nothing","placeId":121259883592610u64,"rootPlaceId":121259883592610u64,"gameId":"0b2c5f2e-9a2b-4c8e-9d43-3d3a0f5c6b7a","universeId":10775804573u64,"userId":7});
        let p = parse_presence(&row).unwrap();
        assert_eq!((p.place_id, p.universe_id, friend_status(Some(&p))), (Some(121259883592610), Some(10775804573), "joinable"));
        // Privacy: Roblox nulls the ids it won't show.
        let hidden = json!({"userPresenceType":2,"lastLocation":"","placeId":null,"rootPlaceId":null,"gameId":null,"universeId":null,"userId":8});
        assert_eq!(friend_status(parse_presence(&hidden).as_ref()), "hidden");
        let empty_job = json!({"userPresenceType":2,"lastLocation":"X","placeId":5,"gameId":"","userId":9});
        assert_eq!(friend_status(parse_presence(&empty_job).as_ref()), "game");
    }

    #[test]
    fn in_game_friends_first() {
        let job = "0b2c5f2e-9a2b-4c8e-9d43-3d3a0f5c6b7a";
        let ids = [1, 2, 3, 4, 5, 6, 7];
        let presence: HashMap<u64, Presence> = [
            pres(1, 0, None, None),
            pres(2, 1, None, None),
            pres(3, 2, None, None),
            pres(4, 2, Some(9), Some(job)),
            pres(6, 2, Some(9), None),
            pres(7, 2, Some(9), Some(job)),
        ]
        .into_iter()
        .map(|p| (p.user_id, p))
        .collect();
        // 5 has no presence row: offline, after 1 (Roblox order kept).
        assert_eq!(order_by_presence(&ids, &presence), vec![4, 7, 6, 3, 2, 1, 5]);
        assert!(order_by_presence(&[], &presence).is_empty());
    }

    #[test]
    fn share_link_shape() {
        assert!(valid_share_link("https://www.roblox.com/share?code=0123456789abcdef0123456789ABCDEF&type=Server"));
        assert!(!valid_share_link(""));
        assert!(!valid_share_link("https://www.roblox.com/share?code=0123&type=Server"));
        assert!(!valid_share_link("https://evil.example/share?code=0123456789abcdef0123456789abcdef&type=Server"));
        assert!(!valid_share_link("https://www.roblox.com/share?code=0123456789abcdef0123456789abcdef&type=ExperienceInvite"));
    }

    fn info(available: bool, price: u64, limit: u64, owned: usize) -> PrivateServerInfo {
        PrivateServerInfo {
            universe_id: 1,
            root_place_id: 2,
            available,
            price,
            limit,
            owned: (0..owned).map(|i| OwnedPrivateServer { id: i as u64 + 1, name: "x".into(), playing: 0, max_players: 10 }).collect(),
            robux: Some(0),
        }
    }

    #[test]
    fn create_money_rules() {
        assert!(check_create(&info(true, 0, 1, 0), 0).is_ok());
        assert!(check_create(&info(true, 200, u32::MAX as u64, 3), 200).is_ok());
        // Disabled, even though Roblox reports price 0 there.
        assert!(check_create(&info(false, 0, 0, 0), 0).unwrap_err().contains("doesn't allow"));
        // Price went up (or the UI showed free for a paid game): refuse.
        assert!(check_create(&info(true, 250, 99, 0), 200).unwrap_err().contains("price changed"));
        assert!(check_create(&info(true, 100, 99, 0), 0).unwrap_err().contains("price changed"));
        // Free limit reached: reuse instead of a duplicate.
        assert!(check_create(&info(true, 0, 1, 1), 0).unwrap_err().contains("existing"));
    }

    #[test]
    fn roblox_error_text() {
        let body = br#"{"errors":[{"code":30,"message":"You can not have more free private servers on this game.","userFacingMessage":"You can not have more free private servers on this experience."}]}"#;
        assert_eq!(roblox_error(body).unwrap(), "You can not have more free private servers on this experience.");
        assert_eq!(roblox_error(br#"{"errors":[{"code":0,"message":"Bad"}]}"#).unwrap(), "Bad");
        assert!(roblox_error(b"<html>").is_none());
    }

    /// Live check against Roblox with a test account, never run by default:
    /// ROVE_LIVE_COOKIE_FILE=<file> ROVE_LIVE_UNIVERSE=<id> cargo test live_ -- --ignored --nocapture
    /// Reads only; it never creates a private server. Prints no secrets.
    #[tokio::test]
    #[ignore]
    async fn live_friends_and_private_servers() {
        let path = std::env::var("ROVE_LIVE_COOKIE_FILE").expect("ROVE_LIVE_COOKIE_FILE");
        let raw = std::fs::read_to_string(path).unwrap();
        let cookie = raw.trim().trim_start_matches(".ROBLOSECURITY=");
        let rbx = Rbx::new();
        let (user_id, name, _) = rbx.authenticated(cookie).await.unwrap();
        let page = rbx.friends_page(cookie, user_id, 0).await.unwrap();
        println!("{name}: {} friends, {} in game, {} online, page {}, next {:?}", page.total, page.in_game, page.online, page.friends.len(), page.next);
        // Paging and names on a public friend list (another user's).
        if let Some(other) = std::env::var("ROVE_LIVE_FRIENDS_OF").ok().and_then(|v| v.parse::<u64>().ok()) {
            let first = rbx.friends_page(cookie, other, 0).await.unwrap();
            println!("user {other}: {} friends, {} in game, {} online, page {}, next {:?}", first.total, first.in_game, first.online, first.friends.len(), first.next);
            for f in first.friends.iter().take(5) {
                println!("  {} (@{}) {} avatar {} game {:?}", f.display_name, f.name, f.status, f.avatar.is_some(), f.game);
            }
            if let Some(next) = first.next {
                let second = rbx.friends_page(cookie, other, next).await.unwrap();
                println!("  page 2 from {}: {} friends, next {:?}, named {}", second.offset, second.friends.len(), second.next, second.friends.iter().filter(|f| !f.name.is_empty()).count());
            }
        }
        let universe: u64 = std::env::var("ROVE_LIVE_UNIVERSE").unwrap_or("10775804573".into()).parse().unwrap();
        let info = rbx.private_server_info(cookie, user_id, universe).await.unwrap();
        println!("available {} price {} limit {} owned {:?} robux {:?}", info.available, info.price, info.limit, info.owned.iter().map(|o| o.id).collect::<Vec<_>>(), info.robux);
        for owned in &info.owned {
            let link = rbx.private_server_link(cookie, owned.id).await.unwrap();
            println!("server {} '{}' place {} link valid {}", link.id, link.name, link.place_id, valid_share_link(&link.link));
        }
        let refused = rbx.private_server_create(cookie, user_id, universe, "rove", info.price + 1).await;
        println!("create with a wrong price: {:?}", refused.map(|l| l.id));
        // ROVE_LIVE_CREATE=1 makes one, but only a FREE one, through the
        // same path as the app, and writes its link (0600) to ROVE_LIVE_LINK_OUT.
        if std::env::var("ROVE_LIVE_CREATE").as_deref() == Ok("1") && info.available && info.price == 0 && (info.owned.len() as u64) < info.limit {
            let made = rbx.private_server_create(cookie, user_id, universe, "rove", 0).await.unwrap();
            println!("created {} '{}' place {} link valid {}", made.id, made.name, made.place_id, valid_share_link(&made.link));
            if let Ok(out) = std::env::var("ROVE_LIVE_LINK_OUT") {
                use std::os::unix::fs::OpenOptionsExt;
                use std::io::Write;
                let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(out).unwrap();
                write!(f, "{}", json!({"url": made.link})).unwrap();
            }
            let again = rbx.private_server_info(cookie, user_id, universe).await.unwrap();
            println!("after create: owned {:?}; a second free create is refused: {:?}", again.owned.iter().map(|o| o.id).collect::<Vec<_>>(), check_create(&again, 0).is_err());
        }
    }
}
