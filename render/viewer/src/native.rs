//! Drawing without a window (feature `native`): one frame of the view into an
//! RGBA image or a PNG file, on the machine's GPU or a software one (Mesa's
//! lavapipe: `VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json`).
//! Used by `examples/render_png.rs` and the golden-image tests; the desktop
//! app can draw the same way into its own surface later.

use crate::{Gpu, QualityChoice, Viewer};
use std::path::Path;

/// The offscreen target's format: the shaders encode sRGB themselves, like
/// on the web's canvas formats, so both give the same pixels.
pub const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

pub struct Offscreen {
    pub viewer: Viewer,
    texture: wgpu::Texture,
    width: u32,
    height: u32,
}

impl Offscreen {
    /// A `width` x `height` view on the first adapter wgpu finds (WGPU_BACKEND
    /// and WGPU_ADAPTER_NAME choose one).
    pub fn new(width: u32, height: u32, quality: QualityChoice) -> Result<Offscreen, String> {
        pollster::block_on(async {
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions { power_preference: wgpu::PowerPreference::HighPerformance, force_fallback_adapter: false, compatible_surface: None, ..Default::default() })
                .await
                .map_err(|e| format!("No GPU adapter: {e}"))?;
            let gpu = Gpu::new(&adapter, FORMAT).await?;
            let texture = target(&gpu.device, width, height);
            let mut viewer = Viewer::new(gpu, FORMAT, quality);
            viewer.resize(width, height, width as f32, height as f32);
            Ok(Offscreen { viewer, texture, width, height })
        })
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Draws a frame at `now` (ms) without reading it back.
    pub fn draw(&mut self, now: f64) {
        let view = self.texture.create_view(&wgpu::TextureViewDescriptor::default());
        self.viewer.frame(now, &view);
    }

    /// Waits for the GPU to finish what was submitted.
    pub fn wait(&self) {
        let _ = self.viewer.gpu.device.poll(wgpu::PollType::wait_indefinitely());
    }

    /// Draws a frame at `now` (ms) and returns its pixels (RGBA, rows top to bottom).
    pub fn render(&mut self, now: f64) -> Result<Vec<u8>, String> {
        self.draw(now);
        self.read()
    }

    /// The last frame's pixels.
    pub fn read(&self) -> Result<Vec<u8>, String> {
        let device = &self.viewer.gpu.device;
        let row = self.width * 4;
        let padded = row.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("rove readback"),
            size: padded as u64 * self.height as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some("rove readback") });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo { texture: &self.texture, mip_level: 0, origin: wgpu::Origin3d::ZERO, aspect: wgpu::TextureAspect::All },
            wgpu::TexelCopyBufferInfo { buffer: &buffer, layout: wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(padded), rows_per_image: Some(self.height) } },
            wgpu::Extent3d { width: self.width, height: self.height, depth_or_array_layers: 1 },
        );
        self.viewer.gpu.queue.submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        device.poll(wgpu::PollType::wait_indefinitely()).map_err(|e| format!("The GPU didn't finish: {e}"))?;
        rx.recv().map_err(|e| e.to_string())?.map_err(|e| format!("Reading the frame failed: {e}"))?;
        let data = buffer.slice(..).get_mapped_range().map_err(|e| format!("Reading the frame failed: {e:?}"))?;
        let mut out = Vec::with_capacity((row * self.height) as usize);
        for y in 0..self.height as usize {
            out.extend_from_slice(&data[y * padded as usize..y * padded as usize + row as usize]);
        }
        drop(data);
        buffer.unmap();
        Ok(out)
    }

    /// Draws a frame at `now` (ms) into a PNG file.
    pub fn save_png(&mut self, now: f64, path: &Path) -> Result<(), String> {
        let rgba = self.render(now)?;
        write_png(path, self.width, self.height, &rgba)
    }
}

fn target(device: &wgpu::Device, width: u32, height: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("rove offscreen"),
        size: wgpu::Extent3d { width: width.max(1), height: height.max(1), depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    })
}

/// RGBA pixels as PNG bytes.
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(rgba).map_err(|e| e.to_string())?;
    }
    Ok(out)
}

pub fn write_png(path: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<(), String> {
    std::fs::write(path, encode_png(width, height, rgba)?).map_err(|e| format!("{}: {e}", path.display()))
}

/// A PNG file's RGBA pixels and size.
pub fn read_png(path: &Path) -> Result<(u32, u32, Vec<u8>), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0; reader.output_buffer_size().ok_or("PNG too large")?];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(info.buffer_size());
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => buf.chunks_exact(3).flat_map(|c| [c[0], c[1], c[2], 255]).collect(),
        other => return Err(format!("unexpected PNG colour type {other:?}")),
    };
    Ok((info.width, info.height, rgba))
}

/// How different two images are: the share of pixels whose largest channel
/// difference is over `tolerance`, and the mean absolute difference.
pub fn compare(a: &[u8], b: &[u8], tolerance: u8) -> (f64, f64) {
    if a.len() != b.len() || a.is_empty() {
        return (1.0, 255.0);
    }
    let (mut off, mut sum) = (0usize, 0u64);
    for (pa, pb) in a.chunks_exact(4).zip(b.chunks_exact(4)) {
        let d = (0..3).map(|k| pa[k].abs_diff(pb[k])).max().unwrap_or(0);
        if d > tolerance {
            off += 1;
        }
        sum += (0..3).map(|k| pa[k].abs_diff(pb[k]) as u64).sum::<u64>();
    }
    let pixels = a.len() / 4;
    (off as f64 / pixels as f64, sum as f64 / (pixels * 3) as f64)
}
