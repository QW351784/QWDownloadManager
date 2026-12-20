//! 逐行移植自 Ghost Downloader 3 `features/bili_pack/danmaku.py`：
//! 弹幕 protobuf 分段解码（`parseVarint`/`parseFields`/`parseElem`/`parseSegment`）、
//! 去重与时间区间裁剪、分段接口抓取（阻塞 HTTP 适配）、XML/ASS 渲染。
//!
//! 上游：https://github.com/XiaoYouChR/Ghost-Downloader-3 （GPL-3.0）
//! 与本体一致按 AGPL-3.0-or-later 兼容方式移植，保留上游版权。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use serde_json::Value;

use super::bili_stream::extract_header;
use super::configure_ghost_client;
use super::task::TaskError;

pub const DANMAKU_SEG_API: &str = "https://api.bilibili.com/x/v2/dm/wbi/web/seg.so";
pub const SEGMENT_SECONDS: i64 = 360;
pub const MAX_CONCURRENCY: usize = 3;
pub const MAX_PROBE_SEGMENTS: usize = 200;
pub const SCROLL_DURATION: f64 = 12.0;
pub const FIXED_DURATION: f64 = 5.0;
pub const BASE_FONT_SIZE: i64 = 38;
pub const TRACK_SLOT_HEIGHT: f64 = 44.0;
pub const TRACK_MARGIN_Y: f64 = 10.0;

/// 对应上游 `danmaku.py::DanmakuItem`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DanmakuItem {
    pub id: u64,
    pub progress_ms: i64,
    pub mode: i64,
    pub fontsize: i64,
    pub color: u32,
    pub mid_hash: String,
    pub content: String,
    pub ctime: i64,
    pub weight: i64,
    pub pool: i64,
    pub id_str: String,
}

impl Default for DanmakuItem {
    fn default() -> Self {
        Self {
            id: 0,
            progress_ms: 0,
            mode: 1,
            fontsize: 25,
            color: 0xFFFFFF,
            mid_hash: String::new(),
            content: String::new(),
            ctime: 0,
            weight: 0,
            pool: 0,
            id_str: String::new(),
        }
    }
}

/// 对应上游 `danmaku.py::parseVarint`。
pub fn parse_varint(buf: &[u8], mut pos: usize) -> Result<(u64, usize), String> {
    let mut value: u64 = 0;
    let mut shift: u32 = 0;
    let length = buf.len();
    while pos < length {
        let byte = buf[pos];
        pos += 1;
        if shift >= 64 {
            return Err("varint 长度超出 64 位上限".to_string());
        }
        value |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            return Ok((value, pos));
        }
        shift += 7;
        if shift > 63 {
            return Err("varint 长度超出 64 位上限".to_string());
        }
    }
    Err("varint 数据被截断".to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FieldValue<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

/// 对应上游 `danmaku.py::parseFields`：wire type 0/2 解码，1/5 跳过，其余或截断即停止。
fn parse_fields(buf: &[u8]) -> Vec<(u64, FieldValue<'_>)> {
    let mut fields = Vec::new();
    let mut pos = 0;
    let length = buf.len();
    while pos < length {
        let Ok((tag, next)) = parse_varint(buf, pos) else {
            break;
        };
        pos = next;
        let field_num = tag >> 3;
        let wire_type = tag & 7;
        match wire_type {
            0 => match parse_varint(buf, pos) {
                Ok((value, next)) => {
                    pos = next;
                    fields.push((field_num, FieldValue::Int(value)));
                }
                Err(_) => break,
            },
            2 => match parse_varint(buf, pos) {
                Ok((size, next)) => {
                    let end = next.saturating_add(size as usize);
                    if end > length {
                        break;
                    }
                    fields.push((field_num, FieldValue::Bytes(&buf[next..end])));
                    pos = end;
                }
                Err(_) => break,
            },
            1 | 5 => {
                let end = pos + if wire_type == 1 { 8 } else { 4 };
                if end > length {
                    break;
                }
                pos = end;
            }
            _ => break,
        }
    }
    fields
}

/// 对应上游 `danmaku.py::parseElem`。
pub fn parse_elem(buf: &[u8]) -> Option<DanmakuItem> {
    let mut ints: BTreeMap<u64, u64> = BTreeMap::new();
    let mut strs: BTreeMap<u64, String> = BTreeMap::new();
    for (field_num, value) in parse_fields(buf) {
        match value {
            FieldValue::Int(number) => {
                ints.insert(field_num, number);
            }
            FieldValue::Bytes(bytes) => {
                if matches!(field_num, 6 | 7 | 12) {
                    strs.insert(field_num, String::from_utf8_lossy(bytes).into_owned());
                }
            }
        }
    }
    let content = strs.get(&7).cloned().unwrap_or_default();
    if content.is_empty() {
        return None;
    }
    let raw_progress = (ints.get(&2).copied().unwrap_or(0) & 0xFFFFFFFF) as u32;
    let progress_ms = if raw_progress >= 0x8000_0000 {
        i64::from(raw_progress) - 0x1_0000_0000
    } else {
        i64::from(raw_progress)
    }
    .max(0);
    let elem_id = ints.get(&1).copied().unwrap_or(0);
    let nonzero = |key: u64, default: i64| -> i64 {
        match ints.get(&key).copied().unwrap_or(0) {
            0 => default,
            value => value as i64,
        }
    };
    let id_str = strs
        .get(&12)
        .cloned()
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| {
            if elem_id != 0 {
                elem_id.to_string()
            } else {
                String::new()
            }
        });
    Some(DanmakuItem {
        id: elem_id,
        progress_ms,
        mode: nonzero(3, 1),
        fontsize: nonzero(4, 25),
        color: ints.get(&5).copied().unwrap_or(0) as u32,
        mid_hash: strs.get(&6).cloned().unwrap_or_default(),
        content,
        ctime: ints.get(&8).copied().unwrap_or(0) as i64,
        weight: ints.get(&9).copied().unwrap_or(0) as i64,
        pool: ints.get(&11).copied().unwrap_or(0) as i64,
        id_str,
    })
}

/// 对应上游 `danmaku.py::parseSegment`。
pub fn parse_segment(buf: &[u8]) -> (Vec<DanmakuItem>, bool) {
    let mut items = Vec::new();
    let mut is_closed = false;
    for (field_num, value) in parse_fields(buf) {
        if field_num == 1 {
            if let FieldValue::Bytes(bytes) = value {
                if let Some(item) = parse_elem(bytes) {
                    items.push(item);
                }
            }
        } else if field_num == 2 && matches!(value, FieldValue::Int(1)) {
            is_closed = true;
        }
    }
    (items, is_closed)
}

/// 对应上游 `danmaku.py::buildFilteredItems`：按非零 id 去重、裁剪时间区间、扣减起点并排序。
pub fn build_filtered_items(
    items: &[DanmakuItem],
    start_time: i64,
    end_time: i64,
) -> Vec<DanmakuItem> {
    let mut deduped = Vec::new();
    let mut seen_ids: HashSet<u64> = HashSet::new();
    let start_ms = start_time.max(0) * 1000;
    let end_ms = end_time * 1000;
    for item in items {
        if item.id != 0 {
            if !seen_ids.insert(item.id) {
                continue;
            }
        }
        if item.progress_ms < start_ms || (end_ms > 0 && item.progress_ms > end_ms) {
            continue;
        }
        let mut cloned = item.clone();
        if start_ms > 0 {
            cloned.progress_ms -= start_ms;
        }
        deduped.push(cloned);
    }
    deduped.sort_by(|left, right| (left.progress_ms, left.id).cmp(&(right.progress_ms, right.id)));
    deduped
}

pub type SignParams<'a> = &'a dyn Fn(BTreeMap<String, String>) -> BTreeMap<String, String>;

fn build_danmaku_client(
    headers: &HashMap<String, String>,
) -> Result<reqwest::blocking::Client, TaskError> {
    let referer = extract_header(headers, "referer", "https://www.bilibili.com");
    let cookie = extract_header(headers, "cookie", "");
    let mut builder = configure_ghost_client(reqwest::blocking::Client::builder())
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60))
        .default_headers({
            let mut map = reqwest::header::HeaderMap::new();
            if let Ok(value) = reqwest::header::HeaderValue::from_str(&referer) {
                map.insert(reqwest::header::REFERER, value);
            }
            if !cookie.is_empty() {
                if let Ok(value) = reqwest::header::HeaderValue::from_str(&cookie) {
                    map.insert(reqwest::header::COOKIE, value);
                }
            }
            map
        });
    builder
        .build()
        .map_err(|error| TaskError::new("Bilibili 弹幕请求失败").with_param("detail", error))
}

/// 对应上游 `danmaku.py::fetchSegment`。
pub fn fetch_segment(
    client: &reqwest::blocking::Client,
    base_url: &str,
    cid: i64,
    aid: i64,
    segment_index: i64,
    sign_params: Option<SignParams<'_>>,
) -> Result<(Vec<DanmakuItem>, bool, usize), TaskError> {
    let mut params: BTreeMap<String, String> = BTreeMap::new();
    params.insert("type".to_string(), "1".to_string());
    params.insert("oid".to_string(), cid.to_string());
    params.insert("segment_index".to_string(), segment_index.to_string());
    if aid > 0 {
        params.insert("pid".to_string(), aid.to_string());
    }
    if let Some(sign) = sign_params {
        params = sign(params);
    }
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(params.iter())
        .finish();
    let url = format!("{base_url}?{query}");
    let response = client
        .get(&url)
        .send()
        .map_err(|error| TaskError::new("Bilibili 弹幕请求失败").with_param("detail", error))?;
    let status = response.status().as_u16();
    if status == 412 {
        return Err(TaskError::new(
            "Bilibili 拦截了弹幕请求（412 风控），请稍后再试",
        ));
    }
    if status == 304 {
        return Ok((Vec::new(), false, 0));
    }
    if !response.status().is_success() {
        return Err(
            TaskError::new("Bilibili 弹幕请求失败（{status}）").with_param("status", status)
        );
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if content_type.contains("application/json") {
        let payload: Value = response
            .json()
            .map_err(|error| TaskError::new("获取弹幕失败").with_param("detail", error))?;
        let code = payload.get("code").and_then(Value::as_i64);
        if let Some(code) = code {
            if code != 0 {
                let message = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("获取弹幕失败");
                return Err(TaskError::new(message));
            }
        }
        return Ok((Vec::new(), false, 0));
    }
    let raw = response
        .bytes()
        .map_err(|error| TaskError::new("读取弹幕响应失败").with_param("detail", error))?;
    if raw.is_empty() {
        return Ok((Vec::new(), false, 0));
    }
    let (items, is_closed) = parse_segment(&raw);
    Ok((items, is_closed, raw.len()))
}

/// 弹幕抓取参数集合（对应上游 `fetchDanmaku` 关键字参数）。
pub struct DanmakuFetchOptions<'a> {
    pub base_url: &'a str,
    pub cid: i64,
    pub aid: i64,
    pub duration: i64,
    pub start_time: i64,
    pub end_time: i64,
    pub headers: &'a HashMap<String, String>,
    pub sign_params: Option<SignParams<'a>>,
}

/// 对应上游 `danmaku.py::fetchDanmaku`（阻塞串行化：按段顺序抓取，遇到关闭标记即返回空）。
pub fn fetch_danmaku(
    options: &DanmakuFetchOptions<'_>,
    mut on_progress: Option<&mut dyn FnMut(usize, usize, usize)>,
) -> Result<Vec<DanmakuItem>, TaskError> {
    let client = build_danmaku_client(options.headers)?;
    let first = options.start_time.max(0) / SEGMENT_SECONDS + 1;
    let effective_end = if options.end_time > 0 {
        options.end_time
    } else {
        options.duration
    };
    let mut raw_items: Vec<DanmakuItem> = Vec::new();
    if effective_end > 0 {
        let last = first.max((effective_end - 1) / SEGMENT_SECONDS + 1);
        let total = (last - first + 1) as usize;
        let mut done = 0usize;
        for segment_index in first..=last {
            let (items, seg_closed, byte_count) = fetch_segment(
                &client,
                options.base_url,
                options.cid,
                options.aid,
                segment_index,
                options.sign_params,
            )?;
            done += 1;
            if let Some(callback) = on_progress.as_deref_mut() {
                callback(done, total, byte_count);
            }
            if seg_closed {
                return Ok(Vec::new());
            }
            raw_items.extend(items);
        }
    } else {
        for offset in 0..MAX_PROBE_SEGMENTS {
            let (items, seg_closed, byte_count) = fetch_segment(
                &client,
                options.base_url,
                options.cid,
                options.aid,
                first + offset as i64,
                options.sign_params,
            )?;
            if let Some(callback) = on_progress.as_deref_mut() {
                callback(offset + 1, 0, byte_count);
            }
            if seg_closed {
                return Ok(Vec::new());
            }
            if byte_count == 0 {
                break;
            }
            raw_items.extend(items);
        }
    }
    Ok(build_filtered_items(
        &raw_items,
        options.start_time,
        options.end_time,
    ))
}

fn strip_xml_invalid(text: &str) -> String {
    text.chars()
        .filter(|ch| {
            let code = *ch as u32;
            !(code <= 0x08 || code == 0x0B || code == 0x0C || (0x0E..=0x1F).contains(&code))
        })
        .collect()
}

/// 对应上游 `danmaku.py::toXmlText`（Python `html.escape(..., quote=True)` 语义）。
pub fn to_xml_text(text: &str) -> String {
    let cleaned = strip_xml_invalid(text);
    let mut out = String::with_capacity(cleaned.len());
    for ch in cleaned.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

/// 对应上游 `danmaku.py::toXml`。
pub fn to_xml(items: &[DanmakuItem], cid: i64) -> String {
    let mut lines = vec![
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>".to_string(),
        "<i>".to_string(),
        "    <chatserver>chat.bilibili.com</chatserver>".to_string(),
        format!("    <chatid>{cid}</chatid>"),
        "    <mission>0</mission>".to_string(),
        format!("    <maxlimit>{}</maxlimit>", items.len().max(1500)),
        format!(
            "    <state>{}</state>",
            if items.is_empty() { 1 } else { 0 }
        ),
        "    <real_name>0</real_name>".to_string(),
        "    <source>k-v</source>".to_string(),
    ];
    for item in items {
        let id_text = if !item.id_str.is_empty() {
            item.id_str.clone()
        } else if item.id != 0 {
            item.id.to_string()
        } else {
            "0".to_string()
        };
        let p_attr = format!(
            "{:.5},{},{},{},{},{},{},{},{}",
            item.progress_ms as f64 / 1000.0,
            item.mode,
            item.fontsize,
            item.color,
            item.ctime,
            item.pool,
            to_xml_text(&item.mid_hash),
            to_xml_text(&id_text),
            item.weight,
        );
        lines.push(format!(
            "    <d p=\"{}\">{}</d>",
            p_attr,
            to_xml_text(&item.content)
        ));
    }
    lines.push("</i>".to_string());
    format!("{}\n", lines.join("\n"))
}

/// 对应上游 `danmaku.py::toAssTime`。
pub fn to_ass_time(ms: i64) -> String {
    let total_cs = ms.max(0) / 10;
    let cs = total_cs % 100;
    let total_sec = total_cs / 100;
    let seconds = total_sec % 60;
    let minutes = (total_sec / 60) % 60;
    let hours = total_sec / 3600;
    format!("{hours}:{minutes:02}:{seconds:02}.{cs:02}")
}

/// 对应上游 `danmaku.py::toAssText`。
pub fn to_ass_text(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = ch as u32;
        if code <= 0x09 || (0x0B..=0x1F).contains(&code) {
            continue;
        }
        cleaned.push(ch);
    }
    let cleaned = cleaned.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(cleaned.len());
    for ch in cleaned.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '{' => out.push_str("\\{"),
            '}' => out.push_str("\\}"),
            '\n' => out.push_str("\\N"),
            _ => out.push(ch),
        }
    }
    out
}

/// 对应上游 `danmaku.py::toTextWidth`。
pub fn to_text_width(text: &str, font_px: i64) -> i64 {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut max_units = 0.0_f64;
    for line in normalized.split('\n') {
        let units: f64 = line
            .chars()
            .map(|ch| if (ch as u32) < 128 { 0.55 } else { 1.0 })
            .sum();
        if units > max_units {
            max_units = units;
        }
    }
    font_px.max((max_units * font_px as f64).ceil() as i64 + 4)
}

/// 对应上游 `danmaku.py::pickTrack`。
pub fn pick_track(ready_at: &[f64], start_sec: f64, span: usize) -> usize {
    if ready_at.is_empty() {
        return 0;
    }
    let span = span.max(1).min(ready_at.len());
    let mut best_slot = 0usize;
    let mut best_ready = f64::INFINITY;
    for slot in 0..=(ready_at.len() - span) {
        let slot_ready = ready_at[slot..slot + span]
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        if start_sec >= slot_ready {
            return slot;
        }
        if slot_ready < best_ready {
            best_ready = slot_ready;
            best_slot = slot;
        }
    }
    best_slot
}

/// 对应上游 `danmaku.py::buildStyleOverrides`。
pub fn build_style_overrides(color: u32, font_px: i64) -> String {
    let mut tags: Vec<String> = Vec::new();
    if font_px != BASE_FONT_SIZE {
        tags.push(format!("\\fs{font_px}"));
    }
    let rgb = color & 0xFFFFFF;
    if rgb != 0xFFFFFF {
        let r = (rgb >> 16) & 0xFF;
        let g = (rgb >> 8) & 0xFF;
        let b = rgb & 0xFF;
        tags.push(format!("\\c&H{b:02X}{g:02X}{r:02X}&"));
        if 0.299 * f64::from(r) + 0.587 * f64::from(g) + 0.114 * f64::from(b) < 32.0 {
            tags.push("\\3c&HFFFFFF&".to_string());
        }
    }
    tags.concat()
}

/// 对应上游 `danmaku.py::toAss`。
pub fn to_ass(items: &[DanmakuItem], width: i64, height: i64, rotate: i64, title: &str) -> String {
    let (mut width, mut height) = (width, height);
    if rotate == 1 || rotate == 3 {
        std::mem::swap(&mut width, &mut height);
    }
    let (play_res_x, play_res_y) = if width <= 0 || height <= 0 {
        (1920_f64, 1080_f64)
    } else if width >= height {
        (
            ((width as f64 * 1080.0 / height as f64).round_ties_even() as i64).max(1) as f64,
            1080.0,
        )
    } else {
        (
            1080.0,
            ((height as f64 * 1080.0 / width as f64).round_ties_even() as i64).max(1) as f64,
        )
    };
    let title_clean: String = title
        .chars()
        .filter(|ch| {
            let code = *ch as u32;
            !(code <= 0x09 || (0x0B..=0x1F).contains(&code))
        })
        .collect();
    let safe_title = title_clean
        .replace('\r', " ")
        .replace('\n', " ")
        .trim()
        .to_string();
    let safe_title = if safe_title.is_empty() {
        "Danmaku".to_string()
    } else {
        safe_title
    };
    let mut lines: Vec<String> = vec![
        "[Script Info]".to_string(),
        format!("Title: {safe_title}"),
        "ScriptType: v4.00+".to_string(),
        format!("PlayResX: {}", play_res_x as i64),
        format!("PlayResY: {}", play_res_y as i64),
        "WrapStyle: 2".to_string(),
        "ScaledBorderAndShadow: yes".to_string(),
        String::new(),
        "[V4+ Styles]".to_string(),
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding".to_string(),
        "Style: Danmaku,Microsoft YaHei,38,&H33FFFFFF,&H33FFFFFF,&H33000000,&H33000000,1,0,0,0,100,100,0,0,1,1.5,0,7,0,0,0,1".to_string(),
        String::new(),
        "[Events]".to_string(),
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text".to_string(),
    ];

    let num_slots = (((play_res_y * 0.75).trunc() as i64 - TRACK_MARGIN_Y as i64)
        / TRACK_SLOT_HEIGHT as i64)
        .max(1) as usize;
    let mut rtl_tracks: Vec<(f64, f64)> = vec![(0.0, 0.0); num_slots];
    let mut ltr_tracks: Vec<(f64, f64)> = vec![(0.0, 0.0); num_slots];
    let mut top_tracks: Vec<f64> = vec![0.0; num_slots];
    let mut bottom_tracks: Vec<f64> = vec![0.0; num_slots];

    for item in items {
        if !matches!(item.mode, 1..=6) {
            continue;
        }
        let raw_font = if item.fontsize == 0 {
            25
        } else {
            item.fontsize
        };
        let font_px = 18_i64.max((raw_font as f64 * 1.5).round_ties_even() as i64);
        let span = 1usize.max(num_slots.min(
            ((font_px + 6 + TRACK_SLOT_HEIGHT as i64 - 1) / TRACK_SLOT_HEIGHT as i64) as usize,
        ));
        let text_width = to_text_width(&item.content, font_px) as f64;
        let start_sec = item.progress_ms as f64 / 1000.0;
        let style_tags = build_style_overrides(item.color, font_px);
        let escaped_text = to_ass_text(&item.content);

        let (motion_tag, layer, end_sec);
        if matches!(item.mode, 1 | 2 | 3 | 6) {
            end_sec = start_sec + SCROLL_DURATION;
            let tracks = if item.mode == 6 {
                &mut ltr_tracks
            } else {
                &mut rtl_tracks
            };
            let lead_time = play_res_x * SCROLL_DURATION / (play_res_x + text_width);
            let ready_at: Vec<f64> = tracks
                .iter()
                .map(|(tc, end)| 0.0_f64.max(*tc).max(*end - lead_time))
                .collect();
            let slot = pick_track(&ready_at, start_sec, span);
            let tail_clear = start_sec + text_width * SCROLL_DURATION / (play_res_x + text_width);
            for entry in tracks.iter_mut().skip(slot).take(span) {
                *entry = (tail_clear, end_sec);
            }
            let y = TRACK_MARGIN_Y + slot as f64 * TRACK_SLOT_HEIGHT;
            let (x1, x2) = if item.mode == 6 {
                (-text_width, play_res_x)
            } else {
                (play_res_x, -text_width)
            };
            motion_tag = format!(
                "\\move({},{},{},{})",
                x1 as i64, y as i64, x2 as i64, y as i64
            );
            layer = 0;
        } else {
            end_sec = start_sec + FIXED_DURATION;
            let fixed_tracks = if item.mode == 5 {
                &mut top_tracks
            } else {
                &mut bottom_tracks
            };
            let slot = pick_track(fixed_tracks, start_sec, span);
            for entry in fixed_tracks.iter_mut().skip(slot).take(span) {
                *entry = end_sec;
            }
            let (y, align) = if item.mode == 5 {
                (TRACK_MARGIN_Y + slot as f64 * TRACK_SLOT_HEIGHT, 8)
            } else {
                (
                    play_res_y - TRACK_MARGIN_Y - slot as f64 * TRACK_SLOT_HEIGHT,
                    2,
                )
            };
            motion_tag = format!("\\an{align}\\pos({},{})", (play_res_x as i64) / 2, y as i64);
            layer = 1;
        }

        let start_text = to_ass_time(item.progress_ms);
        let end_text = to_ass_time((end_sec * 1000.0).round_ties_even() as i64);
        lines.push(format!(
            "Dialogue: {layer},{start_text},{end_text},Danmaku,,0,0,0,,{{{motion_tag}{style_tags}}}{escaped_text}"
        ));
    }
    format!("{}\n", lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    fn encode_varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (value & 0x7F) as u8;
            value >>= 7;
            if value != 0 {
                out.push(byte | 0x80);
            } else {
                out.push(byte);
                break;
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn encode_elem(
        elem_id: u64,
        progress_ms: i64,
        mode: i64,
        fontsize: i64,
        color: u32,
        mid_hash: &str,
        content: &str,
        ctime: i64,
        weight: i64,
        pool: i64,
        id_str: &str,
    ) -> Vec<u8> {
        fn push_varint_field(buf: &mut Vec<u8>, field: u64, value: u64) {
            if value != 0 {
                buf.extend(encode_varint((field << 3) | 0));
                buf.extend(encode_varint(value));
            }
        }
        fn push_bytes_field(buf: &mut Vec<u8>, field: u64, data: &[u8]) {
            if !data.is_empty() {
                buf.extend(encode_varint((field << 3) | 2));
                buf.extend(encode_varint(data.len() as u64));
                buf.extend(data);
            }
        }
        let mut buf = Vec::new();
        push_varint_field(&mut buf, 1, elem_id);
        push_varint_field(&mut buf, 2, progress_ms as u64);
        push_varint_field(&mut buf, 3, mode as u64);
        push_varint_field(&mut buf, 4, fontsize as u64);
        push_varint_field(&mut buf, 5, u64::from(color));
        push_bytes_field(&mut buf, 6, mid_hash.as_bytes());
        push_bytes_field(&mut buf, 7, content.as_bytes());
        push_varint_field(&mut buf, 8, ctime as u64);
        push_varint_field(&mut buf, 9, weight as u64);
        push_varint_field(&mut buf, 11, pool as u64);
        push_bytes_field(&mut buf, 12, id_str.as_bytes());
        buf
    }

    fn encode_segment(elems: &[Vec<u8>], state: i64) -> Vec<u8> {
        let mut buf = Vec::new();
        for elem in elems {
            buf.extend(encode_varint((1 << 3) | 2));
            buf.extend(encode_varint(elem.len() as u64));
            buf.extend(elem);
        }
        if state != 0 {
            buf.extend(encode_varint((2 << 3) | 0));
            buf.extend(encode_varint(state as u64));
        }
        buf
    }

    #[allow(clippy::too_many_arguments)]
    fn item(
        id: u64,
        progress_ms: i64,
        mode: i64,
        fontsize: i64,
        color: u32,
        content: &str,
    ) -> DanmakuItem {
        DanmakuItem {
            id,
            progress_ms,
            mode,
            fontsize,
            color,
            content: content.to_string(),
            ..DanmakuItem::default()
        }
    }

    #[test]
    fn parses_segment_fields_and_black_default() {
        let raw = encode_segment(
            &[
                encode_elem(
                    101,
                    12345,
                    5,
                    36,
                    0,
                    "abcd1234",
                    "黑色顶部弹幕",
                    1700000000,
                    7,
                    1,
                    "101",
                ),
                encode_elem(102, -500, 1, 25, 0xFFFFFF, "", "负时间白色", 0, 0, 0, ""),
                encode_elem(103, 100, 1, 25, 0xFFFFFF, "", "", 0, 0, 0, ""),
            ],
            0,
        );
        let (items, is_closed) = parse_segment(&raw);
        assert!(!is_closed);
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0],
            DanmakuItem {
                id: 101,
                progress_ms: 12345,
                mode: 5,
                fontsize: 36,
                color: 0,
                mid_hash: "abcd1234".to_string(),
                content: "黑色顶部弹幕".to_string(),
                ctime: 1700000000,
                weight: 7,
                pool: 1,
                id_str: "101".to_string(),
            }
        );
        assert_eq!(items[1].progress_ms, 0);
        assert_eq!(items[1].color, 0xFFFFFF);
        assert_eq!(items[1].id_str, "102");
    }

    #[test]
    fn parses_closed_and_truncated_segments() {
        let closed_raw = encode_segment(
            &[encode_elem(1, 0, 1, 25, 0xFFFFFF, "", "hello", 0, 0, 0, "")],
            1,
        );
        let (items, is_closed) = parse_segment(&closed_raw);
        assert!(is_closed);
        assert_eq!(items.len(), 1);

        let valid = encode_segment(
            &[encode_elem(
                2, 1000, 1, 25, 0xFFFFFF, "", "完整", 0, 0, 0, "",
            )],
            0,
        );
        let mut truncated = valid.clone();
        let last = encode_elem(3, 0, 1, 25, 0xFFFFFF, "", "截断", 0, 0, 0, "");
        truncated.extend(encode_varint((1 << 3) | 2));
        truncated.extend(encode_varint(last.len() as u64));
        truncated.extend(&last[..last.len() - 3]);
        let (parsed, closed_flag) = parse_segment(&truncated);
        assert!(!closed_flag);
        assert_eq!(
            parsed
                .iter()
                .map(|x| x.content.as_str())
                .collect::<Vec<_>>(),
            vec!["完整"]
        );
    }

    #[test]
    fn renders_xml_escapes_and_empty_state() {
        let mut entry = item(99, 1234, 1, 25, 16777215, "A < B & C \"D\"\u{0}\u{b}");
        entry.mid_hash = "a1b2c3d4".to_string();
        entry.ctime = 1700000000;
        entry.weight = 6;
        entry.id_str = "99".to_string();
        let xml_text = to_xml(&[entry], 12345);
        assert!(xml_text.contains("<chatid>12345</chatid>"));
        assert!(xml_text.contains("<state>0</state>"));
        assert!(xml_text.contains(
            "<d p=\"1.23400,1,25,16777215,1700000000,0,a1b2c3d4,99,6\">A &lt; B &amp; C &quot;D&quot;</d>"
        ));
        let empty = to_xml(&[], 12345);
        assert!(empty.contains("<state>1</state>"));
        assert!(empty.contains("<maxlimit>1500</maxlimit>"));
        assert!(!empty.contains("<d "));
    }

    #[test]
    fn renders_ass_landscape_portrait_and_rotation() {
        let uhd = to_ass(&[], 3840, 2160, 0, "");
        assert!(uhd.contains("PlayResX: 1920\n") && uhd.contains("PlayResY: 1080\n"));
        let portrait = to_ass(&[], 1080, 1920, 0, "");
        assert!(portrait.contains("PlayResX: 1080\n") && portrait.contains("PlayResY: 1920\n"));
        let rotated = to_ass(&[], 1920, 1080, 1, "");
        assert!(rotated.contains("PlayResX: 1080\n") && rotated.contains("PlayResY: 1920\n"));
        let fallback = to_ass(&[], 0, 0, 0, "");
        assert!(fallback.contains("PlayResX: 1920\n") && fallback.contains("PlayResY: 1080\n"));
    }

    #[test]
    fn renders_ass_modes_colors_collisions_and_empty() {
        let items = vec![
            item(1, 1000, 1, 25, 0xFFFFFF, "第一条滚动"),
            item(2, 1000, 1, 25, 0xFF0000, "第二条滚动{含花括号}\n换行\\斜杠"),
            item(3, 1000, 5, 36, 0x000000, "黑色顶部"),
            item(4, 1000, 4, 25, 0x00FF00, "绿色底部"),
            item(5, 1000, 6, 25, 0xFFFFFF, "逆向弹幕"),
            item(6, 1000, 7, 25, 0xFFFFFF, "高级忽略"),
            item(7, 1000, 8, 25, 0xFFFFFF, "代码忽略"),
        ];
        let ass_text = to_ass(&items, 1920, 1080, 0, "测试标题\n第二行");
        assert!(ass_text.contains("Title: 测试标题 第二行\n"));
        assert!(ass_text.contains("PlayResX: 1920\n"));
        assert!(ass_text.contains("PlayResY: 1080\n"));
        let dialogues: Vec<&str> = ass_text
            .lines()
            .filter(|line| line.starts_with("Dialogue: "))
            .collect();
        assert_eq!(dialogues.len(), 5);
        assert!(!ass_text.contains("高级忽略"));
        assert!(!ass_text.contains("代码忽略"));
        assert!(dialogues[0].contains("\\move(1920,10,"));
        assert!(dialogues[1].contains("\\move(1920,54,"));
        assert!(dialogues[1].contains("\\c&H0000FF&"));
        assert!(dialogues[1].contains("\\{含花括号\\}\\N换行\\\\斜杠"));
        assert!(dialogues[2].contains("\\an8\\pos(960,10)\\fs54\\c&H000000&\\3c&HFFFFFF&"));
        assert!(dialogues[3].contains("\\an2\\pos(960,1070)\\c&H00FF00&"));
        assert!(dialogues[4].contains("\\move(-"));

        let portrait_ass = to_ass(&[], 1920, 1080, 1, "竖屏");
        assert!(portrait_ass.contains("PlayResX: 1080\n"));
        assert!(portrait_ass.contains("PlayResY: 1920\n"));
        assert!(portrait_ass.contains("[Events]"));
        assert!(!portrait_ass.contains("Dialogue:"));
    }

    struct TestServer {
        base_url: String,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn spawn_server<F>(handler: F) -> TestServer
    where
        F: Fn(&tiny_http::Request) -> tiny_http::Response<std::io::Cursor<Vec<u8>>>
            + Send
            + 'static,
    {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let addr = format!("http://{}", server.server_addr().to_ip().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let thread_server = server.clone();
        let thread_stop = stop.clone();
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                if let Ok(Some(request)) = thread_server.recv_timeout(Duration::from_millis(50)) {
                    let response = handler(&request);
                    let _ = request.respond(response);
                }
            }
        });
        TestServer {
            base_url: addr,
            stop,
            handle: Some(handle),
        }
    }

    fn query_param(url: &str, key: &str) -> String {
        let query = url.split_once('?').map(|(_, q)| q).unwrap_or("");
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default()
    }

    #[test]
    fn fetches_danmaku_dedupes_trims_and_skips_304() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::<i64>::new()));
        let seen_clone = seen.clone();
        let server = spawn_server(move |request| {
            let seg: i64 = query_param(request.url(), "segment_index")
                .parse()
                .unwrap_or(0);
            seen_clone.lock().unwrap().push(seg);
            match seg {
                1 => tiny_http::Response::from_data(encode_segment(
                    &[encode_elem(
                        1,
                        10000,
                        1,
                        25,
                        0xFFFFFF,
                        "",
                        "区间前",
                        0,
                        0,
                        0,
                        "",
                    )],
                    0,
                )),
                2 => tiny_http::Response::from_data(encode_segment(
                    &[
                        encode_elem(2, 360000, 1, 25, 0xFFFFFF, "", "边界前", 0, 0, 0, ""),
                        encode_elem(3, 400000, 1, 25, 0xFFFFFF, "", "中段A", 0, 0, 0, ""),
                        encode_elem(4, 500000, 1, 25, 0xFFFFFF, "", "中段B", 0, 0, 0, ""),
                    ],
                    0,
                )),
                3 => tiny_http::Response::from_data(encode_segment(
                    &[
                        encode_elem(4, 500000, 1, 25, 0xFFFFFF, "", "中段B重复", 0, 0, 0, ""),
                        encode_elem(5, 730000, 1, 25, 0xFFFFFF, "", "区间后", 0, 0, 0, ""),
                    ],
                    0,
                )),
                _ => tiny_http::Response::from_data(Vec::new()).with_status_code(304),
            }
        });
        let headers = HashMap::new();
        let options = DanmakuFetchOptions {
            base_url: &server.base_url,
            cid: 100,
            aid: 200,
            duration: 1200,
            start_time: 390,
            end_time: 725,
            headers: &headers,
            sign_params: Some(&|params| params),
        };
        let items = fetch_danmaku(&options, None).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![2, 3]);
        assert_eq!(
            items
                .iter()
                .map(|x| (x.id, x.progress_ms, x.content.clone()))
                .collect::<Vec<_>>(),
            vec![
                (3, 10000, "中段A".to_string()),
                (4, 110000, "中段B".to_string())
            ]
        );

        seen.lock().unwrap().clear();
        let options = DanmakuFetchOptions {
            base_url: &server.base_url,
            cid: 100,
            aid: 0,
            duration: 0,
            start_time: 0,
            end_time: 0,
            headers: &headers,
            sign_params: Some(&|params| params),
        };
        let probed = fetch_danmaku(&options, None).unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(
            probed.iter().map(|x| x.id).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
    }

    #[test]
    fn fetch_danmaku_raises_on_412_and_api_error() {
        let mode = Arc::new(std::sync::Mutex::new("412".to_string()));
        let mode_clone = mode.clone();
        let server = spawn_server(move |_| {
            if *mode_clone.lock().unwrap() == "412" {
                tiny_http::Response::from_string("blocked").with_status_code(412)
            } else {
                tiny_http::Response::from_string(r#"{"code":-400,"message":"参数错误"}"#)
                    .with_header(
                        tiny_http::Header::from_bytes(
                            &b"Content-Type"[..],
                            &b"application/json"[..],
                        )
                        .unwrap(),
                    )
            }
        });
        let headers = HashMap::new();
        let options = DanmakuFetchOptions {
            base_url: &server.base_url,
            cid: 100,
            aid: 0,
            duration: 60,
            start_time: 0,
            end_time: 0,
            headers: &headers,
            sign_params: Some(&|params| params),
        };
        let error = fetch_danmaku(&options, None).unwrap_err();
        assert!(error.to_string().contains("412"));

        *mode.lock().unwrap() = "json_error".to_string();
        let error = fetch_danmaku(&options, None).unwrap_err();
        assert!(error.to_string().contains("参数错误"));
    }
}
