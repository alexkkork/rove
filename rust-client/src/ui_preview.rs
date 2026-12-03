//! The app's UI preview over the session worker's JSON-lines protocol.
//!
//! Answers the same render / GUI / render-asset / display requests as the
//! local session UI (`ui_server.rs` + `session_ui.rs`), with identical
//! validation and reply bodies. Render, GUI and display requests run on the VM
//! owner thread between frames; asset requests never touch the VM. Nothing is
//! sampled unless a request asks for it: with no requests the per-frame cost
//! is one atomic load.
use crate::animation_assets::AnimationAssetBackend;
use crate::input_bridge::{InputBridge, OwnerAction};
use crate::render_assets::{image_info, RenderAssetStore};
use crate::runtime_owner::{successful, Runtime};
use crate::ui_server::{validate_request, UiOperation};
use base64::Engine;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

/// Writes one serialized reply line (without the newline).
pub type ReplySink = Box<dyn Fn(&[u8]) + Send + Sync>;

const MAX_QUEUED: usize = 32;
const MAX_ASSET_FETCHES: usize = 4;
const MAX_REPLY_BYTES: usize = 6 * 1024 * 1024;
const IMAGE_CACHE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ALLOWED_IMAGES: usize = 4096;
const FAILURE_TTL: Duration = Duration::from_secs(60);
const WAITING: &str = "Luau is waiting for the live world; try again when ready";

struct Request {
    id: Value,
    operation: UiOperation,
    payload: Value,
    parts: bool,
}

#[derive(Default)]
struct Images {
    /// Image ids referenced by the most recently rendered frame.
    allowed: HashSet<u64>,
    cache: VecDeque<(u64, Arc<Value>, usize)>,
    cache_bytes: usize,
    failures: HashMap<u64, (Instant, String)>,
}

pub struct UiPreview {
    sink: ReplySink,
    queued: AtomicUsize,
    queue: Mutex<VecDeque<Request>>,
    fetching: AtomicUsize,
    observed_sample: AtomicU64,
    assets: Option<RenderAssetStore>,
    images: Mutex<Images>,
    image_backend: OnceLock<Arc<AnimationAssetBackend>>,
}

impl UiPreview {
    pub fn new(sink: ReplySink, content_root: Option<PathBuf>) -> Arc<Self> {
        Arc::new(Self {
            sink,
            queued: AtomicUsize::new(0),
            queue: Mutex::new(VecDeque::new()),
            fetching: AtomicUsize::new(0),
            observed_sample: AtomicU64::new(0),
            assets: content_root.and_then(|root| RenderAssetStore::new(root, 4 * 1024 * 1024).ok()),
            images: Mutex::new(Images::default()),
            image_backend: OnceLock::new(),
        })
    }

    /// The signed-in asset backend of a live session (Roblox image ids).
    pub fn set_image_backend(&self, backend: Arc<AnimationAssetBackend>) {
        let _ = self.image_backend.set(backend);
    }

    pub fn handles(op: &str) -> bool {
        matches!(op, "ui_render" | "ui_gui" | "ui_asset" | "ui_display")
    }

    /// Accept one request line (any thread). Every request gets exactly one reply.
    pub fn submit(self: &Arc<Self>, op: &str, mut request: Value, ready: bool) {
        let id = match request.get_mut("id").map(Value::take) {
            Some(id) if id.is_u64() || id.as_str().is_some_and(|s| s.len() <= 64) => id,
            _ => return self.reply(Value::Null, Err("UI request needs an id".into())),
        };
        let mut parts = true;
        let checked = match op {
            "ui_render" => {
                match request.get("parts") {
                    None => {}
                    Some(Value::Bool(keep)) => parts = *keep,
                    Some(_) => return self.reply(id, Err("Invalid render sample".into())),
                }
                let body = match request.get_mut("after").map(Value::take) {
                    Some(after) => json!({ "after": after }),
                    None => json!({}),
                };
                validate_request("/api/runtime/render", body)
            }
            "ui_gui" => validate_request("/api/runtime/gui", take(&mut request, "action")),
            "ui_display" => validate_request("/api/runtime/display", take(&mut request, "display")),
            "ui_asset" => return self.asset(id, take(&mut request, "request")),
            _ => Err(format!("Unsupported UI request: {op}")),
        };
        let (operation, payload) = match checked {
            Ok(checked) => checked,
            Err(error) => return self.reply(id, Err(error)),
        };
        if !ready {
            return self.reply(id, Err(WAITING.into()));
        }
        let Ok(mut queue) = self.queue.lock() else {
            return self.reply(id, Err("UI preview queue unavailable".into()));
        };
        if queue.len() >= MAX_QUEUED {
            drop(queue);
            return self.reply(id, Err("UI preview is busy; wait for earlier requests".into()));
        }
        queue.push_back(Request { id, operation, payload, parts });
        self.queued.store(queue.len(), Ordering::Release);
    }

    /// Answer queued render / GUI / display requests. VM owner thread only.
    pub fn poll(&self, vm: &mut Runtime, ready: bool) {
        if self.queued.load(Ordering::Acquire) == 0 {
            return;
        }
        let batch: Vec<Request> = match self.queue.lock() {
            Ok(mut queue) => {
                self.queued.store(0, Ordering::Release);
                queue.drain(..).collect()
            }
            Err(_) => return,
        };
        for request in batch {
            let result = if ready {
                self.run(vm, request.operation, request.payload, request.parts)
            } else {
                Err(WAITING.into())
            };
            self.reply(request.id, result);
        }
    }

    fn run(
        &self,
        vm: &mut Runtime,
        operation: UiOperation,
        payload: Value,
        parts: bool,
    ) -> Result<Value, String> {
        match operation {
            UiOperation::Render => {
                let mut result =
                    vm.render_view(payload.get("after").and_then(Value::as_u64), parts)?;
                let sample = result["sample"].as_u64().unwrap_or(0);
                if self.observed_sample.swap(sample, Ordering::AcqRel) != sample {
                    if let Some(frame) = vm.render_projection() {
                        if let Some(assets) = &self.assets {
                            assets.observe(frame).map_err(|e| e.to_string())?;
                        }
                        self.allow_images(frame.frame());
                    }
                }
                if !parts {
                    if let Some(frame) = result.get_mut("frame").and_then(Value::as_object_mut) {
                        frame.remove("parts");
                    }
                }
                Ok(result)
            }
            UiOperation::Gui => {
                // The engine step's own statistics are of no use to a viewer;
                // keep what ui/workspace.js reads (ok, error, textFocus).
                let step = vm.call(json!({"op":"gui_action","action":payload,"timeout_ms":20}))?;
                let mut reply = serde_json::Map::new();
                for key in ["ok", "error", "textFocus"] {
                    if let Some(value) = step.get(key) {
                        reply.insert(key.into(), value.clone());
                    }
                }
                Ok(Value::Object(reply))
            }
            UiOperation::Display => {
                let OwnerAction::Display(display) =
                    InputBridge::plan_display(&payload).map_err(|e| e.to_string())?
                else {
                    return Err("Invalid display profile".into());
                };
                let delta = json!({"version":1,"delta":true,"actions":[],"display":display});
                successful(&vm.call(json!({"op":"update","delta":delta,"timeout_ms":20}))?)?;
                Ok(json!({"ok":true,"display":payload,"state":"applied_local"}))
            }
            _ => Err("Unsupported UI preview operation".into()),
        }
    }

    fn allow_images(&self, frame: &Value) {
        let Ok(mut images) = self.images.lock() else { return };
        images.allowed.clear();
        for gui in frame["gui"].as_array().into_iter().flatten() {
            for key in ["image", "imageHover", "imagePressed"] {
                if let Some(id) = gui[key].as_str().and_then(image_id) {
                    if images.allowed.len() < MAX_ALLOWED_IMAGES {
                        images.allowed.insert(id);
                    }
                }
            }
        }
    }

    fn asset(self: &Arc<Self>, id: Value, body: Value) {
        if body.get("kind").and_then(Value::as_str) == Some("image") {
            let image = match validate_image(&body) {
                Ok(image) => image,
                Err(error) => return self.reply(id, Err(error)),
            };
            match self.cached_image(image) {
                Ok(Some(value)) => return self.reply_shared(id, &value),
                Ok(None) => {}
                Err(error) => return self.reply(id, Err(error)),
            }
            return self.spawn_fetch(id, move |this| this.fetch_image(image));
        }
        let (_, body) = match validate_request("/api/runtime/render-asset", body) {
            Ok(checked) => checked,
            Err(error) => return self.reply(id, Err(error)),
        };
        self.spawn_fetch(id, move |this| {
            let store = this
                .assets
                .as_ref()
                .ok_or("Local content root is not configured")?;
            store
                .get(
                    body["kind"].as_str().unwrap_or(""),
                    body["reference"].as_str().unwrap_or(""),
                    body.get("weight").and_then(Value::as_u64).map(|v| v as u16),
                    body.get("style").and_then(Value::as_u64).map(|v| v as u8),
                )
                .map(Arc::new)
                .map_err(|e| e.to_string())
        });
    }

    fn spawn_fetch(
        self: &Arc<Self>,
        id: Value,
        work: impl FnOnce(&Self) -> Result<Arc<Value>, String> + Send + 'static,
    ) {
        if self.fetching.fetch_add(1, Ordering::AcqRel) >= MAX_ASSET_FETCHES {
            self.fetching.fetch_sub(1, Ordering::AcqRel);
            return self.reply(id, Err("UI preview is busy loading assets; retry shortly".into()));
        }
        let this = Arc::clone(self);
        let reply_id = id.clone();
        let spawned = std::thread::Builder::new()
            .name("ui-preview-asset".into())
            .spawn(move || {
                let result = work(&this);
                this.fetching.fetch_sub(1, Ordering::AcqRel);
                match result {
                    Ok(value) => this.reply_shared(reply_id, &value),
                    Err(error) => this.reply(reply_id, Err(error)),
                }
            });
        if spawned.is_err() {
            self.fetching.fetch_sub(1, Ordering::AcqRel);
            self.reply(id, Err("Could not start an asset fetch".into()));
        }
    }

    fn cached_image(&self, image: u64) -> Result<Option<Arc<Value>>, String> {
        let mut images = self.images.lock().map_err(|_| "Image cache unavailable")?;
        if !images.allowed.contains(&image) {
            return Err("asset is not referenced by the displayed frame".into());
        }
        if let Some((at, error)) = images.failures.get(&image) {
            if at.elapsed() < FAILURE_TTL {
                return Err(error.clone());
            }
            images.failures.remove(&image);
        }
        let Some(index) = images.cache.iter().position(|(id, _, _)| *id == image) else {
            return Ok(None);
        };
        let entry = images.cache.remove(index).unwrap();
        let value = Arc::clone(&entry.1);
        images.cache.push_back(entry);
        Ok(Some(value))
    }

    fn fetch_image(&self, image: u64) -> Result<Arc<Value>, String> {
        let backend = self
            .image_backend
            .get()
            .ok_or("Roblox images need a signed-in live session")?;
        let result = backend
            .image_bytes(image)
            .map_err(|e| format!("Image {image} is unavailable ({})", e.code()))
            .and_then(|bytes| {
                let (mime, width, height) =
                    image_info(&bytes).map_err(|_| format!("Image {image} is not a PNG or JPEG"))?;
                if width.unwrap_or(1).max(height.unwrap_or(1)) > 8192 {
                    return Err(format!("Image {image} is larger than 8192 pixels"));
                }
                let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
                Ok(json!({"ok":true,"mime":mime,"data":data,"width":width,"height":height}))
            });
        let mut images = self.images.lock().map_err(|_| "Image cache unavailable")?;
        match result {
            Ok(value) => {
                let size = value["data"].as_str().map_or(0, str::len);
                let value = Arc::new(value);
                if size <= IMAGE_CACHE_BYTES && !images.cache.iter().any(|(id, _, _)| *id == image) {
                    images.cache_bytes += size;
                    images.cache.push_back((image, Arc::clone(&value), size));
                    while images.cache_bytes > IMAGE_CACHE_BYTES {
                        let Some((_, _, freed)) = images.cache.pop_front() else { break };
                        images.cache_bytes -= freed;
                    }
                }
                Ok(value)
            }
            Err(error) => {
                if images.failures.len() >= 1024 {
                    images.failures.retain(|_, (at, _)| at.elapsed() < FAILURE_TTL);
                }
                images.failures.insert(image, (Instant::now(), error.clone()));
                Err(error)
            }
        }
    }

    fn reply_shared(&self, id: Value, data: &Value) {
        // Serialize around the shared value instead of cloning large payloads.
        #[derive(serde::Serialize)]
        struct Reply<'a> {
            kind: &'static str,
            id: Value,
            ok: bool,
            data: &'a Value,
        }
        let reply = Reply { kind: "ui_reply", id: id.clone(), ok: true, data };
        match serde_json::to_vec(&reply) {
            Ok(bytes) if bytes.len() <= MAX_REPLY_BYTES => (self.sink)(&bytes),
            Ok(_) => self.reply(id, Err("UI preview reply exceeds 6 MiB".into())),
            Err(_) => self.reply(id, Err("UI preview reply could not be encoded".into())),
        }
    }

    fn reply(&self, id: Value, result: Result<Value, String>) {
        match result {
            Ok(data) => self.reply_shared(id, &data),
            Err(error) => {
                let message = json!({"kind":"ui_reply","id":id,"ok":false,"error":error});
                if let Ok(bytes) = serde_json::to_vec(&message) {
                    (self.sink)(&bytes);
                }
            }
        }
    }
}

fn take(request: &mut Value, key: &str) -> Value {
    request.get_mut(key).map(Value::take).unwrap_or(Value::Null)
}

fn validate_image(body: &Value) -> Result<u64, String> {
    let obj = body.as_object().ok_or("Invalid visual asset request")?;
    if obj.len() != 2 || obj.keys().any(|k| k != "kind" && k != "reference") {
        return Err("Invalid visual asset request".into());
    }
    obj["reference"]
        .as_str()
        .filter(|s| s.len() <= 512)
        .and_then(image_id)
        .ok_or_else(|| "Unsupported image reference".into())
}

/// The Roblox asset id of an image reference: `rbxassetid://N` or a
/// roblox.com / assetdelivery asset URL with `?id=N`.
pub fn image_id(reference: &str) -> Option<u64> {
    let reference = reference.trim();
    let digits = |s: &str| {
        (!s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u64>().ok())
            .flatten()
            .filter(|id| *id > 0)
    };
    if let Some(rest) = reference.strip_prefix("rbxassetid://") {
        return digits(rest);
    }
    let url = url::Url::parse(reference).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    let path = url.path().trim_end_matches('/').to_ascii_lowercase();
    let known = match host.as_str() {
        "www.roblox.com" | "roblox.com" => path == "/asset",
        "assetdelivery.roblox.com" => path == "/v1/asset",
        _ => false,
    };
    if !known || !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let (_, id) = url
        .query_pairs()
        .find(|(key, _)| key.eq_ignore_ascii_case("id"))?;
    digits(&id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    fn preview() -> (Arc<UiPreview>, Arc<StdMutex<Vec<Value>>>) {
        let lines = Arc::new(StdMutex::new(Vec::new()));
        let sink_lines = Arc::clone(&lines);
        let sink: ReplySink = Box::new(move |bytes: &[u8]| {
            sink_lines
                .lock()
                .unwrap()
                .push(serde_json::from_slice(bytes).unwrap());
        });
        (UiPreview::new(sink, None), lines)
    }

    #[test]
    fn image_references_parse_only_roblox_asset_ids() {
        assert_eq!(image_id("rbxassetid://123"), Some(123));
        assert_eq!(image_id("http://www.roblox.com/asset/?id=456"), Some(456));
        assert_eq!(image_id("https://www.roblox.com/asset?id=7"), Some(7));
        assert_eq!(image_id("https://assetdelivery.roblox.com/v1/asset/?id=9"), Some(9));
        assert_eq!(image_id("rbxasset://textures/ui/x.png"), None);
        assert_eq!(image_id("rbxassetid://0"), None);
        assert_eq!(image_id("rbxassetid://12a"), None);
        assert_eq!(image_id("https://evil.example/asset/?id=5"), None);
        assert_eq!(image_id("rbxthumb://type=Avatar&id=1&w=150&h=150"), None);
    }

    #[test]
    fn requests_are_validated_like_the_http_routes_and_always_answered() {
        let (ui, lines) = preview();
        ui.submit("ui_render", json!({"id":1,"after":0}), true);
        ui.submit("ui_gui", json!({"id":2,"action":{"kind":"click"}}), true);
        ui.submit("ui_display", json!({"id":3,"display":{"size":[0,10]}}), true);
        ui.submit("ui_render", json!({"id":4}), false);
        ui.submit("ui_render", json!({}), true);
        ui.submit("ui_asset", json!({"id":5,"request":{"kind":"image","reference":"rbxassetid://5"}}), true);
        ui.submit("ui_asset", json!({"id":6,"request":{"kind":"texture","reference":"rbxasset://x.png","extra":1}}), true);
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 7, "{lines:?}");
        assert!(lines.iter().all(|l| l["kind"] == "ui_reply" && l["ok"] == false), "{lines:?}");
        assert_eq!(lines[0]["error"], "Invalid render sample");
        assert_eq!(lines[1]["error"], "Invalid GUI action");
        assert_eq!(lines[2]["error"], "Invalid display profile");
        assert_eq!(lines[3]["error"], WAITING);
        assert_eq!(lines[4]["id"], Value::Null);
        assert_eq!(lines[5]["error"], "asset is not referenced by the displayed frame");
        assert_eq!(lines[6]["error"], "Invalid visual asset request");
        assert_eq!(ui.queued.load(Ordering::Acquire), 0);
    }

    #[test]
    fn render_gui_and_display_run_on_the_vm_owner() {
        let fixture = serde_json::from_str(include_str!(
            "../../tools/fixtures/rust-rewrite/compact/snapshot.json"
        ))
        .unwrap();
        let mut vm = Runtime::new(fixture, 32).unwrap();
        let (ui, lines) = preview();
        let setup = vm
            .call(json!({"op":"execute","timeout_ms":500,"source":r#"
                local gui = Instance.new("ScreenGui")
                local button = Instance.new("TextButton")
                button.Name = "PreviewButton"
                button.Size = UDim2.fromOffset(200, 50)
                button.Position = UDim2.fromOffset(10, 10)
                button.Text = "Press"
                button.Parent = gui
                local image = Instance.new("ImageLabel")
                image.Image = "rbxassetid://424242"
                image.Size = UDim2.fromOffset(20, 20)
                image.Parent = gui
                button.MouseButton1Click:Connect(function() print("preview clicked") end)
                gui.Parent = game:GetService("CoreGui")
            "#}))
            .unwrap();
        successful(&setup).unwrap();
        // Before any display update: the default 1920x1080 desktop surface.
        ui.submit("ui_render", json!({"id":0,"parts":false}), true);
        ui.poll(&mut vm, true);
        {
            let mut lines = lines.lock().unwrap();
            let first = lines.remove(0);
            assert_eq!(first["data"]["frame"]["viewport"], json!([1920.0, 1080.0]), "{first}");
            assert!(first["data"]["frame"]["gui"].as_array().unwrap().iter().any(|g| g["name"] == "PreviewButton"));
        }
        std::thread::sleep(Duration::from_millis(110));
        ui.submit("ui_display", json!({"id":1,"display":{"size":[800,600]}}), true);
        ui.submit("ui_render", json!({"id":2,"parts":false}), true);
        ui.poll(&mut vm, true);
        let button = {
            let lines = lines.lock().unwrap();
            assert_eq!(lines[0]["ok"], true, "{lines:?}");
            assert_eq!(lines[1]["ok"], true, "{lines:?}");
            let frame = &lines[1]["data"]["frame"];
            assert!(frame.get("parts").is_none());
            assert_eq!(frame["viewport"], json!([800, 600]));
            let button = frame["gui"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["name"] == "PreviewButton")
                .expect("button rendered");
            button["id"].as_str().unwrap().to_owned()
        };
        assert!(ui.images.lock().unwrap().allowed.contains(&424242));
        let before = vm.events(0)["cursor"].as_u64().unwrap();
        ui.submit("ui_gui", json!({"id":3,"action":{"kind":"click","id":button}}), true);
        ui.poll(&mut vm, true);
        {
            let lines = lines.lock().unwrap();
            assert_eq!(lines[2]["ok"], true, "{lines:?}");
            assert!(lines[2]["data"].get("textFocus").is_some() && lines[2]["data"].get("values").is_none());
        }
        for _ in 0..5 {
            vm.poll().unwrap();
        }
        let events = vm.events(before);
        assert!(events.to_string().contains("preview clicked"), "{events}");
    }
}
