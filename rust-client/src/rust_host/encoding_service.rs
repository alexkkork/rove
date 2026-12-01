//! `EncodingService`: Base64, Zstandard and hashes over buffers, on the codecs the engine
//! already has. Every method takes and returns `buffer` values, as in Roblox.
use super::{
    enums,
    world::{self, WorldRef},
};
use mlua::{Lua, MultiValue, Value};

const BASE64_ENCODE: u32 = 0;
const BASE64_DECODE: u32 = 1;
const ZSTD_COMPRESS: u32 = 2;
const ZSTD_SIZE: u32 = 4;
const ZSTD_DECOMPRESS: u32 = 5;
const HASH: u32 = 6;

fn error(message: impl Into<String>) -> mlua::Error {
    mlua::Error::RuntimeError(message.into())
}

fn codec(operation: u32, input: &[u8], parameter: i32, method: &str) -> mlua::Result<Vec<u8>> {
    let mut output = std::ptr::null_mut();
    let mut length = 0usize;
    // SAFETY: `input` is readable for its length for this synchronous call and both
    // output slots are writable. A result is allocated only on status 0 and is handed
    // back to `release` once, after it has been copied.
    let status = unsafe {
        crate::codecs::apply(
            operation,
            input.as_ptr(),
            input.len(),
            &mut output,
            &mut length,
            parameter,
        )
    };
    if status != 0 {
        return Err(error(match status {
            2 => format!("{method}: the input is not valid for this operation"),
            3 => format!("{method}: Zstandard is not available on this machine"),
            _ => format!("{method}: the input is too large"),
        }));
    }
    // SAFETY: status 0 means `output` addresses `length` initialised bytes.
    let bytes = unsafe { std::slice::from_raw_parts(output, length).to_vec() };
    unsafe { crate::codecs::release(output, length) };
    Ok(bytes)
}

fn buffer_argument(value: Option<&Value>, method: &str) -> mlua::Result<Vec<u8>> {
    match value {
        Some(Value::Buffer(buffer)) => Ok(buffer.to_vec()),
        _ => Err(error(format!("{method} expects a buffer"))),
    }
}

fn enum_argument(value: Option<&Value>, kind: &str, method: &str) -> mlua::Result<i32> {
    match value {
        Some(Value::UserData(item)) if enums::enum_item_matches(item, kind).unwrap_or(false) => {
            enums::enum_item_value(item)
        }
        _ => Err(error(format!("{method} expects Enum.{kind}"))),
    }
}

fn integer_argument(value: Option<&Value>) -> Option<i64> {
    match value {
        Some(Value::Integer(number)) => Some(*number),
        Some(Value::Number(number)) if number.is_finite() => Some(*number as i64),
        _ => None,
    }
}

fn call(
    lua: &Lua,
    ctx: &WorldRef,
    id: &str,
    method: &'static str,
    args: MultiValue,
) -> mlua::Result<MultiValue> {
    {
        let world = ctx.borrow();
        if world.nodes.class_name(id) != Some("EncodingService") || !world.nodes.is_live(id) {
            return Err(error(format!("{method} requires EncodingService")));
        }
    }
    let args: Vec<Value> = args.into_iter().collect();
    let value = match method {
        "Base64Encode" => {
            let input = buffer_argument(args.first(), method)?;
            Value::Buffer(lua.create_buffer(codec(BASE64_ENCODE, &input, 0, method)?)?)
        }
        "Base64Decode" => {
            let input = buffer_argument(args.first(), method)?;
            Value::Buffer(lua.create_buffer(codec(BASE64_DECODE, &input, 0, method)?)?)
        }
        "CompressBuffer" => {
            let input = buffer_argument(args.first(), method)?;
            enum_argument(args.get(1), "CompressionAlgorithm", method)?;
            // Zstandard's levels; Roblox's default is 1.
            let level = integer_argument(args.get(2)).unwrap_or(1);
            if !(-7..=22).contains(&level) {
                return Err(error("CompressBuffer: the compression level must be from -7 to 22"));
            }
            Value::Buffer(lua.create_buffer(codec(ZSTD_COMPRESS, &input, level as i32, method)?)?)
        }
        "DecompressBuffer" => {
            let input = buffer_argument(args.first(), method)?;
            enum_argument(args.get(1), "CompressionAlgorithm", method)?;
            Value::Buffer(lua.create_buffer(codec(ZSTD_DECOMPRESS, &input, 0, method)?)?)
        }
        "GetDecompressedBufferSize" => {
            let input = buffer_argument(args.first(), method)?;
            enum_argument(args.get(1), "CompressionAlgorithm", method)?;
            let size = codec(ZSTD_SIZE, &input, 0, method)?;
            let size: [u8; 4] = size
                .try_into()
                .map_err(|_| error("GetDecompressedBufferSize: unexpected size"))?;
            Value::Integer(i64::from(u32::from_le_bytes(size)))
        }
        "ComputeBufferHash" => {
            let input = buffer_argument(args.first(), method)?;
            let algorithm = enum_argument(args.get(1), "HashAlgorithm", method)?;
            Value::Buffer(lua.create_buffer(codec(HASH, &input, algorithm, method)?)?)
        }
        "ComputeStringHash" => {
            let Some(Value::String(input)) = args.first() else {
                return Err(error("ComputeStringHash expects a string"));
            };
            let algorithm = enum_argument(args.get(1), "HashAlgorithm", method)?;
            let digest = codec(HASH, input.as_bytes().as_ref(), algorithm, method)?;
            Value::String(lua.create_string(digest)?)
        }
        _ => return Err(error(format!("{method} is not an EncodingService method"))),
    };
    Ok(MultiValue::from_vec(vec![value]))
}

macro_rules! method {
    ($name:ident, $method:literal) => {
        fn $name(lua: &Lua, ctx: &WorldRef, id: &str, args: MultiValue) -> mlua::Result<MultiValue> {
            call(lua, ctx, id, $method, args)
        }
    };
}
method!(base64_encode, "Base64Encode");
method!(base64_decode, "Base64Decode");
method!(compress_buffer, "CompressBuffer");
method!(decompress_buffer, "DecompressBuffer");
method!(decompressed_size, "GetDecompressedBufferSize");
method!(buffer_hash, "ComputeBufferHash");
method!(string_hash, "ComputeStringHash");

pub(super) fn install(ctx: &WorldRef) {
    for (name, method) in [
        ("Base64Encode", base64_encode as world::Method),
        ("Base64Decode", base64_decode),
        ("CompressBuffer", compress_buffer),
        ("DecompressBuffer", decompress_buffer),
        ("GetDecompressedBufferSize", decompressed_size),
        ("ComputeBufferHash", buffer_hash),
        ("ComputeStringHash", string_hash),
    ] {
        world::register_method(ctx, "EncodingService", name, method);
    }
}
