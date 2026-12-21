// Encrypts the four NIST SP 800-38A F.2.5 (CBC-AES256) blocks, plus the PKCS#7 padding block that the stdlib appends, so
// that each block after the first is chained from the previous ciphertext block.
fn main(plaintext: [u8; 64], iv: [u8; 16], key: [u8; 32], ciphertext: pub [u8; 80]) {
    assert_eq(std::aes256::aes256_encrypt(plaintext, iv, key), ciphertext);
}
