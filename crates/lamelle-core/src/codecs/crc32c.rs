//! CRC-32C (Castagnoli), the checksum of Zarr chunks and shard indexes: eight bytes a step, from
//! tables made at compile time.

/// The polynomial of CRC-32C, its bits reversed.
const POLYNOMIAL: u32 = 0x82f6_3b78;

/// `TABLES[k][b]`: the checksum of the byte `b` followed by `k` zero bytes.
static TABLES: [[u32; 256]; 8] = tables();

#[allow(
    clippy::cast_possible_truncation,
    reason = "indexes below 256, made at compile time"
)]
const fn tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut b = 0;
    while b < 256 {
        let mut crc = b as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                crc >> 1 ^ POLYNOMIAL
            } else {
                crc >> 1
            };
            bit += 1;
        }
        t[0][b] = crc;
        b += 1;
    }
    let mut k = 1;
    while k < 8 {
        let mut b = 0;
        while b < 256 {
            let before = t[k - 1][b];
            t[k][b] = before >> 8 ^ t[0][(before & 0xff) as usize];
            b += 1;
        }
        k += 1;
    }
    t
}

/// The CRC-32C of `data`.
pub(crate) fn crc32c(data: &[u8]) -> u32 {
    let at = |k: usize, b: u8| TABLES[k][usize::from(b)];
    let (words, rest) = data.as_chunks::<8>();
    let crc = words.iter().fold(!0u32, |crc, w| {
        let [a, b, c, d] = (u32::from_le_bytes([w[0], w[1], w[2], w[3]]) ^ crc).to_le_bytes();
        at(7, a)
            ^ at(6, b)
            ^ at(5, c)
            ^ at(4, d)
            ^ at(3, w[4])
            ^ at(2, w[5])
            ^ at(1, w[6])
            ^ at(0, w[7])
    });
    let crc = rest.iter().fold(crc, |crc, &b| {
        let [low, ..] = crc.to_le_bytes();
        crc >> 8 ^ at(0, low ^ b)
    });
    !crc
}

/// `data` without the checksum of its last 4 bytes (little-endian), which must be that of the
/// bytes before it; `None` when it is not, or is not there.
pub(crate) fn verified(data: &[u8]) -> Option<&[u8]> {
    let (body, sum) = data.split_last_chunk::<4>()?;
    (crc32c(body) == u32::from_le_bytes(*sum)).then_some(body)
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    /// The examples of RFC 3720 (B.4) and the check value of the polynomial.
    #[rstest]
    #[case::empty(&[], 0)]
    #[case::check(b"123456789", 0xe306_9283)]
    #[case::zeros(&[0; 32], 0x8a91_36aa)]
    #[case::ones(&[0xff; 32], 0x62a8_ab43)]
    fn known_checksums(#[case] data: &[u8], #[case] want: u32) {
        assert_eq!(crc32c(data), want);
    }

    #[test]
    fn a_checksum_is_verified_and_dropped() {
        let mut data = b"0123456789abc".to_vec();
        data.extend_from_slice(&crc32c(&data).to_le_bytes());
        assert_eq!(verified(&data), Some(&b"0123456789abc"[..]));
        data[3] ^= 1;
        assert_eq!(verified(&data), None);
        assert_eq!(verified(&data[..3]), None);
        // the checksum of no bytes
        assert_eq!(verified(&[0; 4]), Some(&[][..]));
    }
}
