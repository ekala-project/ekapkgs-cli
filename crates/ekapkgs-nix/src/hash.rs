//! Parsing of the hash encodings nix uses in narinfos and `path-info` JSON.
//!
//! Nix accepts the same digest in several forms, and real-world narinfos mix
//! them:
//!
//! - `sha256:<nix32>` — what `nix copy` writes to binary caches
//! - `sha256:<hex>` — accepted by nix, written by our own placeholder narinfos
//! - `sha256:<base64>`
//! - `sha256-<base64>` — SRI, used by `nix path-info --json`
//!
//! Encodings are told apart by length, as nix does.

/// Nix base32 alphabet (omits `e`, `o`, `t`, `u`).
pub const NIX32_ALPHABET: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// A parsed hash: the algorithm name and the raw digest bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NixHash {
    pub algo: String,
    pub digest: Vec<u8>,
}

/// Digest size in bytes for the algorithms nix supports.
fn digest_size(algo: &str) -> Option<usize> {
    match algo {
        "md5" => Some(16),
        "sha1" => Some(20),
        "sha256" => Some(32),
        "sha512" => Some(64),
        _ => None,
    }
}

/// Length of the nix32 encoding of `size` bytes.
pub fn nix32_len(size: usize) -> usize {
    (size * 8 - 1) / 5 + 1
}

/// Parse a hash in any of the forms listed in the module docs.
///
/// Returns `None` for unknown algorithms or digests that don't decode to the
/// algorithm's size.
pub fn parse(hash: &str) -> Option<NixHash> {
    let (algo, digest, is_sri) = if let Some((algo, digest)) = hash.split_once(':') {
        (algo, digest, false)
    } else if let Some((algo, digest)) = hash.split_once('-') {
        (algo, digest, true)
    } else {
        return None;
    };
    let size = digest_size(algo)?;

    let bytes = if is_sri || digest.len() == size.div_ceil(3) * 4 {
        data_encoding::BASE64.decode(digest.as_bytes()).ok()?
    } else if digest.len() == size * 2 {
        data_encoding::HEXLOWER_PERMISSIVE
            .decode(digest.as_bytes())
            .ok()?
    } else if digest.len() == nix32_len(size) {
        nix32_decode(digest, size)?
    } else {
        return None;
    };

    (bytes.len() == size).then(|| NixHash {
        algo: algo.to_owned(),
        digest: bytes,
    })
}

/// Encode bytes in nix base32, which reads the input from its last bit.
pub fn nix32_encode(bytes: &[u8]) -> String {
    (0..nix32_len(bytes.len()))
        .rev()
        .map(|n| {
            let b = n * 5;
            let (i, j) = (b / 8, b % 8);
            let lo = bytes[i] >> j;
            let hi = bytes
                .get(i + 1)
                .map_or(0, |&next| next.checked_shl((8 - j) as u32).unwrap_or(0));
            NIX32_ALPHABET[((lo | hi) & 0x1f) as usize] as char
        })
        .collect()
}

/// Decode a nix base32 string into `size` bytes.
///
/// Returns `None` on a wrong length, a character outside the alphabet, or
/// bits set beyond `size` bytes (as nix rejects).
pub fn nix32_decode(s: &str, size: usize) -> Option<Vec<u8>> {
    if s.len() != nix32_len(size) {
        return None;
    }
    let mut out = vec![0u8; size];
    for (n, c) in s.bytes().rev().enumerate() {
        let digit = NIX32_ALPHABET.iter().position(|&a| a == c)? as u16;
        let b = n * 5;
        let (i, j) = (b / 8, b % 8);
        let v = digit << j;
        out[i] |= v as u8;
        let carry = (v >> 8) as u8;
        match out.get_mut(i + 1) {
            Some(next) => *next |= carry,
            None if carry != 0 => return None,
            None => {},
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    // `nix hash convert --hash-algo sha256 --to nix32
    // sha256-Kfq38z2JwPPa59Si5B/CZOEl8BQo5TtA6ZQRFaSn9Dw=`
    const SRI: &str = "sha256-Kfq38z2JwPPa59Si5B/CZOEl8BQo5TtA6ZQRFaSn9Dw=";
    const NIX32: &str = "sha256:0g7llyj1a4clx503pr982kq2bqb4q8gy98nlwzdg7h497prvgyi9";
    const HEX: &str = "sha256:29fab7f33d89c0f3dae7d4a2e41fc264e125f01428e53b40e9941115a4a7f43c";

    fn digest() -> Vec<u8> {
        data_encoding::HEXLOWER
            .decode(HEX.strip_prefix("sha256:").unwrap().as_bytes())
            .unwrap()
    }

    #[test]
    fn parses_every_encoding_to_the_same_digest() {
        for s in [
            SRI,
            NIX32,
            HEX,
            "sha256:Kfq38z2JwPPa59Si5B/CZOEl8BQo5TtA6ZQRFaSn9Dw=",
        ] {
            let h = parse(s).unwrap_or_else(|| panic!("failed to parse {s}"));
            assert_eq!(h.algo, "sha256");
            assert_eq!(h.digest, digest(), "{s}");
        }
    }

    #[test]
    fn nix32_round_trips() {
        let d = digest();
        let enc = nix32_encode(&d);
        assert_eq!(format!("sha256:{enc}"), NIX32);
        assert_eq!(nix32_decode(&enc, 32).unwrap(), d);
    }

    #[test]
    fn rejects_bad_input() {
        assert_eq!(parse("blake3:abc"), None);
        assert_eq!(parse("sha256:tooshort"), None);
        assert_eq!(parse("no-separator-here"), None);
        // `e` is not in the nix32 alphabet.
        assert_eq!(
            parse("sha256:0g7llyj1a4clx503pr982kq2bqb4q8gy98nlwzdg7h497prvgyie"),
            None
        );
        // Leading digit sets bits beyond 32 bytes.
        assert_eq!(
            parse("sha256:zg7llyj1a4clx503pr982kq2bqb4q8gy98nlwzdg7h497prvgyi9"),
            None
        );
    }
}
