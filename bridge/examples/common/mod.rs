use everything_mac_native_prototype::{Buffer, cn_buffer_free};
use serde_json::Value;

/// Decodes a UTF-8 JSON reply buffer and always frees it, even on parse failure.
pub fn reply(buffer: Buffer) -> Value {
    let parsed =
        serde_json::from_slice(unsafe { std::slice::from_raw_parts(buffer.data, buffer.len) });
    unsafe { cn_buffer_free(buffer) };
    parsed.expect("decode bridge JSON reply")
}
