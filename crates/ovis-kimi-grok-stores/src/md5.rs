//! MD5 digest helper backed by the `md-5` crate.
//!
//! Used exclusively by Kimi's `user-history/<md5(cwd)>.jsonl` filename derivation,
//! matching Node/Bun `createHash("md5").update(cwd, "utf8").digest("hex")`.

use md5::{Digest, Md5};

/// Computes the lowercase 32-character hexadecimal MD5 digest of `input`.
#[must_use]
pub(crate) fn md5_hex(input: &[u8]) -> String {
    let digest = Md5::digest(input);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for &b in &digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::md5_hex;

    #[test]
    fn rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(md5_hex(b"/work"), "1e0bb3bee2d09d2e4ad3523530d3b40c");
    }
}
