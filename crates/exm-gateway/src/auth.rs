//! 管理接口共用的密钥比较。是否允许未配置密钥由各入口单独决定。
use hmac::digest::CtOutput;
use sha2::{Digest, Sha256};

pub(crate) fn constant_time_eq(supplied: &str, expected: &str) -> bool {
    // 固定长度摘要由 RustCrypto 做常量时间比较，不按匹配前缀提前返回。
    let digest = |value: &str| CtOutput::<Sha256>::new(Sha256::digest(value.as_bytes()));
    digest(supplied) == digest(expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_the_whole_key_without_trimming_or_normalizing_it() {
        for key in ["", "key", "临时夹具🔒", " key ", "a\0b"] {
            assert!(constant_time_eq(key, key));
        }
        for (a, b) in [
            ("", "key"),
            ("key", "key "),
            ("a\0b", "a"),
            ("prefix-one", "prefix-two"),
            ("é", "e\u{301}"),
        ] {
            assert!(!constant_time_eq(a, b));
            assert!(!constant_time_eq(b, a));
        }
    }
}
