// The "save game" place writer: the whole DataModel the client can see,
// nil-parented instances included, as Studio XML written straight to a file
// in steps (so a big place never blocks the VM for long), with attributes,
// tags and terrain (`Terrain.SmoothGrid`) that `saveinstance` leaves out.
// The save-game packager converts the XML to a binary `.rbxl`.
use super::studio_schema::{SharedStrings, StudioSchema};
use super::*;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Instances past this are left out (and counted).
const MAX_NODES: usize = 4_000_000;
const MAX_DEPTH: usize = 2000;
const FLUSH_BYTES: usize = 1024 * 1024;

enum Item {
    Open { id: Option<String>, class: String, name: String, referent: String, depth: usize },
    Close { depth: usize },
}

pub(crate) struct FullSave {
    file: std::io::BufWriter<std::fs::File>,
    path: PathBuf,
    items: Vec<Item>,
    pos: usize,
    referent_map: HashMap<String, String>,
    decompiled: HashMap<String, String>,
    attributes: HashMap<String, Vec<u8>>,
    tags: HashMap<String, Vec<u8>>,
    smooth_grid: Option<Vec<u8>>,
    schema: StudioSchema,
    shared: SharedStrings,
    buf: String,
    bytes: u64,
    written: usize,
    total: usize,
    nil_count: usize,
    skipped: usize,
}

pub(crate) struct Extras {
    pub decompiled: HashMap<String, String>,
    pub attributes: HashMap<String, Vec<u8>>,
    pub tags: HashMap<String, Vec<u8>>,
    pub smooth_grid: Option<Vec<u8>>,
}

impl FullSave {
    pub(crate) fn begin(world: &World, path: PathBuf, extras: Extras) -> mlua::Result<Self> {
        let root = find_datamodel_id(world)?;
        let mut items = Vec::new();
        let mut referent_map = HashMap::new();
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(root.clone());
        let mut counter = 0usize;
        let mut skipped = 0usize;
        // Iterative walk: (id, depth); a None id closes the item at that depth.
        let walk = |start: Vec<String>, depth: usize, items: &mut Vec<Item>, visited: &mut HashSet<String>, referent_map: &mut HashMap<String, String>, counter: &mut usize, skipped: &mut usize| {
            let mut stack: Vec<(Option<String>, usize)> = start.into_iter().rev().map(|id| (Some(id), depth)).collect();
            while let Some((entry, depth)) = stack.pop() {
                let Some(id) = entry else {
                    items.push(Item::Close { depth });
                    continue;
                };
                if !world.nodes.is_live(&id) || !visited.insert(id.clone()) {
                    continue;
                }
                if *counter >= MAX_NODES || depth > MAX_DEPTH {
                    *skipped += 1;
                    continue;
                }
                let Some(class) = world.nodes.class_name(&id).map(ToOwned::to_owned) else { continue };
                let name = world.nodes.header_name(&id).map(|c| c.into_owned()).unwrap_or_else(|| class.clone());
                *counter += 1;
                let referent = format!("RBX{:016X}", *counter);
                referent_map.insert(id.clone(), referent.clone());
                items.push(Item::Open { id: Some(id.clone()), class, name, referent, depth });
                stack.push((None, depth));
                for child in world.live_children(&id).into_iter().rev() {
                    stack.push((Some(child), depth + 1));
                }
            }
        };
        walk(world.live_children(&root), 0, &mut items, &mut visited, &mut referent_map, &mut counter, &mut skipped);
        // Instances parented to nil (that scripts still hold), in a folder of their own.
        let service_ids: HashSet<&str> = world.services.values().map(String::as_str).collect();
        let nil_ids: Vec<String> = world
            .header_order()
            .filter(|id| {
                !visited.contains(*id)
                    && !id.starts_with("local:engine:")
                    && !service_ids.contains(id)
                    && world.nodes.is_live(id)
                    && world.nodes.parent_str(id).flatten().is_none()
                    && world.nodes.class_name(id) != Some("DataModel")
            })
            .map(ToOwned::to_owned)
            .collect();
        let nil_count = nil_ids.len();
        if !nil_ids.is_empty() {
            counter += 1;
            items.push(Item::Open {
                id: None,
                class: "Folder".into(),
                name: "Nil Instances".into(),
                referent: format!("RBX{counter:016X}"),
                depth: 0,
            });
            walk(nil_ids, 1, &mut items, &mut visited, &mut referent_map, &mut counter, &mut skipped);
            items.push(Item::Close { depth: 0 });
        }
        // Written beside the place file and renamed over it when complete,
        // so an earlier complete save stays until this one is done.
        let partial = path.with_extension("rbxlx.partial");
        let mut file = std::io::BufWriter::with_capacity(
            1024 * 1024,
            std::fs::File::create(&partial).map_err(|e| err(format!("could not create the place file: {e}")))?,
        );
        let head = "<roblox xmlns:xmime=\"http://www.w3.org/2005/05/xmlmime\" version=\"4\">\n\t<External>null</External>\n\t<External>nil</External>\n";
        file.write_all(head.as_bytes()).map_err(|e| err(e.to_string()))?;
        Ok(Self {
            file,
            path,
            total: counter,
            items,
            pos: 0,
            referent_map,
            decompiled: extras.decompiled,
            attributes: extras.attributes,
            tags: extras.tags,
            smooth_grid: extras.smooth_grid,
            schema: StudioSchema::load(),
            shared: SharedStrings::default(),
            buf: String::with_capacity(FLUSH_BYTES + 64 * 1024),
            bytes: head.len() as u64,
            written: 0,
            nil_count,
            skipped,
        })
    }

    fn flush(&mut self) -> mlua::Result<()> {
        if !self.buf.is_empty() {
            self.file.write_all(self.buf.as_bytes()).map_err(|e| err(format!("writing the place file failed: {e}")))?;
            self.bytes += self.buf.len() as u64;
            self.buf.clear();
        }
        Ok(())
    }

    /// Write instances for up to `budget`; true when every instance is written.
    pub(crate) fn step(&mut self, world: &World, budget: Duration) -> mlua::Result<bool> {
        let deadline = Instant::now() + budget;
        let mut since_check = 0;
        while self.pos < self.items.len() {
            match &self.items[self.pos] {
                Item::Open { id, class, name, referent, depth } => {
                    let indent = depth + 1;
                    let mut piece = String::new();
                    let result = emit_item_open(
                        &mut piece,
                        indent,
                        world,
                        id.as_deref(),
                        class,
                        name,
                        referent,
                        &self.referent_map,
                        &self.decompiled,
                        &self.schema,
                        &mut self.shared,
                    );
                    if result.is_err() {
                        // A property too big for one piece: keep the instance, drop its properties.
                        piece.clear();
                        emit_item_open(&mut piece, indent, world, None, class, name, referent, &self.referent_map, &self.decompiled, &self.schema, &mut self.shared)?;
                    }
                    if let Some(id) = id {
                        if let Some(blob) = self.attributes.get(id).filter(|b| b.len() > 4) {
                            emit_tag(&mut piece, indent + 1, "BinaryString", "AttributesSerialize", &studio_schema::base64(blob))?;
                        }
                        if let Some(blob) = self.tags.get(id).filter(|b| !b.is_empty()) {
                            emit_tag(&mut piece, indent + 1, "BinaryString", "Tags", &studio_schema::base64(blob))?;
                        }
                    }
                    if class == "Terrain" {
                        if let Some(grid) = self.smooth_grid.take() {
                            // Bigger than one piece's limit: written straight to the file.
                            self.buf.push_str(&piece);
                            piece.clear();
                            for _ in 0..indent + 1 {
                                self.buf.push('\t');
                            }
                            self.buf.push_str("<BinaryString name=\"SmoothGrid\">");
                            self.buf.push_str(&studio_schema::base64(&grid));
                            self.buf.push_str("</BinaryString>\n");
                        }
                    }
                    // Text fonts as FontFace, as Studio saves them: the legacy
                    // Font enum has no value for newer families (and 100 is
                    // Enum.Font.Unknown), which place readers cannot migrate.
                    if let Some(at) = piece.find("<token name=\"Font\">") {
                        let start = piece[..at].rfind('\n').map_or(0, |i| i + 1);
                        let end = piece[at..].find('\n').map_or(piece.len(), |i| at + i + 1);
                        piece.replace_range(start..end, "");
                        if let Some(face) = id.as_deref().and_then(|id| font_face_xml(world, id, indent + 1)) {
                            piece.push_str(&face);
                        }
                    }
                    push_indent(&mut piece, indent + 1)?;
                    push_checked(&mut piece, "</Properties>\n")?;
                    self.buf.push_str(&piece);
                    self.written += 1;
                }
                Item::Close { depth } => {
                    for _ in 0..depth + 1 {
                        self.buf.push('\t');
                    }
                    self.buf.push_str("</Item>\n");
                }
            }
            self.pos += 1;
            if self.buf.len() >= FLUSH_BYTES {
                self.flush()?;
            }
            since_check += 1;
            if since_check >= 64 {
                since_check = 0;
                if Instant::now() >= deadline {
                    break;
                }
            }
        }
        Ok(self.pos >= self.items.len())
    }

    /// Finish the file: the SharedStrings table and the closing tag.
    pub(crate) fn end(mut self) -> mlua::Result<serde_json::Value> {
        self.flush()?;
        if !self.shared.is_empty() {
            self.buf.push_str("\t<SharedStrings>\n");
            let entries: Vec<(String, String)> = self.shared.iter().map(|(k, v)| (k.to_owned(), v.to_owned())).collect();
            for (key, data) in entries {
                self.buf.push_str("\t\t<SharedString md5=\"");
                self.buf.push_str(&key);
                self.buf.push_str("\">");
                self.buf.push_str(&data);
                self.buf.push_str("</SharedString>\n");
                if self.buf.len() >= FLUSH_BYTES {
                    self.flush()?;
                }
            }
            self.buf.push_str("\t</SharedStrings>\n");
        }
        self.buf.push_str("</roblox>\n");
        self.flush()?;
        self.file.flush().map_err(|e| err(e.to_string()))?;
        drop(self.file);
        std::fs::rename(self.path.with_extension("rbxlx.partial"), &self.path).map_err(|e| err(e.to_string()))?;
        Ok(json!({
            "path": self.path.to_string_lossy(),
            "bytes": self.bytes,
            "instances": self.written,
            "nil_instances": self.nil_count,
            "skipped": self.skipped,
        }))
    }

    pub(crate) fn progress(&self) -> (usize, usize) {
        (self.written, self.total)
    }
}

/// `<Font name="FontFace">` for a text object, from its received FontFace.
fn font_face_xml(world: &World, id: &str, indent: usize) -> Option<String> {
    let face = crate::rust_host::world::get_property_from_world(world, id, "FontFace").ok()?;
    let face = face.get("$font")?;
    let family = face.get("family")?.as_str()?;
    let weight = face.get("weight").and_then(Json::as_i64).unwrap_or(400);
    let style = if face.get("style").and_then(Json::as_i64) == Some(1) { "Italic" } else { "Normal" };
    let tabs = "\t".repeat(indent);
    let mut family_text = String::new();
    push_escaped(&mut family_text, family).ok()?;
    Some(format!(
        "{tabs}<Font name=\"FontFace\">\n{tabs}\t<Family><url>{family_text}</url></Family>\n{tabs}\t<Weight>{weight}</Weight>\n{tabs}\t<Style>{style}</Style>\n{tabs}</Font>\n"
    ))
}
