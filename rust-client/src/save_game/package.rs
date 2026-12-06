//! Turning a finished save folder into one zip: the place file converted to
//! binary `.rbxl` (Studio-loadable fixes applied), the place's assets
//! downloaded with the account's own Roblox session, a README, and every log.
use super::set_progress;
use crate::allocation::RobloxSession;
use rbx_dom_weak::{types::Variant, ustr, WeakDom};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::{self, File},
    io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// Assets downloaded per save, at most.
pub const MAX_ASSETS: usize = 20_000;
pub const MAX_ASSET_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_ASSETS_TOTAL: u64 = 6 * 1024 * 1024 * 1024;
pub const ASSET_TIME_LIMIT: Duration = Duration::from_secs(20 * 60);
const DOWNLOADERS: usize = 12;
/// Sessions locating assets at once (asset delivery rate-limits by address).
const LOCATORS: usize = 6;

pub struct Inputs {
    pub dir: PathBuf,
    pub account: Option<RobloxSession>,
    pub place_id: Option<u64>,
    pub meta: Value,
    pub capture: Value,
    pub session: Value,
    pub seconds: f64,
}

/// Top-level services Studio keeps in a place file. Anything else the client
/// has at the top (CoreGui, Stats, RunService, ...) is left out.
const KEEP_SERVICES: &[&str] = &[
    "Workspace", "Players", "Lighting", "MaterialService", "ReplicatedFirst", "ReplicatedStorage",
    "ServerScriptService", "ServerStorage", "StarterGui", "StarterPack", "StarterPlayer", "Teams",
    "SoundService", "Chat", "TextChatService", "LocalizationService", "TestService", "VoiceChatService",
    "ProximityPromptService", "InsertService", "JointsService", "HttpService", "CollectionService",
    "PhysicsService", "TweenService", "BadgeService", "Debris", "GroupService", "MarketplaceService",
    "PolicyService", "AvatarEditorService", "SocialService", "TeleportService", "ServiceVisibilityService",
    "VRService", "CaptureService", "GamePassService", "AssetService", "LodDataService", "GuiService",
    "ContextActionService", "UserInputService", "RunService", "TextService", "PathfindingService",
    "NetworkClient", "UGCValidationService", "AnimationClipProvider", "TouchInputService", "Selection",
];

/// Classes that cannot be created in Studio; their instances are saved as a
/// Folder of the same name (children kept) with the original class in the
/// `RoveOriginalClass` attribute.
const AS_FOLDER: &[&str] = &[
    "Player", "PlayerGui", "Backpack", "PlayerScripts", "PlayerMouse", "Mouse", "StarterGear",
    "NetworkReplicator", "ClientReplicator", "CoreGui", "PluginGuiService", "Stats",
];

fn variant_uri(value: &Variant) -> Vec<String> {
    match value {
        Variant::Content(content) => content.as_uri().map(|s| vec![s.to_owned()]).unwrap_or_default(),
        Variant::ContentId(id) => vec![id.as_str().to_owned()],
        Variant::String(text) if text.len() < 512 => vec![text.clone()],
        Variant::Font(font) => vec![font.family.clone()],
        _ => Vec::new(),
    }
}

/// The asset id in a Roblox asset address, if it names one.
pub fn asset_id(uri: &str) -> Option<u64> {
    let text = uri.trim();
    let lower = text.to_ascii_lowercase();
    let digits = if let Some(rest) = lower.strip_prefix("rbxassetid://") {
        rest.trim()
    } else if lower.contains("roblox.com/asset") || lower.contains("assetdelivery.roblox.com") {
        let at = lower.find("id=")?;
        &lower[at + 3..]
    } else {
        return None;
    };
    let digits: String = digits.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok().filter(|id| *id > 0)
}

fn attribute_folder(class: &str) -> Variant {
    let mut attributes = rbx_dom_weak::types::Attributes::new();
    attributes.insert("RoveOriginalClass".to_owned(), Variant::String(class.to_owned()));
    Variant::Attributes(attributes)
}

/// Make the decoded place loadable in Studio: drop top-level instances that
/// are not place services, and turn instances of classes Studio cannot
/// create into Folders. Returns notes on what changed.
pub fn fix_for_studio(dom: &mut WeakDom) -> Vec<String> {
    let mut notes = Vec::new();
    let root = dom.root_ref();
    let top: Vec<_> = dom.get_by_ref(root).map(|r| r.children().to_vec()).unwrap_or_default();
    let mut dropped = Vec::new();
    let mut nil_folder = None;
    let mut storage = None;
    for child in top {
        let Some(inst) = dom.get_by_ref(child) else { continue };
        let class = inst.class.as_str().to_owned();
        if inst.name == "Nil Instances" && class == "Folder" {
            nil_folder = Some(child);
            continue;
        }
        if class == "ReplicatedStorage" {
            storage = Some(child);
        }
        if !KEEP_SERVICES.contains(&class.as_str()) {
            dropped.push(format!("{class} ({} descendants)", dom.descendants_of(child).count().saturating_sub(1)));
            dom.destroy(child);
        }
    }
    // Studio only keeps services at the top of a place: the nil-parented
    // instances go in ReplicatedStorage, where nothing runs or renders.
    if let (Some(folder), Some(storage)) = (nil_folder, storage) {
        dom.transfer_within(folder, storage);
        if let Some(inst) = dom.get_by_ref_mut(folder) {
            inst.name = "Rove Nil Instances".into();
        }
    }
    if !dropped.is_empty() {
        notes.push(format!("left out client-only services: {}", dropped.join(", ")));
    }
    let refs: Vec<_> = dom.descendants().map(|i| i.referent()).collect();
    let mut folded = BTreeMap::<String, usize>::new();
    for referent in refs {
        let Some(inst) = dom.get_by_ref_mut(referent) else { continue };
        let class = inst.class.as_str().to_owned();
        if AS_FOLDER.contains(&class.as_str()) {
            inst.class = ustr("Folder");
            inst.properties.clear();
            inst.properties.insert(ustr("Attributes"), attribute_folder(&class));
            *folded.entry(class).or_default() += 1;
        }
    }
    if !folded.is_empty() {
        notes.push(format!(
            "saved as Folders (Studio cannot create these classes; RoveOriginalClass attribute keeps the class): {}",
            folded.iter().map(|(c, n)| format!("{c} x{n}")).collect::<Vec<_>>().join(", ")
        ));
    }
    notes
}

/// Every asset id the place refers to, with the properties naming it.
/// Where the place uses one asset: how many times, and which properties.
#[derive(Default, Debug)]
pub struct AssetRefs {
    pub uses: usize,
    pub properties: BTreeSet<String>,
}

pub fn collect_assets(dom: &WeakDom) -> BTreeMap<u64, AssetRefs> {
    let mut out: BTreeMap<u64, AssetRefs> = BTreeMap::new();
    for inst in dom.descendants() {
        for (name, value) in &inst.properties {
            for uri in variant_uri(value) {
                if let Some(id) = asset_id(&uri) {
                    let refs = out.entry(id).or_default();
                    refs.uses += 1;
                    if refs.properties.len() < 16 {
                        refs.properties.insert(format!("{}.{}", inst.class, name));
                    }
                }
            }
        }
    }
    out
}

/// Convert `place.rbxlx` into `place.rbxl`. Returns (instances, notes, asset refs).
pub fn convert_place(xml: &Path, out: &Path) -> Result<(usize, Vec<String>, BTreeMap<u64, AssetRefs>), String> {
    let read = |behavior| -> Result<WeakDom, String> {
        let reader = BufReader::with_capacity(1024 * 1024, File::open(xml).map_err(|e| e.to_string())?);
        let options = rbx_xml::DecodeOptions::new().property_behavior(behavior);
        rbx_xml::from_reader(reader, options).map_err(|e| format!("reading the saved place failed: {e}"))
    };
    let mut fallback_note = None;
    let mut dom = match read(rbx_xml::DecodePropertyBehavior::ReadUnknown) {
        Ok(dom) => dom,
        // A value rbx-dom cannot migrate: read the properties as written.
        Err(first) => {
            fallback_note = Some(format!("properties were converted without rbx-dom's reflection ({first})"));
            read(rbx_xml::DecodePropertyBehavior::NoReflection)?
        }
    };
    let mut notes = fix_for_studio(&mut dom);
    notes.extend(fallback_note);
    let assets = collect_assets(&dom);
    let roots: Vec<_> = dom.get_by_ref(dom.root_ref()).map(|r| r.children().to_vec()).unwrap_or_default();
    let writer = BufWriter::with_capacity(1024 * 1024, File::create(out).map_err(|e| e.to_string())?);
    rbx_binary::to_writer(writer, &dom, &roots).map_err(|e| format!("writing the .rbxl failed: {e}"))?;
    let count = dom.descendants().count().saturating_sub(1);
    Ok((count, notes, assets))
}

/// Read a `.rbxl` back: instance count by class (a check the file parses).
pub fn verify_rbxl(path: &Path) -> Result<(usize, BTreeMap<String, usize>), String> {
    let reader = BufReader::new(File::open(path).map_err(|e| e.to_string())?);
    let dom = rbx_binary::from_reader(reader).map_err(|e| format!("the .rbxl does not parse: {e}"))?;
    let mut classes = BTreeMap::new();
    for inst in dom.descendants().skip(1) {
        *classes.entry(inst.class.to_string()).or_default() += 1;
    }
    Ok((dom.descendants().count().saturating_sub(1), classes))
}

fn sniff(bytes: &[u8]) -> (&'static str, &'static str) {
    let starts = |p: &[u8]| bytes.starts_with(p);
    if starts(b"\x89PNG") {
        ("png", "image")
    } else if starts(&[0xff, 0xd8, 0xff]) {
        ("jpg", "image")
    } else if starts(b"GIF8") {
        ("gif", "image")
    } else if starts(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        ("webp", "image")
    } else if starts(b"\xabKTX") || starts(b"KTX") {
        ("ktx", "texture")
    } else if starts(b"DDS ") {
        ("dds", "texture")
    } else if starts(b"OggS") {
        ("ogg", "audio")
    } else if starts(b"ID3") || (bytes.len() > 1 && bytes[0] == 0xff && bytes[1] & 0xe0 == 0xe0) {
        ("mp3", "audio")
    } else if starts(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") {
        ("wav", "audio")
    } else if starts(b"fLaC") {
        ("flac", "audio")
    } else if starts(b"<roblox!") {
        ("rbxm", "model")
    } else if starts(b"<roblox") {
        ("rbxmx", "model")
    } else if starts(b"version ") {
        ("mesh", "mesh")
    } else if starts(&[0x1a, 0x45, 0xdf, 0xa3]) {
        ("webm", "video")
    } else if starts(b"{") || starts(b"[") {
        ("json", "data")
    } else {
        ("bin", "other")
    }
}

struct Downloaded {
    file: Option<String>,
    bytes: u64,
    kind: &'static str,
    error: Option<String>,
    asset_type: Option<i64>,
}

/// Ask asset delivery where an asset is (one id), retrying when rate limited.
fn locate_one(account: &mut RobloxSession, id: u64) -> Result<(String, Option<i64>), String> {
    let mut wait = Duration::from_millis(500);
    let mut attempt = 0;
    let reply = loop {
        let reply = account
            .request("assetdelivery.roblox.com", &format!("/v2/assetId/{id}"), "GET", None, false)
            .map_err(|_| "delivery request failed".to_owned())?;
        let retry = reply.http_status == 429 || (500..600).contains(&reply.http_status);
        if !retry || attempt >= 6 {
            break reply;
        }
        attempt += 1;
        std::thread::sleep(wait);
        wait = (wait * 2).min(Duration::from_secs(10));
    };
    if reply.challenge_present {
        return Err("Roblox asked for a challenge".into());
    }
    if reply.http_status != 200 {
        return Err(format!("HTTP {}", reply.http_status));
    }
    let data = reply.data.ok_or("empty delivery reply")?;
    let asset_type = data.get("assetTypeId").and_then(Value::as_i64);
    let location = crate::animation_assets::delivery_location(&data).map_err(|e| format!("{e:?}"))?;
    Ok((location, asset_type))
}

/// Locate up to 100 assets in one asset-delivery batch call. Ids missing
/// from the answer are left out (the caller asks for them one by one).
fn locate_batch(account: &mut RobloxSession, ids: &[u64]) -> Option<HashMap<u64, Result<(String, Option<i64>), String>>> {
    let body = Value::Array(ids.iter().map(|id| json!({"assetId": id, "requestId": id.to_string()})).collect());
    let mut out = HashMap::new();
    let mut wait = Duration::from_millis(1000);
    for attempt in 0..6 {
        let Ok(reply) = account.request("assetdelivery.roblox.com", "/v2/assets/batch", "POST", Some(&body), true) else {
            return None;
        };
        if reply.http_status == 429 || (500..600).contains(&reply.http_status) {
            if attempt < 5 {
                std::thread::sleep(wait);
                wait = (wait * 2).min(Duration::from_secs(15));
                continue;
            }
            return None;
        }
        if reply.http_status != 200 {
            return None;
        }
        for item in reply.data.as_ref().and_then(Value::as_array).into_iter().flatten() {
            let Some(id) = item["requestId"].as_str().and_then(|s| s.parse::<u64>().ok()).filter(|id| ids.contains(id)) else {
                continue;
            };
            let asset_type = item.get("assetTypeId").and_then(Value::as_i64);
            let result = match crate::animation_assets::delivery_location(item) {
                Ok(location) => Ok((location, asset_type)),
                Err(_) => {
                    let reason = item["errors"][0]["message"].as_str().or(item["errors"][0]["Message"].as_str()).unwrap_or("not delivered");
                    let code = item["errors"][0]["code"].as_i64().or(item["errors"][0]["Code"].as_i64());
                    Err(match code {
                        Some(code) => format!("{reason} ({code})"),
                        None => reason.to_owned(),
                    })
                }
            };
            out.insert(id, result);
        }
        return Some(out);
    }
    None
}

/// Fetch an asset from Roblox's CDN (no cookie), decrypting registered ones.
fn fetch_cdn(cdn: &ureq::Agent, id: u64, location: &str) -> Result<Vec<u8>, String> {
    let mut url = url::Url::parse(location).map_err(|_| "bad location")?;
    for _ in 0..4 {
        let host = url.host_str().unwrap_or("");
        if url.scheme() != "https" || !(host.ends_with(".rbxcdn.com") || host == "rbxcdn.com" || host == "contentdelivery.roblox.com") {
            return Err("asset location outside Roblox's CDN".into());
        }
        let response = match cdn.get(url.as_str()).set("Accept-Encoding", "identity").call() {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(_) => return Err("download failed".into()),
        };
        match response.status() {
            200 => {
                let mut bytes = Vec::new();
                response
                    .into_reader()
                    .take(MAX_ASSET_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|_| "download interrupted")?;
                if bytes.len() > MAX_ASSET_BYTES {
                    return Err("over 256 MB".into());
                }
                let bytes = match crate::asset_crypto::decrypt_asset(id, bytes) {
                    Ok((bytes, _)) => bytes,
                    Err(_) => return Err("encrypted asset could not be decrypted".into()),
                };
                return Ok(maybe_gunzip(bytes));
            }
            301 | 302 | 303 | 307 | 308 => {
                let next = response.header("Location").ok_or("redirect without location")?;
                url = url.join(next).map_err(|_| "bad redirect")?;
            }
            status => return Err(format!("CDN HTTP {status}")),
        }
    }
    Err("too many redirects".into())
}

fn maybe_gunzip(bytes: Vec<u8>) -> Vec<u8> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut out = Vec::new();
        if flate2::read::GzDecoder::new(&bytes[..]).take(MAX_ASSET_BYTES as u64).read_to_end(&mut out).is_ok() {
            return out;
        }
    }
    bytes
}

/// Download `ids` into `dir/assets` with the account's session: located in
/// batches of 100, then fetched from the CDN several at a time. Reports
/// progress; returns the manifest entries.
fn download_assets(dir: &Path, account: &RobloxSession, ids: &[u64]) -> BTreeMap<u64, Downloaded> {
    let started = Instant::now();
    let total = ids.len();
    let results = Arc::new(Mutex::new(BTreeMap::new()));
    let done = Arc::new(AtomicUsize::new(0));
    let total_bytes = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    // Located assets wait here for the CDN fetchers.
    let located: Arc<Mutex<Vec<(u64, String, Option<i64>)>>> = Arc::new(Mutex::new(Vec::new()));
    let locating_done = Arc::new(AtomicBool::new(false));
    let batch_failures = AtomicUsize::new(0);
    let fail = |id: u64, error: String| {
        results.lock().unwrap().insert(id, Downloaded { file: None, bytes: 0, kind: "unknown", error: Some(error), asset_type: None });
        done.fetch_add(1, Ordering::Relaxed);
    };
    std::thread::scope(|scope| {
        // Locating: a few sessions, each taking 100 ids at a time.
        let chunks: Arc<Mutex<Vec<Vec<u64>>>> = Arc::new(Mutex::new(ids.chunks(100).rev().map(<[u64]>::to_vec).collect()));
        let mut locators = Vec::new();
        let batch_failures = &batch_failures;
        for _ in 0..LOCATORS {
            let Ok(mut session) = account.fork() else { continue };
            let chunks = chunks.clone();
            let located = located.clone();
            let stop = stop.clone();
            let fail = &fail;
            locators.push(scope.spawn(move || loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let Some(chunk) = chunks.lock().unwrap().pop() else { break };
                // The batch call is tried until it has failed three times
                // (asset delivery rate-limits it by address); then, and for
                // ids a batch answer leaves out, assets are located one by one.
                let mut answers = if batch_failures.load(Ordering::Relaxed) < 3 {
                    match locate_batch(&mut session, &chunk) {
                        Some(answers) => answers,
                        None => {
                            batch_failures.fetch_add(1, Ordering::Relaxed);
                            HashMap::new()
                        }
                    }
                } else {
                    HashMap::new()
                };
                if started.elapsed() > ASSET_TIME_LIMIT {
                    for id in chunk {
                        fail(id, "not located before the time limit".into());
                    }
                    continue;
                }
                for id in chunk {
                    let answer = answers.remove(&id).unwrap_or_else(|| locate_one(&mut session, id));
                    match answer {
                        Ok((location, asset_type)) => located.lock().unwrap().push((id, location, asset_type)),
                        Err(error) => fail(id, error),
                    }
                }
            }));
        }
        let all_located = locating_done.clone();
        scope.spawn(move || {
            for handle in locators {
                let _ = handle.join();
            }
            all_located.store(true, Ordering::Relaxed);
        });
        // Fetching from the CDN (no cookie).
        for _ in 0..DOWNLOADERS {
            let located = located.clone();
            let results = results.clone();
            let done = done.clone();
            let total_bytes = total_bytes.clone();
            let stop = stop.clone();
            let locating_done = locating_done.clone();
            scope.spawn(move || {
                let cdn = ureq::AgentBuilder::new().timeout(Duration::from_secs(60)).redirects(0).build();
                loop {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let next = located.lock().unwrap().pop();
                    let Some((id, location, asset_type)) = next else {
                        if locating_done.load(Ordering::Relaxed) && located.lock().unwrap().is_empty() {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    };
                    let entry = match fetch_cdn(&cdn, id, &location) {
                        Ok(bytes) => {
                            let (ext, kind) = sniff(&bytes);
                            let name = format!("{id}.{ext}");
                            let written = fs::write(dir.join("assets").join(&name), &bytes);
                            total_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                            if total_bytes.load(Ordering::Relaxed) > MAX_ASSETS_TOTAL || started.elapsed() > ASSET_TIME_LIMIT {
                                stop.store(true, Ordering::Relaxed);
                            }
                            match written {
                                Ok(()) => Downloaded { file: Some(format!("assets/{name}")), bytes: bytes.len() as u64, kind, error: None, asset_type },
                                Err(e) => Downloaded { file: None, bytes: 0, kind, error: Some(e.to_string()), asset_type },
                            }
                        }
                        Err(error) => Downloaded { file: None, bytes: 0, kind: "unknown", error: Some(error), asset_type },
                    };
                    results.lock().unwrap().insert(id, entry);
                    done.fetch_add(1, Ordering::Relaxed);
                }
            });
        }
        // Progress while they run.
        loop {
            let n = done.load(Ordering::Relaxed);
            set_progress(
                "assets",
                "Downloading the place's assets",
                json!({"assets_done": n, "assets_total": total, "bytes": total_bytes.load(Ordering::Relaxed),
                       "fraction": if total == 0 { 1.0 } else { n as f64 / total as f64 }}),
            );
            if n >= total {
                break;
            }
            if started.elapsed() > ASSET_TIME_LIMIT + Duration::from_secs(60) {
                stop.store(true, Ordering::Relaxed);
            }
            if stop.load(Ordering::Relaxed) && locating_done.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(400));
        }
        stop.store(true, Ordering::Relaxed);
    });
    Arc::try_unwrap(results).ok().map(|m| m.into_inner().unwrap()).unwrap_or_default()
}

fn dir_size(path: &Path) -> (u64, usize) {
    let mut bytes = 0;
    let mut files = 0;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let (b, f) = dir_size(&p);
                bytes += b;
                files += f;
            } else if let Ok(meta) = entry.metadata() {
                bytes += meta.len();
                files += 1;
            }
        }
    }
    (bytes, files)
}

fn read_json(path: &Path) -> Value {
    fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    out.trim_end_matches('-').to_owned()
}

/// Package the save folder; always returns a summary (with `zip` when one
/// was written).
pub fn finish(inputs: Inputs) -> Value {
    let dir = inputs.dir.clone();
    let mut missing: Vec<String> = Vec::new();
    let mut notes: Vec<String> = Vec::new();
    let save = read_json(&dir.join("meta/save.json"));
    let mut game = save.get("game").cloned().unwrap_or(Value::Null);
    if let (Some(place), Some(account)) = (inputs.place_id, inputs.account.as_ref()) {
        if let Some(info) = place_details(account, place) {
            if !game.is_object() {
                game = json!({});
            }
            for (key, field) in [("name", "name"), ("universe_id", "universeId"), ("builder", "builder"), ("description", "description")] {
                if !info[field].is_null() {
                    game[key] = info[field].clone();
                }
            }
        }
    }
    let mut summary = json!({
        "seconds": inputs.seconds,
        "capture": inputs.capture,
        "game": game,
        "streaming": {"enabled": save["streaming_enabled"], "points": save["streaming_points"]},
        "scripts": save["scripts"],
        "attributes": save["attributes"],
        "tagged_instances": save["tagged"],
        "terrain": save["terrain"],
    });
    if let Some(error) = save.get("error").and_then(Value::as_str) {
        missing.push(format!("the save script stopped early: {}", error.lines().next().unwrap_or(error)));
    }
    if save.is_null() {
        missing.push("place file: the session ended before the save finished (see session.error below); packets and logs are still included".into());
    }

    // 1. The place: XML -> fixed -> binary .rbxl, checked by reading it back.
    let xml = dir.join("place.rbxlx");
    let rbxl = dir.join("place.rbxl");
    let mut asset_refs = BTreeMap::new();
    if xml.exists() {
        set_progress("saving", "Converting the place to .rbxl", json!({}));
        match convert_place(&xml, &rbxl) {
            Ok((count, fix_notes, assets)) => {
                notes.extend(fix_notes);
                asset_refs = assets;
                match verify_rbxl(&rbxl) {
                    Ok((read_back, classes)) => {
                        summary["rbxl"] = json!({"instances": count, "read_back": read_back,
                            "bytes": fs::metadata(&rbxl).map(|m| m.len()).unwrap_or(0),
                            "top_classes": top_classes(&classes)});
                        let _ = fs::remove_file(&xml);
                    }
                    Err(error) => {
                        missing.push(format!(".rbxl check failed ({error}); place.rbxlx (XML) is included instead"));
                        let _ = fs::remove_file(&rbxl);
                    }
                }
            }
            Err(error) => {
                missing.push(format!("binary .rbxl: {error}; place.rbxlx (XML, also opens in Studio) is included instead"));
                let _ = fs::remove_file(&rbxl);
            }
        }
    }

    // 2. Assets, with the account's own session.
    // Most used first: asset delivery rate-limits, and the time limit may
    // stop the downloads before the end.
    let mut ids: Vec<u64> = asset_refs.keys().copied().collect();
    ids.sort_by_key(|id| std::cmp::Reverse(asset_refs[id].uses));
    ids.truncate(MAX_ASSETS);
    if asset_refs.len() > MAX_ASSETS {
        missing.push(format!("assets past the first {MAX_ASSETS} ({} referenced)", asset_refs.len()));
    }
    let mut manifest = Vec::new();
    if !ids.is_empty() {
        match inputs.account.as_ref() {
            Some(account) => {
                let results = download_assets(&dir, account, &ids);
                let mut failed = 0;
                let mut out_of_time = 0;
                let mut bytes = 0;
                let mut kinds = BTreeMap::<&str, usize>::new();
                for id in &ids {
                    let refs: Vec<&String> = asset_refs.get(id).map(|r| r.properties.iter().collect()).unwrap_or_default();
                    let uses = asset_refs.get(id).map_or(0, |r| r.uses);
                    match results.get(id) {
                        Some(d) => {
                            if let Some(error) = &d.error {
                                failed += 1;
                                if error.contains("time limit") || error.contains("429") {
                                    out_of_time += 1;
                                }
                            } else {
                                *kinds.entry(d.kind).or_default() += 1;
                            }
                            bytes += d.bytes;
                            manifest.push(json!({"id": id, "file": d.file, "bytes": d.bytes, "kind": d.kind,
                                "asset_type_id": d.asset_type, "error": d.error, "uses": uses, "referenced_by": refs}));
                        }
                        None => {
                            failed += 1;
                            out_of_time += 1;
                            manifest.push(json!({"id": id, "file": null, "error": "not downloaded (time or size limit)", "uses": uses, "referenced_by": refs}));
                        }
                    }
                }
                summary["assets"] = json!({"referenced": asset_refs.len(), "downloaded": ids.len() - failed, "failed": failed, "bytes": bytes, "kinds": kinds});
                if out_of_time > 0 {
                    missing.push(format!("{out_of_time} of {} assets were not downloaded in the time allowed (Roblox limits how fast assets can be fetched; the least-used ones were left; their ids are in assets/manifest.json)", ids.len()));
                }
                if failed > out_of_time {
                    missing.push(format!("{} of {} assets could not be downloaded (private, deleted, moderated or not allowed for this account; reasons in assets/manifest.json)", failed - out_of_time, ids.len()));
                }
            }
            None => missing.push("assets: no Roblox session to download them with".into()),
        }
    } else {
        summary["assets"] = json!({"referenced": 0});
    }
    let _ = fs::write(dir.join("assets/manifest.json"), serde_json::to_vec_pretty(&json!({"assets": manifest})).unwrap_or_default());

    // 3. Session report and README.
    let mut session = inputs.session.clone();
    if let Some(object) = session.as_object_mut() {
        object.remove("save");
    }
    let _ = fs::write(dir.join("logs/session.json"), serde_json::to_vec_pretty(&session).unwrap_or_default());
    if let Some(extra) = save.get("notes").and_then(Value::as_array) {
        notes.extend(extra.iter().filter_map(Value::as_str).map(str::to_owned));
    }
    let terrain = &save["terrain"];
    if let Some(error) = terrain.get("error").and_then(Value::as_str) {
        missing.push(format!("terrain voxels: {error}"));
    }
    summary["missing"] = json!(missing);
    summary["notes"] = json!(notes);
    let _ = fs::write(dir.join("meta/summary.json"), serde_json::to_vec_pretty(&summary).unwrap_or_default());
    let _ = fs::write(dir.join("README.txt"), readme(&inputs, &summary, &game, &missing, &notes));

    // 4. One zip.
    set_progress("packaging", "Packaging the zip", json!({}));
    let name = {
        let game_name = game["name"].as_str().map(slug).filter(|s| !s.is_empty()).unwrap_or_else(|| "place".into());
        let place = inputs.place_id.map(|p| p.to_string()).unwrap_or_default();
        let date = chrono_date();
        format!("{game_name}-{place}-{date}.zip")
    };
    let zip_path = dir.join(&name);
    let (raw_bytes, files) = dir_size(&dir);
    match write_zip(&dir, &zip_path, raw_bytes) {
        Ok(zip_bytes) => {
            remove_except(&dir, &zip_path);
            summary["zip"] = json!(zip_path.to_string_lossy());
            summary["file_name"] = json!(name);
            summary["zip_bytes"] = json!(zip_bytes);
            summary["files"] = json!(files);
            summary["uncompressed_bytes"] = json!(raw_bytes);
            set_progress("done", "Saved", json!({"zip": zip_path.to_string_lossy(), "file_name": name, "zip_bytes": zip_bytes}));
        }
        Err(error) => {
            summary["error"] = json!(format!("packaging failed: {error}"));
            set_progress("failed", &format!("Packaging failed: {error}"), json!({}));
        }
    }
    report_save(&summary)
}

/// What the session report carries (`report.save`): where the zip is, a
/// short list of plain counts the app shows, and what is missing. The full
/// summary is meta/summary.json inside the zip.
fn report_save(summary: &Value) -> Value {
    let number = |v: &Value| v.as_f64().map(|n| json!(n));
    let mut counts = serde_json::Map::new();
    let mut put = |key: &str, value: Option<Value>| {
        if let Some(value) = value {
            counts.insert(key.to_owned(), value);
        }
    };
    put("instances", number(&summary["rbxl"]["instances"]));
    put("place_bytes", number(&summary["rbxl"]["bytes"]));
    put("scripts", number(&summary["scripts"]["total"]));
    put("decompiled", number(&summary["scripts"]["decompiled"]));
    put("attributes", number(&summary["attributes"]));
    put("tagged", number(&summary["tagged_instances"]));
    put("terrain_voxels", number(&summary["terrain"]["voxels"]));
    put("terrain_chunks", number(&summary["terrain"]["chunks"]));
    put("assets", number(&summary["assets"]["downloaded"]));
    put("assets_failed", number(&summary["assets"]["failed"]));
    put("asset_bytes", number(&summary["assets"]["bytes"]));
    let packets = &summary["capture"]["packets"];
    put("packets", match (packets["received"].as_u64(), packets["sent"].as_u64()) {
        (Some(a), Some(b)) => Some(json!(a + b)),
        _ => None,
    });
    put("packet_bytes", number(&packets["file_bytes"]));
    put("streaming_points", number(&summary["streaming"]["points"]));
    put("seconds", summary["seconds"].as_f64().map(|s| json!(s.round())));
    put("files", number(&summary["files"]));
    put("uncompressed_bytes", number(&summary["uncompressed_bytes"]));
    let mut out = json!({
        "summary": Value::Object(counts),
        "missing": summary["missing"].as_array().map(|m| m.iter().take(100).cloned().collect::<Vec<_>>()).unwrap_or_default(),
    });
    for key in ["zip", "file_name", "zip_bytes", "error"] {
        if !summary[key].is_null() {
            out[key] = summary[key].clone();
        }
    }
    out
}

/// The place's public details (name, universe, creator) from Roblox's games API.
fn place_details(account: &RobloxSession, place: u64) -> Option<Value> {
    let mut session = account.fork().ok()?;
    let reply = session
        .request("games.roblox.com", &format!("/v1/games/multiget-place-details?placeIds={place}"), "GET", None, false)
        .ok()?;
    (reply.http_status == 200).then_some(())?;
    reply.data?.as_array()?.first().cloned()
}

fn top_classes(classes: &BTreeMap<String, usize>) -> Value {
    let mut list: Vec<_> = classes.iter().collect();
    list.sort_by(|a, b| b.1.cmp(a.1));
    Value::Object(list.into_iter().take(25).map(|(k, v)| (k.clone(), json!(v))).collect())
}

fn chrono_date() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as i64;
    let days = secs.div_euclid(86_400);
    // Civil date from days since 1970 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let rem = secs.rem_euclid(86_400);
    format!("{y:04}-{m:02}-{d:02}-{:02}{:02}", rem / 3600, (rem / 60) % 60)
}

fn remove_except(dir: &Path, keep: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path == keep {
                continue;
            }
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn readme(inputs: &Inputs, summary: &Value, game: &Value, missing: &[String], notes: &[String]) -> String {
    let mut out = String::new();
    let name = game["name"].as_str().unwrap_or("(unknown)");
    out.push_str("Rove save game\n==============\n\n");
    out.push_str(&format!("Game: {name}\nPlace id: {}\nPlace version: {}\nUniverse id: {}\nServer (job id): {}\n",
        inputs.place_id.map(|p| p.to_string()).unwrap_or_default(),
        game["place_version"], game["universe_id"], inputs.meta["job_id"]));
    out.push_str(&format!("Session: {:.0} s, streaming place: {}\n\n", inputs.seconds, game["streaming_enabled"]));
    out.push_str("What is inside\n--------------\n");
    out.push_str("place.rbxl            The place as this client saw it, as a Roblox binary place file that opens in Studio:\n");
    out.push_str("                      every service and instance the client had, instances parented to nil (in the\n");
    out.push_str("                      ReplicatedStorage folder \"Rove Nil Instances\"), every property Rove received or set\n");
    out.push_str("                      (hidden and serialized ones too), attributes, CollectionService tags, Terrain voxels\n");
    out.push_str("                      (SmoothGrid), Lighting/Sky, sounds, PlayerGui (under Players), StarterGui, packages.\n");
    out.push_str("                      Scripts carry Rove's decompiled source where the client had bytecode.\n");
    out.push_str("scripts/bytecode/     Each script's Luau bytecode as the client received it (.luac).\n");
    out.push_str("scripts/decompiled/   Rove's decompiled source of each (.luau). scripts/index.json maps files to instances.\n");
    out.push_str("assets/               Meshes, textures, images, sounds, animations and other assets the place refers to,\n");
    out.push_str("                      downloaded with the account's own Roblox session; assets/manifest.json lists every\n");
    out.push_str("                      id, its file, type and which properties use it (and why any failed).\n");
    out.push_str("packets/packets.bin   Every message received and sent on the game connection for the whole session,\n");
    out.push_str("                      decrypted, with timestamps and directions (format: packets/FORMAT.txt; reader:\n");
    out.push_str("                      packets/read_packets.py). Login packets are zeroed and secrets overwritten.\n");
    out.push_str("logs/replication.jsonl  The decoded replication stream: instances created, properties changed, instances\n");
    out.push_str("                      removed, remote events and other events with their arguments, one line per packet.\n");
    out.push_str("logs/remotes.jsonl    Remote calls this client sent.\n");
    out.push_str("logs/session.json     The session report.\n");
    out.push_str("meta/join.json        Place, job id, server, account name; meta/save.json and meta/summary.json: counts.\n\n");
    out.push_str("No cookies, auth tickets or session ids are in any file.\n\n");
    out.push_str("Counts\n------\n");
    out.push_str(&serde_json::to_string_pretty(&json!({
        "rbxl": summary["rbxl"], "scripts": summary["scripts"], "assets": summary["assets"],
        "terrain": summary["terrain"], "attributes": summary["attributes"], "tagged_instances": summary["tagged_instances"],
        "packets": summary["capture"]["packets"],
    })).unwrap_or_default());
    out.push_str("\n\nWhat could not be saved\n-----------------------\n");
    out.push_str("- Server-side content never sent to clients: ServerScriptService, ServerStorage, server Scripts' code\n");
    out.push_str("  (Script instances are saved, their Source is empty), and anything the server keeps to itself.\n");
    out.push_str("- Script comments, local names and formatting: the client only receives bytecode; sources are decompiled.\n");
    out.push_str("- Parts of a streaming place the server never sent to this client, and instances that changed after the save.\n");
    out.push_str("- Terrain PhysicsGrid (Studio rebuilds it from SmoothGrid); unions/meshes keep the data the server sent.\n");
    for item in missing {
        out.push_str(&format!("- {item}\n"));
    }
    if !notes.is_empty() {
        out.push_str("\nNotes\n-----\n");
        for item in notes {
            out.push_str(&format!("- {item}\n"));
        }
    }
    out
}

/// Files that are already compressed are stored, the rest deflated.
fn store_only(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [".png", ".jpg", ".gif", ".webp", ".ogg", ".mp3", ".flac", ".zip", ".webm", ".ktx", ".rbxl", ".rbxm"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

struct Counting<W> {
    inner: W,
    count: u64,
}
impl<W: Write> Write for Counting<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct Entry {
    name: String,
    crc: u32,
    compressed: u64,
    size: u64,
    offset: u64,
    method: u16,
}

fn files_under(root: &Path, dir: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            files_under(root, &path, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push((rel.to_string_lossy().replace('\\', "/"), path));
        }
    }
}

/// Write every file under `dir` (except the zip itself) into `zip` (ZIP64
/// where sizes need it). Returns the zip's size.
pub fn write_zip(dir: &Path, zip: &Path, raw_bytes: u64) -> std::io::Result<u64> {
    let mut files = Vec::new();
    files_under(dir, dir, &mut files);
    files.retain(|(_, path)| path != zip);
    // README first, then the place, then the rest.
    files.sort_by_key(|(name, _)| match name.as_str() {
        "README.txt" => 0,
        "place.rbxl" | "place.rbxlx" => 1,
        _ => 2,
    });
    let mut out = BufWriter::with_capacity(1024 * 1024, File::create(zip)?);
    let mut entries = Vec::with_capacity(files.len());
    let mut offset = 0u64;
    let mut done = 0u64;
    let (dos_time, dos_date) = dos_now();
    for (name, path) in files {
        let method = if store_only(&name) { 0u16 } else { 8u16 };
        // Local header with ZIP64 sizes filled in after the data.
        let mut header = Vec::with_capacity(30 + name.len() + 20);
        header.extend(0x0403_4b50u32.to_le_bytes());
        header.extend(45u16.to_le_bytes());
        header.extend(0x0800u16.to_le_bytes());
        header.extend(method.to_le_bytes());
        header.extend(dos_time.to_le_bytes());
        header.extend(dos_date.to_le_bytes());
        header.extend(0u32.to_le_bytes());
        header.extend(u32::MAX.to_le_bytes());
        header.extend(u32::MAX.to_le_bytes());
        header.extend((name.len() as u16).to_le_bytes());
        header.extend(20u16.to_le_bytes());
        header.extend(name.as_bytes());
        header.extend(1u16.to_le_bytes());
        header.extend(16u16.to_le_bytes());
        header.extend([0u8; 16]);
        out.write_all(&header)?;
        let mut hasher = crc32fast::Hasher::new();
        let mut size = 0u64;
        let mut input = BufReader::with_capacity(256 * 1024, File::open(&path)?);
        let mut buf = vec![0u8; 256 * 1024];
        let compressed = if method == 8 {
            let level = if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > 64 * 1024 * 1024 { 1 } else { 5 };
            let mut encoder = flate2::write::DeflateEncoder::new(Counting { inner: &mut out, count: 0 }, flate2::Compression::new(level));
            loop {
                let n = input.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                size += n as u64;
                encoder.write_all(&buf[..n])?;
            }
            encoder.finish()?.count
        } else {
            let mut counting = Counting { inner: &mut out, count: 0 };
            loop {
                let n = input.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                size += n as u64;
                counting.write_all(&buf[..n])?;
            }
            counting.count
        };
        let crc = hasher.finalize();
        // Fill in the CRC and the ZIP64 sizes.
        out.flush()?;
        let file = out.get_mut();
        let end = file.stream_position()?;
        file.seek(SeekFrom::Start(offset + 14))?;
        file.write_all(&crc.to_le_bytes())?;
        file.seek(SeekFrom::Start(offset + 30 + name.len() as u64 + 4))?;
        file.write_all(&size.to_le_bytes())?;
        file.write_all(&compressed.to_le_bytes())?;
        file.seek(SeekFrom::Start(end))?;
        entries.push(Entry { name, crc, compressed, size, offset, method });
        offset = end;
        done += size;
        if raw_bytes > 0 {
            set_progress("packaging", "Packaging the zip", json!({"fraction": done as f64 / raw_bytes as f64, "bytes": offset}));
        }
    }
    let cd_start = offset;
    let mut cd = Vec::new();
    for e in &entries {
        let big = e.size >= u32::MAX as u64 || e.compressed >= u32::MAX as u64 || e.offset >= u32::MAX as u64;
        cd.extend(0x0201_4b50u32.to_le_bytes());
        cd.extend((0x0300u16 | 45).to_le_bytes());
        cd.extend(45u16.to_le_bytes());
        cd.extend(0x0800u16.to_le_bytes());
        cd.extend(e.method.to_le_bytes());
        cd.extend(dos_time.to_le_bytes());
        cd.extend(dos_date.to_le_bytes());
        cd.extend(e.crc.to_le_bytes());
        if big {
            cd.extend(u32::MAX.to_le_bytes());
            cd.extend(u32::MAX.to_le_bytes());
        } else {
            cd.extend((e.compressed as u32).to_le_bytes());
            cd.extend((e.size as u32).to_le_bytes());
        }
        cd.extend((e.name.len() as u16).to_le_bytes());
        cd.extend((if big { 28u16 } else { 0 }).to_le_bytes());
        cd.extend(0u16.to_le_bytes());
        cd.extend(0u16.to_le_bytes());
        cd.extend(0u16.to_le_bytes());
        cd.extend((0o100644u32 << 16).to_le_bytes());
        cd.extend((if big { u32::MAX } else { e.offset as u32 }).to_le_bytes());
        cd.extend(e.name.as_bytes());
        if big {
            cd.extend(1u16.to_le_bytes());
            cd.extend(24u16.to_le_bytes());
            cd.extend(e.size.to_le_bytes());
            cd.extend(e.compressed.to_le_bytes());
            cd.extend(e.offset.to_le_bytes());
        }
    }
    out.write_all(&cd)?;
    let cd_end = cd_start + cd.len() as u64;
    let zip64 = entries.len() >= 0xffff || cd_start >= u32::MAX as u64 || cd.len() as u64 >= u32::MAX as u64;
    if zip64 {
        let mut rec = Vec::new();
        rec.extend(0x0606_4b50u32.to_le_bytes());
        rec.extend(44u64.to_le_bytes());
        rec.extend((0x0300u16 | 45).to_le_bytes());
        rec.extend(45u16.to_le_bytes());
        rec.extend(0u32.to_le_bytes());
        rec.extend(0u32.to_le_bytes());
        rec.extend((entries.len() as u64).to_le_bytes());
        rec.extend((entries.len() as u64).to_le_bytes());
        rec.extend((cd.len() as u64).to_le_bytes());
        rec.extend(cd_start.to_le_bytes());
        rec.extend(0x0706_4b50u32.to_le_bytes());
        rec.extend(0u32.to_le_bytes());
        rec.extend(cd_end.to_le_bytes());
        rec.extend(1u32.to_le_bytes());
        out.write_all(&rec)?;
    }
    let mut eocd = Vec::new();
    eocd.extend(0x0605_4b50u32.to_le_bytes());
    eocd.extend(0u16.to_le_bytes());
    eocd.extend(0u16.to_le_bytes());
    let count = if zip64 { 0xffff } else { entries.len() as u16 };
    eocd.extend(count.to_le_bytes());
    eocd.extend(count.to_le_bytes());
    eocd.extend((if zip64 { u32::MAX } else { cd.len() as u32 }).to_le_bytes());
    eocd.extend((if zip64 { u32::MAX } else { cd_start as u32 }).to_le_bytes());
    eocd.extend(0u16.to_le_bytes());
    out.write_all(&eocd)?;
    out.flush()?;
    Ok(out.get_ref().metadata()?.len())
}

fn dos_now() -> (u16, u16) {
    let date = chrono_date();
    let parts: Vec<i64> = date.split('-').filter_map(|p| p.parse().ok()).collect();
    if parts.len() < 4 {
        return (0, 0x21);
    }
    let (y, m, d, hm) = (parts[0], parts[1], parts[2], parts[3]);
    let time = (((hm / 100) as u16) << 11) | (((hm % 100) as u16) << 5);
    let date = ((((y - 1980).max(0)) as u16) << 9) | ((m as u16) << 5) | d as u16;
    (time, date)
}


#[cfg(test)]
mod tests {
    use super::*;

    /// Check a saved place: `ROVE_SAVE_RBXL=/path/place.rbxl cargo test --lib
    /// saved_place_reads_back -- --ignored --nocapture`. Reads it with
    /// rbx_binary, writes it again, reads that back, and decodes the terrain.
    #[test]
    #[ignore]
    fn saved_place_reads_back() {
        let mut path = std::env::var("ROVE_SAVE_RBXL").expect("ROVE_SAVE_RBXL");
        if path.ends_with(".rbxlx") {
            let out = format!("{path}.converted.rbxl");
            let (count, notes, assets) = convert_place(Path::new(&path), Path::new(&out)).unwrap();
            println!("converted {count} instances, {} asset ids, notes {notes:?}", assets.len());
            path = out;
        }
        let dom = rbx_binary::from_reader(BufReader::new(File::open(&path).unwrap())).unwrap();
        let count = dom.descendants().count() - 1;
        let roots = dom.get_by_ref(dom.root_ref()).unwrap().children().to_vec();
        let mut again = Vec::new();
        rbx_binary::to_writer(&mut again, &dom, &roots).unwrap();
        let back = rbx_binary::from_reader(&again[..]).unwrap();
        assert_eq!(back.descendants().count() - 1, count);
        let mut classes = BTreeMap::<String, usize>::new();
        let mut attributes = 0;
        let mut tags = 0;
        let mut sources = 0;
        for inst in dom.descendants().skip(1) {
            *classes.entry(inst.class.to_string()).or_default() += 1;
            if matches!(inst.properties.get(&ustr("Attributes")), Some(Variant::Attributes(a)) if a.iter().next().is_some()) {
                attributes += 1;
            }
            if matches!(inst.properties.get(&ustr("Tags")), Some(Variant::Tags(t)) if t.iter().next().is_some()) {
                tags += 1;
            }
            if let Some(Variant::String(text)) = inst.properties.get(&ustr("Source")) {
                if !text.is_empty() {
                    sources += 1;
                }
            }
        }
        let terrain = dom.descendants().find(|i| i.class == "Terrain").and_then(|t| match t.properties.get(&ustr("SmoothGrid")) {
            Some(Variant::BinaryString(b)) => Some(super::super::terrain::decode_smooth_grid(b.as_ref()).unwrap()),
            _ => None,
        });
        let services: Vec<String> = roots.iter().map(|r| dom.get_by_ref(*r).unwrap().class.to_string()).collect();
        println!("instances {count} (rewritten and read back: {}), services {services:?}", back.descendants().count() - 1);
        println!("attributes on {attributes}, tags on {tags}, scripts with source {sources}");
        match terrain {
            Some(grid) => println!("terrain: {} chunks, {} voxels, materials {:?}", grid.chunks.len(), grid.solid_voxels(),
                grid.materials().into_iter().map(|(m, n)| (super::super::terrain::MATERIAL_NAMES.get(m as usize).copied().unwrap_or("?"), n)).collect::<Vec<_>>()),
            None => println!("terrain: none"),
        }
        let mut top: Vec<_> = classes.into_iter().collect();
        top.sort_by(|a, b| b.1.cmp(&a.1));
        println!("top classes {:?}", &top[..top.len().min(20)]);
    }

    #[test]
    fn asset_ids_from_roblox_addresses() {
        assert_eq!(asset_id("rbxassetid://12345"), Some(12345));
        assert_eq!(asset_id("http://www.roblox.com/asset/?id=987"), Some(987));
        assert_eq!(asset_id("https://assetdelivery.roblox.com/v1/asset?id=55&version=2"), Some(55));
        assert_eq!(asset_id("rbxasset://textures/face.png"), None);
        assert_eq!(asset_id("hello"), None);
    }

    #[test]
    fn zip_round_trips_through_a_reader_and_place_round_trips_through_rbx_binary() {
        let dir = std::env::temp_dir().join(format!("rove-save-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("logs")).unwrap();
        fs::write(dir.join("README.txt"), "hello").unwrap();
        fs::write(dir.join("logs/a.jsonl"), "x".repeat(100_000)).unwrap();
        fs::write(dir.join("logs/b.png"), [0x89, b'P', b'N', b'G', 1, 2, 3]).unwrap();
        // A place: Workspace with a part and attributes, a client-only service, a Player.
        let xml = r#"<roblox version="4">
<Item class="Workspace" referent="RBX1"><Properties><string name="Name">Workspace</string></Properties>
<Item class="Part" referent="RBX2"><Properties><string name="Name">P</string>
<BinaryString name="AttributesSerialize">AQAAAAEAAABhBgAAAAAAAPA/</BinaryString>
<BinaryString name="Tags">YQBi</BinaryString>
<Content name="TextureID"><url>rbxassetid://4242</url></Content></Properties></Item></Item>
<Item class="CoreGui" referent="RBX3"><Properties><string name="Name">CoreGui</string></Properties></Item>
<Item class="Players" referent="RBX4"><Properties><string name="Name">Players</string></Properties>
<Item class="Player" referent="RBX5"><Properties><string name="Name">Someone</string></Properties>
<Item class="PlayerGui" referent="RBX6"><Properties><string name="Name">PlayerGui</string></Properties>
<Item class="ScreenGui" referent="RBX7"><Properties><string name="Name">Hud</string></Properties></Item></Item></Item></Item>
</roblox>"#;
        fs::write(dir.join("place.rbxlx"), xml).unwrap();
        let (count, notes, assets) = convert_place(&dir.join("place.rbxlx"), &dir.join("place.rbxl")).unwrap();
        assert_eq!(count, 6, "{notes:?}");
        assert!(assets.contains_key(&4242));
        let (read_back, classes) = verify_rbxl(&dir.join("place.rbxl")).unwrap();
        assert_eq!(read_back, 6);
        assert_eq!(classes.get("Folder"), Some(&2), "{classes:?}");
        assert!(!classes.contains_key("CoreGui"));
        let dom = rbx_binary::from_reader(File::open(dir.join("place.rbxl")).unwrap()).unwrap();
        let part = dom.descendants().find(|i| i.class == "Part").unwrap();
        match part.properties.get(&ustr("Attributes")) {
            Some(Variant::Attributes(a)) => assert_eq!(a.get("a"), Some(&Variant::Float64(1.0))),
            other => panic!("attributes: {other:?}"),
        }
        assert!(matches!(part.properties.get(&ustr("Tags")), Some(Variant::Tags(_))));
        fs::remove_file(dir.join("place.rbxlx")).unwrap();
        let zip = dir.join("out.zip");
        let size = write_zip(&dir, &zip, 100_000).unwrap();
        assert!(size > 0);
        // Python's zipfile checks every CRC.
        let status = std::process::Command::new("python3")
            .args(["-c", "import sys,zipfile; z=zipfile.ZipFile(sys.argv[1]); assert z.testzip() is None; print(sorted(z.namelist()))"])
            .arg(&zip)
            .output();
        if let Ok(output) = status {
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let names = String::from_utf8_lossy(&output.stdout);
            assert!(names.contains("logs/a.jsonl") && names.contains("place.rbxl") && names.contains("README.txt"), "{names}");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
