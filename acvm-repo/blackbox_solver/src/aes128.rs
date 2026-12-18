use crate::BlackBoxResolutionError;
use acir::BlackBoxFunc;
use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>; // cSpell:disable-line
type Aes256CbcEnc = cbc::Encryptor<aes::Aes256>; // cSpell:disable-line

pub fn aes128_encrypt(
    inputs: &[u8],
    iv: [u8; 16],
    key: [u8; 16],
) -> Result<Vec<u8>, BlackBoxResolutionError> {
    cbc_encrypt(BlackBoxFunc::AES128Encrypt, inputs, Aes128CbcEnc::new(&key.into(), &iv.into()))
}

pub fn aes256_encrypt(
    inputs: &[u8],
    iv: [u8; 16],
    key: [u8; 32],
) -> Result<Vec<u8>, BlackBoxResolutionError> {
    cbc_encrypt(BlackBoxFunc::AES256Encrypt, inputs, Aes256CbcEnc::new(&key.into(), &iv.into()))
}

fn cbc_encrypt(
    func: BlackBoxFunc,
    inputs: &[u8],
    cipher: impl BlockModeEncrypt,
) -> Result<Vec<u8>, BlackBoxResolutionError> {
    if !inputs.len().is_multiple_of(16) {
        return Err(BlackBoxResolutionError::Failed(
            func,
            "input length must be a multiple of 16".to_string(),
        ));
    }

    let mut buffer = inputs.to_vec();
    // This blackbox does not apply padding; callers must pad inputs in Noir before calling.
    // The expect cannot fail because we verify block-alignment above.
    cipher
        .encrypt_padded::<NoPadding>(&mut buffer, inputs.len())
        .expect("input length is block-aligned");

    Ok(buffer)
}
