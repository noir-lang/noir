// Both AES opcodes in one circuit: they share the same lookup tables but have different key schedules and round counts.
fn main(
    plaintext: [u8; 20],
    iv: [u8; 16],
    key_128: [u8; 16],
    key_256: [u8; 32],
    ciphertext_128: pub [u8; 32],
    ciphertext_256: pub [u8; 32],
) {
    assert_eq(std::aes128::aes128_encrypt(plaintext, iv, key_128), ciphertext_128);
    assert_eq(std::aes256::aes256_encrypt(plaintext, iv, key_256), ciphertext_256);
}
