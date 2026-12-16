//! Risuko HLS (m3u8) 模块移植起点：先落 parser 与 RequestHeaders，后续批次补齐 decrypt/segment/download。

pub mod download;
pub mod parser;
