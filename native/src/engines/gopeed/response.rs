//! Gopeed HTTP 内容编码处理，逐行对应上游 `internal/protocol/http/content_encoding.go`
//! （commit b1c5681，v2.0.0 之后修复）。
//!
//! 关键语义：只在 HTTP 内容编码层解码（绝不按文件名/Content-Type 猜测）；
//! 200 响应按编码栈逆序流式解码并改为未知长度顺序流；206 携带内容编码
//! 视为非法 Range 响应（压缩字节偏移不可随机寻址）；不支持的编码直接终止。
//!
//! 上游：<https://github.com/GopeedLab/gopeed>，GPL-3.0，保留上游版权。

use std::io::{self, BufRead, BufReader, Read};
use std::sync::{Arc, Mutex};

use reqwest::blocking::Response as ReqwestResponse;
use reqwest::header::{
    HeaderMap, ACCEPT_RANGES, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
};
use reqwest::{StatusCode, Url};

const ERR_INVALID_RANGE_RESPONSE: &str = "invalid HTTP range response";

#[derive(Debug)]
pub(crate) struct DecodeError {
    pub message: String,
    pub terminal: bool,
}

/// 已完成内容编码判定的 HTTP 响应；接口形状与 `reqwest::blocking::Response`
/// 的常用只读方法保持一致，便于替换。
pub struct HttpResponse {
    status: StatusCode,
    headers: HeaderMap,
    url: Url,
    content_length: Option<u64>,
    reader: Box<dyn Read + Send>,
}

impl HttpResponse {
    pub fn status(&self) -> StatusCode {
        self.status
    }

    pub fn headers(&self) -> &HeaderMap {
        &self.headers
    }

    pub fn url(&self) -> &Url {
        &self.url
    }

    pub fn content_length(&self) -> Option<u64> {
        self.content_length
    }

    pub fn text(mut self) -> io::Result<String> {
        let mut text = String::new();
        self.read_to_string(&mut text)?;
        Ok(text)
    }

    /// 上游 `decodeResponse`：返回可继续读取的响应。
    pub(crate) fn from_reqwest(response: ReqwestResponse) -> Result<Self, DecodeError> {
        let status = response.status();
        let mut headers = response.headers().clone();
        let url = response.url().clone();
        let raw_length = response.content_length();
        let code = status.as_u16();
        if code != 200 && code != 206 {
            return Ok(Self {
                status,
                headers,
                url,
                content_length: raw_length,
                reader: Box::new(response),
            });
        }

        let mut codings: Vec<String> = Vec::new();
        for value in headers.get_all(CONTENT_ENCODING.as_str()) {
            let Ok(text) = value.to_str() else {
                continue;
            };
            for part in text.split(',') {
                let coding = part.trim().to_ascii_lowercase();
                match coding.as_str() {
                    "" | "identity" => {}
                    "gzip" | "x-gzip" | "deflate" | "br" | "zstd" => {
                        codings.push(coding);
                    }
                    _ => {
                        return Err(DecodeError {
                            message: format!("unsupported HTTP content encoding {coding:?}"),
                            terminal: true,
                        });
                    }
                }
            }
        }
        if codings.is_empty() {
            return Ok(Self {
                status,
                headers,
                url,
                content_length: raw_length,
                reader: Box::new(response),
            });
        }
        if code == 206 {
            return Err(DecodeError {
                message: format!(
                    "{ERR_INVALID_RANGE_RESPONSE}: cannot decode a content-encoded byte range"
                ),
                terminal: false,
            });
        }

        // 线上长度、偏移和校验器都对应编码后的字节：解码后按未知长度
        // 顺序流处理（暂停/恢复后同样沿用该路径）。
        headers.remove(CONTENT_ENCODING.as_str());
        headers.remove(CONTENT_LENGTH.as_str());
        headers.remove(CONTENT_RANGE.as_str());
        headers.remove(ACCEPT_RANGES.as_str());
        let source: Box<dyn Read + Send> = Box::new(response);
        Ok(Self {
            status,
            headers,
            url,
            content_length: None,
            reader: Box::new(DecodedBody::new(source, codings)),
        })
    }
}

impl Read for HttpResponse {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

/// 上游 `codingReader`：内层解码器可能在吐出最后一段数据时吞掉校验/截断
/// 错误；把首次错误粘住，等到外层流结束后从内向外逐个检查剩余错误与尾随数据。
struct StickyError {
    kind: io::ErrorKind,
    message: String,
}

struct DecoderLayer {
    decoder: Box<dyn Read + Send>,
    error: Option<StickyError>,
}

struct SharedLayer {
    layer: Arc<Mutex<DecoderLayer>>,
}

impl SharedLayer {
    fn new(layer: Arc<Mutex<DecoderLayer>>) -> Self {
        Self { layer }
    }
}

impl Read for SharedLayer {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut layer = self.layer.lock().unwrap_or_else(|poison| poison.into_inner());
        if let Some(error) = &layer.error {
            return Err(io::Error::new(error.kind, error.message.clone()));
        }
        match layer.decoder.read(buf) {
            Ok(read) => Ok(read),
            Err(error) => {
                layer.error = Some(StickyError {
                    kind: error.kind(),
                    message: error.to_string(),
                });
                Err(error)
            }
        }
    }
}

/// 上游 `decodedBody`：首次读时才构造解码器（与上游把构造放在同一取消/读
/// 超时上下文内一致）；按编码栈逆序包装。
struct DecodedBody {
    source: Option<Box<dyn Read + Send>>,
    decode_order: Vec<String>,
    reader: Option<Box<dyn Read + Send>>,
    outer_layers: Vec<Arc<Mutex<DecoderLayer>>>,
    init_error: Option<io::Error>,
}

impl DecodedBody {
    fn new(source: Box<dyn Read + Send>, codings: Vec<String>) -> Self {
        let decode_order: Vec<String> = codings.into_iter().rev().collect();
        Self {
            source: Some(source),
            decode_order,
            reader: None,
            outer_layers: Vec::new(),
            init_error: None,
        }
    }

    fn initialize(&mut self) -> io::Result<()> {
        if let Some(error) = self.init_error.take() {
            return Err(error);
        }
        if self.reader.is_some() {
            return Ok(());
        }
        let Some(source) = self.source.take() else {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "HTTP decoded body source missing",
            ));
        };
        let total = self.decode_order.len();
        let mut current: Option<Box<dyn Read + Send>> = Some(source);
        for (index, coding) in self.decode_order.iter().enumerate() {
            let input = current.take().ok_or_else(|| {
                io::Error::new(io::ErrorKind::Other, "HTTP decoded body input missing")
            })?;
            let next: Result<Box<dyn Read + Send>, io::Error> = match coding.as_str() {
                "gzip" | "x-gzip" => Ok(Box::new(flate2::read::MultiGzDecoder::new(input))),
                "deflate" => deflate_reader(input).map(|reader| reader as Box<dyn Read + Send>),
                "br" => Ok(Box::new(brotli_decompressor::Decompressor::new(
                    input, 4096,
                ))),
                "zstd" => zstd::stream::read::Decoder::new(input)
                    .map(|decoder| Box::new(decoder) as Box<dyn Read + Send>),
                other => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("decode HTTP {other}: unsupported coding"),
                )),
            };
            let decoder = match next {
                Ok(reader) => reader,
                Err(error) => {
                    let message = format!("decode HTTP {coding}: {error}");
                    let wrapped = io::Error::new(error.kind(), message);
                    self.init_error = Some(io::Error::new(wrapped.kind(), wrapped.to_string()));
                    return Err(wrapped);
                }
            };
            let layer = Arc::new(Mutex::new(DecoderLayer {
                decoder,
                error: None,
            }));
            if index + 1 < total {
                self.outer_layers.push(layer.clone());
                current = Some(Box::new(SharedLayer::new(layer)));
            } else {
                self.reader = Some(Box::new(SharedLayer::new(layer)));
            }
        }
        Ok(())
    }
}

impl Read for DecodedBody {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        self.initialize()?;
        let Some(reader) = self.reader.as_mut() else {
            return Ok(0);
        };
        let read = reader.read(buf)?;
        if read != 0 {
            return Ok(read);
        }
        // 与上游一致：外层流结束后，从外向内检查每个内层包装的错误与尾随数据；
        // 不主动抽干内层流之后的任意尾随字节。
        for index in (0..self.outer_layers.len()).rev() {
            let mut probe = SharedLayer::new(self.outer_layers[index].clone());
            let mut extra = [0u8; 1];
            match probe.read(&mut extra) {
                Ok(0) => {}
                Ok(_) => {
                    let coding = &self.decode_order[index + 1];
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("trailing data after HTTP {coding} stream"),
                    ));
                }
                Err(error) => return Err(error),
            }
        }
        Ok(0)
    }
}

/// 上游 `deflateReader`：RFC 9110 规定 zlib 包装，但部分源站发送裸 DEFLATE；
/// 仅预读不消费地判断 2 字节头；校验和失败绝不回退按裸流重试。
fn deflate_reader(source: Box<dyn Read + Send>) -> io::Result<Box<dyn Read + Send>> {
    let mut buffered = BufReader::new(source);
    let header = buffered.fill_buf()?;
    if header.len() < 2 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "unexpected EOF",
        ));
    }
    let first = header[0];
    let second = header[1];
    let is_zlib = first & 15 == 8
        && first >> 4 <= 7
        && ((usize::from(first) << 8) | usize::from(second)) % 31 == 0;
    if is_zlib {
        Ok(Box::new(flate2::read::ZlibDecoder::new(buffered)))
    } else {
        Ok(Box::new(flate2::read::DeflateDecoder::new(buffered)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn serve_once(status: u16, headers: Vec<(&'static str, String)>, body: Vec<u8>) -> String {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let address = format!("http://{}", server.server_addr());
        std::thread::spawn(move || {
            let request = server.recv().unwrap();
            let mut response = tiny_http::Response::from_data(body).with_status_code(status);
            for (name, value) in headers {
                response.add_header(tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()).unwrap());
            }
            request.respond(response).unwrap();
        });
        address
    }

    fn raw_client() -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .no_gzip()
            .no_deflate()
            .no_brotli()
            .no_zstd()
            .build()
            .unwrap()
    }

    #[test]
    fn decodes_gzip_200_as_unknown_length_stream() {
        let body = gzip(b"hello compressed");
        let url = serve_once(
            200,
            vec![
                ("Content-Encoding", "gzip".into()),
                ("Content-Length", body.len().to_string()),
                ("Accept-Ranges", "bytes".into()),
            ],
            body,
        );
        let raw = raw_client().get(url).send().unwrap();
        let response = HttpResponse::from_reqwest(raw).unwrap();
        assert_eq!(response.content_length(), None);
        assert!(response.headers().get("content-encoding").is_none());
        assert!(response.headers().get("accept-ranges").is_none());
        assert_eq!(response.text().unwrap(), "hello compressed");
    }

    #[test]
    fn rejects_content_encoded_partial_content() {
        let body = gzip(b"partial");
        let url = serve_once(
            206,
            vec![
                ("Content-Encoding", "gzip".into()),
                ("Content-Range", "bytes 0-6/7".into()),
            ],
            body,
        );
        let raw = raw_client().get(url).send().unwrap();
        let error = HttpResponse::from_reqwest(raw).err().unwrap();
        assert!(error.message.contains(ERR_INVALID_RANGE_RESPONSE));
        assert!(!error.terminal);
    }

    fn zlib_encode(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn zstd_encode(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 0).unwrap();
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn decode_body(wire: &[u8], encoding: &str) -> io::Result<Vec<u8>> {
        let codings = encoding
            .split(',')
            .map(|part| part.trim().to_ascii_lowercase())
            .collect::<Vec<_>>();
        let mut body = DecodedBody::new(Box::new(io::Cursor::new(wire.to_vec())), codings);
        let mut decoded = Vec::new();
        body.read_to_end(&mut decoded)?;
        Ok(decoded)
    }

    #[test]
    fn stacked_encodings_are_decoded_in_reverse_order() {
        let data = b"stacked encoded body".repeat(32);
        // 头顺序 gzip, deflate 表示先 gzip 后 deflate，线上字节是 zlib(gzip(data))。
        let wire = zlib_encode(&gzip(&data));
        assert_eq!(decode_body(&wire, "gzip, deflate").unwrap(), data);
        // 反过来先 deflate 后 gzip，线上字节是 gzip(zlib(data))。
        let wire = gzip(&zlib_encode(&data));
        assert_eq!(decode_body(&wire, "deflate, gzip").unwrap(), data);
    }

    #[test]
    fn preserves_inner_checksum_and_truncation_errors_at_outer_eof() {
        let data = b"hello".repeat(500);
        for inner in ["deflate", "zstd"] {
            let encoded_inner = if inner == "deflate" {
                zlib_encode(&data)
            } else {
                zstd_encode(&data)
            };
            let wire = gzip(&encoded_inner);
            let encoding = format!("{inner}, gzip");
            assert_eq!(decode_body(&wire, &encoding).unwrap(), data);
            assert!(decode_body(&wire[..wire.len() - 8], &encoding).is_err());
            let mut corrupt = wire.clone();
            let corrupt_index = corrupt.len() - 8;
            corrupt[corrupt_index] ^= 1;
            assert!(decode_body(&corrupt, &encoding).is_err());
        }
    }

    #[test]
    fn deflate_detects_zlib_wrapper_and_raw_streams() {
        let data = b"deflate body".repeat(64);
        assert_eq!(decode_body(&zlib_encode(&data), "deflate").unwrap(), data);
        let mut raw = Vec::new();
        {
            let mut encoder = flate2::write::DeflateEncoder::new(&mut raw, Compression::default());
            encoder.write_all(&data).unwrap();
            encoder.finish().unwrap();
        }
        assert_eq!(decode_body(&raw, "deflate").unwrap(), data);
        // 带校验和错误的 zlib 流不得按裸 DEFLATE 重试蒙混通过。
        let mut corrupt = zlib_encode(&data);
        let len = corrupt.len();
        corrupt[len - 1] ^= 0xFF;
        assert!(decode_body(&corrupt, "deflate").is_err());
    }

    #[test]
    fn rejects_unknown_encoding_terminally() {
        let url = serve_once(
            200,
            vec![("Content-Encoding", "snappy".into())],
            b"x".to_vec(),
        );
        let raw = raw_client().get(url).send().unwrap();
        let error = HttpResponse::from_reqwest(raw).err().unwrap();
        assert!(error.terminal);
        assert!(error.message.contains("unsupported HTTP content encoding"));
    }
}
