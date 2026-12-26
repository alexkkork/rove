# Rove's 3D view (render/)

A client's world in 3D, drawn the way Roblox Studio's viewport looks: parts with their shape, size, CFrame,
colour, material (approximated), transparency and reflectance; MeshParts and SpecialMeshes with their real
meshes; characters with name tags; Lighting (time of day, sun, ambient, fog, Atmosphere), a procedural sky and
soft sun shadows. It runs in the browser (WebGPU, or WebGL2 where WebGPU isn't available) and natively.

```
render/
  format/   rove-scene-format: the stream (RSC1 frames) and mesh blobs (RSM1), std-only. The session worker
            writes them (rust-client live_ops::scene compiles this crate in by #[path]); the viewer reads them.
  viewer/   rove-render: the renderer (wgpu), a standalone crate with its own Cargo.lock.
  web/      the demo page, build.sh, and synthetic fixtures (fixtures/*.jsonl).
```

## How a frame is drawn

The worker sends what changed since the cursor the viewer acknowledged (`scene.pull`), as records: parts entering,
moving, changing and leaving the view, characters, Lighting, Sky, Atmosphere, the client's camera and the culling
focus. `SceneView` (viewer/src/lib.rs) applies them to a `format::Scene`, keeps a pose history for moving parts
(`interp.rs`: drawn about one pull interval behind the newest pose and blended, so 10 pulls a second look smooth;
teleports snap), moves the camera (`camera.rs`: Follow, Orbit, Fly, Game; Follow comes in front of a wall between it
and the character, as Roblox's camera does) and builds the frame's draw list on the
CPU: opaque parts in instanced batches by mesh, transparent parts sorted far to near.

The GPU side (`draw.rs`) draws the sun's shadow map (`shadows.rs`: one directional map snapped to whole texels,
PCF), then opaque parts, the sky where nothing was drawn (`sky.rs`, `shaders/sky.wgsl`), transparent parts and
the selection box, and on high quality a Neon glow (Neon and cracked-lava surfaces drawn into a quarter-size
image where every other part is black, so walls still hide them, blurred and added on top). Depth is reversed on a 32-bit float buffer, so a 2048-stud baseplate and a hand-sized part both
keep their precision. Materials (`materials.rs`) map each `Enum.Material` to a lighting class (Plastic,
SmoothPlastic, Neon, Glass, Metal, ForceField, Ice, rough) and a procedural surface pattern (wood grain, planks,
brick, marble, diamond plate, cobblestone, grass, fabric, stone, concrete, sand, rust, foil, cracked lava): no
Roblox textures are shipped. Lighting (`lighting.rs`) follows the place's Lighting service: the sun's direction and
colour through the day (warm near the horizon, the moon at night), Brightness, Ambient, OutdoorAmbient,
ColorShift_Top, ExposureCompensation, EnvironmentDiffuse/SpecularScale, FogStart/FogEnd/FogColor, or an
Atmosphere's density and colour. Studs and inlets aren't drawn (Studio's modern default).

Shapes (`meshes.rs`): Block, Ball (a sphere of the smallest side), Cylinder (along X, as Roblox draws it), Wedge,
CornerWedge, Truss (a lattice), Union (its box in version 1), and SpecialMesh / BlockMesh / CylinderMesh. A
MeshPart's mesh is drawn at the stream's Size / MeshSize, centred on its own box (fitted to the Size when the
worker didn't know MeshSize); a FileMesh keeps its own size times Scale plus Offset. Roblox's mesh files
(versions 1.00 to 5.00) are decoded by the session worker into RSM1 blobs; a mesh the worker can't decode
(newer chunked versions), or one still on its way, is drawn as the part's box, except on characters: a missing
accessory mesh draws nothing and a missing head mesh draws the classic round head.

Everything stays inside WebGL2's limits: per-instance vertex attributes (no storage buffers), one 400-byte uniform
buffer, no compute, index buffers used only for indices. `cargo test` checks every shader with naga and
translates it to GLSL ES 3.00, the language WebGL2 runs.

## Build and test

```sh
cd render/viewer
cargo test                                   # unit tests (no GPU)
cargo run --example synth_scene              # rewrites web/fixtures/*.jsonl (synthetic, no real players)

# Native rendering (Vulkan, Metal, DX12 or GL; lavapipe works on a server):
export VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json WGPU_BACKEND=vulkan
cargo run --release --features native --example render_png -- synthetic:showcase out.png --t 8
cargo run --release --features native --example render_png -- recording.jsonl out.png --camera orbit --distance 200 --bench 60
ROVE_RENDER_GPU_TESTS=1 cargo test --release --features native --test golden   # golden images (tests/golden/)

# The browser module (needs: rustup target add wasm32-unknown-unknown; cargo install wasm-bindgen-cli
# --version <the wasm-bindgen version in viewer/Cargo.lock>; wasm-opt from binaryen, optional):
../web/build.sh                              # -> render/web/pkg/rove_render.js + rove_render_bg.wasm
```

On rove-build, `cargo build|test` in an agent worktree may run on the rented build box; set `ROVE_CARGO_LOCAL=1`
for the GPU tests, which need this machine's lavapipe.

## The demo (render/web)

Serve `render/web/` with any static server (`.wasm` as `application/wasm`), e.g.
`python3 -m http.server 19290 --directory render/web`, and open it. It plays a recording: a synthetic fixture,
a generated city (6000 or 20000 parts) or a local `.jsonl` file (real recordings are only ever opened from a
local file: they hold other players' names, so they never go into this folder). Camera modes, quality, picking
(click a part: its explorer id), name tags, and a stats line with the frame rate. Query parameters:
`fixture=`, `quality=auto|low|medium|high`, `backend=auto|webgpu|webgl2`, `camera=`, `t=`, `paused=1`, `clean=1`.

The **Live** panel pulls a running client's stream from a rove-web: its URL, a session id (`x-rove-session`)
and the client's id. It follows the contract's pull loop (`scene_subscribe`, `scene_pull` with `ack`, at once
while `more`, else every 100 ms; `scene_asset` for meshes, at most 4 at a time; `scene_focus` while flying;
`scene_unsubscribe` on stop). The rove-web must list the page's origin in `ROVE_ORIGINS`.

## Embedding (the app)

The JavaScript API is section 2 of the wave C UI contract (`Viewer.create(canvas, {quality})`, `apply_frame`,
`missing_meshes`, `add_mesh`, `mesh_failed`, `set_camera`, `pointer`, `key`, `resize`, `frame`, `pick`,
`select`, `focus_point`, `labels`, `stats`, `destroy`). Extras: `apply_frame_at(bytes, t_ms)`, `set_quality`,
`camera()`, and the module functions `version()` and `synthetic(name, parts)`. Copy `pkg/rove_render.js`,
`pkg/rove_render_bg.wasm` and `pkg/snippets/` together. A page with a Content-Security-Policy needs
`script-src 'self' 'wasm-unsafe-eval'`.

WebGPU first, WebGL2 when the browser has no working WebGPU adapter (a canvas that tried WebGPU can't give
WebGL2, so the demo retries on a fresh canvas; the app should do the same). wgpu names every limit it knows when
it asks for a WebGPU device, and browsers that don't know one refuse the device; the module keeps only the limit
names the adapter lists, so older browsers still get WebGPU.

Quality: `high` (2048 shadow map with 9 taps, 4x MSAA, clouds, Neon glow, up to 2 device pixels per CSS pixel), `medium`
(1024, 4 taps, 4x MSAA, 1.5), `low` (no shadows, no MSAA, 1); `auto` starts high and steps down after 2 seconds
under 20 fps.
