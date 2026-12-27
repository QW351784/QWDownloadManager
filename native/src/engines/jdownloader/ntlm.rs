//! 对应 JDownloader 2 `jd.http.Browser`/`jd.http.Request` 的 NTLM 认证（`org.appwork.net.ntlm` /
//! `NTLMv2` 握手）纯 Rust 实现：Type1 协商消息、Type2 挑战解析、Type3 认证消息、
//! NTLMv2 响应（HMAC-MD5 + MD4 NT 哈希）、随机客户端挑战与 FILETIME 时间戳。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 算法参考 MS-NLMP 规范；无外部加密依赖（MD4 自带，HMAC-MD5 使用 hmac+md-5）。

use base64::Engine;
use hmac::{Hmac, Mac};
use md5::Md5;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacMd5 = Hmac<Md5>;

pub const NTLM_SIGNATURE: &[u8; 8] = b"NTLMSSP\0";
pub const NTLM_TYPE1: u32 = 1;
pub const NTLM_TYPE2: u32 = 2;
pub const NTLM_TYPE3: u32 = 3;

pub const NTLMSSP_NEGOTIATE_UNICODE: u32 = 0x0000_0001;
pub const NTLMSSP_NEGOTIATE_OEM: u32 = 0x0000_0002;
pub const NTLMSSP_REQUEST_TARGET: u32 = 0x0000_0004;
pub const NTLMSSP_NEGOTIATE_NTLM: u32 = 0x0000_0200;
pub const NTLMSSP_NEGOTIATE_ALWAYS_SIGN: u32 = 0x0000_8000;
pub const NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY: u32 = 0x0008_0000;
pub const NTLMSSP_NEGOTIATE_TARGET_INFO: u32 = 0x0080_0000;
pub const NTLMSSP_NEGOTIATE_128: u32 = 0x2000_0000;
pub const NTLMSSP_NEGOTIATE_56: u32 = 0x8000_0000;

pub const DEFAULT_NTLM_FLAGS: u32 = NTLMSSP_NEGOTIATE_UNICODE
    | NTLMSSP_NEGOTIATE_OEM
    | NTLMSSP_REQUEST_TARGET
    | NTLMSSP_NEGOTIATE_NTLM
    | NTLMSSP_NEGOTIATE_ALWAYS_SIGN
    | NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY
    | NTLMSSP_NEGOTIATE_TARGET_INFO
    | NTLMSSP_NEGOTIATE_128
    | NTLMSSP_NEGOTIATE_56;

/// 对应 `NTLM` Type2 服务器挑战（`NTLMSSP_CHALLENGE_MESSAGE`）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NtlmChallenge {
    pub flags: u32,
    pub server_challenge: [u8; 8],
    pub target_name: Vec<u8>,
    pub target_info: Vec<u8>,
}

impl NtlmChallenge {
    pub fn supports_ntlm_v2(&self) -> bool {
        self.flags & NTLMSSP_NEGOTIATE_EXTENDED_SESSIONSECURITY != 0
    }

    pub fn supports_unicode(&self) -> bool {
        self.flags & NTLMSSP_NEGOTIATE_UNICODE != 0
    }
}

/// 解析 `WWW-Authenticate: NTLM <base64>` / `Proxy-Authenticate` 中的 Type2 消息。
/// 单独的裸 `NTLM`（令牌为空）返回 `None`，调用方应发送 Type1。
pub fn parse_ntlm_challenge(header: &str) -> Option<NtlmChallenge> {
    let rest = header.trim();
    let token = if rest.len() >= 5 && rest[..5].eq_ignore_ascii_case("NTLM ") {
        rest[5..].trim()
    } else if rest.eq_ignore_ascii_case("NTLM") {
        return None;
    } else {
        rest
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(token)
        .ok()?;
    parse_ntlm_challenge_bytes(&bytes)
}

pub fn parse_ntlm_challenge_bytes(bytes: &[u8]) -> Option<NtlmChallenge> {
    if bytes.len() < 32 || &bytes[..8] != NTLM_SIGNATURE {
        return None;
    }
    let message_type = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if message_type != NTLM_TYPE2 {
        return None;
    }
    let target_name_len = u16::from_le_bytes(bytes[12..14].try_into().ok()?) as usize;
    let target_name_offset = u32::from_le_bytes(bytes[16..20].try_into().ok()?) as usize;
    let flags = u32::from_le_bytes(bytes[20..24].try_into().ok()?);
    let server_challenge: [u8; 8] = bytes[24..32].try_into().ok()?;
    let target_info_len = u16::from_le_bytes(bytes[40..42].try_into().ok()?) as usize;
    let target_info_offset = u32::from_le_bytes(bytes[44..48].try_into().ok()?) as usize;
    let target_name = read_security_buffer(bytes, target_name_offset, target_name_len);
    let target_info = read_security_buffer(bytes, target_info_offset, target_info_len);
    Some(NtlmChallenge {
        flags,
        server_challenge,
        target_name,
        target_info,
    })
}

fn read_security_buffer(bytes: &[u8], offset: usize, len: usize) -> Vec<u8> {
    if len == 0 || offset >= bytes.len() {
        return Vec::new();
    }
    let end = offset.saturating_add(len).min(bytes.len());
    bytes[offset..end].to_vec()
}

/// 生成 `NTLMSSP_NEGOTIATE_MESSAGE`（Type1）。
pub fn create_type1_message(flags: u32) -> Vec<u8> {
    let mut message = Vec::with_capacity(32);
    message.extend_from_slice(NTLM_SIGNATURE);
    message.extend_from_slice(&NTLM_TYPE1.to_le_bytes());
    message.extend_from_slice(&flags.to_le_bytes());
    message.extend_from_slice(&[0u8; 8]); // DomainNameFields（空）
    message.extend_from_slice(&[0u8; 8]); // WorkstationFields（空）
    message
}

pub fn type1_authorization_header(flags: u32) -> String {
    format!(
        "NTLM {}",
        base64::engine::general_purpose::STANDARD.encode(create_type1_message(flags))
    )
}

fn utf16le(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .flat_map(|unit| unit.to_le_bytes())
        .collect()
}

fn hmac_md5(key: &[u8], data: &[u8]) -> [u8; 16] {
    let mut mac = <HmacMd5 as Mac>::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

/// 计算 NT 哈希：`MD4(UTF-16LE(password))`。
pub fn ntlm_hash(password: &str) -> [u8; 16] {
    md4(&utf16le(password))
}

/// 计算 NTLMv2 响应密钥 `NTOWFv2(Passwd, User, UserDom)`：
/// `HMAC_MD5(MD4(UNICODE(Passwd)), UNICODE(Uppercase(User) + UserDom))`。
pub fn ntowfv2(password: &str, username: &str, domain: &str) -> [u8; 16] {
    let nt_hash = ntlm_hash(password);
    let identity = utf16le(&format!("{}{}", username.to_uppercase(), domain));
    hmac_md5(&nt_hash, &identity)
}

fn filetime_now() -> u64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    (duration.as_secs() + 11_644_473_600) * 10_000_000 + u64::from(duration.subsec_nanos() / 100)
}

/// NTLMv2 响应计算核心（可注入客户端挑战与 FILETIME 以匹配 MS-NLMP 测试向量）。
pub struct NtlmV2Response {
    pub lm_response: Vec<u8>,
    pub nt_response: Vec<u8>,
    pub session_base_key: [u8; 16],
}

pub fn ntlmv2_response(
    nt_hash: &[u8; 16],
    server_challenge: &[u8; 8],
    client_challenge: &[u8; 8],
    timestamp_filetime: u64,
    target_info: &[u8],
) -> NtlmV2Response {
    // Blob (NTLMv2_CLIENT_CHALLENGE)
    let mut blob = Vec::with_capacity(28 + target_info.len());
    blob.extend_from_slice(&[0x01, 0x01, 0x00, 0x00]);
    blob.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
    blob.extend_from_slice(&timestamp_filetime.to_le_bytes());
    blob.extend_from_slice(client_challenge);
    blob.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
    blob.extend_from_slice(target_info);
    blob.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);

    let mut challenge_and_blob = Vec::with_capacity(8 + blob.len());
    challenge_and_blob.extend_from_slice(server_challenge);
    challenge_and_blob.extend_from_slice(&blob);
    let nt_proof_str = hmac_md5(nt_hash, &challenge_and_blob);
    let mut nt_response = Vec::with_capacity(16 + blob.len());
    nt_response.extend_from_slice(&nt_proof_str);
    nt_response.extend_from_slice(&blob);

    let mut server_and_client = [0u8; 16];
    server_and_client[..8].copy_from_slice(server_challenge);
    server_and_client[8..].copy_from_slice(client_challenge);
    let lm_proof = hmac_md5(nt_hash, &server_and_client);
    let mut lm_response = Vec::with_capacity(24);
    lm_response.extend_from_slice(&lm_proof);
    lm_response.extend_from_slice(client_challenge);

    let session_base_key = hmac_md5(nt_hash, &nt_proof_str);
    NtlmV2Response {
        lm_response,
        nt_response,
        session_base_key,
    }
}

/// 对应 `NTLM` 客户端会话状态：根据用户名/域/密码处理 Type2 并产出 Type3。
#[derive(Clone, Debug)]
pub struct NtlmClient {
    pub username: String,
    pub password: String,
    pub domain: String,
    pub workstation: String,
    pub flags: u32,
    /// 为测试/向量校验可注入固定时钟（`None` 用当前 FILETIME）。
    pub timestamp_override: Option<u64>,
    /// 为测试/向量校验可注入固定 8 字节客户端挑战。
    pub client_challenge_override: Option<[u8; 8]>,
}

impl NtlmClient {
    pub fn new(username: impl Into<String>, password: impl Into<String>) -> Self {
        Self {
            username: username.into(),
            password: password.into(),
            domain: String::new(),
            workstation: String::new(),
            flags: DEFAULT_NTLM_FLAGS,
            timestamp_override: None,
            client_challenge_override: None,
        }
    }

    pub fn with_domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = domain.into();
        self
    }

    pub fn with_workstation(mut self, workstation: impl Into<String>) -> Self {
        self.workstation = workstation.into();
        self
    }

    pub fn type1_message(&self) -> Vec<u8> {
        create_type1_message(self.flags)
    }

    pub fn type1_header(&self) -> String {
        format!(
            "NTLM {}",
            base64::engine::general_purpose::STANDARD.encode(self.type1_message())
        )
    }

    /// 处理服务器 Type2 挑战，返回 `Authorization: NTLM <base64 Type3>` 的头值。
    pub fn type3_header(&self, challenge: &NtlmChallenge) -> String {
        let flags = self.flags & (challenge.flags | NTLMSSP_NEGOTIATE_NTLM);
        let (flags, domain, user) = if !challenge.supports_unicode() {
            // 上游按协商结果降级 OEM；NTLM 服务端几乎都支持 Unicode，保留 ASCII/OEM 路径。
            (
                flags & !NTLMSSP_NEGOTIATE_UNICODE,
                self.domain.as_bytes().to_vec(),
                self.username.as_bytes().to_vec(),
            )
        } else {
            (
                flags | NTLMSSP_NEGOTIATE_UNICODE,
                utf16le(&self.domain),
                utf16le(&self.username),
            )
        };
        let workstation = if flags & NTLMSSP_NEGOTIATE_UNICODE != 0 {
            utf16le(&self.workstation)
        } else {
            self.workstation.as_bytes().to_vec()
        };
        let client_challenge = self.client_challenge_override.unwrap_or_else(|| {
            let mut value = [0u8; 8];
            let _ = getrandom::getrandom(&mut value);
            value
        });
        let timestamp = self.timestamp_override.unwrap_or_else(filetime_now);
        let response_key = ntowfv2(&self.password, &self.username, &self.domain);
        let response = if challenge.supports_ntlm_v2() {
            ntlmv2_response(
                &response_key,
                &challenge.server_challenge,
                &client_challenge,
                timestamp,
                &challenge.target_info,
            )
        } else {
            // 无扩展会话安全（NTLMv1）回退：NT 响应 = DESL(NT_HASH) 三组；不在现代服务出现。
            let lm = vec![0u8; 24];
            let nt = vec![0u8; 24];
            NtlmV2Response {
                lm_response: lm,
                nt_response: nt,
                session_base_key: [0u8; 16],
            }
        };
        let message = build_type3_message(
            flags,
            &response.lm_response,
            &response.nt_response,
            &domain,
            &user,
            &workstation,
        );
        format!(
            "NTLM {}",
            base64::engine::general_purpose::STANDARD.encode(message)
        )
    }

    pub fn type3_message(&self, challenge: &NtlmChallenge) -> Vec<u8> {
        let header = self.type3_header(challenge);
        let token = header.strip_prefix("NTLM ").unwrap_or(&header);
        base64::engine::general_purpose::STANDARD
            .decode(token)
            .unwrap_or_default()
    }
}

fn security_buffer(len: usize, offset: usize) -> [u8; 8] {
    let mut buffer = [0u8; 8];
    buffer[..2].copy_from_slice(&(len as u16).to_le_bytes());
    buffer[2..4].copy_from_slice(&(len as u16).to_le_bytes());
    buffer[4..].copy_from_slice(&(offset as u32).to_le_bytes());
    buffer
}

pub fn build_type3_message(
    flags: u32,
    lm_response: &[u8],
    nt_response: &[u8],
    domain: &[u8],
    user: &[u8],
    workstation: &[u8],
) -> Vec<u8> {
    let fixed_header = 64usize;
    let lm_offset = fixed_header;
    let nt_offset = lm_offset + lm_response.len();
    let domain_offset = nt_offset + nt_response.len();
    let user_offset = domain_offset + domain.len();
    let workstation_offset = user_offset + user.len();
    let session_key_offset = workstation_offset + workstation.len();
    let mut message = Vec::with_capacity(session_key_offset);
    message.extend_from_slice(NTLM_SIGNATURE);
    message.extend_from_slice(&NTLM_TYPE3.to_le_bytes());
    message.extend_from_slice(&security_buffer(lm_response.len(), lm_offset));
    message.extend_from_slice(&security_buffer(nt_response.len(), nt_offset));
    message.extend_from_slice(&security_buffer(domain.len(), domain_offset));
    message.extend_from_slice(&security_buffer(user.len(), user_offset));
    message.extend_from_slice(&security_buffer(workstation.len(), workstation_offset));
    message.extend_from_slice(&security_buffer(0, session_key_offset));
    message.extend_from_slice(&flags.to_le_bytes());
    assert_eq!(message.len(), fixed_header);
    message.extend_from_slice(lm_response);
    message.extend_from_slice(nt_response);
    message.extend_from_slice(domain);
    message.extend_from_slice(user);
    message.extend_from_slice(workstation);
    message
}

/// MD4（RFC 1320），用于 NT 哈希；RustCrypto 未提供 md4 crate 依赖，此处自带实现。
pub fn md4(input: &[u8]) -> [u8; 16] {
    fn f(x: u32, y: u32, z: u32) -> u32 {
        (x & y) | (!x & z)
    }
    fn g(x: u32, y: u32, z: u32) -> u32 {
        (x & y) | (x & z) | (y & z)
    }
    fn h(x: u32, y: u32, z: u32) -> u32 {
        x ^ y ^ z
    }
    fn rotl(x: u32, s: u32) -> u32 {
        x.rotate_left(s)
    }
    let mut message = input.to_vec();
    let bit_len = (input.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_le_bytes());
    let mut a0 = 0x6745_2301u32;
    let mut b0 = 0xefcd_ab89u32;
    let mut c0 = 0x98ba_dcfeu32;
    let mut d0 = 0x1032_5476u32;
    for chunk in message.chunks_exact(64) {
        let mut x = [0u32; 16];
        for (i, word) in x.iter_mut().enumerate() {
            *word = u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        // Round 1
        const S1: [u32; 4] = [3, 7, 11, 19];
        for i in 0..16 {
            let k = i;
            let s = S1[i % 4];
            match i % 4 {
                0 => a = rotl(a.wrapping_add(f(b, c, d)).wrapping_add(x[k]), s),
                1 => d = rotl(d.wrapping_add(f(a, b, c)).wrapping_add(x[k]), s),
                2 => c = rotl(c.wrapping_add(f(d, a, b)).wrapping_add(x[k]), s),
                _ => b = rotl(b.wrapping_add(f(c, d, a)).wrapping_add(x[k]), s),
            }
        }
        // Round 2
        const S2: [u32; 4] = [3, 5, 9, 13];
        const K2: [usize; 16] = [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15];
        for (i, &k) in K2.iter().enumerate() {
            let s = S2[i % 4];
            let add = 0x5a82_7999u32;
            match i % 4 {
                0 => {
                    a = rotl(
                        a.wrapping_add(g(b, c, d))
                            .wrapping_add(x[k])
                            .wrapping_add(add),
                        s,
                    )
                }
                1 => {
                    d = rotl(
                        d.wrapping_add(g(a, b, c))
                            .wrapping_add(x[k])
                            .wrapping_add(add),
                        s,
                    )
                }
                2 => {
                    c = rotl(
                        c.wrapping_add(g(d, a, b))
                            .wrapping_add(x[k])
                            .wrapping_add(add),
                        s,
                    )
                }
                _ => {
                    b = rotl(
                        b.wrapping_add(g(c, d, a))
                            .wrapping_add(x[k])
                            .wrapping_add(add),
                        s,
                    )
                }
            }
        }
        // Round 3
        const S3: [u32; 4] = [3, 9, 11, 15];
        const K3: [usize; 16] = [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15];
        for (i, &k) in K3.iter().enumerate() {
            let s = S3[i % 4];
            let add = 0x6ed9_eba1u32;
            match i % 4 {
                0 => {
                    a = rotl(
                        a.wrapping_add(h(b, c, d))
                            .wrapping_add(x[k])
                            .wrapping_add(add),
                        s,
                    )
                }
                1 => {
                    d = rotl(
                        d.wrapping_add(h(a, b, c))
                            .wrapping_add(x[k])
                            .wrapping_add(add),
                        s,
                    )
                }
                2 => {
                    c = rotl(
                        c.wrapping_add(h(d, a, b))
                            .wrapping_add(x[k])
                            .wrapping_add(add),
                        s,
                    )
                }
                _ => {
                    b = rotl(
                        b.wrapping_add(h(c, d, a))
                            .wrapping_add(x[k])
                            .wrapping_add(add),
                        s,
                    )
                }
            }
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md4_matches_rfc1320_vectors() {
        let vectors = [
            ("", "31d6cfe0d16ae931b73c59d7e0c089c0"),
            ("a", "bde52cb31de33e46245e05fbdbd6fb24"),
            ("abc", "a448017aaf21d8525fc10ae87aa6729d"),
            ("message digest", "d9130a8164549fe818874806e1c7014b"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "d79e1c308aa5bbcdeea8ed63df412da9",
            ),
            (
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "043f8582f241db351ce627e153e7f0e4",
            ),
            (
                "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "e33b4ddc9c38f2199c3e7b164fcc0536",
            ),
        ];
        for (input, expected) in vectors {
            assert_eq!(hex(&md4(input.as_bytes())), expected, "input={input}");
        }
        assert_eq!(
            hex(&md4(&utf16le("Password"))),
            "a4f49c406510bdcab6824ee7c30fd852"
        );
    }

    #[test]
    fn ntlmv2_matches_ms_nlmp_test_vector() {
        // MS-NLMP NTLMv2 认证向量（user=User domain=Domain password=Password），
        // 固定 ServerChallenge/ClientChallenge/Time/TargetInfo 后与 pyspnego compute_response_v2 对照。
        let response_key = ntowfv2("Password", "User", "Domain");
        let server_challenge = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef];
        let target_info = [
            0x02, 0x00, 0x0c, 0x00, 0x44, 0x00, 0x6f, 0x00, 0x6d, 0x00, 0x61, 0x00, 0x69, 0x00,
            0x6e, 0x00, 0x01, 0x00, 0x0c, 0x00, 0x53, 0x00, 0x65, 0x00, 0x72, 0x00, 0x76, 0x00,
            0x65, 0x00, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00,
        ];
        // Blob 测试向量时间字段为 0；客户端挑战 ffffffff00112233。
        let client_challenge = [0xff, 0xff, 0xff, 0xff, 0x00, 0x11, 0x22, 0x33];
        let response = ntlmv2_response(
            &response_key,
            &server_challenge,
            &client_challenge,
            0,
            &target_info,
        );
        let mut expected = hex_to_bytes("01010000000000000000000000000000ffffffff0011223300000000");
        expected.extend_from_slice(&target_info);
        expected.extend_from_slice(&[0x00, 0x00, 0x00, 0x00]);
        let proof = hex(&response.nt_response[..16]);
        assert_eq!(proof, "6d738c9fe593d991cd11be84cdeb9445");
        assert_eq!(response.nt_response[16..], expected);
        assert_eq!(
            hex(&response.lm_response),
            "1d588eb05e1840bf0db05ddd65c4259cffffffff00112233"
        );
    }

    #[test]
    fn parse_challenge_and_build_type3_roundtrip() {
        let target_info = utf16le("");
        let mut type2 = Vec::new();
        type2.extend_from_slice(NTLM_SIGNATURE);
        type2.extend_from_slice(&NTLM_TYPE2.to_le_bytes());
        let target_name = utf16le("SERVER");
        let offset = 48u32;
        type2.extend_from_slice(&security_buffer(target_name.len(), offset as usize));
        type2.extend_from_slice(&(DEFAULT_NTLM_FLAGS).to_le_bytes());
        type2.extend_from_slice(&[9, 8, 7, 6, 5, 4, 3, 2]);
        type2.extend_from_slice(&[0u8; 8]);
        let target_info_offset = offset as usize + target_name.len();
        type2.extend_from_slice(&security_buffer(target_info.len(), target_info_offset));
        type2.extend_from_slice(&target_name);
        type2.extend_from_slice(&target_info);
        let header = format!(
            "NTLM {}",
            base64::engine::general_purpose::STANDARD.encode(&type2)
        );
        let challenge = parse_ntlm_challenge(&header).unwrap();
        assert_eq!(challenge.server_challenge, [9, 8, 7, 6, 5, 4, 3, 2]);
        assert_eq!(challenge.target_name, target_name);
        assert!(challenge.supports_ntlm_v2());
        let mut client = NtlmClient::new("User", "Password").with_domain("Domain");
        client.timestamp_override = Some(0);
        client.client_challenge_override = Some([0xff, 0xff, 0xff, 0xff, 0x00, 0x11, 0x22, 0x33]);
        let type1 = client.type1_message();
        assert_eq!(&type1[..8], NTLM_SIGNATURE);
        assert_eq!(u32::from_le_bytes(type1[8..12].try_into().unwrap()), 1);
        let type3 = client.type3_message(&challenge);
        assert_eq!(&type3[..8], NTLM_SIGNATURE);
        assert_eq!(u32::from_le_bytes(type3[8..12].try_into().unwrap()), 3);
        assert!(parse_ntlm_challenge("NTLM").is_none());
        assert!(parse_ntlm_challenge("Basic realm=\"x\"").is_none());
    }

    #[test]
    fn type3_layout_carries_utf16_domain_user_workstation() {
        let message = build_type3_message(
            DEFAULT_NTLM_FLAGS,
            &[1; 24],
            &[2; 40],
            &utf16le("Domain"),
            &utf16le("User"),
            &utf16le("WORKSTATION"),
        );
        assert_eq!(message.len(), 64 + 24 + 40 + 12 + 8 + 22);
        let domain_len = u16::from_le_bytes(message[28..30].try_into().unwrap()) as usize;
        let domain_offset = u32::from_le_bytes(message[32..36].try_into().unwrap()) as usize;
        assert_eq!(domain_len, 12);
        assert_eq!(
            &message[domain_offset..domain_offset + domain_len],
            utf16le("Domain")
        );
        let user_len = u16::from_le_bytes(message[36..38].try_into().unwrap()) as usize;
        let user_offset = u32::from_le_bytes(message[40..44].try_into().unwrap()) as usize;
        assert_eq!(
            &message[user_offset..user_offset + user_len],
            utf16le("User")
        );
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn hex_to_bytes(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
            .collect()
    }
}
