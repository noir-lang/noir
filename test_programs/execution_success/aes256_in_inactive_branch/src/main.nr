// The AES-256 opcode has no predicate, so it is constrained even though its branch is not taken. The circuit must still
// be satisfiable when `ciphertext` is wrong.
fn main(enabled: bool, plaintext: [u8; 20], iv: [u8; 16], key: [u8; 32], ciphertext: pub [u8; 32]) {
    if enabled {
        assert_eq(std::aes256::aes256_encrypt(plaintext, iv, key), ciphertext);
    }
}
