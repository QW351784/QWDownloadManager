//! 逐行移植自 JDownloader 2 `src/jd/crypt/JDCrypt.java`：
//! AES/CBC/PKCS5Padding 加解密（16 字节 key/iv），解密失败时回退 AES/CBC/NoPadding，
//! 以及 UTF-8 字符串解密封装。Base64 编解码由调用方使用标准 RFC 4648 实现。
//! 上游 Copyright (C) 2008 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use aes::cipher::block_padding::{NoPadding, Pkcs7};
use aes::cipher::{BlockModeDecrypt, BlockModeEncrypt, KeyIvInit};
use base64::Engine as _;

type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;

/// 对应 `DownloadLinkStorable.KEY`：`{0,1,2,...,15}`。
pub const JD_CRYPT_KEY: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

/// 对应 `DownloadLinkStorable.CRYPTED` 前缀。
pub const CRYPTED_PREFIX: &str = "CRYPTED:";

/// 对应 `JDCrypt.encrypt(String, byte[])`：iv 与 key 相同。
pub fn encrypt(string: &str, key: &[u8; 16]) -> Option<Vec<u8>> {
    encrypt_with_iv(string, key, key)
}

/// 对应 `JDCrypt.encrypt(String, byte[], byte[])`：AES/CBC/PKCS5Padding，UTF-8 明文。
pub fn encrypt_with_iv(string: &str, key: &[u8; 16], iv: &[u8; 16]) -> Option<Vec<u8>> {
    let plain = string.as_bytes();
    let mut buffer = plain.to_vec();
    let needed = buffer.len() + 16 - (buffer.len() % 16);
    buffer.resize(needed, 0);
    let length = Aes128CbcEnc::new(key.into(), iv.into())
        .encrypt_padded::<Pkcs7>(&mut buffer, plain.len())
        .ok()?
        .len();
    buffer.truncate(length);
    Some(buffer)
}

/// 对应 `JDCrypt.decrypt(byte[], byte[], byte[])`：先 AES/CBC/PKCS5Padding，
/// 失败后回退 AES/CBC/NoPadding（不校验/不去除 padding，直接返回全部明文块）。
pub fn decrypt_with_iv(bytes: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Option<Vec<u8>> {
    if bytes.is_empty() {
        // Java Cipher.doFinal(empty) 在 PKCS5 下报错，回退 NoPadding 返回空数组。
        return Some(Vec::new());
    }
    if bytes.len() % 16 != 0 {
        return None;
    }
    let mut buffer = bytes.to_vec();
    if let Ok(plain) = Aes128CbcDec::new(key.into(), iv.into()).decrypt_padded::<Pkcs7>(&mut buffer)
    {
        return Some(plain.to_vec());
    }
    let mut buffer = bytes.to_vec();
    let plain = Aes128CbcDec::new(key.into(), iv.into())
        .decrypt_padded::<NoPadding>(&mut buffer)
        .ok()?;
    Some(plain.to_vec())
}

/// 对应 `JDCrypt.decrypt(byte[], byte[])`：iv 与 key 相同。
pub fn decrypt_with_key(bytes: &[u8], key: &[u8; 16]) -> Option<Vec<u8>> {
    decrypt_with_iv(bytes, key, key)
}

/// 对应 `JDCrypt.decrypt(byte[], byte[])` 的 `new String(ret, UTF-8)` 字符串版本。
pub fn decrypt_string(bytes: &[u8], key: &[u8; 16]) -> Option<String> {
    String::from_utf8(decrypt_with_key(bytes, key)?).ok()
}

/// 对应 AppWork `Base64.encodeToString(bytes, false)`（标准字母表、带 padding、不换行）。
pub fn base64_encode(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// 对应 AppWork `Base64.decodeFast(String)`：兼容缺失 padding 的输入（补齐后解码）。
pub fn base64_decode_fast(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim().trim_end_matches('=');
    let mut padded = trimmed.to_string();
    while padded.len() % 4 != 0 {
        padded.push('=');
    }
    base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 16] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];

    #[test]
    fn aes_cbc_pkcs5_matches_openssl_vector_and_roundtrips() {
        // openssl enc -aes-128-cbc -K 0001..0f -iv 0001..0f <<< 'hello'
        let encrypted = encrypt("hello", &KEY).unwrap();
        assert_eq!(base64_encode(&encrypted), "Hf6DbfcOiTEKlwox+jNR/Q==");
        assert_eq!(decrypt_string(&encrypted, &KEY).as_deref(), Some("hello"));
        assert_eq!(
            base64_decode_fast("Hf6DbfcOiTEKlwox+jNR/Q").unwrap(),
            encrypted
        );
        // Unicode 明文按 UTF-8 编解码。
        let text = "中文链接 https://example.test/文件.bin";
        let encrypted = encrypt(text, &KEY).unwrap();
        assert_eq!(decrypt_string(&encrypted, &KEY).as_deref(), Some(text));
    }

    #[test]
    fn decrypt_falls_back_to_no_padding_and_rejects_bad_input() {
        // 手工构造一个 PKCS5 校验会失败的密文块：全 0 块解密后末字节不是合法 padding 长度。
        let block = [0u8; 16];
        let decrypted = decrypt_with_iv(&block, &KEY, &KEY).unwrap();
        assert_eq!(decrypted.len(), 16);

        // 非 16 字节倍数返回 None；空输入按 NoPadding 回退返回空。
        assert_eq!(decrypt_with_iv(&[0u8; 15], &KEY, &KEY), None);
        assert_eq!(decrypt_with_iv(&[], &KEY, &KEY), Some(Vec::new()));
        // 空字符串加密产生一个完整 PKCS5 padding 块。
        let encrypted = encrypt("", &KEY).unwrap();
        assert_eq!(encrypted.len(), 16);
        assert_eq!(decrypt_string(&encrypted, &KEY).as_deref(), Some(""));
    }
}
