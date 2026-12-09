//! 稳定、非加密的指纹。
//!
//! 用途是检测计划内容是否被意外改动，以及避免在 SQLite 中保存一次性 token
//! 明文。真正的权限边界是 GUI 审批和 token 本身，不依赖这里的抗碰撞性。

/// FNV-1a 64 位哈希，输出 16 位十六进制。
pub fn fingerprint(value: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_known_fnv1a_vector() {
        assert_eq!(fingerprint("hello"), "a430d84680aabd0b");
    }

    #[test]
    fn changes_with_input() {
        assert_ne!(fingerprint("a"), fingerprint("b"));
    }
}
