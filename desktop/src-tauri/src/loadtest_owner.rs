//! The load test's abuse guard: bots only ever join an experience the
//! signed-in creator account can edit.
//!
//! Roblox answers that question itself. With the creator account's own
//! cookie (straight to roblox.com, never through a proxy):
//! - `users.roblox.com/v1/users/authenticated`: who the account is;
//! - `apis.roblox.com/universes/v1/places/{place}/universe`: which experience
//!   the place belongs to;
//! - `develop.roblox.com/v1/universes/{universe}`: its creator (a user or a
//!   group), name, root place and whether it is archived;
//! - `develop.roblox.com/v1/universes/multiget/permissions?ids=`: whether
//!   Roblox lets this account manage the experience (`canManage`: its
//!   creator, or a group role allowed to manage the group's experiences) or
//!   edit it in Team Create (`canCloudEdit`: collaborators);
//! - for group experiences, `develop.roblox.com/v1/user/groups/canmanage`:
//!   the groups whose experiences the account may manage.
//!
//! `decide` reads those replies (pure, so tests feed it recorded ones). It
//! allows only when Roblox says the account can manage or edit the universe,
//! and fails closed: an unreadable or missing answer is a refusal.
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;

const MAX_PLACE_ID: u64 = (1 << 53) - 1;

/// The Roblox calls the check needs, so tests can answer them.
#[allow(async_fn_in_trait)]
pub trait CreatorApi {
    async fn whoami(&self, cookie: &str) -> Result<(u64, String), String>;
    async fn universe_of(&self, place_id: u64) -> Result<u64, String>;
    async fn universe(&self, cookie: &str, universe_id: u64) -> Result<Value, String>;
    async fn permissions(&self, cookie: &str, universe_ids: &[u64]) -> Result<Value, String>;
    async fn manageable_groups(&self, cookie: &str) -> Result<Value, String>;
    async fn universes(&self, cookie: &str, group: Option<u64>, cursor: Option<&str>) -> Result<Value, String>;
    async fn icons(&self, _universe_ids: &[u64]) -> HashMap<u64, String> {
        HashMap::new()
    }
}

impl CreatorApi for crate::roblox::Rbx {
    async fn whoami(&self, cookie: &str) -> Result<(u64, String), String> {
        self.authenticated(cookie).await.map(|(id, name, _)| (id, name))
    }
    async fn universe_of(&self, place_id: u64) -> Result<u64, String> {
        crate::roblox::Rbx::universe_of(self, place_id).await
    }
    async fn universe(&self, cookie: &str, universe_id: u64) -> Result<Value, String> {
        self.develop_universe(cookie, universe_id).await
    }
    async fn permissions(&self, cookie: &str, universe_ids: &[u64]) -> Result<Value, String> {
        self.develop_permissions(cookie, universe_ids).await
    }
    async fn manageable_groups(&self, cookie: &str) -> Result<Value, String> {
        self.develop_manageable_groups(cookie).await
    }
    async fn universes(&self, cookie: &str, group: Option<u64>, cursor: Option<&str>) -> Result<Value, String> {
        self.develop_universes(cookie, group, cursor).await
    }
    async fn icons(&self, universe_ids: &[u64]) -> HashMap<u64, String> {
        self.universe_icons(universe_ids).await
    }
}

/// One thing the check looked at, as the app shows it.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Check {
    pub label: String,
    pub ok: bool,
}

fn check(label: impl Into<String>, ok: bool) -> Check {
    Check { label: label.into(), ok }
}

/// Permission to load test one place, as Roblox confirmed it.
#[derive(Serialize, Clone, Debug)]
pub struct Grant {
    pub place_id: u64,
    pub universe_id: u64,
    pub root_place_id: u64,
    pub name: String,
    /// "User" or "Group".
    pub creator_type: String,
    pub creator_id: u64,
    pub creator_name: String,
    /// owner, group, manager or collaborator.
    pub role: String,
    pub role_text: String,
    pub user_id: u64,
    pub user_name: String,
    /// Not public (private or unpublished): only accounts with access join.
    pub private: bool,
    pub checks: Vec<Check>,
    pub checked_at: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Refusal {
    pub message: String,
    pub checks: Vec<Check>,
}

impl Refusal {
    fn new(message: impl Into<String>, checks: Vec<Check>) -> Self {
        Self { message: message.into(), checks }
    }
}

/// An experience the account can edit, for the picker.
#[derive(Serialize, Clone, Debug)]
pub struct EditableGame {
    pub universe_id: u64,
    pub place_id: u64,
    pub name: String,
    pub creator_type: String,
    pub creator_name: String,
    pub role: String,
    pub private: bool,
    pub updated: String,
    pub icon: Option<String>,
}

fn perm_of(perms: &Value, universe_id: u64) -> Option<(bool, bool)> {
    perms["data"]
        .as_array()?
        .iter()
        .find(|p| p["universeId"].as_u64() == Some(universe_id))
        .map(|p| (p["canManage"] == true, p["canCloudEdit"] == true))
}

fn group_ids(groups: &Value) -> Vec<u64> {
    groups["data"].as_array().into_iter().flatten().filter_map(|g| g["id"].as_u64()).collect()
}

/// Whether `user_id` may load test `place_id`, from Roblox's replies.
/// `groups` is only read for group experiences (Null otherwise).
pub fn decide(user_id: u64, user_name: &str, place_id: u64, universe_id: u64, info: &Value, perms: &Value, groups: &Value) -> Result<Grant, Refusal> {
    let mut checks = vec![
        check(format!("Signed in as {user_name} (user {user_id})"), true),
        check(format!("Place {place_id} belongs to experience {universe_id}"), true),
    ];
    if info["id"].as_u64() != Some(universe_id) {
        checks.push(check("Roblox described a different experience", false));
        return Err(Refusal::new("Roblox didn't describe this experience, so Rove can't confirm you may edit it. Nothing was started.", checks));
    }
    let name = info["name"].as_str().unwrap_or("this experience").trim().to_owned();
    let creator_type = info["creatorType"].as_str().unwrap_or("").to_owned();
    let creator_id = info["creatorTargetId"].as_u64().unwrap_or(0);
    let creator_name = info["creatorName"].as_str().unwrap_or("").to_owned();
    let creator_text = match creator_type.as_str() {
        "Group" => format!("the group {creator_name} ({creator_id})"),
        "User" => format!("{creator_name} (user {creator_id})"),
        _ => "an unknown creator".to_owned(),
    };
    checks.push(check(format!("“{name}” was made by {creator_text}"), true));
    if info["isArchived"] == true {
        checks.push(check("The experience is archived", false));
        return Err(Refusal::new(format!("“{name}” is archived. Restore it on create.roblox.com first."), checks));
    }
    let Some((can_manage, can_edit)) = perm_of(perms, universe_id) else {
        checks.push(check("Roblox didn't say what this account may do there", false));
        return Err(Refusal::new("Roblox didn't confirm this account's permissions for that experience. Nothing was started; try again in a moment.", checks));
    };
    checks.push(check(format!("Roblox: may manage {}", if can_manage { "yes" } else { "no" }), can_manage));
    checks.push(check(format!("Roblox: may edit in Team Create {}", if can_edit { "yes" } else { "no" }), can_edit));
    let own = creator_type == "User" && creator_id == user_id;
    let group_manager = creator_type == "Group" && group_ids(groups).contains(&creator_id);
    if creator_type == "Group" {
        checks.push(check(
            if group_manager { "You may manage this group's experiences" } else { "You may not manage this group's experiences" },
            group_manager,
        ));
    }
    let (role, role_text) = if own && can_manage {
        ("owner", "You made this experience".to_owned())
    } else if own {
        // Roblox names this account the creator but doesn't confirm it may
        // manage it: fail closed.
        return Err(Refusal::new(format!("Roblox didn't confirm that {user_name} may manage “{name}”. Nothing was started."), checks));
    } else if group_manager && can_manage {
        ("group", format!("You manage {creator_name}'s experiences"))
    } else if can_manage {
        ("manager", "Roblox lets this account manage it".to_owned())
    } else if can_edit {
        ("collaborator", "You're a Team Create collaborator".to_owned())
    } else {
        return Err(Refusal::new(
            format!(
                "{user_name} can't edit “{name}” (made by {creator_text}). Load tests only run on experiences your account can edit: your own, your group's (with permission to manage its experiences) or ones you collaborate on in Team Create."
            ),
            checks,
        ));
    };
    Ok(Grant {
        place_id,
        universe_id,
        root_place_id: info["rootPlaceId"].as_u64().unwrap_or(place_id),
        name,
        creator_type,
        creator_id,
        creator_name,
        role: role.to_owned(),
        role_text,
        user_id,
        user_name: user_name.to_owned(),
        private: info["privacyType"].as_str().is_some_and(|p| p != "Public"),
        checks,
        checked_at: crate::util::now_ms(),
    })
}

/// Asks Roblox whether this account may load test `place_id`.
pub async fn verify<A: CreatorApi>(api: &A, cookie: &str, place_id: u64) -> Result<Grant, Refusal> {
    if place_id == 0 || place_id > MAX_PLACE_ID {
        return Err(Refusal::new("That isn't a place ID", vec![]));
    }
    let (user_id, user_name) = match api.whoami(cookie).await {
        Ok(u) => u,
        Err(e) if e == "signed-out" => return Err(Refusal::new("The creator account isn't signed in any more; add it again.", vec![check("Signed in", false)])),
        Err(e) => return Err(Refusal::new(format!("Couldn't confirm who the creator account is: {e}"), vec![check("Signed in", false)])),
    };
    let universe_id = match api.universe_of(place_id).await {
        Ok(u) => u,
        Err(e) => return Err(Refusal::new(format!("Couldn't find place {place_id}: {e}"), vec![check(format!("Signed in as {user_name}"), true)])),
    };
    let fail = |what: &str, e: String| {
        Refusal::new(
            format!("Couldn't confirm with Roblox that {user_name} may edit this experience ({what}: {e}). Nothing was started."),
            vec![check(format!("Signed in as {user_name}"), true), check(format!("Read {what}"), false)],
        )
    };
    let info = api.universe(cookie, universe_id).await.map_err(|e| fail("the experience", e))?;
    let perms = api.permissions(cookie, &[universe_id]).await.map_err(|e| fail("permissions", e))?;
    let groups = if info["creatorType"] == "Group" {
        api.manageable_groups(cookie).await.map_err(|e| fail("groups", e))?
    } else {
        Value::Null
    };
    decide(user_id, &user_name, place_id, universe_id, &info, &perms, &groups)
}

fn role_of(u: &Value, user_id: u64, manageable: &[u64], can_manage: bool, can_edit: bool) -> Option<&'static str> {
    let creator = u["creatorTargetId"].as_u64().unwrap_or(0);
    match (u["creatorType"].as_str(), can_manage, can_edit) {
        (Some("User"), true, _) if creator == user_id => Some("owner"),
        (Some("Group"), true, _) if manageable.contains(&creator) => Some("group"),
        (_, true, _) => Some("manager"),
        (_, false, true) => Some("collaborator"),
        _ => None,
    }
}

/// The experiences this account can edit: its own and those of the groups
/// whose experiences it may manage, each confirmed by the permissions call.
/// (Roblox has no list of Team Create collaborations; those are checked by
/// place ID with `verify`.)
pub async fn editable_games<A: CreatorApi>(api: &A, cookie: &str) -> Result<(u64, String, Vec<EditableGame>), String> {
    let (user_id, user_name) = api.whoami(cookie).await.map_err(|e| if e == "signed-out" { "The creator account isn't signed in any more; add it again.".to_owned() } else { e })?;
    let mut found: Vec<Value> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..2 {
        let page = api.universes(cookie, None, cursor.as_deref()).await?;
        found.extend(page["data"].as_array().cloned().unwrap_or_default());
        cursor = page["nextPageCursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    let groups = api.manageable_groups(cookie).await.unwrap_or(Value::Null);
    let manageable = group_ids(&groups);
    for g in manageable.iter().take(10) {
        if let Ok(page) = api.universes(cookie, Some(*g), None).await {
            found.extend(page["data"].as_array().cloned().unwrap_or_default());
        }
    }
    let mut seen = std::collections::HashSet::new();
    found.retain(|u| u["id"].as_u64().is_some_and(|id| seen.insert(id)) && u["isArchived"] != true);
    let ids: Vec<u64> = found.iter().filter_map(|u| u["id"].as_u64()).collect();
    let mut perms: Vec<Value> = Vec::new();
    for chunk in ids.chunks(50) {
        let reply = api.permissions(cookie, chunk).await?;
        perms.extend(reply["data"].as_array().cloned().unwrap_or_default());
    }
    let perms = json!({ "data": perms });
    let icons = api.icons(&ids).await;
    let mut games = Vec::new();
    for u in &found {
        let id = u["id"].as_u64().unwrap_or(0);
        let Some((can_manage, can_edit)) = perm_of(&perms, id) else { continue };
        let Some(role) = role_of(u, user_id, &manageable, can_manage, can_edit) else { continue };
        let Some(place_id) = u["rootPlaceId"].as_u64().filter(|p| *p > 0) else { continue };
        games.push(EditableGame {
            universe_id: id,
            place_id,
            name: u["name"].as_str().unwrap_or("Untitled").trim().to_owned(),
            creator_type: u["creatorType"].as_str().unwrap_or("").to_owned(),
            creator_name: u["creatorName"].as_str().unwrap_or("").to_owned(),
            role: role.to_owned(),
            private: u["privacyType"].as_str().is_some_and(|p| p != "Public"),
            updated: u["updated"].as_str().unwrap_or("").to_owned(),
            icon: icons.get(&id).cloned(),
        });
    }
    Ok((user_id, user_name, games))
}
