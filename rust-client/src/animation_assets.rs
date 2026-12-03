//! Bounded animation loading. Credentials stay in the account HTTP client.
use crate::allocation::RobloxSession;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

pub const MAX_CLIP_BYTES: usize = 8 * 1024 * 1024;
/// Field of a loaded clip: its encoded length as plain JSON. Loaded clips keep
/// their pose rows packed (`animation_codec::packed`); every clip size limit
/// still counts the plain JSON.
pub(crate) const PLAIN_LEN: &str = "plain_json_len";

/// The encoded length of `clip` as plain JSON. `loaded`: it came from this
/// runtime's loader, so a recorded plain length is its own.
pub(crate) fn plain_json_len(clip: &Value, loaded: bool) -> usize {
    match clip.get(PLAIN_LEN).and_then(Value::as_u64).filter(|_| loaded) {
        Some(len) => len as usize,
        None => crate::json_bounds::encoded_len(clip),
    }
}

/// Sets a field of a clip that has fields, keeping `len` its encoded length.
fn set_counted(clip: &mut Value, len: &mut usize, key: &str, value: Value) {
    use crate::json_bounds::encoded_len;
    match clip.get(key) {
        Some(old) => *len = *len - encoded_len(old) + encoded_len(&value),
        // `,"key":value`
        None => *len += 1 + encoded_len(&Value::from(key)) + 1 + encoded_len(&value),
    }
    clip[key] = value;
}
const MAX_BYTES: usize = animation_codec::MAX_INPUT;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssetError {
    InvalidReference,
    LocalUnavailable,
    InvalidPath,
    TooLarge,
    AuthenticationRequired,
    Http(u16),
    Challenge,
    DeliveryFailed,
    InvalidDelivery,
    InvalidRedirect,
    DownloadFailed,
    DecryptFailed(&'static str),
    DecodeFailed(&'static str),
}
impl AssetError {
    pub fn code(&self) -> String {
        match self {
            Self::Http(status) => format!("animation_asset_http_{status}"),
            Self::DecodeFailed(reason) => format!("animation_decode_{reason}"),
            other => match other {
                Self::InvalidReference => "invalid_animation_reference",
                Self::LocalUnavailable => "animation_local_asset_unavailable",
                Self::InvalidPath => "animation_asset_path_rejected",
                Self::TooLarge => "animation_asset_size_limit",
                Self::AuthenticationRequired => "animation_authentication_required",
                Self::Challenge => "animation_account_challenge",
                Self::DeliveryFailed => "animation_delivery_failed",
                Self::InvalidDelivery => "invalid_animation_delivery",
                Self::InvalidRedirect => "unsupported_animation_redirect",
                Self::DownloadFailed => "animation_download_failed",
                Self::DecryptFailed(reason) => match *reason {
                    "tag" => "animation_asset_decrypt_tag_mismatch",
                    "malformed" => "animation_asset_payload_malformed",
                    _ => "animation_asset_decrypt_failed",
                },
                Self::Http(_) | Self::DecodeFailed(_) => unreachable!(),
            }
            .into(),
        }
    }
}
impl std::fmt::Display for AssetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.code())
    }
}
impl std::error::Error for AssetError {}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Reference {
    Local(String),
    Roblox(u64),
}
impl Reference {
    pub(crate) fn parse(raw: &str) -> Result<Self, AssetError> {
        if raw.is_empty() || raw.len() > 512 || raw.chars().any(char::is_control) {
            return Err(AssetError::InvalidReference);
        }
        if let Some(path) = raw.strip_prefix("rbxasset://") {
            if path.is_empty()
                || path.contains(['\\', ':', '%', '?', '#'])
                || path
                    .split('/')
                    .any(|p| p.is_empty() || p == "." || p == "..")
                || Path::new(path)
                    .components()
                    .any(|p| !matches!(p, Component::Normal(_)))
            {
                return Err(AssetError::InvalidPath);
            }
            return Ok(Self::Local(path.into()));
        }
        let id = if let Some(id) = raw.strip_prefix("rbxassetid://") {
            id.to_owned()
        } else {
            let url = url::Url::parse(raw).map_err(|_| AssetError::InvalidReference)?;
            if !matches!(url.scheme(), "http" | "https")
                || !matches!(url.host_str(), Some("www.roblox.com" | "roblox.com"))
                || !url.username().is_empty()
                || url.password().is_some()
                || url.port().is_some()
                || url.fragment().is_some()
                || !matches!(url.path(), "/asset" | "/asset/")
            {
                return Err(AssetError::InvalidReference);
            }
            let query = url.query_pairs().collect::<Vec<_>>();
            if query.len() != 1 || query[0].0 != "id" {
                return Err(AssetError::InvalidReference);
            }
            query[0].1.to_string()
        };
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
            return Err(AssetError::InvalidReference);
        }
        let id = id
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .ok_or(AssetError::InvalidReference)?;
        Ok(Self::Roblox(id))
    }
    pub(crate) fn canonical(&self) -> String {
        match self {
            Self::Local(path) => format!("rbxasset://{path}"),
            Self::Roblox(id) => format!("rbxassetid://{id}"),
        }
    }
}

pub trait AnimationBackend: Send + Sync {
    fn load(&self, reference: &str) -> Result<Value, AssetError>;
}

pub fn default_backend() -> std::sync::Arc<dyn AnimationBackend> {
    std::sync::Arc::new(AnimationAssetBackend::local(
        crate::engine_services::local_text::default_content_root(),
    ))
}

pub struct AnimationAssetBackend {
    content_root: Option<PathBuf>,
    account: Option<Mutex<RobloxSession>>,
    cdn: ureq::Agent,
}
impl AnimationAssetBackend {
    pub fn local(content_root: Option<PathBuf>) -> Self {
        Self::new(content_root, None)
    }
    pub fn authenticated(content_root: Option<PathBuf>, account: RobloxSession) -> Self {
        Self::new(content_root, Some(account))
    }
    fn new(content_root: Option<PathBuf>, account: Option<RobloxSession>) -> Self {
        Self {
            content_root: content_root
                .and_then(|p| fs::canonicalize(p).ok())
                .filter(|p| p.is_dir()),
            account: account.map(Mutex::new),
            cdn: ureq::AgentBuilder::new()
                .timeout(Duration::from_secs(12))
                .redirects(0)
                .build(),
        }
    }
    fn local_bytes(&self, path: &str) -> Result<Vec<u8>, AssetError> {
        let root = self
            .content_root
            .as_ref()
            .ok_or(AssetError::LocalUnavailable)?;
        let path = fs::canonicalize(root.join(path)).map_err(|_| AssetError::LocalUnavailable)?;
        if !path.starts_with(root) {
            return Err(AssetError::InvalidPath);
        }
        let file = File::open(path).map_err(|_| AssetError::LocalUnavailable)?;
        let info = file.metadata().map_err(|_| AssetError::LocalUnavailable)?;
        if !info.is_file() || info.len() > MAX_BYTES as u64 {
            return Err(AssetError::TooLarge);
        }
        read_bounded(file)
    }
    fn remote_bytes(&self, id: u64) -> Result<Vec<u8>, AssetError> {
        // Assets don't change under an id: a cached copy (plain Roblox file)
        // spares the rate-limited delivery service, as Roblox's client does.
        if let Some(bytes) = cache_read(id) {
            return Ok(bytes);
        }
        let bytes = self.download(id)?;
        if bytes.starts_with(b"<roblox") {
            cache_write(id, &bytes);
        }
        Ok(bytes)
    }
    /// Raw bytes of a Roblox image asset, for the UI preview. A Decal id is
    /// resolved once to the image it wraps, as Roblox's own client does.
    pub fn image_bytes(&self, id: u64) -> Result<Vec<u8>, AssetError> {
        let bytes = self.download(id)?;
        if !bytes.starts_with(b"<roblox") {
            return Ok(bytes);
        }
        match decal_texture_id(&bytes) {
            Some(texture) if texture != id => {
                let bytes = self.download(texture)?;
                if bytes.starts_with(b"<roblox") {
                    return Err(AssetError::DecodeFailed("image"));
                }
                Ok(bytes)
            }
            _ => Err(AssetError::DecodeFailed("image")),
        }
    }
    fn download(&self, id: u64) -> Result<Vec<u8>, AssetError> {
        let account = self
            .account
            .as_ref()
            .ok_or(AssetError::AuthenticationRequired)?;
        // Delivery answers 429 (and occasionally 5xx) when many assets are
        // asked for at once, e.g. a character's dozen animations on spawn:
        // back off and retry instead of failing the animation for good.
        let mut wait = Duration::from_millis(500);
        let mut attempt = 0;
        let response = loop {
            let response = account
                .lock()
                .map_err(|_| AssetError::DeliveryFailed)?
                .request(
                    "assetdelivery.roblox.com",
                    &format!("/v2/assetId/{id}"),
                    "GET",
                    None,
                    false,
                )
                .map_err(|_| AssetError::DeliveryFailed)?;
            let retry = response.http_status == 429 || (500..600).contains(&response.http_status);
            if !retry || attempt >= 5 {
                break response;
            }
            attempt += 1;
            std::thread::sleep(wait);
            wait = (wait * 2).min(Duration::from_secs(8));
        };
        if response.challenge_present {
            return Err(AssetError::Challenge);
        }
        if response.http_status != 200 {
            return Err(AssetError::Http(response.http_status));
        }
        let location =
            delivery_location(response.data.as_ref().ok_or(AssetError::InvalidDelivery)?)?;
        let mut current = cdn_url(&location)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(12);
        for attempt in 0..=3 {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(AssetError::DownloadFailed);
            }
            // This separate agent has no cookie or account headers, including on redirects.
            let response = match self
                .cdn
                .get(current.as_str())
                .timeout(remaining)
                .set("Accept-Encoding", "identity")
                .call()
            {
                Ok(response) => response,
                Err(ureq::Error::Status(_, response)) => response,
                Err(_) => return Err(AssetError::DownloadFailed),
            };
            match response.status() {
                200 => {
                    // Decrypt before any decoder sees the bytes. Unregistered
                    // assets pass straight through.
                    let raw = read_bounded(response.into_reader())?;
                    return decrypt_registered(id, raw);
                }
                301 | 302 | 303 | 307 | 308 if attempt < 3 => {
                    let next = response
                        .header("Location")
                        .ok_or(AssetError::InvalidRedirect)?;
                    let next = current
                        .join(next)
                        .map_err(|_| AssetError::InvalidRedirect)?;
                    current = cdn_url(next.as_str())?;
                }
                status => return Err(AssetError::Http(status)),
            }
        }
        Err(AssetError::InvalidRedirect)
    }
}
/// The image id inside an XML Decal/Texture model (`<Content name="Texture"><url>…id=N</url>`).
fn decal_texture_id(xml: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(&xml[..xml.len().min(64 * 1024)]).ok()?;
    let at = text.find("name=\"Texture\"")?;
    let rest = &text[at..];
    let url = &rest[rest.find("<url>")? + 5..];
    let url = &url[..url.find("</url>")?];
    let digits = url
        .rsplit(|c: char| c == '=' || c == '/')
        .next()?
        .trim();
    digits.parse().ok().filter(|id| *id > 0)
}
/// Decrypt a downloaded payload when its asset id is registered.
/// Directory for downloaded animation assets: ROVE_ASSET_CACHE, else
/// $XDG_CACHE_HOME/rove/assets or ~/.cache/rove/assets.
fn cache_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("ROVE_ASSET_CACHE") {
        return Some(PathBuf::from(dir));
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))?;
    Some(base.join("rove").join("assets"))
}

fn cache_read(id: u64) -> Option<Vec<u8>> {
    let path = cache_dir()?.join(format!("{id}.rbxm"));
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_BYTES as u64 {
        return None;
    }
    read_bounded(file).ok().filter(|bytes| bytes.starts_with(b"<roblox"))
}

fn cache_write(id: u64, bytes: &[u8]) {
    let Some(dir) = cache_dir() else { return };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join(format!("{id}.rbxm"));
    let temp = dir.join(format!("{id}.rbxm.{}.tmp", std::process::id()));
    if fs::write(&temp, bytes).is_ok() {
        let _ = fs::rename(&temp, &path);
    }
}

fn decrypt_registered(id: u64, raw: Vec<u8>) -> Result<Vec<u8>, AssetError> {
    match crate::asset_crypto::decrypt_asset(id, raw) {
        Ok((bytes, decrypted)) => {
            crate::asset_crypto::record_fetch(id, if decrypted { "decrypted" } else { "plain" });
            Ok(bytes)
        }
        Err(error) => {
            crate::asset_crypto::record_failure(id, error.code());
            let reason = match error {
                crate::asset_crypto::DecryptError::TagMismatch => "tag",
                crate::asset_crypto::DecryptError::Malformed => "malformed",
                crate::asset_crypto::DecryptError::NotEncryptedKey => "key",
            };
            Err(AssetError::DecryptFailed(reason))
        }
    }
}

fn read_bounded(reader: impl Read) -> Result<Vec<u8>, AssetError> {
    let mut data = Vec::new();
    reader
        .take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut data)
        .map_err(|_| AssetError::DownloadFailed)?;
    if data.is_empty() || data.len() > MAX_BYTES {
        return Err(AssetError::TooLarge);
    }
    Ok(data)
}
pub(crate) fn delivery_location(data: &Value) -> Result<String, AssetError> {
    if data
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|v| !v.is_empty())
    {
        return Err(AssetError::InvalidDelivery);
    }
    let locations = data["locations"]
        .as_array()
        .filter(|a| !a.is_empty() && a.len() <= 8)
        .ok_or(AssetError::InvalidDelivery)?;
    let location = locations[0]["location"]
        .as_str()
        .filter(|s| s.len() <= 4096)
        .ok_or(AssetError::InvalidDelivery)?;
    cdn_url(location)?;
    Ok(location.into())
}
fn cdn_url(raw: &str) -> Result<url::Url, AssetError> {
    let url = url::Url::parse(raw).map_err(|_| AssetError::InvalidRedirect)?;
    let host = url.host_str().ok_or(AssetError::InvalidRedirect)?;
    if url.scheme() != "https"
        || !(host == "rbxcdn.com"
            || host.ends_with(".rbxcdn.com")
            || host == "contentdelivery.roblox.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.port().is_some_and(|p| p != 443)
        || url.fragment().is_some()
        || raw.len() > 4096
    {
        return Err(AssetError::InvalidRedirect);
    }
    Ok(url)
}
impl AnimationBackend for AnimationAssetBackend {
    fn load(&self, reference: &str) -> Result<Value, AssetError> {
        let parsed = Reference::parse(reference)?;
        let raw = match &parsed {
            Reference::Local(path) => self.local_bytes(path)?,
            Reference::Roblox(id) => self.remote_bytes(*id)?,
        };
        // Packed as it decodes: a large clip held as JSON rows was tens of
        // megabytes until the VM compiled it.
        let (mut clip, mut len) = animation_codec::decode_packed(&raw).map_err(AssetError::DecodeFailed)?;
        set_counted(&mut clip, &mut len, "source_sha256", json!(format!("{:x}", Sha256::digest(&raw))));
        if let Reference::Roblox(id) = parsed {
            set_counted(&mut clip, &mut len, "asset_id", json!(id.to_string()));
        }
        if len > MAX_CLIP_BYTES {
            return Err(AssetError::TooLarge);
        }
        clip[PLAIN_LEN] = json!(len);
        Ok(clip)
    }
}

#[cfg(test)]
#[path = "animation_assets_tests.rs"]
mod tests;
