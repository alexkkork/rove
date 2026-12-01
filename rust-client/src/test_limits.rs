#![allow(dead_code)]
pub fn large() -> bool {
    std::env::var("RCR_LUAU_LARGE_TEST").as_deref() == Ok("1")
}
pub fn source(normal: usize) -> usize {
    normal
}
pub fn time_ms() -> u32 {
    if large() {
        30000
    } else {
        2000
    }
}
pub fn memory_mb() -> u32 {
    512
}
pub fn codec(operation: u32) -> usize {
    if operation == 100 {
        return 1024 * 1024;
    } // bounded Base64 decompiler request
    if operation == 2 {
        // Zstandard compression of a whole chunk of a saved place. A workspace file holds
        // at most 100 MiB, so nothing a script can keep is larger than this.
        return 128 * 1024 * 1024;
    }
    if matches!(operation, 0 | 1 | 3 | 4 | 5 | 6 | 7) {
        // Base64 HTTP bodies, and decompression and hashing of a whole file.
        32 * 1024 * 1024
    } else {
        256 * 1024
    }
}
