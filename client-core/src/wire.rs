//! Bounded readers for the little-endian game protocol.
use std::{
    error::Error,
    fmt,
    io::{self, Read},
};

/// A malformed, truncated, or over-limit network field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireError {
    message: String,
}

impl WireError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}
impl Error for WireError {}
impl From<io::Error> for WireError {
    fn from(error: io::Error) -> Self {
        Self::new(format!("Compressed stream error: {error}"))
    }
}

/// A cursor over an immutable byte slice. Reads never advance on truncation.
#[derive(Debug, Clone)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }
    pub fn position(&self) -> usize {
        self.pos
    }
    pub fn slice(&self) -> &'a [u8] {
        self.data
    }
    pub fn set_position(&mut self, pos: usize) {
        self.pos = pos.min(self.data.len());
    }

    pub fn take(&mut self, size: usize) -> Result<&'a [u8], WireError> {
        let end = self
            .pos
            .checked_add(size)
            .ok_or_else(|| WireError::new(format!("Truncated field at offset {}", self.pos)))?;
        if end > self.data.len() {
            return Err(WireError::new(format!(
                "Truncated field at offset {}",
                self.pos
            )));
        }
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    pub fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }
    pub fn i8(&mut self) -> Result<i8, WireError> {
        Ok(i8::from_le_bytes([self.u8()?]))
    }
    pub fn u16(&mut self) -> Result<u16, WireError> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().expect("fixed-size read"),
        ))
    }
    pub fn i16(&mut self) -> Result<i16, WireError> {
        Ok(i16::from_le_bytes(
            self.take(2)?.try_into().expect("fixed-size read"),
        ))
    }
    pub fn u32(&mut self) -> Result<u32, WireError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("fixed-size read"),
        ))
    }
    pub fn i32(&mut self) -> Result<i32, WireError> {
        Ok(i32::from_le_bytes(
            self.take(4)?.try_into().expect("fixed-size read"),
        ))
    }
    pub fn u64(&mut self) -> Result<u64, WireError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("fixed-size read"),
        ))
    }
    pub fn i64(&mut self) -> Result<i64, WireError> {
        Ok(i64::from_le_bytes(
            self.take(8)?.try_into().expect("fixed-size read"),
        ))
    }
    pub fn f32(&mut self) -> Result<f32, WireError> {
        Ok(f32::from_bits(self.u32()?))
    }
    pub fn f64(&mut self) -> Result<f64, WireError> {
        Ok(f64::from_bits(self.u64()?))
    }

    /// Decode the protocol's unsigned LEB128 field with an explicit width.
    pub fn varuint(&mut self, bits: u32) -> Result<u64, WireError> {
        if bits == 0 || bits > 64 {
            return Err(WireError::new("Variable integer width is invalid"));
        }
        let max = if bits == 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        let mut value = 0u64;
        let mut shift = 0u32;
        while shift < bits {
            let part = self.u8()?;
            let payload = u64::from(part & 0x7f);
            if payload > (max >> shift) {
                return Err(WireError::new("Variable integer exceeds width"));
            }
            value |= payload << shift;
            if part & 0x80 == 0 {
                return Ok(value);
            }
            // There cannot be another byte when fewer than seven bits remain.
            if shift + 7 >= bits {
                return Err(WireError::new("Variable integer exceeds width"));
            }
            shift += 7;
        }
        Err(WireError::new("Variable integer exceeds width"))
    }

    pub fn varint_zigzag(&mut self, bits: u32) -> Result<i64, WireError> {
        let mut result: u64 = 0;
        let mut shift = 0u32;
        loop {
            let byte = self.u8()?;
            result |= u64::from(byte & 0x7f) << shift;
            shift += 7;
            if byte & 0x80 == 0 || shift >= bits {
                break;
            }
        }
        Ok(((result >> 1) as i64) ^ -((result & 1) as i64))
    }
    pub fn signed(&mut self, bits: u32) -> Result<i64, WireError> {
        let value = self.varuint(bits)?;
        let sign = -((value & 1) as i64);
        Ok(((value >> 1) as i64) ^ sign)
    }

    pub fn count(&mut self, limit: u64) -> Result<usize, WireError> {
        let value = self.varuint(32)?;
        if value > limit {
            return Err(WireError::new(format!(
                "Collection value {value} exceeds limit {limit}"
            )));
        }
        usize::try_from(value).map_err(|_| WireError::new("Collection exceeds platform limit"))
    }

    pub fn string(&mut self, limit: u64) -> Result<String, WireError> {
        let size = self.count(limit)?;
        let bytes = self.take(size)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| WireError::new("Invalid UTF-8 string"))
    }

    pub fn finish(&self) -> Result<(), WireError> {
        if self.remaining() != 0 && std::env::var_os("ROVE_ISR_DUMP").is_some() {
            eprintln!("FINISH-LEFT rem={} pos={} len={} tail={:02x?}", self.remaining(),
                self.position(), self.data.len(), &self.data[self.data.len().saturating_sub(24)..]);
        }
        if self.remaining() != 0 {
            return Err(WireError::new(format!(
                "Unexpected trailing data at offset {}",
                self.pos
            )));
        }
        Ok(())
    }
}

/// Decode the framed, exact-size Zstandard stream used by the wire reader.
pub fn decompress_stream(reader: &mut Reader<'_>, limit: usize) -> Result<Vec<u8>, WireError> {
    let compressed_len = usize::try_from(reader.u32()?)
        .map_err(|_| WireError::new("Compressed stream exceeds limit"))?;
    let expanded_len = usize::try_from(reader.u32()?)
        .map_err(|_| WireError::new("Compressed stream exceeds limit"))?;
    if compressed_len > limit || expanded_len > limit {
        return Err(WireError::new("Compressed stream exceeds limit"));
    }
    let compressed = reader.take(compressed_len)?;
    decompress_bytes(compressed, expanded_len, limit)
}

/// Decode one frame, rejecting trailing frames and bounding the zstd window/output.
pub fn decompress_bytes(data: &[u8], expanded: usize, limit: usize) -> Result<Vec<u8>, WireError> {
    if data.len() > limit || expanded > limit {
        return Err(WireError::new("Compressed stream exceeds limit"));
    }
    let frame_size = zstd::zstd_safe::find_frame_compressed_size(data)
        .map_err(|e| WireError::new(format!("Invalid Zstandard frame: {e:?}")))?;
    if frame_size != data.len() {
        return Err(WireError::new(
            "Unexpected trailing data after compressed frame",
        ));
    }
    match zstd::zstd_safe::get_frame_content_size(data) {
        Ok(Some(size)) if size != expanded as u64 => {
            return Err(WireError::new("Compression size header mismatch"))
        }
        Ok(None) | Ok(Some(_)) => {}
        Err(_) => return Err(WireError::new("Invalid Zstandard frame size header")),
    }
    let window_log = if limit <= 1 {
        0
    } else {
        usize::BITS - (limit - 1).leading_zeros()
    };
    if let Some(output) = decompress_in_one_pass(data, expanded, window_log) {
        return Ok(output);
    }
    let mut decoder = zstd::stream::read::Decoder::new(data)?;
    if window_log > 0 {
        decoder.window_log_max(window_log)?;
    }
    let mut decoder = decoder.single_frame();
    let mut output = Vec::with_capacity(expanded.min(limit));
    decoder
        .by_ref()
        .take((expanded as u64).saturating_add(1))
        .read_to_end(&mut output)?;
    if output.len() != expanded {
        return Err(WireError::new("Decompressed length mismatch"));
    }
    Ok(output)
}

/// The window a standard Zstandard frame header asks for, or None when the
/// header is not one this fast path reads.
fn frame_window_size(data: &[u8]) -> Option<u64> {
    const MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
    if data.get(..4)? != MAGIC {
        return None;
    }
    let descriptor = *data.get(4)?;
    let single_segment = descriptor & 0x20 != 0;
    if single_segment {
        // The window is the content size, which the caller already matched
        // against `expanded` (at most the limit).
        return Some(0);
    }
    let window = *data.get(5)?;
    let log = 10 + u64::from(window >> 3);
    let base = 1u64 << log;
    Some(base + (base / 8) * u64::from(window & 7))
}

/// Decode straight into an exact-size buffer with one reused context. The
/// streaming decoder this replaces also allocated the frame's whole window
/// (about the expanded size again for one-segment frames) and a fresh context
/// for every payload, so a large join packet briefly cost twice its size.
/// Returns None to leave unusual or failing frames to the streaming decoder,
/// which keeps its exact checks and messages for them.
fn decompress_in_one_pass(data: &[u8], expanded: usize, window_log: u32) -> Option<Vec<u8>> {
    // A window limit zstd itself would refuse to set, or none at all: rare,
    // let the streaming decoder report exactly what it did before.
    if !(10..=31).contains(&window_log) {
        return None;
    }
    let window = frame_window_size(data)?;
    if window > (1u64 << window_log) + 1 {
        return None;
    }
    thread_local! {
        static CONTEXT: std::cell::RefCell<Option<zstd::zstd_safe::DCtx<'static>>> =
            const { std::cell::RefCell::new(None) };
    }
    CONTEXT.with(|cell| {
        let mut cell = cell.try_borrow_mut().ok()?;
        if cell.is_none() {
            *cell = Some(zstd::zstd_safe::DCtx::try_create()?);
        }
        let context = cell.as_mut()?;
        let mut output = Vec::with_capacity(expanded);
        match context.decompress(&mut output, data) {
            Ok(written) if written == expanded => Some(output),
            // Malformed or mis-sized: the streaming decoder decodes it again
            // and fails with the same error as always.
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn encode_varuint(mut value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            bytes.push(byte);
            if value == 0 {
                return bytes;
            }
        }
    }

    #[test]
    fn reads_little_endian_fields_and_zigzag() {
        let mut reader = Reader::new(&[0x34, 0x12, 0, 0, 0, 0, 0x7f]);
        assert_eq!(reader.u16().unwrap(), 0x1234);
        assert_eq!(reader.f32().unwrap(), 0.0);
        assert_eq!(reader.signed(8).unwrap(), -64);
        reader.finish().unwrap();
    }

    #[test]
    fn reads_signed_little_endian_fields_and_rejects_truncation() {
        let mut reader = Reader::new(&[
            0x80,
            0x00, 0x80,
            0x00, 0x00, 0x00, 0x80,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80,
            0xff, 0x7f,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f,
        ]);
        assert_eq!(reader.i8().unwrap(), i8::MIN);
        assert_eq!(reader.i16().unwrap(), i16::MIN);
        assert_eq!(reader.i32().unwrap(), i32::MIN);
        assert_eq!(reader.i64().unwrap(), i64::MIN);
        assert_eq!(reader.i16().unwrap(), i16::MAX);
        assert_eq!(reader.i64().unwrap(), i64::MAX);
        reader.finish().unwrap();
        assert!(Reader::new(&[]).i8().is_err());
        let mut short_i16 = Reader::new(&[1]);
        assert!(short_i16.i16().is_err());
        assert_eq!(short_i16.position(), 0);
        assert!(Reader::new(&[1, 2, 3]).i32().is_err());
        let mut short_i64 = Reader::new(&[1, 2, 3, 4, 5, 6, 7]);
        assert!(short_i64.i64().is_err());
        assert_eq!(short_i64.position(), 0);
    }

    #[test]
    fn variable_integers_cover_width_edges_and_reject_overflow() {
        for value in [0, 127, 128, 16_384, u32::MAX as u64, u64::MAX] {
            assert_eq!(
                Reader::new(&encode_varuint(value))
                    .varuint(if value > u32::MAX as u64 { 64 } else { 32 })
                    .unwrap(),
                value
            );
        }
        assert!(Reader::new(&[0x80, 0x00]).varuint(32).is_ok()); // non-canonical forms are accepted by the Python reader
        assert!(Reader::new(&[0xff; 5]).varuint(32).is_err());
        assert!(Reader::new(&[0x80; 10]).varuint(64).is_err());
        assert!(Reader::new(&[0x80]).varuint(64).is_err());
    }

    #[test]
    fn truncation_does_not_advance_cursor_and_finish_rejects_trailing() {
        let mut reader = Reader::new(b"abc");
        assert!(reader.take(4).is_err());
        assert_eq!(reader.position(), 0);
        assert!(reader.finish().is_err());
        assert_eq!(Reader::new(b"").finish(), Ok(()));
    }

    #[test]
    fn zstd_size_bounds_and_extra_frames() {
        let raw = b"world fixture".repeat(100);
        let compressed = zstd::bulk::compress(&raw, 1).unwrap();
        let mut framed = Vec::new();
        framed.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        framed.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        framed.extend_from_slice(&compressed);
        let mut reader = Reader::new(&framed);
        assert_eq!(decompress_stream(&mut reader, 1 << 20).unwrap(), raw);
        reader.finish().unwrap();

        let mut bad = framed.clone();
        bad[4..8].copy_from_slice(&((raw.len() - 1) as u32).to_le_bytes());
        assert!(decompress_stream(&mut Reader::new(&bad), 1 << 20).is_err());
        assert!(decompress_stream(&mut Reader::new(&framed), 8).is_err());

        let mut doubled = compressed.clone();
        doubled.extend_from_slice(&compressed);
        assert!(decompress_bytes(&doubled, raw.len(), 1 << 20).is_err());
    }

    /// The decoder that decodes like the one-pass path, for comparisons.
    fn streamed(data: &[u8], expanded: usize, limit: usize) -> Result<Vec<u8>, String> {
        let mut decoder = zstd::stream::read::Decoder::new(data).map_err(|e| e.to_string())?;
        decoder
            .window_log_max(usize::BITS - (limit - 1).leading_zeros())
            .map_err(|e| e.to_string())?;
        let mut output = Vec::new();
        decoder
            .single_frame()
            .take(expanded as u64 + 1)
            .read_to_end(&mut output)
            .map_err(|e| e.to_string())?;
        Ok(output)
    }

    fn pseudo_random(len: usize) -> Vec<u8> {
        let mut state = 0x2545_f491u32;
        (0..len)
            .map(|i| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                // Compressible but not trivial.
                if i % 7 == 0 { state as u8 } else { (i / 64) as u8 }
            })
            .collect()
    }

    #[test]
    fn one_pass_decoding_matches_the_streaming_decoder() {
        // Frames with their size (one segment when small, a window when
        // large) and streamed frames without a size, large and small.
        for len in [0usize, 1, 13, 4096, 200_000, 3 * 1024 * 1024] {
            let raw = pseudo_random(len);
            let single = zstd::bulk::compress(&raw, 3).unwrap();
            let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
            encoder.include_contentsize(false).unwrap();
            encoder.write_all(&raw).unwrap();
            let unsized_frame = encoder.finish().unwrap();
            for frame in [&single, &unsized_frame] {
                let decoded = decompress_bytes(frame, raw.len(), 16 << 20).unwrap();
                assert_eq!(decoded, raw);
                assert_eq!(decoded, streamed(frame, raw.len(), 16 << 20).unwrap());
                assert_eq!(decoded.capacity(), raw.len(), "exact-size output");
            }
            if len > 0 {
                // A wrong expected size fails as before, whichever way it is wrong.
                for wrong in [len - 1, len + 1] {
                    assert_eq!(
                        decompress_bytes(&unsized_frame, wrong, 16 << 20).unwrap_err(),
                        WireError::new("Decompressed length mismatch")
                    );
                }
            }
        }
    }

    #[test]
    fn frames_past_the_window_limit_or_corrupt_still_fail_like_the_streaming_decoder() {
        let raw = pseudo_random(600_000);
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 1).unwrap();
        encoder.include_contentsize(false).unwrap();
        encoder.window_log(22).unwrap();
        encoder.write_all(&raw).unwrap();
        let wide = encoder.finish().unwrap();
        assert_eq!(frame_window_size(&wide), Some(1 << 22));
        // A 1 MiB limit allows a 2^20 window: refused, as the streaming decoder does.
        let error = decompress_bytes(&wide, raw.len(), 1 << 20).unwrap_err();
        assert_eq!(error, WireError::new(format!("Compressed stream error: {}", streamed(&wide, raw.len(), 1 << 20).unwrap_err())));
        assert_eq!(decompress_bytes(&wide, raw.len(), 8 << 20).unwrap(), raw);

        // Damaged frames: whatever the streaming decoder made of them (an
        // error, a short output, or bytes of the right length) is unchanged.
        let good = zstd::bulk::compress(&raw, 1).unwrap();
        for position in (6..good.len()).step_by(997) {
            let mut corrupt = good.clone();
            corrupt[position] ^= 0x5a;
            if zstd::zstd_safe::find_frame_compressed_size(&corrupt) != Ok(corrupt.len()) {
                continue;
            }
            if !matches!(zstd::zstd_safe::get_frame_content_size(&corrupt), Ok(Some(n)) if n == raw.len() as u64) {
                continue;
            }
            let expected = match streamed(&corrupt, raw.len(), 16 << 20) {
                Err(message) => Err(WireError::new(format!("Compressed stream error: {message}"))),
                Ok(out) if out.len() != raw.len() => Err(WireError::new("Decompressed length mismatch")),
                Ok(out) => Ok(out),
            };
            assert_eq!(decompress_bytes(&corrupt, raw.len(), 16 << 20), expected, "byte {position}");
        }
        // Not a Zstandard frame header this path reads.
        assert_eq!(frame_window_size(b"\x50\x2a\x4d\x18rest"), None);
    }
}
