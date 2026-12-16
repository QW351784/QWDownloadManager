//! 1:1 移植自 Risuko `crates/risuko-engine/src/engine/ftp/sftp_wire.rs`（MIT，Copyright 2018-present Dr_rOot / 2026-present YueMiyuki）。
//! 阻塞版适配：tokio 读写任务 + mpsc/oneshot → 单 IO 线程 + std::sync::mpsc 请求/应答通道；`set_timeout` 用 `recv_timeout` 执行；
//! thiserror → 手写 Display/Error。协议帧编码/解析、状态码、Limits/FileAttributes 与上游一致。

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Read, Write};
use std::ops::BitOr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub const LIMITS_EXT: &str = "limits@openssh.com";

const SSH_FXP_INIT: u8 = 1;
const SSH_FXP_VERSION: u8 = 2;
const SSH_FXP_OPEN: u8 = 3;
const SSH_FXP_CLOSE: u8 = 4;
const SSH_FXP_READ: u8 = 5;
const SSH_FXP_WRITE: u8 = 6;
const SSH_FXP_REMOVE: u8 = 13;
const SSH_FXP_MKDIR: u8 = 14;
const SSH_FXP_STAT: u8 = 17;
const SSH_FXP_RENAME: u8 = 18;
const SSH_FXP_STATUS: u8 = 101;
const SSH_FXP_HANDLE: u8 = 102;
const SSH_FXP_DATA: u8 = 103;
const SSH_FXP_ATTRS: u8 = 105;
const SSH_FXP_EXTENDED: u8 = 200;
const SSH_FXP_EXTENDED_REPLY: u8 = 201;

const MAX_INCOMING_PACKET: usize = 16 * 1024 * 1024;
const ATTR_SIZE: u32 = 0x0000_0001;
const ATTR_UIDGID: u32 = 0x0000_0002;
const ATTR_PERMISSIONS: u32 = 0x0000_0004;
const ATTR_ACMODTIME: u32 = 0x0000_0008;
const ATTR_EXTENDED: u32 = 0x8000_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OpenFlags(u32);

impl OpenFlags {
    pub const READ: Self = Self(0x0000_0001);
    pub const WRITE: Self = Self(0x0000_0002);
    pub const CREATE: Self = Self(0x0000_0008);
    pub const TRUNCATE: Self = Self(0x0000_0010);
}

impl BitOr for OpenFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusCode {
    Ok,
    Eof,
    NoSuchFile,
    PermissionDenied,
    Failure,
    BadMessage,
    NoConnection,
    ConnectionLost,
    OpUnsupported,
    Other(u32),
}

impl StatusCode {
    fn from_u32(code: u32) -> Self {
        match code {
            0 => Self::Ok,
            1 => Self::Eof,
            2 => Self::NoSuchFile,
            3 => Self::PermissionDenied,
            4 => Self::Failure,
            5 => Self::BadMessage,
            6 => Self::NoConnection,
            7 => Self::ConnectionLost,
            8 => Self::OpUnsupported,
            other => Self::Other(other),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Status {
    pub status_code: StatusCode,
    pub error_message: String,
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.error_message.is_empty() {
            write!(f, "{:?}", self.status_code)
        } else {
            write!(f, "{:?}: {}", self.status_code, self.error_message)
        }
    }
}

#[derive(Debug)]
pub enum SftpError {
    Status(Status),
    Io(String),
    Timeout,
    UnexpectedPacket,
    UnexpectedBehavior(String),
    Limited(String),
}

impl fmt::Display for SftpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SftpError::Status(s) => write!(f, "SFTP status: {s}"),
            SftpError::Io(e) => write!(f, "SFTP IO: {e}"),
            SftpError::Timeout => write!(f, "SFTP request timed out"),
            SftpError::UnexpectedPacket => write!(f, "SFTP unexpected packet"),
            SftpError::UnexpectedBehavior(e) => write!(f, "SFTP unexpected behavior: {e}"),
            SftpError::Limited(e) => write!(f, "SFTP limit exceeded: {e}"),
        }
    }
}

impl std::error::Error for SftpError {}

#[derive(Clone, Copy, Debug, Default)]
pub struct Limits {
    pub packet_len: Option<u64>,
    pub read_len: Option<u64>,
    pub write_len: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct LimitsExtension {
    pub max_packet_len: u64,
    pub max_read_len: u64,
    pub max_write_len: u64,
}

impl From<LimitsExtension> for Limits {
    fn from(ext: LimitsExtension) -> Self {
        Self {
            packet_len: (ext.max_packet_len > 0).then_some(ext.max_packet_len),
            read_len: (ext.max_read_len > 0).then_some(ext.max_read_len),
            write_len: (ext.max_write_len > 0).then_some(ext.max_write_len),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct FileAttributes {
    pub size: Option<u64>,
    pub mtime: Option<u32>,
}

pub struct Version {
    pub extensions: HashMap<String, String>,
}

pub struct AttrsReply {
    pub attrs: FileAttributes,
}

pub struct HandleReply {
    pub handle: Vec<u8>,
}

pub struct DataReply {
    pub data: Vec<u8>,
}

type PacketResult = Result<(u8, Vec<u8>), SftpError>;

enum Command {
    Init(Sender<PacketResult>),
    Request {
        id: u32,
        packet: Vec<u8>,
        reply: Sender<PacketResult>,
    },
    Shutdown,
}

fn read_frame<R: Read>(reader: &mut R) -> Result<(u8, Vec<u8>), SftpError> {
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .map_err(|e| SftpError::Io(format!("read length: {e}")))?;
    let packet_len = u32::from_be_bytes(len_buf) as usize;
    if packet_len == 0 || packet_len > MAX_INCOMING_PACKET {
        return Err(SftpError::Io(format!(
            "invalid SFTP packet length {packet_len}"
        )));
    }
    let mut payload = vec![0u8; packet_len];
    reader
        .read_exact(&mut payload)
        .map_err(|e| SftpError::Io(format!("read body: {e}")))?;
    let kind = payload[0];
    let body = payload.split_off(1);
    Ok((kind, body))
}

fn io_thread<S: Read + Write + Send + 'static>(stream: S, commands: mpsc::Receiver<Command>) {
    let mut stream = stream;
    let mut cached: HashMap<u32, (u8, Vec<u8>)> = HashMap::new();
    while let Ok(command) = commands.recv() {
        match command {
            Command::Shutdown => return,
            Command::Init(reply) => {
                let frame = {
                    let mut f = Vec::with_capacity(9);
                    f.extend_from_slice(&5u32.to_be_bytes());
                    f.push(SSH_FXP_INIT);
                    f.extend_from_slice(&3u32.to_be_bytes());
                    f
                };
                if let Err(e) = stream.write_all(&frame).and_then(|_| stream.flush()) {
                    let _ = reply.send(Err(SftpError::Io(format!("write frame: {e}"))));
                    return;
                }
                loop {
                    match read_frame(&mut stream) {
                        Ok((kind, body)) if kind == SSH_FXP_VERSION => {
                            let _ = reply.send(Ok((kind, body)));
                            break;
                        }
                        Ok((kind, body)) => {
                            if let Some(id) = packet_id(&body) {
                                cached.insert(id, (kind, body));
                            }
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            return;
                        }
                    }
                }
            }
            Command::Request { id, packet, reply } => {
                if let Some(found) = cached.remove(&id) {
                    let _ = reply.send(Ok(found));
                    continue;
                }
                if let Err(e) = stream.write_all(&packet).and_then(|_| stream.flush()) {
                    let _ = reply.send(Err(SftpError::Io(format!("write frame: {e}"))));
                    return;
                }
                loop {
                    match read_frame(&mut stream) {
                        Ok((kind, body)) => {
                            if packet_id(&body) == Some(id) {
                                let _ = reply.send(Ok((kind, body)));
                                break;
                            }
                            if let Some(other) = packet_id(&body) {
                                cached.insert(other, (kind, body));
                            }
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            return;
                        }
                    }
                }
            }
        }
    }
}

fn packet_id(body: &[u8]) -> Option<u32> {
    if body.len() < 4 {
        return None;
    }
    Some(u32::from_be_bytes([body[0], body[1], body[2], body[3]]))
}

pub struct RawSftpSession {
    commands: Mutex<Option<Sender<Command>>>,
    next_id: AtomicU32,
    timeout_secs: AtomicU64,
    limits: Mutex<Limits>,
    io_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for RawSftpSession {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.commands.lock() {
            if let Some(tx) = guard.take() {
                let _ = tx.send(Command::Shutdown);
            }
        }
        if let Ok(mut handle) = self.io_thread.lock() {
            if let Some(handle) = handle.take() {
                let _ = handle.join();
            }
        }
    }
}

impl RawSftpSession {
    pub fn new<S>(stream: S) -> Self
    where
        S: Read + Write + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<Command>();
        let handle = std::thread::Builder::new()
            .name("risuko-sftp-io".into())
            .spawn(move || io_thread(stream, rx))
            .ok();
        Self {
            commands: Mutex::new(Some(tx)),
            next_id: AtomicU32::new(1),
            timeout_secs: AtomicU64::new(30),
            limits: Mutex::new(Limits::default()),
            io_thread: Mutex::new(handle),
        }
    }

    pub fn set_timeout(&self, secs: u64) {
        self.timeout_secs.store(secs, Ordering::Relaxed);
    }

    pub fn set_limits(&self, limits: Limits) {
        *self.limits.lock().unwrap_or_else(|e| e.into_inner()) = limits;
    }

    fn send_command(&self, command: Command, reply: &mpsc::Receiver<PacketResult>) -> PacketResult {
        {
            let guard = self.commands.lock().unwrap_or_else(|e| e.into_inner());
            let Some(tx) = guard.as_ref() else {
                return Err(SftpError::Io("session closed".into()));
            };
            if tx.send(command).is_err() {
                return Err(SftpError::Io("session closed".into()));
            }
        }
        let secs = self.timeout_secs.load(Ordering::Relaxed);
        if secs > 0 {
            match reply.recv_timeout(Duration::from_secs(secs)) {
                Ok(result) => result,
                Err(RecvTimeoutError::Timeout) => Err(SftpError::Timeout),
                Err(RecvTimeoutError::Disconnected) => {
                    Err(SftpError::UnexpectedBehavior("session closed".into()))
                }
            }
        } else {
            reply
                .recv()
                .map_err(|_| SftpError::UnexpectedBehavior("session closed".into()))?
        }
    }

    fn request(&self, id: u32, packet: Vec<u8>) -> Result<(u8, Vec<u8>), SftpError> {
        if let Some(max) = self
            .limits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .packet_len
        {
            if packet.len() as u64 > max {
                return Err(SftpError::Limited(format!(
                    "packet length {} exceeds server limit {}",
                    packet.len(),
                    max
                )));
            }
        }
        let (tx, rx) = mpsc::channel();
        self.send_command(
            Command::Request {
                id,
                packet,
                reply: tx,
            },
            &rx,
        )
    }

    pub fn init(&self) -> Result<Version, SftpError> {
        let (tx, rx) = mpsc::channel();
        let (kind, body) = self.send_command(Command::Init(tx), &rx)?;
        if kind != SSH_FXP_VERSION {
            return Err(SftpError::UnexpectedPacket);
        }
        let mut cur = Cursor::new(&body);
        let _version = cur.read_u32()?;
        let mut extensions = HashMap::new();
        while !cur.is_empty() {
            let k = cur.read_string()?;
            let v = cur.read_string()?;
            extensions.insert(k, v);
        }
        Ok(Version { extensions })
    }

    pub fn limits(&self) -> Result<LimitsExtension, SftpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut buf = PacketBuilder::new(SSH_FXP_EXTENDED, id);
        buf.put_str(LIMITS_EXT);
        let (kind, body) = self.request(id, buf.finish())?;
        match kind {
            SSH_FXP_EXTENDED_REPLY => {
                let mut cur = Cursor::new(&body);
                let _id = cur.read_u32()?;
                let max_packet_len = cur.read_u64()?;
                let max_read_len = cur.read_u64()?;
                let max_write_len = cur.read_u64()?;
                let _max_open_handles = cur.read_u64()?;
                Ok(LimitsExtension {
                    max_packet_len,
                    max_read_len,
                    max_write_len,
                })
            }
            SSH_FXP_STATUS => Err(parse_status(&body)),
            _ => Err(SftpError::UnexpectedPacket),
        }
    }

    pub fn stat(&self, path: &str) -> Result<AttrsReply, SftpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut buf = PacketBuilder::new(SSH_FXP_STAT, id);
        buf.put_str(path);
        let (kind, body) = self.request(id, buf.finish())?;
        match kind {
            SSH_FXP_ATTRS => {
                let mut cur = Cursor::new(&body);
                let _id = cur.read_u32()?;
                Ok(AttrsReply {
                    attrs: parse_attrs(&mut cur)?,
                })
            }
            SSH_FXP_STATUS => Err(parse_status(&body)),
            _ => Err(SftpError::UnexpectedPacket),
        }
    }

    pub fn open(&self, path: &str, flags: OpenFlags) -> Result<HandleReply, SftpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut buf = PacketBuilder::new(SSH_FXP_OPEN, id);
        buf.put_str(path);
        buf.put_u32(flags.0);
        buf.put_u32(0);
        let (kind, body) = self.request(id, buf.finish())?;
        match kind {
            SSH_FXP_HANDLE => {
                let mut cur = Cursor::new(&body);
                let _id = cur.read_u32()?;
                Ok(HandleReply {
                    handle: cur.read_bytes()?.to_vec(),
                })
            }
            SSH_FXP_STATUS => Err(parse_status(&body)),
            _ => Err(SftpError::UnexpectedPacket),
        }
    }

    pub fn close(&self, handle: &[u8]) -> Result<(), SftpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut buf = PacketBuilder::new(SSH_FXP_CLOSE, id);
        buf.put_bytes(handle);
        let (kind, body) = self.request(id, buf.finish())?;
        expect_ok_status(kind, &body)
    }

    pub fn read(&self, handle: &[u8], offset: u64, len: u32) -> Result<DataReply, SftpError> {
        if let Some(max) = self
            .limits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read_len
        {
            if u64::from(len) > max {
                return Err(SftpError::Limited(format!(
                    "read length {len} exceeds server limit {max}"
                )));
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut buf = PacketBuilder::new(SSH_FXP_READ, id);
        buf.put_bytes(handle);
        buf.put_u64(offset);
        buf.put_u32(len);
        let (kind, body) = self.request(id, buf.finish())?;
        match kind {
            SSH_FXP_DATA => {
                let mut cur = Cursor::new(&body);
                let _id = cur.read_u32()?;
                Ok(DataReply {
                    data: cur.read_bytes()?.to_vec(),
                })
            }
            SSH_FXP_STATUS => Err(parse_status(&body)),
            _ => Err(SftpError::UnexpectedPacket),
        }
    }

    pub fn write(&self, handle: &[u8], offset: u64, data: &[u8]) -> Result<(), SftpError> {
        if let Some(max) = self
            .limits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_len
        {
            if data.len() as u64 > max {
                return Err(SftpError::Limited(format!(
                    "write length {} exceeds server limit {max}",
                    data.len()
                )));
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let packet = encode_write_packet(id, handle, offset, data);
        let (kind, body) = self.request(id, packet)?;
        expect_ok_status(kind, &body)
    }

    pub fn mkdir(&self, path: &str) -> Result<(), SftpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut buf = PacketBuilder::new(SSH_FXP_MKDIR, id);
        buf.put_str(path);
        buf.put_u32(0);
        let (kind, body) = self.request(id, buf.finish())?;
        expect_ok_status(kind, &body)
    }

    pub fn remove(&self, path: &str) -> Result<(), SftpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut buf = PacketBuilder::new(SSH_FXP_REMOVE, id);
        buf.put_str(path);
        let (kind, body) = self.request(id, buf.finish())?;
        expect_ok_status(kind, &body)
    }

    pub fn rename(&self, old: &str, new: &str) -> Result<(), SftpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut buf = PacketBuilder::new(SSH_FXP_RENAME, id);
        buf.put_str(old);
        buf.put_str(new);
        let (kind, body) = self.request(id, buf.finish())?;
        expect_ok_status(kind, &body)
    }
}

pub fn encode_write_packet(id: u32, handle: &[u8], offset: u64, data: &[u8]) -> Vec<u8> {
    let body_len = 1 + 4 + 4 + handle.len() + 8 + 4 + data.len();
    let mut out = Vec::with_capacity(4 + body_len);
    out.extend_from_slice(&(body_len as u32).to_be_bytes());
    out.push(SSH_FXP_WRITE);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&(handle.len() as u32).to_be_bytes());
    out.extend_from_slice(handle);
    out.extend_from_slice(&offset.to_be_bytes());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

fn expect_ok_status(kind: u8, body: &[u8]) -> Result<(), SftpError> {
    if kind != SSH_FXP_STATUS {
        return Err(SftpError::UnexpectedPacket);
    }
    match parse_status(body) {
        SftpError::Status(s) if s.status_code == StatusCode::Ok => Ok(()),
        err => Err(err),
    }
}

fn parse_status(body: &[u8]) -> SftpError {
    let mut cur = Cursor::new(body);
    let Ok(_id) = cur.read_u32() else {
        return SftpError::UnexpectedPacket;
    };
    let Ok(code) = cur.read_u32() else {
        return SftpError::UnexpectedPacket;
    };
    let error_message = cur.read_string().unwrap_or_default();
    let _language_tag = cur.read_string().unwrap_or_default();
    SftpError::Status(Status {
        status_code: StatusCode::from_u32(code),
        error_message,
    })
}

fn parse_attrs(cur: &mut Cursor<'_>) -> Result<FileAttributes, SftpError> {
    let flags = cur.read_u32()?;
    let size = if flags & ATTR_SIZE != 0 {
        Some(cur.read_u64()?)
    } else {
        None
    };
    if flags & ATTR_UIDGID != 0 {
        let _ = cur.read_u32()?;
        let _ = cur.read_u32()?;
    }
    if flags & ATTR_PERMISSIONS != 0 {
        let _ = cur.read_u32()?;
    }
    let mtime = if flags & ATTR_ACMODTIME != 0 {
        let _atime = cur.read_u32()?;
        Some(cur.read_u32()?)
    } else {
        None
    };
    if flags & ATTR_EXTENDED != 0 {
        let count = cur.read_u32()?;
        for _ in 0..count {
            let _ = cur.read_bytes()?;
            let _ = cur.read_bytes()?;
        }
    }
    Ok(FileAttributes { size, mtime })
}

struct PacketBuilder {
    buf: Vec<u8>,
}

impl PacketBuilder {
    fn new(kind: u8, id: u32) -> Self {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&[0u8; 4]);
        buf.push(kind);
        buf.extend_from_slice(&id.to_be_bytes());
        Self { buf }
    }

    fn put_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn put_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }

    fn put_bytes(&mut self, b: &[u8]) {
        self.put_u32(b.len() as u32);
        self.buf.extend_from_slice(b);
    }

    fn put_str(&mut self, s: &str) {
        self.put_bytes(s.as_bytes());
    }

    fn finish(mut self) -> Vec<u8> {
        let len = (self.buf.len() - 4) as u32;
        self.buf[..4].copy_from_slice(&len.to_be_bytes());
        self.buf
    }
}

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], SftpError> {
        let end = self.pos.checked_add(n).ok_or(SftpError::UnexpectedPacket)?;
        if end > self.data.len() {
            return Err(SftpError::UnexpectedPacket);
        }
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u32(&mut self) -> Result<u32, SftpError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, SftpError> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8], SftpError> {
        let len = self.read_u32()? as usize;
        self.take(len)
    }

    fn read_string(&mut self) -> Result<String, SftpError> {
        let bytes = self.read_bytes()?;
        Ok(String::from_utf8_lossy(bytes).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

    fn read_wire_frame<R: Read>(reader: &mut R) -> (u8, u32, Vec<u8>) {
        let mut len_buf = [0u8; 4];
        reader.read_exact(&mut len_buf).unwrap();
        let len = u32::from_be_bytes(len_buf) as usize;
        let mut body = vec![0u8; len];
        reader.read_exact(&mut body).unwrap();
        let kind = body[0];
        let id = u32::from_be_bytes([body[1], body[2], body[3], body[4]]);
        (kind, id, body[1..].to_vec())
    }

    fn status_frame(id: u32, code: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(SSH_FXP_STATUS);
        body.extend_from_slice(&id.to_be_bytes());
        body.extend_from_slice(&code.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes());
        body.extend_from_slice(&0u32.to_be_bytes());
        let mut frame = Vec::new();
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        frame
    }

    fn version_frame() -> Vec<u8> {
        let mut body = Vec::new();
        body.push(SSH_FXP_VERSION);
        body.extend_from_slice(&3u32.to_be_bytes());
        body.extend_from_slice(&(b"limits@openssh.com".len() as u32).to_be_bytes());
        body.extend_from_slice(b"limits@openssh.com");
        body.extend_from_slice(&0u32.to_be_bytes());
        let mut frame = Vec::new();
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        frame
    }

    fn attrs_frame(id: u32, size: u64, mtime: u32) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(SSH_FXP_ATTRS);
        body.extend_from_slice(&id.to_be_bytes());
        body.extend_from_slice(&(ATTR_SIZE | ATTR_ACMODTIME).to_be_bytes());
        body.extend_from_slice(&size.to_be_bytes());
        body.extend_from_slice(&1u32.to_be_bytes());
        body.extend_from_slice(&mtime.to_be_bytes());
        let mut frame = Vec::new();
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        frame
    }

    fn handle_frame(id: u32, handle: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(SSH_FXP_HANDLE);
        body.extend_from_slice(&id.to_be_bytes());
        body.extend_from_slice(&(handle.len() as u32).to_be_bytes());
        body.extend_from_slice(handle);
        let mut frame = Vec::new();
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        frame
    }

    fn data_frame(id: u32, data: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(SSH_FXP_DATA);
        body.extend_from_slice(&id.to_be_bytes());
        body.extend_from_slice(&(data.len() as u32).to_be_bytes());
        body.extend_from_slice(data);
        let mut frame = Vec::new();
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        frame
    }

    #[test]
    fn request_round_trip_over_tcp() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (kind, id, body) = read_wire_frame(&mut stream);
            assert_eq!(kind, SSH_FXP_INIT);
            assert_eq!(id, 3);
            stream.write_all(&version_frame()).unwrap();
            let (_kind, id, _) = read_wire_frame(&mut stream);
            stream.write_all(&attrs_frame(id, 1024, 77)).unwrap();
            let (_kind, id, _) = read_wire_frame(&mut stream);
            stream.write_all(&status_frame(id, 2)).unwrap();
        });
        let stream = TcpStream::connect(addr).unwrap();
        let session = RawSftpSession::new(stream);
        let version = session.init().unwrap();
        assert!(version.extensions.contains_key("limits@openssh.com"));
        let attrs = session.stat("/x").unwrap().attrs;
        assert_eq!(attrs.size, Some(1024));
        assert_eq!(attrs.mtime, Some(77));
        let err = session.mkdir("/x").unwrap_err();
        assert!(matches!(err, SftpError::Status(s) if s.status_code == StatusCode::NoSuchFile));
        server.join().unwrap();
    }

    #[test]
    fn request_times_out_when_server_never_answers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (kind, _, _) = read_wire_frame(&mut stream);
            assert_eq!(kind, SSH_FXP_INIT);
            stream.write_all(&version_frame()).unwrap();
            let _ = read_wire_frame(&mut stream);
            std::thread::sleep(Duration::from_millis(1200));
        });
        let stream = TcpStream::connect(addr).unwrap();
        let session = RawSftpSession::new(stream);
        session.init().unwrap();
        session.set_timeout(1);
        let started = std::time::Instant::now();
        let err = session.mkdir("/x").unwrap_err();
        assert!(matches!(err, SftpError::Timeout), "{err:?}");
        assert!(started.elapsed() >= Duration::from_millis(900));
        drop(session);
        server.join().unwrap();
    }

    fn extended_reply_frame(id: u32, values: [u64; 4]) -> Vec<u8> {
        let mut body = Vec::new();
        body.push(SSH_FXP_EXTENDED_REPLY);
        body.extend_from_slice(&id.to_be_bytes());
        for v in values {
            body.extend_from_slice(&v.to_be_bytes());
        }
        let mut frame = Vec::new();
        frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
        frame.extend_from_slice(&body);
        frame
    }

    #[test]
    fn limits_open_write_read_close_round_trip() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let (kind, _, _) = read_wire_frame(&mut stream);
            assert_eq!(kind, SSH_FXP_INIT);
            stream.write_all(&version_frame()).unwrap();

            let (kind, id, _) = read_wire_frame(&mut stream);
            assert_eq!(kind, SSH_FXP_EXTENDED);
            stream
                .write_all(&extended_reply_frame(id, [100_000, 32_000, 16_000, 8]))
                .unwrap();

            let (kind, id, _) = read_wire_frame(&mut stream);
            assert_eq!(kind, SSH_FXP_OPEN);
            stream.write_all(&handle_frame(id, b"h1")).unwrap();

            let (kind, id, body) = read_wire_frame(&mut stream);
            assert_eq!(kind, SSH_FXP_WRITE);
            assert_eq!(&body[4..8], &2u32.to_be_bytes());
            assert_eq!(&body[8..10], b"h1");
            assert_eq!(&body[18..22], &3u32.to_be_bytes());
            assert_eq!(&body[22..25], b"xyz");
            stream.write_all(&status_frame(id, 0)).unwrap();

            let (kind, id, _) = read_wire_frame(&mut stream);
            assert_eq!(kind, SSH_FXP_READ);
            stream.write_all(&data_frame(id, b"abc")).unwrap();

            let (kind, id, _) = read_wire_frame(&mut stream);
            assert_eq!(kind, SSH_FXP_CLOSE);
            stream.write_all(&status_frame(id, 0)).unwrap();

            let (kind, id, _) = read_wire_frame(&mut stream);
            assert_eq!(kind, SSH_FXP_RENAME);
            stream.write_all(&status_frame(id, 0)).unwrap();
        });
        let stream = TcpStream::connect(addr).unwrap();
        let session = RawSftpSession::new(stream);
        session.init().unwrap();
        let limits = session.limits().unwrap();
        assert_eq!(limits.max_packet_len, 100_000);
        assert_eq!(limits.max_read_len, 32_000);
        assert_eq!(limits.max_write_len, 16_000);
        session.set_limits(limits.into());
        let handle = session
            .open("/x", OpenFlags::WRITE | OpenFlags::CREATE)
            .unwrap()
            .handle;
        session.write(&handle, 0, b"xyz").unwrap();
        assert_eq!(session.read(&handle, 0, 10).unwrap().data, b"abc");
        session.close(&handle).unwrap();
        session.rename("/x", "/y").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn write_packet_layout_matches_protocol() {
        let packet = encode_write_packet(9, b"h", 5, b"abc");
        assert_eq!(
            u32::from_be_bytes(packet[..4].try_into().unwrap()) as usize,
            packet.len() - 4
        );
        assert_eq!(packet[4], SSH_FXP_WRITE);
        assert_eq!(u32::from_be_bytes(packet[5..9].try_into().unwrap()), 9);
    }
}
