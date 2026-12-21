/// Given a plaintext as an array of bytes, returns the corresponding aes256 ciphertext (CBC mode). Input padding is performed using PKCS#7, so that the output length is `input.len() + (16 - input.len() % 16)`.
///
/// An input whose length is already a multiple of 16 gets a full extra block of padding. The
/// function only encrypts: it does not authenticate the ciphertext, and the caller is responsible
/// for choosing a fresh, unpredictable `iv` for each encryption with the same `key`.
///
/// Example:
///
/// ```noir
/// let input = "hello, world".as_bytes();
/// let iv = "0000000000000000".as_bytes();
/// let key = "00000000000000000000000000000000".as_bytes();
///
/// let ciphertext = std::aes256::aes256_encrypt(input, iv, key);
/// assert_eq(
///     ciphertext,
///     [124, 105, 158, 243, 78, 9, 151, 40, 216, 197, 228, 38, 87, 14, 164, 18],
/// );
/// ```
// docs:start:aes256
pub fn aes256_encrypt<let N: u32>(
    input: [u8; N],
    iv: [u8; 16],
    key: [u8; 32],
) -> [u8; N + 16 - N % 16] {
    let padding_length = (16 - N % 16) as u8;
    let mut padded_input: [u8; N + 16 - N % 16] = [0; N + 16 - N % 16];
    for i in 0..N {
        padded_input[i] = input[i];
    }
    for i in N..N + 16 - N % 16 {
        padded_input[i] = padding_length;
    }
    let output = aes256_encrypt_padded_input(padded_input, iv, key);
    output
}

#[foreign(aes256_encrypt)]
fn aes256_encrypt_padded_input<let N: u32>(input: [u8; N], iv: [u8; 16], key: [u8; 32]) -> [u8; N] {}

// docs:end:aes256

mod tests {
    use super::aes256_encrypt;

    #[test]
    fn encrypt() {
        let input = "hello world!".as_bytes();
        let iv = "0000000000000000".as_bytes();
        let key = "00000000000000000000000000000000".as_bytes();
        let output = [1, 79, 252, 182, 202, 36, 70, 68, 95, 5, 82, 54, 94, 224, 252, 208];
        assert_eq(aes256_encrypt(input, iv, key), output);
    }

    // NIST SP 800-38A F.2.5, first block. A block-aligned input gets a full block of padding.
    #[test]
    fn encrypt_nist_block() {
        let input = [
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a,
        ];
        let iv = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
        let key = [
            0x60, 0x3d, 0xeb, 0x10, 0x15, 0xca, 0x71, 0xbe, 0x2b, 0x73, 0xae, 0xf0, 0x85, 0x7d,
            0x77, 0x81, 0x1f, 0x35, 0x2c, 0x07, 0x3b, 0x61, 0x08, 0xd7, 0x2d, 0x98, 0x10, 0xa3,
            0x09, 0x14, 0xdf, 0xf4,
        ];
        let output = [
            0xf5, 0x8c, 0x4c, 0x04, 0xd6, 0xe5, 0xf1, 0xba, 0x77, 0x9e, 0xab, 0xfb, 0x5f, 0x7b,
            0xfb, 0xd6, 0x48, 0x5a, 0x5c, 0x81, 0x51, 0x9c, 0xf3, 0x78, 0xfa, 0x36, 0xd4, 0x2b,
            0x85, 0x47, 0xed, 0xc0,
        ];
        assert_eq(aes256_encrypt(input, iv, key), output);
    }
}
