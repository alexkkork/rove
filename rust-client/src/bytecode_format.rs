//! Bounded, data-only normalization of the pinned Luau bytecode formats.
//! This preserves every non-opcode byte, including opaque extensions/trailers.
//! Structural checks are not producer authentication or a full VM verifier.
use serde_json::{json, Value};
use std::{fmt, sync::OnceLock};

/// Largest script bytecode accepted. Big ModuleScripts (data tables, UI
/// frameworks) exceed the old 128 KiB cap; the VM itself has no such limit.
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_ITEMS: usize = 1_000_000;
/// `LPF_INLINABLE`: from version 12 a prototype with this flag carries a cost.
const INLINABLE: u8 = 1 << 3;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatError(&'static str);
impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for FormatError {}
type Result<T> = std::result::Result<T, FormatError>;
fn require(ok: bool, error: &'static str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(FormatError(error))
    }
}

struct Reader<'a> {
    data: &'a [u8],
    at: usize,
    end: usize,
}
impl<'a> Reader<'a> {
    fn take(&mut self, size: usize) -> Result<&'a [u8]> {
        require(size <= self.end - self.at, "truncated-bytecode-field")?;
        let result = &self.data[self.at..self.at + size];
        self.at += size;
        Ok(result)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn word(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn var(&mut self, bits: u32) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..bits).step_by(7) {
            let b = self.byte()?;
            require(
                u64::from(b & 127) <= u64::MAX >> shift,
                "bytecode-varint-overflow",
            )?;
            value |= u64::from(b & 127) << shift;
            require(
                bits == 64 || value < (1u64 << bits),
                "bytecode-varint-overflow",
            )?;
            if b & 128 == 0 {
                return Ok(value);
            }
        }
        Err(FormatError("unterminated-bytecode-varint"))
    }
    fn index(&mut self) -> Result<usize> {
        Ok(self.var(32)? as usize)
    }
    fn count(&mut self, minimum: usize) -> Result<usize> {
        let count = self.index()?;
        require(
            count <= MAX_ITEMS && count <= (self.end - self.at) / minimum,
            "unreasonable-bytecode-count",
        )?;
        Ok(count)
    }
    fn flag(&mut self) -> Result<bool> {
        let v = self.byte()?;
        require(v <= 1, "invalid-bytecode-boolean")?;
        Ok(v != 0)
    }
    fn string_ref(&mut self, count: usize, optional: bool) -> Result<usize> {
        let index = self.index()?;
        require(
            index <= count && (optional || index != 0),
            "invalid-bytecode-string-reference",
        )?;
        Ok(index)
    }
}
#[derive(Default)]
struct Constant {
    tag: u8,
    child: usize,
    /// Where this constant's tag byte is.
    offset: usize,
}
/// One prototype and where its parts are in the module, in file order:
/// `start` (header, flags, type info, instruction count), `code_offset`
/// (instructions, then constants, children, line and debug info),
/// `feedback_offset` (version 11+ feedback slots, version 12+ cost),
/// then `extension` bytes this decoder does not know (version 12+).
#[derive(Default)]
struct Proto {
    stack: u8,
    upvalues: u8,
    flags: u8,
    start: usize,
    flags_offset: usize,
    type_info: (usize, usize),
    code_offset: usize,
    code: Vec<u32>,
    constants: Vec<Constant>,
    children: Vec<usize>,
    feedback_offset: usize,
    feedback: Vec<u8>,
    extension: usize,
}
struct Module {
    version: u8,
    types: u8,
    prototypes: Vec<Proto>,
    /// First byte after the prototype count: the first prototype.
    header_end: usize,
    /// The main prototype's index, the last field the loader reads.
    main_offset: usize,
    parsed: usize,
    extensions: usize,
}

fn parse(data: &[u8]) -> Result<Module> {
    require(
        !data.is_empty() && data.len() <= MAX_BYTES,
        "invalid-bytecode-size",
    )?;
    let mut r = Reader {
        data,
        at: 0,
        end: data.len(),
    };
    // Same versions as the pinned VM loader (`luau_load`); 100 is the
    // experimental classes format, which the decoder does not model.
    let version = r.byte()?;
    require((3..=14).contains(&version), "unsupported-bytecode-version")?;
    let types = if version >= 4 { r.byte()? } else { 0 };
    require(version < 4 || (1..=3).contains(&types), "unsupported-bytecode-version")?;
    let strings = r.count(1)?;
    for _ in 0..strings {
        let length = r.index()?;
        r.take(length)?;
    }
    if types == 3 {
        let mut seen = [false; 256];
        loop {
            let index = r.byte()? as usize;
            if index == 0 {
                break;
            }
            require(!seen[index], "duplicate-userdata-mapping")?;
            seen[index] = true;
            r.string_ref(strings, false)?;
        }
    }
    let count = r.count(1)?;
    let header_end = r.at;
    let mut prototypes = Vec::with_capacity(count);
    let mut extensions = 0;
    for pid in 0..count {
        let end = if version >= 12 {
            let size = r.index()?;
            require(size <= r.end - r.at, "prototype-exceeds-bytecode")?;
            r.at + size
        } else {
            r.end
        };
        let mut s = Reader {
            data,
            at: r.at,
            end,
        };
        let start = s.at;
        let stack = s.byte()?;
        let _parameters = s.byte()?;
        let upvalues = s.byte()?;
        let _vararg = s.byte()?;
        let mut flags = 0;
        let flags_offset = s.at;
        let mut type_info = (s.at, 0);
        if version >= 4 {
            flags = s.byte()?;
            let type_length = s.index()?;
            type_info = (s.at, type_length);
            s.take(type_length)?;
        }
        let words = s.count(4)?;
        require(words > 0, "empty-instruction-array")?;
        let code_offset = s.at;
        let mut code = Vec::with_capacity(words);
        for _ in 0..words {
            code.push(s.word()?);
        }
        let constant_count = s.count(1)?;
        let mut constants = Vec::with_capacity(constant_count);
        for index in 0..constant_count {
            let offset = s.at;
            let tag = s.byte()?;
            let mut child = 0;
            match tag {
                0 => {}
                1 => {
                    s.flag()?;
                }
                2 => {
                    s.take(8)?;
                }
                3 => {
                    s.string_ref(strings, false)?;
                }
                4 => {
                    s.take(4)?;
                }
                5 | 8 => {
                    // Keys must be earlier constants (a later one is still nil
                    // and the loader cannot use it as a key). Values may refer
                    // forward: the loader fills those in as nil.
                    for _ in 0..s.count(if tag == 5 { 1 } else { 5 })? {
                        let key = s.index()?;
                        let value = if tag == 8 { s.word()? as i32 } else { -1 };
                        require(
                            key < index && (value < 0 || (value as usize) < constant_count),
                            "table-constant-reference-out-of-range",
                        )?;
                    }
                }
                6 => {
                    child = s.index()?;
                    require(child < pid, "closure-prototype-unavailable")?;
                }
                7 | 11 => {
                    s.take(if tag == 7 { 16 } else { 32 })?;
                }
                9 => {
                    let negative = s.byte()? != 0;
                    let magnitude = s.var(64)?;
                    require(
                        magnitude <= i64::MAX as u64 + u64::from(negative),
                        "integer-magnitude-out-of-range",
                    )?;
                }
                _ => return Err(FormatError("unsupported-constant-kind")),
            }
            constants.push(Constant { tag, child, offset });
        }
        let mut children = Vec::new();
        for _ in 0..s.count(1)? {
            let child = s.index()?;
            require(child < pid, "child-prototype-unavailable")?;
            children.push(child);
        }
        s.index()?;
        s.string_ref(strings, true)?;
        // Line and debug info are read exactly as the loader reads them and
        // are otherwise not validated: they never affect opcode decoding.
        if s.byte()? != 0 {
            let gap = s.byte()?;
            require(gap <= 31, "invalid-line-interval")?;
            s.take(words)?;
            s.take((((words - 1) >> gap) + 1) * 4)?;
        }
        if s.byte()? != 0 {
            for _ in 0..s.count(4)? {
                s.string_ref(strings, false)?;
                s.index()?;
                s.index()?;
                s.byte()?;
            }
            for _ in 0..s.count(1)? {
                s.string_ref(strings, false)?;
            }
        }
        let feedback_offset = s.at;
        let mut feedback = Vec::new();
        if version >= 11 {
            for _ in 0..s.count(2)? {
                let kind = s.byte()?;
                require(kind <= 1, "invalid-feedback-entry")?;
                s.index()?;
                feedback.push(kind);
            }
        }
        if version >= 12 && flags & INLINABLE != 0 {
            s.var(64)?;
        }
        let extension = if version >= 12 { s.end - s.at } else { 0 };
        extensions += extension;
        r.at = if version >= 12 { s.end } else { s.at };
        prototypes.push(Proto {
            stack,
            upvalues,
            flags,
            start,
            flags_offset,
            type_info,
            code_offset,
            code,
            constants,
            children,
            feedback_offset,
            feedback,
            extension,
        });
    }
    let main_offset = r.at;
    require(r.index()? < prototypes.len(), "invalid-main-prototype")?;
    Ok(Module {
        version,
        types,
        prototypes,
        header_end,
        main_offset,
        parsed: r.at,
        extensions,
    })
}

struct Opcode {
    name: &'static str,
    words: usize,
}
fn catalogue() -> &'static [Opcode] {
    static OPS: OnceLock<Vec<Opcode>> = OnceLock::new();
    OPS.get_or_init(|| {
        let header = include_str!("../../vendor/luau/Common/include/Luau/Bytecode.h");
        let utils = include_str!("../../vendor/luau/Common/include/Luau/BytecodeUtils.h");
        let enumeration = header
            .split_once("enum LuauOpcode")
            .expect("pinned enum")
            .1
            .split_once("LOP__COUNT")
            .expect("pinned count")
            .0;
        let lengths = utils
            .split_once("inline int getOpLength")
            .expect("pinned lengths")
            .1
            .split_once("default:")
            .expect("pinned default")
            .0;
        enumeration
            .lines()
            .filter_map(|line| {
                let name = line.trim().strip_prefix("LOP_")?.split_once(',')?.0;
                Some(Opcode {
                    name,
                    words: if lengths.contains(&format!("case LOP_{name}:")) {
                        2
                    } else {
                        1
                    },
                })
            })
            .collect()
    })
}
fn minimum_version(name: &str) -> u8 {
    match name {
        "IDIV" | "IDIVK" => 4,
        "SUBRK" | "DIVRK" => 5,
        "FASTCALL3" => 6,
        "GETUDATAKS" | "SETUDATAKS" | "NAMECALLUDATA" => 9,
        "NEWCLASSMEMBER" => 10,
        "CALLFB" | "CMPPROTO" => 11,
        "FASTPCALL" => 14,
        _ => 3,
    }
}
fn fastcall(name: &str) -> bool {
    matches!(
        name,
        "FASTCALL"
            | "FASTCALL1"
            | "FASTCALL2"
            | "FASTCALL2K"
            | "FASTCALL3"
            | "FASTPCALL"
            | "FINCONSTRUCT"
    )
}
struct Instruction {
    pc: usize,
    op: usize,
    a: u8,
    b: u8,
    c: u8,
    d: i16,
    aux: u32,
    target: Option<i64>,
}

fn decode(module: &Module, multiplier: u8) -> Result<Vec<(usize, u8)>> {
    let ops = catalogue();
    let mut patches = Vec::new();
    for proto in &module.prototypes {
        let mut instructions = Vec::new();
        let mut pc = 0;
        let mut starts = vec![None; proto.code.len()];
        while pc < proto.code.len() {
            let word = proto.code[pc];
            let op = (word as u8).wrapping_mul(multiplier) as usize;
            let meta = ops.get(op).ok_or(FormatError("unknown-bytecode-opcode"))?;
            require(
                module.version >= minimum_version(meta.name)
                    && !matches!(
                        meta.name,
                        "NEWCLASS"
                            | "CONSTRUCT"
                            | "FINCONSTRUCT"
                            | "GETPRIVATEFIELD"
                            | "SETPRIVATEFIELD"
                    ),
                "opcode-outside-supported-version",
            )?;
            require(
                meta.words <= proto.code.len() - pc,
                "missing-auxiliary-word",
            )?;
            let a = (word >> 8) as u8;
            let b = (word >> 16) as u8;
            let c = (word >> 24) as u8;
            let d = (word >> 16) as i16;
            let e = (word as i32) >> 8;
            let target = if matches!(
                meta.name,
                "JUMP"
                    | "JUMPBACK"
                    | "JUMPIF"
                    | "JUMPIFNOT"
                    | "JUMPIFEQ"
                    | "JUMPIFLE"
                    | "JUMPIFLT"
                    | "JUMPIFNOTEQ"
                    | "JUMPIFNOTLE"
                    | "JUMPIFNOTLT"
                    | "FORNPREP"
                    | "FORNLOOP"
                    | "FORGPREP"
                    | "FORGLOOP"
                    | "FORGPREP_INEXT"
                    | "FORGPREP_NEXT"
                    | "JUMPXEQKNIL"
                    | "JUMPXEQKB"
                    | "JUMPXEQKN"
                    | "JUMPXEQKS"
                    | "CMPPROTO"
            ) {
                Some(pc as i64 + 1 + i64::from(d))
            } else if fastcall(meta.name) {
                Some(pc as i64 + i64::from(c) + 2)
            } else if meta.name == "LOADB" && c != 0 {
                Some(pc as i64 + i64::from(c) + 1)
            } else if meta.name == "JUMPX" {
                Some(pc as i64 + 1 + i64::from(e))
            } else {
                None
            };
            starts[pc] = Some(instructions.len());
            instructions.push(Instruction {
                pc,
                op,
                a,
                b,
                c,
                d,
                target,
                aux: if meta.words == 2 {
                    proto.code[pc + 1]
                } else {
                    0
                },
            });
            patches.push((proto.code_offset + pc * 4, op as u8));
            pc += meta.words;
        }
        let at = |pc: i64| -> Option<&Instruction> {
            usize::try_from(pc)
                .ok()
                .and_then(|pc| starts.get(pc))
                .and_then(|i| *i)
                .map(|i| &instructions[i])
        };
        let mut captures = vec![false; proto.code.len()];
        for ins in &instructions {
            let name = ops[ins.op].name;
            if let Some(target) = ins.target {
                require(
                    at(target).is_some(),
                    "branch-outside-instruction-boundaries",
                )?;
            }
            let constant = match name {
                "LOADK" | "DUPTABLE" | "DUPCLOSURE" | "GETIMPORT" => Some(i64::from(ins.d)),
                "GETGLOBAL" | "SETGLOBAL" | "GETTABLEKS" | "SETTABLEKS" | "NAMECALL" | "LOADKX"
                | "FASTCALL2K" => Some(i64::from(ins.aux)),
                "GETUDATAKS" | "SETUDATAKS" | "NAMECALLUDATA" => Some(i64::from(ins.aux & 65535)),
                "JUMPXEQKN" | "JUMPXEQKS" => Some(i64::from(ins.aux & 0xffffff)),
                "ADDK" | "SUBK" | "MULK" | "DIVK" | "MODK" | "POWK" | "ANDK" | "ORK" | "IDIVK" => {
                    Some(i64::from(ins.c))
                }
                "SUBRK" | "DIVRK" => Some(i64::from(ins.b)),
                _ => None,
            };
            if let Some(index) = constant {
                require(
                    index >= 0 && (index as usize) < proto.constants.len(),
                    "constant-operand-out-of-range",
                )?;
            }
            if matches!(name, "GETUPVAL" | "SETUPVAL") {
                require(ins.b < proto.upvalues, "upvalue-operand-out-of-range")?;
            }
            let child = if name == "NEWCLOSURE" {
                require(
                    ins.d >= 0 && (ins.d as usize) < proto.children.len(),
                    "child-operand-out-of-range",
                )?;
                Some(proto.children[ins.d as usize])
            } else if name == "DUPCLOSURE" {
                let value = &proto.constants[ins.d as usize];
                require(value.tag == 6, "closure-constant-required")?;
                Some(value.child)
            } else {
                None
            };
            if let Some(child) = child {
                for index in 0..module.prototypes[child].upvalues {
                    let capture = at(ins.pc as i64 + 1 + i64::from(index))
                        .ok_or(FormatError("missing-closure-capture"))?;
                    require(
                        ops[capture.op].name == "CAPTURE" && capture.a <= 2,
                        "invalid-closure-capture",
                    )?;
                    let limit = if capture.a == 2 {
                        proto.upvalues
                    } else {
                        proto.stack
                    };
                    require(
                        capture.b < limit && !(name == "DUPCLOSURE" && capture.a == 1),
                        "invalid-capture-source",
                    )?;
                    captures[capture.pc] = true;
                }
            }
            if fastcall(name) {
                let call = at(ins.target.expect("fastcall target") - 1)
                    .ok_or(FormatError("invalid-fastcall-fallback"))?;
                require(ops[call.op].name == "CALL", "invalid-fastcall-fallback")?;
            }
        }
        for ins in &instructions {
            if let Some(target) = ins.target {
                require(!captures[target as usize], "branch-into-capture-sequence")?;
            }
            require(
                ops[ins.op].name != "CAPTURE" || captures[ins.pc],
                "orphan-closure-capture",
            )?;
        }
    }
    Ok(patches)
}

pub struct Normalized {
    pub bytes: Vec<u8>,
    pub metadata: Value,
}
/// Decodes Roblox's opcode encoding (each opcode multiplied by 227).
pub const ROBLOX_DECODE_MULTIPLIER: u8 = 203;

/// An explicit multiplier is useful for owned format fixtures. Auto mode
/// accepts standard opcodes first, then Roblox's encoding, otherwise demands
/// exactly one valid odd map. Small programs can decode validly under several
/// maps, so the known encoding is tried before the uniqueness search.
/// Rebuild the original (opcode-encoded) bytes from normalized bytes and the
/// odd multiplier `normalize` decoded them with. Lets a catalog keep one copy
/// of each script instead of two.
pub fn encode_original(normalized: &[u8], multiplier: u8) -> Result<Vec<u8>> {
    require(multiplier & 1 == 1, "invalid-opcode-multiplier")?;
    if multiplier == 1 {
        return Ok(normalized.to_vec());
    }
    // The inverse of an odd number modulo 256 always exists.
    let inverse = (1..=255u8).step_by(2).find(|i| i.wrapping_mul(multiplier) == 1).ok_or(FormatError("invalid-opcode-multiplier"))?;
    let module = parse(normalized)?;
    let mut bytes = normalized.to_vec();
    for (offset, opcode) in decode(&module, 1)? {
        bytes[offset] = opcode.wrapping_mul(inverse);
    }
    Ok(bytes)
}

pub fn normalize(data: &[u8], requested: Option<u8>) -> Result<Normalized> {
    let module = parse(data)?;
    let (multiplier, patches) = if let Some(multiplier) = requested {
        require(multiplier & 1 == 1, "invalid-opcode-multiplier")?;
        (multiplier, decode(&module, multiplier)?)
    } else if let Ok(patches) = decode(&module, 1) {
        (1, patches)
    } else if let Ok(patches) = decode(&module, ROBLOX_DECODE_MULTIPLIER) {
        (ROBLOX_DECODE_MULTIPLIER, patches)
    } else {
        let mut candidate = None;
        for multiplier in (3..=255).step_by(2) {
            if let Ok(patches) = decode(&module, multiplier) {
                require(candidate.is_none(), "ambiguous-opcode-encoding")?;
                candidate = Some((multiplier, patches));
            }
        }
        candidate.ok_or(FormatError("unrecognized-opcode-encoding"))?
    };
    let mut bytes = data.to_vec();
    for &(offset, opcode) in &patches {
        bytes[offset] = opcode;
    }
    Ok(Normalized {
        bytes,
        metadata: json!({"bytecode_version":module.version,
        "type_version":module.types,"prototype_count":module.prototypes.len(),
        "instruction_count":patches.len(),"opcode_decode_multiplier":multiplier,
        "trailer_bytes":data.len()-module.parsed,"prototype_extension_bytes":module.extensions,
        "authentication_validated":false,"execution_safety_verified":false}),
    })
}

/// The newest bytecode version with the classic prototype layout. Versions 4
/// to 10 serialize a prototype the same way (7, 8 and 10 only add constant
/// kinds, 9 and 10 opcodes); 11 appends feedback slots, 12 prefixes every
/// prototype with its size and appends a cost, 13 adds double vectors and 14
/// FASTPCALL.
pub const CLASSIC_VERSION: u8 = 10;

/// Whether every type tag in a prototype's type information exists in the
/// classic versions: the base types up to `integer`, `any`, and (type version
/// 3) tagged userdata. Class and object tags came later.
fn classic_type_info(info: &[u8], types: u8) -> bool {
    let known = |tag: &u8| {
        let base = tag & 0x7f;
        base <= 10 || base == 15 || (types == 3 && (64..96).contains(&base))
    };
    if info.is_empty() {
        return true;
    }
    if types == 1 {
        return info.iter().all(known);
    }
    let mut r = Reader { data: info, at: 0, end: info.len() };
    let mut walk = || -> Result<bool> {
        let (signature, upvalues, locals) = (r.index()?, r.index()?, r.index()?);
        // The signature starts with the function tag and its parameter count.
        let mut fine = r.take(signature)?.iter().skip(2).all(known);
        fine &= r.take(upvalues)?.iter().all(known);
        for _ in 0..locals {
            fine &= known(&r.byte()?);
            r.byte()?;
            r.index()?;
            r.index()?;
        }
        Ok(fine && r.at == r.end)
    };
    walk().unwrap_or(false)
}

/// Re-emits a version 11 to 14 module in the classic layout as a valid
/// `CLASSIC_VERSION` module with the same behaviour, or fails when the module
/// uses something the classic format cannot express exactly. A module that is
/// already classic is returned as it is. The input must have plain opcodes
/// (`normalize` output); so has the result.
///
/// What changes, and why each change keeps the meaning:
/// - the per-prototype size prefix (12+) is a serialization detail; unknown
///   bytes after a prototype's known fields make the conversion fail;
/// - feedback slots (11+) only collect call statistics for `CALLFB`, which
///   becomes `CALL` with the same operands followed by `NOP` in place of its
///   slot word: the same call, without the statistics;
/// - the inlining cost (12+) and its `LPF_INLINABLE` flag are advice to an
///   optimizer; both are dropped;
/// - `FASTPCALL` (14) is a shortcut that is always followed by the ordinary
///   call of `pcall`/`xpcall` it stands for (the VM itself falls through to
///   it whenever the shortcut does not apply), so it becomes `NOP`;
/// - a double vector constant (13) becomes a float one only when all four
///   numbers are exactly representable as floats.
/// Instructions keep their positions, so jump offsets, line numbers, local
/// variable ranges and type information stay valid byte for byte.
///
/// Fails on: `CMPPROTO` (its operand is a runtime prototype id, meaningless in
/// a stored module), feedback slots other than call targets, a `CALLFB` slot
/// that does not exist, prototype flags or type tags newer than the classic
/// versions (`LPF_USES_EXPORT` changes what the module returns to its host),
/// and inexact double vectors.
///
/// Bytes after the main prototype index are not part of the module for any
/// loader version (Roblox appends its 24-byte signature of the received
/// bytes there). The result ends at the main prototype index: a signature of
/// other bytes would say nothing about it.
pub fn to_classic(normalized: &[u8]) -> Result<Vec<u8>> {
    let module = parse(normalized)?;
    if module.version <= CLASSIC_VERSION {
        return Ok(normalized.to_vec());
    }
    decode(&module, 1)?;
    let ops = catalogue();
    let op = |name: &str| ops.iter().position(|o| o.name == name).expect("pinned opcode") as u32;
    let (call, callfb, nop, fastpcall, cmpproto) =
        (op("CALL"), op("CALLFB"), op("NOP"), op("FASTPCALL"), op("CMPPROTO"));
    let mut out = Vec::with_capacity(normalized.len());
    out.push(CLASSIC_VERSION);
    out.extend_from_slice(&normalized[1..module.header_end]);
    for proto in &module.prototypes {
        require(proto.extension == 0, "classic-layout-has-no-prototype-extension")?;
        require(proto.flags & !0b1111 == 0, "prototype-flag-newer-than-classic")?;
        require(proto.feedback.iter().all(|kind| *kind == 0), "feedback-slot-newer-than-classic")?;
        let (at, length) = proto.type_info;
        require(
            classic_type_info(&normalized[at..at + length], module.types),
            "type-information-newer-than-classic",
        )?;
        let base = out.len();
        out.extend_from_slice(&normalized[proto.start..proto.code_offset]);
        out[base + proto.flags_offset - proto.start] &= !INLINABLE;
        let mut pc = 0;
        while pc < proto.code.len() {
            let word = proto.code[pc];
            let (opcode, words) = (word & 0xff, ops[(word & 0xff) as usize].words);
            if opcode == callfb {
                let slot = proto.code[pc + 1];
                require(
                    slot == u32::MAX || (slot as usize) < proto.feedback.len(),
                    "call-feedback-slot-out-of-range",
                )?;
                out.extend_from_slice(&((word & !0xff) | call).to_le_bytes());
                out.extend_from_slice(&nop.to_le_bytes());
            } else if opcode == fastpcall {
                out.extend_from_slice(&nop.to_le_bytes());
            } else {
                require(opcode != cmpproto, "runtime-prototype-check-in-stored-module")?;
                for word in &proto.code[pc..pc + words] {
                    out.extend_from_slice(&word.to_le_bytes());
                }
            }
            pc += words;
        }
        let mut at = proto.code_offset + proto.code.len() * 4;
        for constant in proto.constants.iter().filter(|c| c.tag == 11) {
            out.extend_from_slice(&normalized[at..constant.offset]);
            out.push(7);
            for part in normalized[constant.offset + 1..constant.offset + 33].chunks_exact(8) {
                let wide = f64::from_le_bytes(part.try_into().unwrap());
                let narrow = wide as f32;
                require(
                    f64::from(narrow).to_bits() == wide.to_bits(),
                    "double-vector-not-exact-as-float",
                )?;
                out.extend_from_slice(&narrow.to_le_bytes());
            }
            at = constant.offset + 33;
        }
        out.extend_from_slice(&normalized[at..proto.feedback_offset]);
    }
    out.extend_from_slice(&normalized[module.main_offset..module.parsed]);
    // The result must itself be a well-formed classic module with plain opcodes.
    let converted = parse(&out)?;
    require(
        converted.version == CLASSIC_VERSION
            && converted.parsed == out.len()
            && converted.prototypes.len() == module.prototypes.len(),
        "classic-conversion-self-check",
    )?;
    decode(&converted, 1)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    const TINY: &[u8] = include_bytes!("../../tests/fixtures/luau-v9/tiny.luac");
    const CALC: &[u8] = include_bytes!("../../tests/fixtures/luau-v9/calculation.luac");
    #[test]
    fn pinned_v6_bundle_remains_byte_exact() {
        use sha2::{Digest, Sha256};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("vendor/roblox-player-scripts-745");
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(root.join("bytecode-v6-manifest.json")).unwrap())
                .unwrap();
        let entries = manifest["files"].as_array().unwrap();
        assert_eq!(entries.len(), 44);
        for entry in entries {
            let bytes = std::fs::read(root.join(entry["bytecode_path"].as_str().unwrap())).unwrap();
            assert_eq!(
                format!("{:x}", Sha256::digest(&bytes)),
                entry["bytecode_sha256"].as_str().unwrap()
            );
            assert_eq!(&bytes[..2], &[6, 3]);
            assert_eq!(normalize(&bytes, Some(1)).unwrap().bytes, bytes);
        }
    }

    #[test]
    fn original_bytes_rebuild_exactly_from_normalized_and_multiplier() {
        for input in [TINY, CALC] {
            let module = parse(input).unwrap();
            let mut encoded = input.to_vec();
            for (at, op) in decode(&module, 1).unwrap() {
                encoded[at] = op.wrapping_mul(227);
            }
            encoded.extend([0x5a; 16]);
            let normalized = normalize(&encoded, None).unwrap();
            let multiplier = normalized.metadata["opcode_decode_multiplier"].as_u64().unwrap() as u8;
            assert_eq!(encode_original(&normalized.bytes, multiplier).unwrap(), encoded);
            assert_eq!(encode_original(input, 1).unwrap(), input);
        }
        assert!(encode_original(TINY, 2).is_err());
    }

    #[test]
    fn compiler_fixtures_roundtrip_and_preserve_opaque_trailer() {
        for input in [TINY, CALC] {
            assert_eq!(normalize(input, None).unwrap().bytes, input);
            let module = parse(input).unwrap();
            let mut encoded = input.to_vec();
            for (at, op) in decode(&module, 1).unwrap() {
                encoded[at] = op.wrapping_mul(227);
            }
            encoded.extend([0xa5; 24]);
            let normalized = normalize(&encoded, Some(203)).unwrap();
            assert_eq!(normalized.bytes, [input, &[0xa5; 24]].concat());
            assert_eq!(normalized.metadata["trailer_bytes"], 24);
            assert_eq!(normalized.metadata["authentication_validated"], false);
            assert_eq!(normalized.metadata["execution_safety_verified"], false);
        }
    }
    #[test]
    fn rejects_truncations_unsupported_headers_and_bad_operands() {
        for size in 0..TINY.len() {
            assert!(normalize(&TINY[..size], Some(1)).is_err(), "cut {size}");
        }
        // Versions the pinned VM loader refuses (it accepts 3..=14).
        for version in [0, 1, 2, 15, 16, 100, 255] {
            let mut bad = TINY.to_vec();
            bad[0] = version;
            assert!(normalize(&bad, None).is_err(), "version {version}");
        }
        let module = parse(TINY).unwrap();
        let first = module.prototypes[0].code_offset;
        let mut bad = TINY.to_vec();
        bad[first] = 255;
        assert!(normalize(&bad, Some(1)).is_err());
        assert!(normalize(TINY, Some(0)).is_err());
        assert!(normalize(TINY, Some(2)).is_err());
    }
    #[test]
    fn jump_into_auxiliary_word_and_orphan_capture_are_rejected() {
        let op = |name| catalogue().iter().position(|v| v.name == name).unwrap() as u32;
        let module = |code| Module {
            version: 9,
            types: 3,
            header_end: 0,
            main_offset: 0,
            parsed: 0,
            extensions: 0,
            prototypes: vec![Proto {
                stack: 2,
                code,
                constants: vec![Constant { tag: 3, ..Default::default() }],
                ..Default::default()
            }],
        };
        assert!(decode(
            &module(vec![
                op("JUMP") | (1 << 16),
                op("GETGLOBAL"),
                0,
                op("RETURN")
            ]),
            1
        )
        .is_err());
        assert!(decode(&module(vec![op("CAPTURE"), op("RETURN")]), 1).is_err());
        assert!(decode(&module(vec![op("GETGLOBAL")]), 1).is_err());
    }
    /// Every program the pinned compiler produces must normalize back to its
    /// exact bytes, both plain and with Roblox's opcode encoding (x227).
    #[cfg(feature = "rust-host")]
    #[test]
    fn every_compiler_output_round_trips_plain_and_encoded() {
        use mlua::chunk::Compiler;
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
        let mut sources: Vec<(String, String)> = Vec::new();
        let mut stack = vec![
            root.join("vendor/roblox-player-scripts-745"),
            root.join("examples"),
            root.join("tests"),
        ];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "lua" || e == "luau") {
                    if let Ok(text) = std::fs::read_to_string(&path) {
                        sources.push((path.display().to_string(), text));
                    }
                }
            }
        }
        // Generated stress programs for encodings real scripts can hit.
        let many_strings: String = (0..70_000).map(|i| format!("t.k{i} = 's{i}'\n")).collect();
        sources.push(("many-constants".into(), format!("local t = {{}}\n{many_strings}return t")));
        let long_jump: String = (0..12_000).map(|i| format!("  x = x + {i}\n")).collect();
        sources.push(("long-jump".into(), format!("local x = 0\nif x == 0 then\n{long_jump}end\nwhile x < 10 do\n{long_jump}end\nreturn x")));
        sources.push(("closures".into(), r#"
            local a, b, c = 1, 2, 3
            local function f(...) local d = select('#', ...)
                return function() a += 1; return a + b + c + d end, function() return f end end
            for i = 1, 3 do local j = i; task = function() return i + j end end
            return f(1, 2, 3)"#.into()));
        sources.push(("features".into(), r#"
            local v = Vector3.new(1, 2, 3)
            local t = {x = 1, y = 2, z = "s", [1] = true}
            local s = `a{v}b{t.x}c`
            local m = math.max(1, 2, 3) + math.floor(2.5) + bit32.band(7, 3) + #s + 7 // 2
            for k, x in t do m += if type(x) == "number" then x else 0 end
            for i, x in ipairs({1, 2}) do m -= x end
            for k, x in pairs(t) do end
            local ok = pcall(function() error("x") end)
            local function typed(a: number, b: Vector3): number return a end
            local y = 2^0.5 - 1/3 % 2
            return m, ok, typed(1, v), y, t.x == nil, t.y ~= 2, s == "a"
        "#.into()));
        let options = [(0u8, 0u8, 0u8, 0u8), (1, 1, 0, 0), (2, 0, 0, 0), (2, 2, 1, 0), (1, 2, 1, 2), (2, 1, 0, 1)];
        let mut checked = 0;
        let mut failures = std::collections::BTreeMap::<String, Vec<String>>::new();
        for (name, text) in &sources {
            for (optimize, debug, types, coverage) in options {
                let compiler = Compiler::new()
                    .set_optimization_level(optimize)
                    .set_debug_level(debug)
                    .set_type_info_level(types)
                    .set_coverage_level(coverage)
                    .set_vector_ctor("Vector3.new")
                    .set_vector_type("Vector3")
                    .set_userdata_types(["Instance", "CFrame", "Vector3"]);
                let Ok(plain) = compiler.compile(text) else { continue };
                if plain.first() == Some(&0) {
                    continue; // a compile error message, not bytecode
                }
                let mut record = |stage: &str, error: String| {
                    failures.entry(format!("{stage}: {error}")).or_default().push(format!("{name} O{optimize}g{debug}t{types}c{coverage} ({} B)", plain.len()));
                };
                checked += 1;
                match normalize(&plain, None) {
                    Ok(n) if n.bytes == plain => {}
                    Ok(_) => record("plain", "bytes-changed".into()),
                    Err(e) => record("plain", e.to_string()),
                }
                let Ok(module) = parse(&plain) else { continue };
                let Ok(patches) = decode(&module, 1) else { continue };
                let mut encoded = plain.clone();
                for (at, op) in patches {
                    encoded[at] = op.wrapping_mul(227);
                }
                for requested in [None, Some(203)] {
                    match normalize(&encoded, requested) {
                        Ok(n) if n.bytes == plain => {}
                        Ok(_) => record(if requested.is_some() { "x203" } else { "auto" }, "bytes-changed".into()),
                        Err(e) => record(if requested.is_some() { "x203" } else { "auto" }, e.to_string()),
                    }
                }
            }
        }
        for (error, cases) in &failures {
            eprintln!("{error}: {} cases, e.g. {:?}", cases.len(), &cases[..cases.len().min(3)]);
        }
        eprintln!("checked {checked} programs from {} sources", sources.len());
        assert!(checked > 200, "corpus too small: {checked}");
        assert!(failures.is_empty(), "{} failure kinds", failures.len());
    }

    /// Versions 6..=10 share one layout (7 and 8 only add constant kinds, 9
    /// and 10 only opcodes that real scripts here do not use), so the pinned
    /// Roblox v6 scripts restamped as each of them must normalize unchanged,
    /// plain and Roblox-encoded. These versions used to be rejected outright.
    #[test]
    fn every_loader_version_with_the_v6_layout_normalizes() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("vendor/roblox-player-scripts-745");
        let manifest: Value =
            serde_json::from_slice(&std::fs::read(root.join("bytecode-v6-manifest.json")).unwrap())
                .unwrap();
        for entry in manifest["files"].as_array().unwrap() {
            let original = std::fs::read(root.join(entry["bytecode_path"].as_str().unwrap())).unwrap();
            for version in [6u8, 7, 8, 9, 10] {
                let mut plain = original.clone();
                plain[0] = version;
                assert_eq!(normalize(&plain, None).unwrap().bytes, plain, "v{version}");
                let module = parse(&plain).unwrap();
                let mut encoded = plain.clone();
                for (at, op) in decode(&module, 1).unwrap() {
                    encoded[at] = op.wrapping_mul(227);
                }
                assert_eq!(normalize(&encoded, None).unwrap().bytes, plain, "v{version} encoded");
            }
        }
    }

    // ---- Conversion to the classic layout (`to_classic`) ----

    fn opcode(name: &str) -> u32 {
        catalogue().iter().position(|v| v.name == name).unwrap() as u32
    }

    /// How often each named opcode occurs in a plain-opcode module.
    fn opcode_count(bytes: &[u8], name: &str) -> usize {
        let module = parse(bytes).unwrap();
        let ops = catalogue();
        let mut count = 0;
        for proto in &module.prototypes {
            let mut pc = 0;
            while pc < proto.code.len() {
                let meta = &ops[(proto.code[pc] & 0xff) as usize];
                count += usize::from(meta.name == name);
                pc += meta.words;
            }
        }
        count
    }

    /// The module in its own layout with only the instructions `to_classic`
    /// rewrites replaced (CALLFB by CALL and NOP, FASTPCALL by NOP). The VM
    /// must load this and the converted module as the same function.
    fn rewritten_in_place(original: &[u8]) -> Vec<u8> {
        let module = parse(original).unwrap();
        let ops = catalogue();
        let mut bytes = original.to_vec();
        for proto in &module.prototypes {
            let mut pc = 0;
            while pc < proto.code.len() {
                let at = proto.code_offset + pc * 4;
                let meta = &ops[(proto.code[pc] & 0xff) as usize];
                match meta.name {
                    "CALLFB" => {
                        bytes[at] = opcode("CALL") as u8;
                        bytes[at + 4..at + 8].fill(0);
                    }
                    "FASTPCALL" => bytes[at..at + 4].fill(0),
                    _ => {}
                }
                pc += meta.words;
            }
        }
        bytes
    }

    /// Everything outside the instructions that must survive conversion byte
    /// for byte, read back with the parser: the header fields, type
    /// information, and the constants, children, line and debug information.
    fn assert_same_layout_fields(original: &[u8], classic: &[u8], what: &str) {
        let (a, b) = (parse(original).unwrap(), parse(classic).unwrap());
        assert_eq!(b.version, CLASSIC_VERSION, "{what}");
        assert_eq!((a.types, a.prototypes.len()), (b.types, b.prototypes.len()), "{what}");
        assert_eq!(original[1..a.header_end], classic[1..b.header_end], "{what}: strings");
        assert_eq!(original[a.main_offset..a.parsed], classic[b.main_offset..b.parsed], "{what}: main");
        assert_eq!(b.parsed, classic.len(), "{what}");
        for (index, (p, q)) in a.prototypes.iter().zip(&b.prototypes).enumerate() {
            let what = format!("{what} prototype {index}");
            let head = |bytes: &[u8], proto: &Proto| {
                let mut head = bytes[proto.start..proto.code_offset].to_vec();
                head[proto.flags_offset - proto.start] &= !INLINABLE;
                head
            };
            assert_eq!(head(original, p), head(classic, q), "{what}: header and types");
            assert_eq!(q.flags & INLINABLE, 0, "{what}");
            assert_eq!(p.code.len(), q.code.len(), "{what}");
            assert_eq!(p.children, q.children, "{what}");
            assert!(q.feedback.is_empty() && q.extension == 0, "{what}");
            let tail = |bytes: &[u8], proto: &Proto| {
                bytes[proto.code_offset + proto.code.len() * 4..proto.feedback_offset].to_vec()
            };
            if p.constants.iter().all(|c| c.tag != 11) {
                assert_eq!(tail(original, p), tail(classic, q), "{what}: constants and debug info");
            }
        }
    }

    #[cfg(feature = "rust-host")]
    fn vm_function_data(lua: &mlua::Lua, bytes: &[u8]) -> Vec<u8> {
        let function = lua
            .load(bytes)
            .set_name("=module")
            .set_mode(mlua::chunk::ChunkMode::Binary)
            .into_function()
            .unwrap();
        crate::rust_host::closures::raw_vm_debug::function_data(lua, &function).unwrap()
    }

    /// Converts, then proves the result against the VM: it loads, and what the
    /// VM holds for it (every prototype's parameters, constants, strings and
    /// instructions) equals what it holds for the original.
    #[cfg(feature = "rust-host")]
    fn assert_converts_exactly(lua: &mlua::Lua, original: &[u8], what: &str) -> Vec<u8> {
        let classic = to_classic(original).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert_eq!(classic[0], CLASSIC_VERSION, "{what}");
        assert_eq!(to_classic(&classic).unwrap(), classic, "{what}: already classic");
        assert_eq!(normalize(&classic, Some(1)).unwrap().bytes, classic, "{what}");
        for name in ["CALLFB", "FASTPCALL", "CMPPROTO"] {
            assert_eq!(opcode_count(&classic, name), 0, "{what}: {name} left");
        }
        assert_same_layout_fields(original, &classic, what);
        // No collection between the two loads: a collector pass retires the
        // keys of nil-valued entries in table constants (`{ field = nil }`),
        // and the description below would then depend on its timing.
        lua.gc_stop();
        let (expected, loaded) = (vm_function_data(lua, &rewritten_in_place(original)), vm_function_data(lua, &classic));
        lua.gc_restart();
        if expected != loaded {
            let at = expected.iter().zip(&loaded).position(|(a, b)| a != b).unwrap_or(expected.len().min(loaded.len()));
            let near = |data: &[u8]| format!("{:02x?}", &data[at.saturating_sub(12)..data.len().min(at + 12)]);
            let again = vm_function_data(lua, &rewritten_in_place(original)) == expected;
            panic!(
                "{what}: the VM loads a different function ({} and {} bytes, first difference at {at}: {} / {}; original loads the same twice: {again})",
                expected.len(), loaded.len(), near(&expected), near(&loaded)
            );
        }
        classic
    }

    /// Calls the function a fixture module returns and writes its results as
    /// text; a function is written as its source, line and name.
    #[cfg(feature = "rust-host")]
    fn run_fixture(lua: &mlua::Lua, bytes: &[u8]) -> String {
        let describe: mlua::Function = lua
            .load(
                r#"local module = ...
                local out = {}
                for index, value in module()() do
                    if type(value) == "function" then
                        local source, line, name = debug.info(value, "sln")
                        value = `function {source}:{line} {name}`
                    end
                    out[index] = `{typeof(value)} {tostring(value)}`
                end
                return table.concat(out, "\n")"#,
            )
            .into_function()
            .unwrap();
        let module = lua
            .load(bytes)
            .set_name("=module")
            .set_mode(mlua::chunk::ChunkMode::Binary)
            .into_function()
            .unwrap();
        describe.call(module).unwrap()
    }

    const V14_FIXTURES: [&str; 2] = ["calls", "values"];
    fn v14_fixture(name: &str, extension: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join(format!("tests/fixtures/luau-v14/{name}.{extension}"))
    }

    /// Rewrites tests/fixtures/luau-v14/*.luac from the sources next to them
    /// with the pinned compiler set up the way a current Roblox server
    /// compiles: version 14 with FASTPCALL, call feedback (CALLFB and
    /// feedback slots) and inlining costs. The flags are global to the
    /// process, so this only runs on request:
    /// `cargo test ... regenerate_v14_fixtures -- --ignored --test-threads=1`.
    #[cfg(feature = "rust-host")]
    #[test]
    #[ignore]
    fn regenerate_v14_fixtures() {
        const FLAGS: [&str; 5] = [
            "LuauCompileFastpcall",
            "LuauEmitCallFeedback",
            "LuauCompileRefactorFeedback",
            "LuauCompileCallFbRemap",
            "LuauBytecodeCostModel",
        ];
        for flag in FLAGS {
            mlua::Lua::set_fflag(flag, true).unwrap();
        }
        for name in V14_FIXTURES {
            let source = std::fs::read(v14_fixture(name, "luau")).unwrap();
            let bytes = mlua::chunk::Compiler::new()
                .set_optimization_level(1)
                .set_debug_level(1)
                .set_type_info_level(1)
                .compile(&source)
                .unwrap();
            assert_eq!(&bytes[..2], &[14, 3], "{name}");
            std::fs::write(v14_fixture(name, "luac"), bytes).unwrap();
        }
        for flag in FLAGS.iter().filter(|flag| **flag != "LuauCompileFastpcall") {
            mlua::Lua::set_fflag(flag, false).unwrap();
        }
    }

    /// The version 14 fixtures use everything the conversion rewrites. Each is
    /// converted, loaded next to its original and run: both must return the
    /// same values, error messages (with their line numbers) and function
    /// names and lines.
    #[cfg(feature = "rust-host")]
    #[test]
    fn version_14_fixtures_convert_and_run_the_same() {
        let lua = mlua::Lua::new();
        let mut seen = std::collections::BTreeMap::new();
        for name in V14_FIXTURES {
            let original = std::fs::read(v14_fixture(name, "luac")).unwrap();
            assert_eq!(&original[..2], &[14, 3], "{name}");
            let module = parse(&original).unwrap();
            for counted in ["CALLFB", "FASTPCALL"] {
                *seen.entry(counted).or_insert(0) += opcode_count(&original, counted);
            }
            *seen.entry("feedback slots").or_insert(0) +=
                module.prototypes.iter().map(|p| p.feedback.len()).sum::<usize>();
            *seen.entry("costs").or_insert(0) +=
                module.prototypes.iter().filter(|p| p.flags & INLINABLE != 0).count();
            let classic = assert_converts_exactly(&lua, &original, name);
            assert!(classic.len() < original.len(), "{name}");
            let expected = run_fixture(&lua, &original);
            assert!(expected.lines().count() > 15, "{name}: {expected}");
            assert_eq!(run_fixture(&lua, &classic), expected, "{name}");
        }
        for (what, count) in &seen {
            assert!(*count > 0, "the fixtures no longer contain {what}");
        }
        eprintln!("version 14 fixtures contain {seen:?}");
    }

    /// Roblox's own player scripts as a live server sent them (version 14 with
    /// call feedback, costs and a signature trailer; see the manifest). They
    /// convert, the VM loads the result as the same function, and the text
    /// tools look for is in it.
    #[cfg(feature = "rust-host")]
    #[test]
    fn roblox_version_14_scripts_convert_exactly() {
        use sha2::{Digest, Sha256};
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join("tests/fixtures/roblox-v14");
        let manifest: Value = serde_json::from_slice(&std::fs::read(root.join("manifest.json")).unwrap()).unwrap();
        let lua = mlua::Lua::new();
        let mut rewritten = 0;
        for entry in manifest["files"].as_array().unwrap() {
            let name = entry["name"].as_str().unwrap();
            let original = std::fs::read(root.join(entry["path"].as_str().unwrap())).unwrap();
            assert_eq!(format!("{:x}", Sha256::digest(&original)), entry["sha256"].as_str().unwrap(), "{name}");
            assert_eq!(&original[..2], &[14, 3], "{name}");
            let module = parse(&original).unwrap();
            assert_eq!(original.len() - module.parsed, 24, "{name}: signature trailer");
            assert!(module.prototypes.iter().any(|p| !p.feedback.is_empty()), "{name}");
            assert!(module.prototypes.iter().any(|p| p.flags & INLINABLE != 0), "{name}");
            rewritten += opcode_count(&original, "CALLFB") + opcode_count(&original, "FASTPCALL");
            let classic = assert_converts_exactly(&lua, &original, name);
            assert_eq!(&classic[..2], &[10, 3], "{name}");
            let text = match name {
                "RbxCharacterSounds" => "terminate",
                "AtomicBinding" => "_parsedManifest",
                _ => "Animation",
            };
            let found = |bytes: &[u8]| bytes.windows(text.len()).any(|w| w == text.as_bytes());
            assert!(found(&original) && found(&classic), "{name}: {text}");
        }
        assert!(rewritten > 100, "{rewritten} instructions rewritten");
    }

    /// Every program the pinned compiler produces from the sources in this
    /// repository (it emits version 14 once a VM exists) converts, and the VM
    /// loads the result as the same function.
    #[cfg(feature = "rust-host")]
    #[test]
    fn every_compiler_output_converts_to_classic_exactly() {
        use mlua::chunk::Compiler;
        let lua = mlua::Lua::new();
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().to_path_buf();
        let mut sources: Vec<(String, Vec<u8>)> = Vec::new();
        let mut stack = vec![
            root.join("vendor/roblox-player-scripts-745"),
            root.join("examples"),
            root.join("tests"),
        ];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "lua" || e == "luau") {
                    if let Ok(text) = std::fs::read(&path) {
                        sources.push((path.display().to_string(), text));
                    }
                }
            }
        }
        let many: String = (0..40_000).map(|i| format!("t.k{i} = 's{i}'\n")).collect();
        sources.push(("many-constants".into(), format!("local t = {{}}\n{many}return t").into_bytes()));
        let (mut checked, mut versions, mut rewritten) = (0, std::collections::BTreeMap::new(), 0);
        for (name, text) in &sources {
            for (optimize, debug, types) in [(0u8, 0u8, 0u8), (1, 1, 1), (2, 2, 2)] {
                let compiler = Compiler::new()
                    .set_optimization_level(optimize)
                    .set_debug_level(debug)
                    .set_type_info_level(types)
                    .set_vector_ctor("Vector3.new")
                    .set_vector_type("Vector3")
                    .set_userdata_types(["Instance", "CFrame", "Vector3"]);
                let Ok(plain) = compiler.compile(text) else { continue };
                if plain.first() == Some(&0) {
                    continue; // a compile error message, not bytecode
                }
                *versions.entry(plain[0]).or_insert(0) += 1;
                rewritten += opcode_count(&plain, "FASTPCALL");
                assert_converts_exactly(&lua, &plain, &format!("{name} O{optimize}g{debug}t{types}"));
                checked += 1;
            }
        }
        eprintln!("converted {checked} programs from {} sources; versions {versions:?}; {rewritten} FASTPCALL rewritten", sources.len());
        assert!(checked > 150, "corpus too small: {checked}");
        assert!(versions.keys().all(|v| *v > CLASSIC_VERSION), "{versions:?}");
        assert!(rewritten > 0, "no program used FASTPCALL");
    }

    /// One version 13 prototype (no strings), written out by hand.
    fn handmade(code: &[u32], constants: &[u8], constant_count: u8, flags: u8, types: &[u8], tail: &[u8]) -> Vec<u8> {
        let mut proto = vec![2, 0, 0, 1, flags, types.len() as u8];
        proto.extend_from_slice(types);
        proto.push(code.len() as u8);
        for word in code {
            proto.extend_from_slice(&word.to_le_bytes());
        }
        proto.push(constant_count);
        proto.extend_from_slice(constants);
        // No children, line 0, no name, no line info, no debug info.
        proto.extend_from_slice(&[0, 0, 0, 0, 0]);
        proto.extend_from_slice(tail);
        let mut module = vec![13, 3, 0, 0, 1, proto.len() as u8];
        module.extend(proto);
        module.push(0);
        module
    }

    #[test]
    fn conversion_fails_on_what_the_classic_format_cannot_express() {
        let ret = opcode("RETURN") | (1 << 16); // RETURN R0, no values
        let error = |module: &[u8]| to_classic(module).unwrap_err().0;
        // The plain module converts: feedback count and size prefix go.
        let plain = handmade(&[ret], &[], 0, 0, &[], &[0]);
        let classic = to_classic(&plain).unwrap();
        assert_eq!(classic, [vec![10, 3, 0, 0, 1], vec![2, 0, 0, 1, 0, 0, 1], ret.to_le_bytes().to_vec(), vec![0; 7]].concat());
        // An inlinable prototype's cost goes together with its flag.
        let costed = handmade(&[ret], &[], 0, INLINABLE | 2, &[], &[0, 0x85, 0x01]);
        let mut expected = classic.clone();
        expected[9] = 2;
        assert_eq!(to_classic(&costed).unwrap(), expected);
        // Call feedback: CALLFB R0 with slot 0 becomes CALL and NOP.
        let callfb = opcode("CALLFB") | (1 << 16) | (1 << 24);
        let call = opcode("CALL") | (1 << 16) | (1 << 24);
        let with_feedback = handmade(&[callfb, 0, ret], &[], 0, 0, &[], &[1, 0, 0]);
        assert_eq!(to_classic(&with_feedback).unwrap(), to_classic(&handmade(&[call, 0, ret], &[], 0, 0, &[], &[0])).unwrap());
        let sealed = handmade(&[callfb, u32::MAX, ret], &[], 0, 0, &[], &[0]);
        assert_eq!(to_classic(&sealed).unwrap(), to_classic(&with_feedback).unwrap());

        assert_eq!(error(&handmade(&[callfb, 1, ret], &[], 0, 0, &[], &[1, 0, 0])), "call-feedback-slot-out-of-range");
        assert_eq!(error(&handmade(&[callfb, 0, ret], &[], 0, 0, &[], &[1, 1, 0])), "feedback-slot-newer-than-classic");
        let cmpproto = opcode("CMPPROTO") | (1 << 16); // skips to RETURN
        assert_eq!(error(&handmade(&[cmpproto, 0, ret], &[], 0, 0, &[], &[0])), "runtime-prototype-check-in-stored-module");
        assert_eq!(error(&handmade(&[ret], &[], 0, 1 << 4, &[], &[0])), "prototype-flag-newer-than-classic");
        assert_eq!(error(&handmade(&[ret], &[], 0, 0, &[], &[0, 0xaa])), "classic-layout-has-no-prototype-extension");
        // Bytes after the main prototype index (a signature) are not module data.
        let signed = [plain.clone(), vec![0x5a; 24]].concat();
        assert_eq!(to_classic(&signed).unwrap(), classic);
        // Type information: no upvalues or locals, a function of no parameters
        // returning... then a local of type `class` (11), unknown before 11.
        assert!(to_classic(&handmade(&[ret], &[], 0, 0, &[2, 0, 1, 5, 0, 2 | 0x80, 0, 0, 0], &[0])).is_ok());
        assert!(to_classic(&handmade(&[ret], &[], 0, 0, &[2, 0, 1, 5, 0, 64, 0, 0, 0], &[0])).is_ok());
        assert_eq!(error(&handmade(&[ret], &[], 0, 0, &[2, 0, 1, 5, 0, 11, 0, 0, 0], &[0])), "type-information-newer-than-classic");
        assert_eq!(error(&handmade(&[ret], &[], 0, 0, &[2, 0, 1, 5, 0, 2, 0, 0], &[0])), "type-information-newer-than-classic");
        // Already classic modules are returned untouched, whatever they hold.
        assert_eq!(to_classic(TINY).unwrap(), TINY);
        assert!(to_classic(&[]).is_err());
    }

    /// A double vector constant converts only when nothing is lost, and then
    /// the VM builds the same vector from both modules.
    #[test]
    fn double_vector_constants_convert_only_when_exact() {
        let code = [opcode("LOADK"), opcode("RETURN") | (2 << 16)]; // return K0
        let vector = |parts: [f64; 4]| {
            let mut constant = vec![11];
            for part in parts {
                constant.extend_from_slice(&part.to_le_bytes());
            }
            handmade(&code, &constant, 1, 0, &[], &[0])
        };
        let exact = vector([1.5, -2.0, 0.25, 0.0]);
        let classic = to_classic(&exact).unwrap();
        let mut floats = vec![7];
        for part in [1.5f32, -2.0, 0.25, 0.0] {
            floats.extend_from_slice(&part.to_le_bytes());
        }
        let converted = parse(&classic).unwrap();
        let at = converted.prototypes[0].constants[0].offset;
        assert_eq!(classic[at..at + 17], floats);
        assert_eq!(classic.len(), exact.len() - 16 - 2);
        for inexact in [[0.1, 0.0, 0.0, 0.0], [0.0, 1e300, 0.0, 0.0], [0.0, 0.0, 0.0, f64::MIN_POSITIVE]] {
            assert_eq!(to_classic(&vector(inexact)).unwrap_err().0, "double-vector-not-exact-as-float");
        }
        #[cfg(feature = "rust-host")]
        {
            let lua = mlua::Lua::new();
            assert!(vm_function_data(&lua, &exact) == vm_function_data(&lua, &classic));
            let run = |bytes: &[u8]| -> mlua::Vector {
                lua.load(bytes).set_mode(mlua::chunk::ChunkMode::Binary).eval().unwrap()
            };
            assert_eq!(run(&exact), run(&classic));
            assert_eq!((run(&classic).x(), run(&classic).y(), run(&classic).z()), (1.5, -2.0, 0.25));
        }
    }

    /// The proof over real scripts. Point ROVE_BYTECODE_CORPUS at a folder of
    /// pack files (records of <u32 name length><name><u32 length><bytes>, as
    /// a script writes them from `getscriptbytecode(script, true)`); every
    /// module in them is converted and checked against the VM. Prints how
    /// many converted and why the others did not. Skipped without the folder.
    #[cfg(feature = "rust-host")]
    #[test]
    fn real_script_corpus_converts_to_classic_exactly() {
        let Some(folder) = std::env::var_os("ROVE_BYTECODE_CORPUS") else {
            eprintln!("ROVE_BYTECODE_CORPUS is not set; skipping");
            return;
        };
        let lua = mlua::Lua::new();
        let mut files: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|e| e == "bin"))
            .collect();
        files.sort();
        let (mut total, mut converted, mut classic_already, mut bytes_in, mut bytes_out) = (0, 0, 0, 0usize, 0usize);
        let mut versions = std::collections::BTreeMap::<u8, usize>::new();
        let mut features = std::collections::BTreeMap::<&str, usize>::new();
        let mut refused = std::collections::BTreeMap::<&str, Vec<String>>::new();
        for file in &files {
            let pack = std::fs::read(file).unwrap();
            let mut at = 0;
            let mut field = |at: &mut usize| {
                let length = u32::from_le_bytes(pack[*at..*at + 4].try_into().unwrap()) as usize;
                *at += 4 + length;
                &pack[*at - length..*at]
            };
            while at < pack.len() {
                let name = String::from_utf8_lossy(field(&mut at)).into_owned();
                let original = field(&mut at);
                total += 1;
                *versions.entry(original[0]).or_insert(0) += 1;
                assert_eq!(normalize(original, Some(1)).unwrap().bytes, original, "{name}: not plain opcodes");
                if original[0] <= CLASSIC_VERSION {
                    classic_already += 1;
                    assert_eq!(to_classic(original).unwrap(), original, "{name}");
                    continue;
                }
                let module = parse(original).unwrap();
                for counted in ["CALLFB", "FASTPCALL", "CMPPROTO"] {
                    *features.entry(counted).or_insert(0) += usize::from(opcode_count(original, counted) > 0);
                }
                let any = |test: &dyn Fn(&Proto) -> bool| usize::from(module.prototypes.iter().any(test));
                *features.entry("feedback slots").or_insert(0) += any(&|p| !p.feedback.is_empty());
                *features.entry("inlining cost").or_insert(0) += any(&|p| p.flags & INLINABLE != 0);
                *features.entry("double vector").or_insert(0) += any(&|p| p.constants.iter().any(|c| c.tag == 11));
                *features.entry("type information").or_insert(0) += any(&|p| p.type_info.1 > 0);
                let trailer = original.len() - module.parsed;
                *features.entry("24-byte signature trailer").or_insert(0) += usize::from(trailer == 24);
                *features.entry("other trailer").or_insert(0) += usize::from(trailer != 0 && trailer != 24);
                match to_classic(original) {
                    Ok(_) => {
                        let classic = assert_converts_exactly(&lua, original, &name);
                        converted += 1;
                        bytes_in += original.len();
                        bytes_out += classic.len();
                    }
                    Err(error) => refused.entry(error.0).or_default().push(name),
                }
            }
        }
        eprintln!("corpus: {total} modules in {} files; versions {versions:?}", files.len());
        eprintln!("already classic: {classic_already}; converted and verified in the VM: {converted} ({bytes_in} -> {bytes_out} bytes)");
        eprintln!("modules using each newer feature: {features:?}");
        for (reason, names) in &refused {
            eprintln!("refused, {reason}: {} modules, e.g. {:?}", names.len(), &names[..names.len().min(3)]);
        }
        assert!(total > 0, "no modules in {folder:?}");
    }

    #[test]
    fn varint_overflow_is_rejected() {
        for (bits, data) in [(32, vec![255; 5]), (64, vec![255; 10])] {
            let mut reader = Reader {
                data: &data,
                at: 0,
                end: data.len(),
            };
            assert!(reader.var(bits).is_err());
        }
    }
}
