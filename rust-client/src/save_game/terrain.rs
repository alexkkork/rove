//! Terrain: the server's terrain cluster packets (packet 141) kept during the
//! session, decoded into voxels, and written as `Terrain.SmoothGrid` (the
//! format Studio saves; spec: rbx-dom docs/smooth-grid.md, PR #444).
//!
//! Cluster packets are kept as received (compressed) and decoded only when a
//! save asks for them. A save-game session keeps up to `SAVE_LIMIT` bytes of
//! them; other sessions keep up to `SESSION_LIMIT` so `saveinstance()` can
//! still include terrain in small and medium maps.
use std::{
    collections::BTreeMap,
    sync::{LazyLock, Mutex},
};

pub const SAVE_LIMIT: usize = 512 * 1024 * 1024;
pub const SESSION_LIMIT: usize = 16 * 1024 * 1024;
/// Voxels per chunk side; a chunk is 32 voxels of 4 studs (128 studs).
pub const CHUNK: usize = 32;
pub const CHUNK_VOXELS: usize = CHUNK * CHUNK * CHUNK;

struct Store {
    packets: Vec<Vec<u8>>,
    bytes: usize,
    limit: usize,
    dropped: u64,
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| {
    Mutex::new(Store { packets: Vec::new(), bytes: 0, limit: SESSION_LIMIT, dropped: 0 })
});

/// Start a new session's store (save sessions keep more).
pub fn reset(save_session: bool) {
    if let Ok(mut store) = STORE.lock() {
        store.packets = Vec::new();
        store.bytes = 0;
        store.dropped = 0;
        store.limit = if save_session { SAVE_LIMIT } else { SESSION_LIMIT };
    }
}

/// Keep one received cluster packet (the whole packet, id byte first).
pub fn observe_cluster(payload: &[u8]) {
    if let Ok(mut store) = STORE.lock() {
        if store.bytes + payload.len() > store.limit {
            store.dropped += 1;
            return;
        }
        store.bytes += payload.len();
        store.packets.push(payload.to_vec());
    }
}

/// (packets kept, bytes kept, packets dropped over the limit)
pub fn stats() -> (usize, usize, u64) {
    STORE.lock().map_or((0, 0, 0), |s| (s.packets.len(), s.bytes, s.dropped))
}

/// A copy of the kept cluster packets, oldest first.
pub fn packets() -> Vec<Vec<u8>> {
    STORE.lock().map(|s| s.packets.clone()).unwrap_or_default()
}

/// One voxel: SmoothGrid material index (0 Air, 1 Water, 2 Grass, ...), and
/// solid and water occupancy as 0..=255.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Voxel {
    pub material: u8,
    pub solid: u8,
    pub water: u8,
}

pub const AIR: Voxel = Voxel { material: 0, solid: 255, water: 0 };

/// 32^3 voxels, index `x + z * 32 + y * 1024` (Y, then Z, then X, X fastest).
#[derive(Clone, Debug, PartialEq)]
pub struct Chunk {
    pub voxels: Vec<Voxel>,
}

impl Default for Chunk {
    fn default() -> Self {
        Self { voxels: vec![AIR; CHUNK_VOXELS] }
    }
}

impl Chunk {
    pub fn index(x: usize, y: usize, z: usize) -> usize {
        x + z * CHUNK + y * CHUNK * CHUNK
    }
    pub fn is_empty(&self) -> bool {
        self.voxels.iter().all(|v| v.material == 0 || (v.solid == 0 && v.water == 0))
    }
}

/// Chunks by chunk coordinate (128-stud cells); BTreeMap order is X, then Y,
/// then Z, the order SmoothGrid stores them in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Grid {
    pub chunks: BTreeMap<[i32; 3], Chunk>,
}

impl Grid {
    /// Voxels that are not air.
    pub fn solid_voxels(&self) -> u64 {
        self.chunks
            .values()
            .map(|c| c.voxels.iter().filter(|v| v.material != 0 && (v.solid != 0 || v.water != 0)).count() as u64)
            .sum()
    }
    /// Count of non-air voxels per material index.
    pub fn materials(&self) -> BTreeMap<u8, u64> {
        let mut out = BTreeMap::new();
        for chunk in self.chunks.values() {
            for voxel in &chunk.voxels {
                if voxel.material != 0 && (voxel.solid != 0 || voxel.water != 0) {
                    *out.entry(voxel.material).or_default() += 1;
                }
            }
        }
        out
    }
}

pub const MATERIAL_NAMES: [&str; 23] = [
    "Air", "Water", "Grass", "Slate", "Concrete", "Brick", "Sand", "WoodPlanks", "Rock", "Glacier", "Snow",
    "Sandstone", "Mud", "Basalt", "Ground", "CrackedLava", "Asphalt", "Cobblestone", "Ice", "LeafyGrass", "Salt",
    "Limestone", "Pavement",
];

/// Normalise a voxel the way Studio stores it: empty is Air at full
/// occupancy; water alone is the Water material; full solids hold no water.
fn normal(voxel: Voxel) -> Voxel {
    let Voxel { material, solid, water } = voxel;
    if material == 0 || material > 22 {
        if water > 0 {
            return Voxel { material: 1, solid: water, water: 0 };
        }
        return AIR;
    }
    if solid == 0 && water == 0 {
        return AIR;
    }
    if material == 1 {
        return Voxel { material: 1, solid: solid.max(water), water: 0 };
    }
    if solid == 0 {
        return Voxel { material: 1, solid: water, water: 0 };
    }
    Voxel { material, solid, water: if solid == 255 { 0 } else { water } }
}

fn push_run(out: &mut Vec<u8>, voxel: Voxel, count: usize) {
    debug_assert!((1..=256).contains(&count));
    let mut flag = voxel.material & 0x3f;
    let occupancy = (voxel.solid != 255 && voxel.solid != 0).then_some(voxel.solid);
    if occupancy.is_some() {
        flag |= 0x40;
    }
    if voxel.water != 0 {
        // A count byte of 0 is followed by the water occupancy, so runs of
        // shoreline voxels are written one voxel at a time.
        for _ in 0..count {
            out.push(flag | 0x80);
            if let Some(o) = occupancy {
                out.push(o);
            }
            out.push(0);
            out.push(voxel.water);
        }
        return;
    }
    if count > 1 {
        flag |= 0x80;
    }
    out.push(flag);
    if let Some(o) = occupancy {
        out.push(o);
    }
    if count > 1 {
        out.push((count - 1) as u8);
    }
}

fn push_interleaved_i32(out: &mut Vec<u8>, values: [i32; 3]) {
    let bytes = values.map(i32::to_be_bytes);
    for j in 0..4 {
        for value in &bytes {
            out.push(value[j]);
        }
    }
}

/// The `Terrain.SmoothGrid` bytes for `grid` (empty chunks left out).
pub fn encode_smooth_grid(grid: &Grid) -> Vec<u8> {
    let mut out = vec![0x01, 0x05];
    let mut cursor = [0i32; 3];
    let mut first = true;
    for (position, chunk) in &grid.chunks {
        if chunk.is_empty() {
            continue;
        }
        let offset = if first {
            *position
        } else {
            [position[0] - cursor[0], position[1] - cursor[1], position[2] - cursor[2]]
        };
        first = false;
        cursor = *position;
        push_interleaved_i32(&mut out, offset);
        let mut run: Option<(Voxel, usize)> = None;
        for voxel in chunk.voxels.iter().copied().map(normal) {
            match &mut run {
                Some((current, count)) if *current == voxel && *count < 256 => *count += 1,
                _ => {
                    if let Some((current, count)) = run.take() {
                        push_run(&mut out, current, count);
                    }
                    run = Some((voxel, 1));
                }
            }
        }
        if let Some((current, count)) = run {
            push_run(&mut out, current, count);
        }
    }
    out
}

/// Read SmoothGrid bytes back (for tests and checks).
pub fn decode_smooth_grid(data: &[u8]) -> Result<Grid, String> {
    if data.len() < 2 || data[0] != 1 || data[1] != 5 {
        return Err("not a SmoothGrid (version 1, chunk size 5)".into());
    }
    let mut at = 2;
    let mut cursor = [0i32; 3];
    let mut grid = Grid::default();
    while at < data.len() {
        let head = data.get(at..at + 12).ok_or("truncated chunk offset")?;
        let mut offset = [0i32; 3];
        for (i, slot) in offset.iter_mut().enumerate() {
            *slot = i32::from_be_bytes([head[i], head[3 + i], head[6 + i], head[9 + i]]);
        }
        at += 12;
        for axis in 0..3 {
            cursor[axis] += offset[axis];
        }
        let mut chunk = Chunk { voxels: Vec::with_capacity(CHUNK_VOXELS) };
        while chunk.voxels.len() < CHUNK_VOXELS {
            let flag = *data.get(at).ok_or("truncated voxel")?;
            at += 1;
            let material = flag & 0x3f;
            let mut solid = 255;
            let mut water = 0;
            let mut count = 1usize;
            if flag & 0x40 != 0 {
                solid = *data.get(at).ok_or("truncated occupancy")?;
                at += 1;
            }
            if flag & 0x80 != 0 {
                let c = *data.get(at).ok_or("truncated count")?;
                at += 1;
                if c == 0 {
                    water = *data.get(at).ok_or("truncated water")?;
                    at += 1;
                } else {
                    count = c as usize + 1;
                }
            }
            if chunk.voxels.len() + count > CHUNK_VOXELS {
                return Err("voxel run past the end of a chunk".into());
            }
            chunk.voxels.extend(std::iter::repeat_n(Voxel { material, solid, water }, count));
        }
        grid.chunks.insert(cursor, chunk);
    }
    Ok(grid)
}

/// Decode the kept cluster packets into a voxel grid, oldest first so later
/// packets overwrite earlier ones. A packet that can't be decoded is skipped;
/// the result is an error only when no packet could be decoded at all.
/// The terrain this session has received, as `Terrain.SmoothGrid` bytes
/// (`None` when no voxel arrived or none could be decoded).
pub fn smooth_grid() -> Option<Vec<u8>> {
    let packets = packets();
    if packets.is_empty() {
        return None;
    }
    let grid = decode_clusters(&packets).ok()?;
    (!grid.chunks.is_empty()).then(|| encode_smooth_grid(&grid))
}

pub fn decode_clusters(packets: &[Vec<u8>]) -> Result<Grid, String> {
    let mut grid = Grid::default();
    let mut failed = 0usize;
    let mut first_error = None;
    for packet in packets {
        if let Err(error) = apply_cluster_packet(&mut grid, packet) {
            failed += 1;
            first_error.get_or_insert(error);
        }
    }
    match first_error {
        Some(error) if failed == packets.len() => {
            Err(format!("no terrain cluster packet could be decoded ({failed} failed; first: {error})"))
        }
        _ => Ok(grid),
    }
}

// Packet 141, as the Roblox client (0.749) reads it: ClientReplicator builds
// a DeserializedClusterItem (0x104e833b8), the compressed stream is read by
// 0x104ed3a6c, its chunk entries by 0x104e82ee4 (coordinates 0x105034f4c,
// change boxes 0x105034ed8), voxel runs by 0x104aabee4/0x104aabdfc (the
// same run reader the place-file SmoothGrid loader uses), and entries are
// applied by 0x104e820cc.
//
//   u8 141 | Terrain's wire GUID (LEB128 scope, then u32 index)
//   streaming games only: u8 item kind 0..=5, kind 5 followed by an i32
//   u32 LE compressed length | u32 LE raw length | zstd frame
//
// The raw bytes are chunk entries until the end:
//   u8 header: bits 0-3 log2 of the chunk side in cells (4: 16^3 cells),
//              bits 4-5 coordinate width (0 i8, 1 i16 LE, 2 i32 LE),
//              bits 6-7 LOD level (0 full resolution; a level-n cell is
//              2^n voxels wide: streaming games send distant terrain as
//              2^3-cell chunks at level 3)
//   x, y, z: chunk coordinates as deltas from the previous entry of the same
//            packet (the first from 0); the entry covers voxels
//            [c << (log2 + lod), (c + 1) << (log2 + lod)) on each axis
//   u8 empty: nonzero means the chunk is all air and no runs follow
//   voxel runs for (2^log2)^3 cells, X fastest, then Z, then Y
//   u8 n, then n change boxes of 3 bytes (low nibble start, high nibble
//            size - 1, per axis): which part of the chunk changed (ignored)
//
// Grids that keep chunks as "fragments" (a flag on the client's voxel grid)
// send `u32 length + blob` (inline fragment or a fragment asset reference)
// after the coordinates instead, with no box list; those are not decoded.
// A client flag can also drop the box list from the run layout; both run
// layouts are tried.

/// Largest decompressed cluster stream accepted.
const MAX_CLUSTER_RAW: usize = 16 * 1024 * 1024;
/// Largest chunk side accepted, as log2 of cells (real packets use 4 and 1).
const MAX_CHUNK_LOG2: u8 = 6;
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// The zstd frame and raw length of a cluster packet.
fn cluster_stream(packet: &[u8]) -> Result<(&[u8], usize), String> {
    if packet.first() != Some(&141) {
        return Err("not a cluster packet (id 141)".into());
    }
    let mut at = 1;
    let mut scope = 0u64;
    let mut shift = 0;
    loop {
        let byte = *packet.get(at).ok_or("truncated terrain GUID")?;
        at += 1;
        scope |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 28 {
            return Err("invalid terrain GUID".into());
        }
    }
    if scope == 0 {
        return Err("cluster packet without a terrain GUID".into());
    }
    at += 4;
    let rest = packet.get(at..).ok_or("truncated terrain GUID")?;
    let lengths = |skip: usize| -> Option<(&[u8], usize)> {
        let head = rest.get(skip..skip + 8)?;
        let compressed = u32::from_le_bytes(head[..4].try_into().ok()?) as usize;
        let raw = u32::from_le_bytes(head[4..].try_into().ok()?) as usize;
        let frame = rest.get(skip + 8..)?;
        (frame.len() == compressed && raw <= MAX_CLUSTER_RAW).then_some((frame, raw))
    };
    // Non-streaming games start with the lengths; streaming games put an item
    // kind (and for kind 5 an i32) first. Prefer the layout whose frame starts
    // with the zstd magic.
    let mut candidates = vec![lengths(0)];
    match rest.first() {
        Some(&kind) if kind < 5 => candidates.push(lengths(1)),
        Some(&5) => candidates.push(lengths(5)),
        _ => {}
    }
    let candidates: Vec<_> = candidates.into_iter().flatten().collect();
    candidates
        .iter()
        .find(|(frame, _)| frame.starts_with(&ZSTD_MAGIC))
        .or(candidates.first())
        .copied()
        .ok_or_else(|| "invalid cluster packet framing".into())
}

/// One chunk entry of a cluster stream.
struct ClusterEntry {
    log2: u8,
    lod: u8,
    /// Chunk coordinate (units of 2^(log2 + lod) voxels).
    position: [i32; 3],
    /// None: an empty (all-air) chunk. Runs are kept only at LOD 0.
    cells: Option<Vec<Voxel>>,
}

/// Read voxel runs filling `cells` cells; returns the bytes read.
fn read_runs(data: &[u8], cells: usize, mut out: Option<&mut Vec<Voxel>>) -> Result<usize, String> {
    let mut at = 0;
    let mut filled = 0;
    while filled < cells {
        let flag = *data.get(at).ok_or("truncated voxel run")?;
        at += 1;
        let material = flag & 0x3f;
        let mut solid = 255u8;
        let mut water = 0u8;
        let mut count = 1usize;
        if flag & 0x40 != 0 {
            solid = *data.get(at).ok_or("truncated voxel occupancy")?;
            at += 1;
        }
        if flag & 0x80 != 0 {
            let c = *data.get(at).ok_or("truncated voxel count")?;
            at += 1;
            if c == 0 {
                water = *data.get(at).ok_or("truncated water occupancy")?;
                at += 1;
            } else {
                count = c as usize + 1;
            }
        }
        if filled + count > cells {
            return Err("voxel run past the end of a chunk".into());
        }
        filled += count;
        if let Some(out) = out.as_deref_mut() {
            // As the client reads it: air has no occupancy, air and water hold
            // no water, and a full solid holds no water.
            let voxel = if material == 0 {
                AIR
            } else {
                let water = if material <= 1 || solid == 255 { 0 } else { water };
                Voxel { material, solid, water }
            };
            out.extend(std::iter::repeat_n(voxel, count));
        }
    }
    Ok(at)
}

/// Parse a decompressed cluster stream in the run layout, with or without the
/// change-box list after each entry.
fn parse_cluster_entries(data: &[u8], boxes: bool) -> Result<Vec<ClusterEntry>, String> {
    let mut entries = Vec::new();
    let mut at = 0;
    let mut position = [0i32; 3];
    while at < data.len() {
        let header = data[at];
        at += 1;
        let log2 = header & 0x0f;
        let lod = header >> 6;
        if log2 == 0 || log2 > MAX_CHUNK_LOG2 {
            return Err(format!("unsupported cluster chunk size 2^{log2}"));
        }
        let width = match (header >> 4) & 3 {
            0 => 1,
            1 => 2,
            2 => 4,
            _ => return Err("unexpected cluster chunk header".into()),
        };
        for slot in &mut position {
            let bytes = data.get(at..at + width).ok_or("truncated cluster chunk coordinate")?;
            at += width;
            let delta = match width {
                1 => i32::from(bytes[0] as i8),
                2 => i32::from(i16::from_le_bytes([bytes[0], bytes[1]])),
                _ => i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            };
            *slot = slot.wrapping_add(delta);
        }
        let empty = *data.get(at).ok_or("truncated cluster chunk")?;
        at += 1;
        let cells = if empty != 0 {
            None
        } else {
            let count = 1usize << (3 * log2 as usize);
            let mut cells = Vec::new();
            let keep = lod == 0;
            if keep {
                cells.reserve_exact(count);
            }
            at += read_runs(&data[at..], count, keep.then_some(&mut cells))?;
            Some(cells)
        };
        if boxes {
            let n = *data.get(at).ok_or("truncated cluster change boxes")? as usize;
            at += 1 + 3 * n;
            if at > data.len() {
                return Err("truncated cluster change boxes".into());
            }
        }
        entries.push(ClusterEntry { log2, lod, position, cells });
    }
    Ok(entries)
}

/// Whether `data` parses as the fragment layout (u32 length + blob per entry).
fn is_fragment_stream(data: &[u8]) -> bool {
    let mut at = 0;
    while at < data.len() {
        let header = data[at];
        let width = match (header >> 4) & 3 {
            0 => 1,
            1 => 2,
            2 => 4,
            _ => return false,
        };
        at += 1 + 3 * width;
        let Some(len) = data.get(at..at + 4) else { return false };
        at += 4 + u32::from_le_bytes([len[0], len[1], len[2], len[3]]) as usize;
    }
    at == data.len()
}

/// Write one full-resolution entry into the grid. Empty entries clear the
/// voxels they cover; all-air blocks don't create chunks.
fn write_entry(grid: &mut Grid, entry: &ClusterEntry) {
    let side = 1i64 << entry.log2;
    let origin = entry.position.map(|c| i64::from(c) << entry.log2);
    // Entries are aligned to their size, so a block of min(side, 32) voxels
    // never straddles a 32^3 chunk.
    let block = side.min(CHUNK as i64);
    let mut by = 0;
    while by < side {
        let mut bz = 0;
        while bz < side {
            let mut bx = 0;
            while bx < side {
                let start = [origin[0] + bx, origin[1] + by, origin[2] + bz];
                let key = start.map(|v| v.div_euclid(CHUNK as i64) as i32);
                let local = start.map(|v| v.rem_euclid(CHUNK as i64) as usize);
                let cell = |x: i64, y: i64, z: i64| (x + side * (z + side * y)) as usize;
                let air_block = match &entry.cells {
                    None => true,
                    Some(cells) => (0..block).all(|y| {
                        (0..block).all(|z| {
                            (0..block).all(|x| cells[cell(bx + x, by + y, bz + z)].material == 0)
                        })
                    }),
                };
                let chunk = if air_block {
                    grid.chunks.get_mut(&key)
                } else {
                    Some(grid.chunks.entry(key).or_default())
                };
                if let Some(chunk) = chunk {
                    for y in 0..block {
                        for z in 0..block {
                            for x in 0..block {
                                let voxel = match &entry.cells {
                                    None => AIR,
                                    Some(cells) => cells[cell(bx + x, by + y, bz + z)],
                                };
                                let index =
                                    Chunk::index(local[0] + x as usize, local[1] + y as usize, local[2] + z as usize);
                                chunk.voxels[index] = voxel;
                            }
                        }
                    }
                }
                bx += block;
            }
            bz += block;
        }
        by += block;
    }
}

/// Apply one cluster packet (id 141) to `grid`. Only full-resolution (LOD 0)
/// chunks are written; coarser LOD chunks are skipped.
pub fn apply_cluster_packet(grid: &mut Grid, packet: &[u8]) -> Result<(), String> {
    let (frame, raw_len) = cluster_stream(packet)?;
    if raw_len == 0 {
        return Ok(());
    }
    let data = zstd::bulk::decompress(frame, raw_len).map_err(|e| format!("cluster zstd: {e}"))?;
    if data.len() != raw_len {
        return Err(format!("cluster stream is {} bytes, expected {raw_len}", data.len()));
    }
    let entries = match parse_cluster_entries(&data, true) {
        Ok(entries) => entries,
        Err(error) => match parse_cluster_entries(&data, false) {
            Ok(entries) => entries,
            Err(_) if is_fragment_stream(&data) => {
                return Err("terrain sent as voxel-grid fragments, which are not decoded".into());
            }
            Err(_) => return Err(error),
        },
    };
    for entry in entries.iter().filter(|e| e.lod == 0) {
        write_entry(grid, entry);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_grid_round_trips_runs_occupancy_and_shorelines() {
        let mut grid = Grid::default();
        let mut chunk = Chunk::default();
        for x in 0..32 {
            for z in 0..32 {
                chunk.voxels[Chunk::index(x, 0, z)] = Voxel { material: 2, solid: 255, water: 0 };
                chunk.voxels[Chunk::index(x, 1, z)] = Voxel { material: 8, solid: 128, water: 0 };
            }
        }
        chunk.voxels[Chunk::index(3, 2, 4)] = Voxel { material: 6, solid: 100, water: 90 };
        chunk.voxels[Chunk::index(4, 2, 4)] = Voxel { material: 6, solid: 100, water: 90 };
        chunk.voxels[Chunk::index(5, 2, 4)] = Voxel { material: 1, solid: 200, water: 0 };
        grid.chunks.insert([-1, 0, 2], chunk.clone());
        grid.chunks.insert([3, -2, 0], chunk);
        let bytes = encode_smooth_grid(&grid);
        assert_eq!(&bytes[..2], &[1, 5]);
        let back = decode_smooth_grid(&bytes).unwrap();
        assert_eq!(back, grid);
        assert_eq!(back.materials()[&2], 2 * 1024);
    }

    #[test]
    fn matches_the_studio_snapshot_header() {
        // rbx-dom's checked snapshot: a single all-air chunk at the origin starts
        // 01 05, twelve zero offset bytes, then Air runs of 256 (0x80 0xff).
        let mut grid = Grid::default();
        let mut chunk = Chunk::default();
        chunk.voxels[0] = Voxel { material: 22, solid: 255, water: 0 };
        grid.chunks.insert([0, 0, 0], chunk);
        let bytes = encode_smooth_grid(&grid);
        assert_eq!(&bytes[..14], &[1, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(&bytes[14..17], &[22, 0x80, 0xff]);
    }

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len()).step_by(2).map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap()).collect()
    }

    const WATER: Voxel = Voxel { material: 1, solid: 255, water: 0 };

    /// A non-streaming cluster packet around `raw` (as Brookhaven's start).
    fn packet(raw: &[u8]) -> Vec<u8> {
        let frame = zstd::bulk::compress(raw, 3).unwrap();
        let mut out = hex("8d0149e10900");
        out.extend((frame.len() as u32).to_le_bytes());
        out.extend((raw.len() as u32).to_le_bytes());
        out.extend(frame);
        out
    }

    #[test]
    fn brookhaven_shoreline_chunk_lands_at_its_world_voxels() {
        // Brookhaven (non-streaming): chunk (-126, -16, -93) of 16^3 with three
        // pairs of partly filled water voxels, then an empty chunk next to it.
        let mut grid = Grid::default();
        apply_cluster_packet(
            &mut grid,
            &hex("8d0149e10900300000003700000028b52ffd20373d0100f80482f0a30080fff9c10a0180fdc1380180fdc1210180ff03000401000001000200405f15ce08"),
        )
        .unwrap();
        // Voxel (-126*16 + 10, -16*16 + 5, -93*16 + 15) = (-2006, -251, -1473):
        // 32^3 chunk (-63, -8, -47), local (10, 5, 31).
        assert_eq!(grid.chunks.keys().copied().collect::<Vec<_>>(), vec![[-63, -8, -47]]);
        let chunk = &grid.chunks[&[-63, -8, -47]];
        for (y, solid) in [(5, 10), (6, 56), (7, 33)] {
            for x in [10, 11] {
                assert_eq!(chunk.voxels[Chunk::index(x, y, 31)], Voxel { material: 1, solid, water: 0 });
            }
        }
        assert_eq!(grid.materials(), BTreeMap::from([(1, 6)]));
    }

    #[test]
    fn streaming_full_resolution_and_lod_packets() {
        let mut grid = Grid::default();
        // Fisch (streaming, item kind 3): chunk (7, 1, 2), 15 layers of water
        // and a top layer at occupancy 159.
        apply_cluster_packet(
            &mut grid,
            &hex("8d0181ce0b00031a0000002700000028b52ffd20278d000058040701020081ffc19fff00010031ce08"),
        )
        .unwrap();
        // Item kind 2: four LOD-3 chunks of 2^3 cells; skipped.
        apply_cluster_packet(
            &mut grid,
            &hex("8d0181ce0b00021e0000002c00000028b52ffd202cad000078c134016d008103c1ec0300c10100000100be4b1d"),
        )
        .unwrap();
        assert_eq!(grid.chunks.len(), 1);
        // Voxels x 112..128, y 16..32, z 32..48: chunk (3, 0, 1), local 16.., 16.., 0..
        let chunk = &grid.chunks[&[3, 0, 1]];
        assert_eq!(chunk.voxels[Chunk::index(16, 16, 0)], WATER);
        assert_eq!(chunk.voxels[Chunk::index(31, 30, 15)], WATER);
        assert_eq!(chunk.voxels[Chunk::index(20, 31, 7)], Voxel { material: 1, solid: 159, water: 0 });
        assert_eq!(chunk.voxels[Chunk::index(15, 16, 0)], AIR);
        assert_eq!(chunk.voxels[Chunk::index(16, 16, 16)], AIR);
        assert_eq!(grid.solid_voxels(), 4096);
    }

    #[test]
    fn empty_chunks_clear_and_empty_packets_do_nothing() {
        let mut grid = Grid::default();
        // Brookhaven: chunks (-2, 0, 36) and (-1, 0, 36) are empty.
        let empty = hex("8d0149e10900150000000c00000028b52ffd200c61000004fe00240100040100000100");
        apply_cluster_packet(&mut grid, &empty).unwrap();
        assert!(grid.chunks.is_empty());
        let mut chunk = Chunk::default();
        chunk.voxels.fill(WATER);
        grid.chunks.insert([-1, 0, 18], chunk);
        apply_cluster_packet(&mut grid, &empty).unwrap();
        // Voxels x -32..0, y 0..16, z 576..592 cleared; the rest kept.
        let kept = 32 * 32 * 32 - 32 * 16 * 16;
        assert_eq!(grid.solid_voxels(), kept);
        assert_eq!(grid.chunks[&[-1, 0, 18]].voxels[Chunk::index(31, 15, 0)], AIR);
        assert_eq!(grid.chunks[&[-1, 0, 18]].voxels[Chunk::index(0, 16, 0)], WATER);
        assert_eq!(grid.chunks[&[-1, 0, 18]].voxels[Chunk::index(0, 0, 15)], AIR);
        assert_eq!(grid.chunks[&[-1, 0, 18]].voxels[Chunk::index(0, 0, 16)], WATER);
        // A packet with no chunks at all.
        apply_cluster_packet(&mut grid, &hex("8d0149e10900090000000000000028b52ffd2000010000")).unwrap();
        assert_eq!(grid.solid_voxels(), kept);
    }

    #[test]
    fn wide_coordinates_materials_shorelines_and_change_boxes() {
        // An i16-coordinate 2^3 chunk at (-300, 2, 1000): grass, a sand
        // shoreline voxel (occupancy 100, water 90), rock at 128, then air;
        // one change box. Then an i8 delta (+1, 0, 0) chunk of slate.
        let mut raw = vec![0x11];
        for v in [-300i16, 2, 1000] {
            raw.extend(v.to_le_bytes());
        }
        raw.extend([0, 0x82, 1, 0xc6, 100, 0, 90, 0x48, 128, 0x80, 3, 0x01, 0x10, 0x10, 0x10]);
        raw.extend([0x01, 1, 0, 0, 0, 0x83, 7, 0]);
        let mut grid = Grid::default();
        apply_cluster_packet(&mut grid, &packet(&raw)).unwrap();
        let at = |x: i32, y: i32, z: i32| {
            let chunk = &grid.chunks[&[x.div_euclid(32), y.div_euclid(32), z.div_euclid(32)]];
            chunk.voxels[Chunk::index(x.rem_euclid(32) as usize, y.rem_euclid(32) as usize, z.rem_euclid(32) as usize)]
        };
        let (x, y, z) = (-600, 4, 2000);
        assert_eq!(at(x, y, z), Voxel { material: 2, solid: 255, water: 0 });
        assert_eq!(at(x + 1, y, z), Voxel { material: 2, solid: 255, water: 0 });
        assert_eq!(at(x, y, z + 1), Voxel { material: 6, solid: 100, water: 90 });
        assert_eq!(at(x + 1, y, z + 1), Voxel { material: 8, solid: 128, water: 0 });
        assert_eq!(at(x, y + 1, z), AIR);
        assert_eq!(at(x + 1, y + 1, z + 1), AIR);
        assert_eq!(at(x + 2, y + 1, z + 1), Voxel { material: 3, solid: 255, water: 0 });
        assert_eq!(grid.materials(), BTreeMap::from([(2, 2), (3, 8), (6, 1), (8, 1)]));
        // Round trip through SmoothGrid keeps the shoreline voxel.
        let back = decode_smooth_grid(&encode_smooth_grid(&grid)).unwrap();
        assert_eq!(back.materials(), grid.materials());
    }

    #[test]
    fn rejects_bad_packets_and_skips_them_in_a_batch() {
        let mut grid = Grid::default();
        assert!(apply_cluster_packet(&mut grid, &[0x83, 1, 2]).is_err());
        // A run past the end of a 2^3 chunk.
        assert!(apply_cluster_packet(&mut grid, &packet(&[0x01, 0, 0, 0, 0, 0x82, 9, 0])).is_err());
        let good = hex("8d0181ce0b00031a0000002700000028b52ffd20278d000058040701020081ffc19fff00010031ce08");
        let grid = decode_clusters(&[vec![141, 0], good]).unwrap();
        assert_eq!(grid.solid_voxels(), 4096);
        assert!(decode_clusters(&[vec![141, 0]]).is_err());
    }
}
