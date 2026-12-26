//! The browser module (`wasm32-unknown-unknown`, feature `web`), built by
//! `render/web/build.sh` into `render/web/pkg/rove_render.js` +
//! `rove_render_bg.wasm`:
//!
//! ```js
//! import init, { Viewer } from "./pkg/rove_render.js";
//! await init();
//! const viewer = await Viewer.create(canvas, { quality: "auto" });
//! viewer.apply_frame(bytes);           // an RSC1 frame from scene_pull
//! viewer.frame(performance.now());     // from requestAnimationFrame
//! ```
//!
//! The whole API is in `~/relcheck/features/wave-c-contract.md` section 2. It
//! draws with WebGPU when the browser has a working adapter, else WebGL2.

use crate::{CameraMode, Pointer, PointerKind, Quality, QualityChoice};
use js_sys::{Array, Object, Reflect};
use wasm_bindgen::prelude::*;
use web_sys::HtmlCanvasElement;

const NO_3D: &str = "This browser can't draw 3D (no WebGPU or WebGL2)";

// wgpu names every WebGPU limit it knows in requestDevice; a browser that
// doesn't know one of them (Chrome before the compatibility-mode limits, for
// one) refuses the device. Keep only the names the adapter itself lists.
#[wasm_bindgen(inline_js = r#"
export function rove_known_limits_only() {
  const A = globalThis.GPUAdapter;
  if (!A || A.prototype.__roveKnownLimits) return;
  const original = A.prototype.requestDevice;
  A.prototype.requestDevice = function (desc) {
    if (desc && desc.requiredLimits) {
      const known = this.limits;
      const limits = {};
      for (const key of Object.keys(desc.requiredLimits)) {
        if (key in known) limits[key] = desc.requiredLimits[key];
      }
      desc = Object.assign({}, desc, { requiredLimits: limits });
    }
    return original.call(this, desc);
  };
  A.prototype.__roveKnownLimits = true;
}
"#)]
extern "C" {
    fn rove_known_limits_only();
}

#[wasm_bindgen(start)]
pub fn start() {
    console_error_panic_hook::set_once();
}

/// The module's version.
#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// A synthetic recording (`.jsonl` text): "showcase", "sunset" or "city"
/// (about `parts` parts; default 6000). No real players in it.
#[wasm_bindgen]
pub fn synthetic(name: &str, parts: Option<u32>) -> Result<String, JsValue> {
    let rec = match name {
        "showcase" => crate::synth::showcase(),
        "sunset" => crate::synth::sunset(),
        "city" => crate::synth::city(parts.unwrap_or(6000).clamp(100, 50_000) as usize),
        _ => return Err(JsValue::from(js_sys::Error::new("Unknown synthetic scene"))),
    };
    Ok(rec.to_jsonl(0, name))
}

fn now() -> f64 {
    web_sys::window().and_then(|w| w.performance()).map(|p| p.now()).unwrap_or(0.0)
}

fn get(obj: &JsValue, key: &str) -> JsValue {
    if obj.is_object() {
        Reflect::get(obj, &JsValue::from_str(key)).unwrap_or(JsValue::UNDEFINED)
    } else {
        JsValue::UNDEFINED
    }
}

fn num(obj: &JsValue, key: &str) -> f32 {
    get(obj, key).as_f64().unwrap_or(0.0) as f32
}

fn set(obj: &Object, key: &str, value: impl Into<JsValue>) {
    let _ = Reflect::set(obj, &JsValue::from_str(key), &value.into());
}

fn error(message: &str) -> JsValue {
    JsValue::from(js_sys::Error::new(message))
}

fn no_3d(detail: impl std::fmt::Display) -> JsValue {
    web_sys::console::warn_1(&JsValue::from_str(&format!("rove-render: {detail}")));
    let e = js_sys::Error::new(NO_3D);
    let _ = Reflect::set(&e, &JsValue::from_str("detail"), &JsValue::from_str(&detail.to_string()));
    JsValue::from(e)
}

/// The view's surface formats, best first: one the shaders encode sRGB for
/// (so blending and the canvas agree on every browser), else whatever there is.
fn pick_format(formats: &[wgpu::TextureFormat]) -> Option<wgpu::TextureFormat> {
    for want in [wgpu::TextureFormat::Bgra8Unorm, wgpu::TextureFormat::Rgba8Unorm] {
        if formats.contains(&want) {
            return Some(want);
        }
    }
    formats.first().copied()
}

struct Inner {
    viewer: crate::Viewer,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    canvas: HtmlCanvasElement,
    /// The last resize: CSS width, height and device pixel ratio.
    css: (f64, f64, f64),
    quality: Quality,
}

impl Inner {
    fn resize(&mut self, width: f64, height: f64, dpr: f64) {
        self.css = (width, height, dpr);
        let ratio = dpr.clamp(0.5, 4.0).min(self.viewer.quality().max_pixel_ratio());
        let max = self.viewer.gpu.max_texture.max(1) as f64;
        let w = (width * ratio).round().clamp(1.0, max) as u32;
        let h = (height * ratio).round().clamp(1.0, max) as u32;
        if self.canvas.width() != w {
            self.canvas.set_width(w);
        }
        if self.canvas.height() != h {
            self.canvas.set_height(h);
        }
        if self.config.width != w || self.config.height != h {
            self.config.width = w;
            self.config.height = h;
            self.surface.configure(&self.viewer.gpu.device, &self.config);
        }
        self.viewer.resize(w, h, width as f32, height as f32);
    }
}

#[wasm_bindgen]
pub struct Viewer {
    inner: Option<Inner>,
}

#[wasm_bindgen]
impl Viewer {
    /// `options`: `{quality: "auto"|"low"|"medium"|"high", backend: "auto"|"webgpu"|"webgl2"}`.
    pub async fn create(canvas: HtmlCanvasElement, options: JsValue) -> Result<Viewer, JsValue> {
        let choice = get(&options, "quality").as_string().and_then(|s| QualityChoice::parse(&s)).unwrap_or(QualityChoice::Auto);
        let backends = match get(&options, "backend").as_string().as_deref() {
            Some("webgl2") => wgpu::Backends::GL,
            Some("webgpu") => wgpu::Backends::BROWSER_WEBGPU,
            _ => wgpu::Backends::BROWSER_WEBGPU | wgpu::Backends::GL,
        };
        if backends.contains(wgpu::Backends::BROWSER_WEBGPU) {
            rove_known_limits_only();
        }
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = backends;
        let instance = wgpu::util::new_instance_with_webgpu_detection(desc).await;
        let surface = instance.create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone())).map_err(no_3d)?;
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::HighPerformance, force_fallback_adapter: false, compatible_surface: Some(&surface), ..Default::default() })
            .await
            .map_err(no_3d)?;
        let caps = surface.get_capabilities(&adapter);
        let format = pick_format(&caps.formats).ok_or_else(|| no_3d("the canvas offers no format"))?;
        let (width, height) = (canvas.width().max(1), canvas.height().max(1));
        let mut config = surface.get_default_config(&adapter, width, height).ok_or_else(|| no_3d("the canvas can't be drawn to"))?;
        config.format = format;
        config.alpha_mode = if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) { wgpu::CompositeAlphaMode::Opaque } else { config.alpha_mode };
        if caps.present_modes.contains(&wgpu::PresentMode::Fifo) {
            config.present_mode = wgpu::PresentMode::Fifo;
        }
        let gpu = crate::Gpu::new(&adapter, format).await.map_err(no_3d)?;
        surface.configure(&gpu.device, &config);
        let viewer = crate::Viewer::new(gpu, format, choice);
        let css = (canvas.client_width().max(1) as f64, canvas.client_height().max(1) as f64, 1.0);
        let quality = viewer.quality();
        let mut inner = Inner { viewer, surface, config, canvas, css, quality };
        inner.resize(css.0, css.1, web_sys::window().map(|w| w.device_pixel_ratio()).unwrap_or(1.0));
        Ok(Viewer { inner: Some(inner) })
    }

    /// "webgpu" or "webgl2".
    pub fn backend(&self) -> String {
        self.inner.as_ref().map(|i| i.viewer.gpu.backend.to_string()).unwrap_or_default()
    }

    /// Applies an RSC1 frame (the decoded `frame` of a scene_pull answer):
    /// `{reset, more, cursor, generation}`.
    pub fn apply_frame(&mut self, bytes: &[u8]) -> Result<JsValue, JsValue> {
        self.apply_frame_at(bytes, now())
    }

    /// `apply_frame` with the arrival time given (ms, the clock `frame` gets).
    pub fn apply_frame_at(&mut self, bytes: &[u8], t_ms: f64) -> Result<JsValue, JsValue> {
        let Some(inner) = self.inner.as_mut() else { return Err(error("The 3D view was closed")) };
        let info = inner.viewer.apply_frame_at(bytes, t_ms).map_err(|e| error(&format!("That scene frame couldn't be read: {e}")))?;
        let out = Object::new();
        set(&out, "reset", info.reset);
        set(&out, "more", info.more);
        set(&out, "cursor", info.cursor as f64);
        set(&out, "generation", info.generation);
        set(&out, "added", info.added);
        set(&out, "moved", info.moved);
        set(&out, "changed", info.changed);
        set(&out, "removed", info.removed);
        Ok(out.into())
    }

    /// Asset ids of meshes the scene needs and the view doesn't have.
    pub fn missing_meshes(&self) -> Array {
        let out = Array::new();
        if let Some(inner) = &self.inner {
            for id in inner.viewer.missing_meshes() {
                out.push(&JsValue::from_f64(id as f64));
            }
        }
        out
    }

    /// An RSM1 mesh blob (a scene_asset answer's `mesh`, decoded) for asset `id`.
    pub fn add_mesh(&mut self, id: f64, bytes: &[u8]) -> Result<(), JsValue> {
        let Some(inner) = self.inner.as_mut() else { return Ok(()) };
        let id = id.max(0.0) as u64;
        inner.viewer.add_mesh(id, bytes).map_err(|e| {
            inner.viewer.mesh_failed(id);
            error(&format!("That mesh couldn't be read: {e}"))
        })
    }

    /// The worker couldn't give that mesh: keep drawing its box.
    pub fn mesh_failed(&mut self, id: f64) {
        if let Some(inner) = self.inner.as_mut() {
            inner.viewer.mesh_failed(id.max(0.0) as u64);
        }
    }

    /// "follow" | "orbit" | "fly" | "game".
    pub fn set_camera(&mut self, mode: &str) -> Result<(), JsValue> {
        let mode = CameraMode::parse(mode).ok_or_else(|| error("Unknown camera mode"))?;
        if let Some(inner) = self.inner.as_mut() {
            inner.viewer.set_camera(mode);
        }
        Ok(())
    }

    pub fn camera(&self) -> String {
        self.inner.as_ref().map(|i| i.viewer.view.camera.mode.name().to_string()).unwrap_or_default()
    }

    /// `{kind: "down"|"up"|"move"|"wheel", x, y, dx, dy, buttons, wheel}` in canvas CSS pixels.
    pub fn pointer(&mut self, event: JsValue) {
        let Some(inner) = self.inner.as_mut() else { return };
        let Some(kind) = get(&event, "kind").as_string().and_then(|k| PointerKind::parse(&k)) else { return };
        let p = Pointer {
            kind,
            x: num(&event, "x"),
            y: num(&event, "y"),
            dx: num(&event, "dx"),
            dy: num(&event, "dy"),
            buttons: get(&event, "buttons").as_f64().unwrap_or(0.0) as u32,
            wheel: num(&event, "wheel"),
        };
        inner.viewer.pointer(&p);
    }

    /// A key went down or up (`KeyboardEvent.code`; fly mode).
    pub fn key(&mut self, code: &str, down: bool) {
        if let Some(inner) = self.inner.as_mut() {
            inner.viewer.key(code, down);
        }
    }

    /// The canvas's CSS size and the device pixel ratio.
    pub fn resize(&mut self, width_css: f64, height_css: f64, device_pixel_ratio: f64) {
        if let Some(inner) = self.inner.as_mut() {
            inner.resize(width_css.max(1.0), height_css.max(1.0), device_pixel_ratio);
        }
    }

    /// Draws one frame (call from requestAnimationFrame with its time).
    pub fn frame(&mut self, now_ms: f64) {
        let Some(inner) = self.inner.as_mut() else { return };
        let started = now();
        let texture = match inner.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => t,
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                inner.surface.configure(&inner.viewer.gpu.device, &inner.config);
                return;
            }
            _ => return,
        };
        let view = texture.texture.create_view(&wgpu::TextureViewDescriptor::default());
        inner.viewer.frame(now_ms, &view);
        inner.viewer.gpu.queue.present(texture);
        inner.viewer.record_cpu_ms(now() - started);
        if inner.viewer.quality() != inner.quality {
            // Auto quality stepped down: the pixel ratio cap changed too.
            inner.quality = inner.viewer.quality();
            let (w, h, dpr) = inner.css;
            inner.resize(w, h, dpr);
        }
    }

    /// The explorer id of the part under a point of the canvas (CSS pixels), or null.
    pub fn pick(&self, x: f64, y: f64) -> JsValue {
        self.inner.as_ref().and_then(|i| i.viewer.pick(x as f32, y as f32)).map(JsValue::from).unwrap_or(JsValue::NULL)
    }

    /// Selects a part by explorer id (null: nothing).
    pub fn select(&mut self, instance_id: JsValue) {
        if let Some(inner) = self.inner.as_mut() {
            inner.viewer.select(instance_id.as_string().as_deref());
        }
    }

    /// `[x, y, z]`: where the camera looks (the culling centre while flying).
    pub fn focus_point(&self) -> Array {
        let p = self.inner.as_ref().map(|i| i.viewer.focus_point()).unwrap_or([0.0; 3]);
        p.iter().map(|v| JsValue::from_f64(*v as f64)).collect()
    }

    /// `[{id, name, display_name, local, health, max_health, x, y, visible}]` in CSS pixels.
    pub fn labels(&self) -> Array {
        let out = Array::new();
        let Some(inner) = &self.inner else { return out };
        for l in inner.viewer.labels() {
            let o = Object::new();
            set(&o, "id", l.id);
            set(&o, "name", l.name.as_str());
            set(&o, "display_name", l.display_name.as_str());
            set(&o, "local", l.local);
            set(&o, "health", l.health);
            set(&o, "max_health", l.max_health);
            set(&o, "x", l.x);
            set(&o, "y", l.y);
            set(&o, "visible", l.visible);
            set(&o, "distance", l.distance);
            out.push(&o);
        }
        out
    }

    /// `{fps, frame_ms, parts, drawn, meshes, meshes_missing, draw_calls, triangles, backend, quality, ...}`.
    pub fn stats(&self) -> JsValue {
        let Some(inner) = &self.inner else { return JsValue::NULL };
        let s = inner.viewer.stats();
        let o = Object::new();
        set(&o, "fps", s.fps);
        set(&o, "frame_ms", s.frame_ms);
        set(&o, "parts", s.parts);
        set(&o, "drawn", s.drawn);
        set(&o, "meshes", s.meshes);
        set(&o, "meshes_missing", s.meshes_missing);
        set(&o, "moving", s.moving);
        set(&o, "draw_calls", s.draw_calls);
        set(&o, "triangles", s.triangles as f64);
        set(&o, "backend", s.backend.as_str());
        set(&o, "adapter", s.adapter.as_str());
        set(&o, "quality", s.quality.as_str());
        set(&o, "msaa", s.msaa);
        set(&o, "shadow_map", s.shadow_map);
        set(&o, "width", s.width);
        set(&o, "height", s.height);
        set(&o, "camera", inner.viewer.view.camera.mode.name());
        o.into()
    }

    /// "auto" | "low" | "medium" | "high".
    pub fn set_quality(&mut self, quality: &str) -> Result<(), JsValue> {
        let choice = QualityChoice::parse(quality).ok_or_else(|| error("Unknown quality"))?;
        if let Some(inner) = self.inner.as_mut() {
            inner.viewer.set_quality(choice);
            inner.quality = inner.viewer.quality();
            let (w, h, dpr) = inner.css;
            inner.resize(w, h, dpr);
        }
        Ok(())
    }

    /// Frees the GPU resources; the viewer draws nothing after this.
    pub fn destroy(&mut self) {
        self.inner = None;
    }
}
