//! 逐行移植自 XDM `xdm-core/src/main/java/xdm/core/downloaders/web/streaming/manifest/dash/`：
//! MPD 解析、Period 时长推导、`SegmentTemplate` 模板展开、`SegmentList` 单文件字节范围、
//! `SegmentTimeline` 显式/重复段、WebVTT 字幕轨与 xlink 远程元素拼接。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::OnceLock;

use quick_xml::escape::unescape;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use regex::Regex;
use url::Url;

use super::hls::resolve_uri;

pub const TEXT_VTT: &str = "text/vtt";
pub const MAX_SEGMENTS_PER_REPRESENTATION: u64 = 100_000;
pub const MAX_SEGMENTS_PER_MANIFEST: u64 = 400_000;
const MAX_DIGIT_WIDTH: usize = 20;
const XLINK_HREF: &str = "xlink:href";
const RESOLVE_TO_ZERO: &str = "urn:mpeg:dash:resolve-to-zero:2013";
const MAX_XLINK_DEPTH: usize = 5;
const TRICK_MODE_URL: &str = "http://dashif.org/guidelines/trickmode";

/// 极简 DOM 节点：上游 `org.w3c.dom` 在解析器里用到的能力（标签名大小写敏感、
/// `getElementsByTagName` 递归后代、`textContent`、命名属性表）。
#[derive(Clone, Debug, Default)]
pub struct XmlNode {
    pub name: String,
    pub attrs: BTreeMap<String, String>,
    pub children: Vec<XmlNode>,
    pub text: String,
}

impl XmlNode {
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs.get(name).map(String::as_str)
    }

    pub fn has_attr(&self, name: &str) -> bool {
        self.attrs.contains_key(name)
    }

    pub fn text_content(&self) -> String {
        let mut out = self.text.clone();
        for child in &self.children {
            out.push_str(&child.text_content());
        }
        out
    }

    pub fn direct_child(&self, name: &str) -> Option<&XmlNode> {
        self.children.iter().find(|child| child.name == name)
    }

    pub fn direct_child_value(&self, name: &str) -> Option<String> {
        self.direct_child(name).map(XmlNode::text_content)
    }

    fn collect_descendants<'a>(&'a self, name: &str, out: &mut Vec<&'a XmlNode>) {
        for child in &self.children {
            if child.name == name {
                out.push(child);
            }
            child.collect_descendants(name, out);
        }
    }

    pub fn descendants(&self, name: &str) -> Vec<&XmlNode> {
        let mut out = Vec::new();
        self.collect_descendants(name, &mut out);
        out
    }

    pub fn first_descendant(&self, name: &str) -> Option<&XmlNode> {
        for child in &self.children {
            if child.name == name {
                return Some(child);
            }
            if let Some(found) = child.first_descendant(name) {
                return Some(found);
            }
        }
        None
    }

    pub fn contains_tag(&self, name: &str) -> bool {
        self.first_descendant(name).is_some()
    }

    pub fn first_tag_in(&self, names: &[&str]) -> Option<&XmlNode> {
        for name in names {
            if let Some(found) = self.first_descendant(name) {
                return Some(found);
            }
        }
        None
    }
}

/// 对应上游 `MpdEntry`。
#[derive(Clone, Debug, PartialEq)]
pub struct MpdEntry {
    pub video: Option<Representation>,
    pub audio: Option<Representation>,
    pub subtitles: Vec<SubtitleTrack>,
}

/// 对应上游 `DashSegment`；`to_string()` 只返回裸 URL。
#[derive(Clone, Debug, PartialEq)]
pub struct DashSegment {
    pub url: String,
    pub range: Option<(u64, u64)>,
    pub duration: f64,
    pub init: bool,
}

impl DashSegment {
    pub fn url(&self) -> &str {
        &self.url
    }
}

/// 对应上游 `Representation`。
#[derive(Clone, Debug, PartialEq)]
pub struct Representation {
    pub width: i32,
    pub height: i32,
    pub codec: String,
    pub bandwidth: i64,
    pub duration: i64,
    pub segments: Vec<DashSegment>,
    pub mime_type: String,
    pub language: String,
}

/// 对应上游 `downloaders.SubtitleTrack`（DASH 用到的字段）。
#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleTrack {
    pub name: String,
    pub language: String,
    pub segments: Vec<DashSegment>,
    pub is_default: bool,
    pub forced: bool,
}

/// 对应上游 `SegmentBudget`：限制单 Representation 与整份清单展开出的分段数量。
#[derive(Clone, Debug, Default)]
pub struct SegmentBudget {
    used: u64,
}

impl SegmentBudget {
    pub fn new() -> Self {
        Self { used: 0 }
    }

    pub fn check(&self, count: u64) -> Result<(), String> {
        if count > MAX_SEGMENTS_PER_REPRESENTATION {
            return Err(format!(
                "Representation has more than {MAX_SEGMENTS_PER_REPRESENTATION} segments"
            ));
        }
        if self.used + count > MAX_SEGMENTS_PER_MANIFEST {
            return Err(format!(
                "Manifest has more than {MAX_SEGMENTS_PER_MANIFEST} segments"
            ));
        }
        Ok(())
    }

    pub fn commit(&mut self, count: usize) {
        self.used += count as u64;
    }
}

fn parse_xml_document(xml: &str) -> Result<XmlNode, String> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().check_end_names = false;
    let mut stack: Vec<XmlNode> = Vec::new();
    let mut root: Option<XmlNode> = None;

    let finish = |node: &mut XmlNode| {
        if !node.text.is_empty() {
            node.text = unescape(&node.text)
                .map(Cow::into_owned)
                .unwrap_or_else(|_| node.text.clone());
        }
    };

    loop {
        match reader.read_event() {
            Err(err) => return Err(format!("XML parse error: {err}")),
            Ok(Event::Eof) => break,
            Ok(Event::Start(e)) => {
                stack.push(element_from_start(&e)?);
            }
            Ok(Event::Empty(e)) => {
                let node = element_from_start(&e)?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else if root.is_none() {
                    root = Some(node);
                } else {
                    return Err("Multiple root elements".to_string());
                }
            }
            Ok(Event::End(_)) => {
                let Some(mut node) = stack.pop() else {
                    continue;
                };
                finish(&mut node);
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else if root.is_none() {
                    root = Some(node);
                } else {
                    return Err("Multiple root elements".to_string());
                }
            }
            Ok(Event::Text(e)) => {
                if let Some(node) = stack.last_mut() {
                    node.text.push_str(e.as_ref());
                }
            }
            Ok(Event::CData(e)) => {
                if let Some(node) = stack.last_mut() {
                    node.text.push_str(e.as_ref());
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if let Some(node) = stack.last_mut() {
                    node.text.push('&');
                    node.text.push_str(e.as_ref());
                    node.text.push(';');
                }
            }
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err("Unexpected end of XML document".to_string());
    }
    root.ok_or_else(|| "Empty XML document".to_string())
}

fn element_from_start(e: &BytesStart<'_>) -> Result<XmlNode, String> {
    let name = e.name().as_ref().to_string();
    let mut attrs = BTreeMap::new();
    for attribute in e.attributes().with_checks(false) {
        let attribute = attribute.map_err(|err| format!("XML attribute error: {err}"))?;
        let key = attribute.key.as_ref().to_string();
        let value = attribute
            .unescape_value()
            .map(Cow::into_owned)
            .unwrap_or_else(|_| attribute.value.as_ref().to_string());
        attrs.insert(key, value);
    }
    Ok(XmlNode {
        name,
        attrs,
        children: Vec::new(),
        text: String::new(),
    })
}

fn xs_duration_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?i)^(-)?P((\d*)Y)?((\d*)M)?((\d*)D)?(T((\d*)H)?((\d*)M)?(([0-9.]*)S)?)?$")
            .expect("valid xs:duration regex")
    })
}

/// 对应上游 `parseXsDuration`：ISO-8601 时长转毫秒，失败时按小时数解析。
pub fn parse_xs_duration(value: &str) -> Result<i64, String> {
    let Some(captures) = xs_duration_regex().captures(value) else {
        return value
            .parse::<f64>()
            .map(|hours| (hours * 3600.0 * 1000.0) as i64)
            .map_err(|_| format!("Invalid duration: {value}"));
    };
    let negated = captures.get(1).is_some();
    let numeric = |index: usize| -> f64 {
        captures
            .get(index)
            .map(|m| m.as_str())
            .and_then(|text| text.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let mut seconds = 0.0;
    seconds += numeric(3) * 31_556_908.0;
    seconds += numeric(5) * 2_629_739.0;
    seconds += numeric(7) * 86_400.0;
    seconds += numeric(10) * 3_600.0;
    seconds += numeric(12) * 60.0;
    seconds += numeric(14);
    let millis = (seconds * 1000.0) as i64;
    Ok(if negated { -millis } else { millis })
}

/// 对应上游 `containsTrickMode`。
pub fn contains_trick_mode(node: &XmlNode) -> bool {
    if let Some(property) = node.first_descendant("EssentialProperty") {
        if property.attr("schemeIdUri") == Some(TRICK_MODE_URL) {
            return true;
        }
    }
    if let Some(property) = node.first_descendant("SupplementalProperty") {
        return property.attr("schemeIdUri") == Some(TRICK_MODE_URL);
    }
    false
}

fn resolve_base_url(node: &XmlNode, base_url: &str) -> Result<String, String> {
    match node.direct_child_value("BaseURL") {
        Some(value) => resolve_uri(base_url, &value),
        None => Ok(base_url.to_string()),
    }
}

fn validate_manifest_url(url: &str) -> Result<String, String> {
    let parsed = Url::parse(url).map_err(|_| format!("Not an http(s) URL: {url}"))?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err(format!("Not an http(s) URL: {url}"));
    }
    Ok(url.to_string())
}

fn strip_xml_prolog(raw: &str) -> String {
    let mut s = raw.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    if s.starts_with("<?xml") {
        if let Some(end) = s.find("?>") {
            s = &s[end + 2..];
        }
    }
    s.to_string()
}

/// 对应上游 `XlinkResolver`：给远程 xlink 实体的绝对 URL，返回 XML 文本。
pub type XlinkResolver<'a> = dyn Fn(&str) -> Option<String> + 'a;

fn fetch_remote_elements(
    href: &str,
    tag_name: &str,
    base_url: &str,
    resolver: &XlinkResolver<'_>,
) -> Vec<XmlNode> {
    let Ok(absolute) = resolve_uri(base_url, href) else {
        return Vec::new();
    };
    let lower = absolute.to_ascii_lowercase();
    if !lower.starts_with("http://") && !lower.starts_with("https://") {
        return Vec::new();
    }
    let Some(body) = resolver(&absolute) else {
        return Vec::new();
    };
    let body = strip_xml_prolog(&body);
    let wrapped = format!("<xdmXlinkRoot>{body}</xdmXlinkRoot>");
    let Ok(root) = parse_xml_document(&wrapped) else {
        return Vec::new();
    };
    root.children
        .into_iter()
        .filter(|child| child.name == tag_name)
        .collect()
}

fn resolve_xlinks(
    parent: &mut XmlNode,
    tag_name: &str,
    base_url: &str,
    resolver: Option<&XlinkResolver<'_>>,
    depth: usize,
) {
    let old_children = std::mem::take(&mut parent.children);
    let mut new_children = Vec::with_capacity(old_children.len());
    for mut child in old_children {
        let href = child.attr(XLINK_HREF).map(str::to_string);
        if child.name == tag_name && href.is_some() {
            let href = href.unwrap_or_default();
            let replacements =
                if href == RESOLVE_TO_ZERO || resolver.is_none() || depth >= MAX_XLINK_DEPTH {
                    Vec::new()
                } else {
                    fetch_remote_elements(&href, tag_name, base_url, resolver.unwrap())
                };
            for mut remote in replacements {
                resolve_xlinks(&mut remote, tag_name, base_url, resolver, depth + 1);
                new_children.push(remote);
            }
            // 占位节点总是移除（resolve-to-zero、无 resolver、超过深度或抓取失败都留空）。
        } else {
            new_children.push(child);
        }
    }
    parent.children = new_children;
}

fn resolve_adaptation_xlinks_in_periods(
    node: &mut XmlNode,
    base_url: &str,
    resolver: Option<&XlinkResolver<'_>>,
) -> Result<(), String> {
    let current_base = if node.name == "Period" {
        let resolved = resolve_base_url(node, base_url)?;
        resolve_xlinks(node, "AdaptationSet", &resolved, resolver, 0);
        Some(resolved)
    } else {
        None
    };
    let child_base = current_base.as_deref().unwrap_or(base_url);
    for child in &mut node.children {
        resolve_adaptation_xlinks_in_periods(child, child_base, resolver)?;
    }
    Ok(())
}

/// 对应上游 `calculatePeriodDurationsIfMissing`。
pub fn calculate_period_durations_if_missing(
    period_nodes: &[&XmlNode],
    media_presentation_duration: i64,
) -> Result<Vec<i64>, String> {
    let n = period_nodes.len();
    let mut starts = vec![0i64; n];
    let mut has_start = vec![false; n];
    for (i, period) in period_nodes.iter().enumerate() {
        let start_attr = period.attr("start");
        let previous_duration = if i > 0 {
            period_nodes[i - 1].attr("duration")
        } else {
            None
        };
        if let Some(value) = start_attr {
            starts[i] = parse_xs_duration(value)?;
            has_start[i] = true;
        } else if i == 0 {
            starts[i] = 0;
            has_start[i] = true;
        } else if has_start[i - 1] && previous_duration.is_some() {
            starts[i] = starts[i - 1] + parse_xs_duration(previous_duration.unwrap())?;
            has_start[i] = true;
        }
    }
    let mut durations = Vec::with_capacity(n);
    for i in 0..n {
        let duration = if let Some(value) = period_nodes[i].attr("duration") {
            parse_xs_duration(value)?
        } else if i + 1 < n && has_start[i] && has_start[i + 1] {
            starts[i + 1] - starts[i]
        } else if i + 1 == n && has_start[i] {
            media_presentation_duration - starts[i]
        } else {
            return Err(format!("Cannot determine duration for period {i}"));
        };
        durations.push(duration);
    }
    Ok(durations)
}

fn parse_range_attr(range: Option<&str>) -> Option<(u64, u64)> {
    let range = range?;
    let (start_text, end_text) = range.split_once('-')?;
    if end_text.contains('-') {
        return None;
    }
    let start = start_text.trim().parse::<u64>().ok()?;
    let end = end_text.trim().parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    Some((start, end - start + 1))
}

fn template_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(
            r"\$(RepresentationID|Time|Time%0(?P<timedigits>\d+)(?P<timedx>[dx])?|Number|Number%0(?P<numdigits>\d+)(?P<numdx>[dx])?|Bandwidth)\$",
        )
        .expect("valid DASH template regex")
    })
}

#[derive(Clone, Debug, Default)]
pub struct TemplateMatch {
    pub variable: String,
    pub timedigits: Option<String>,
    pub timedx: Option<String>,
    pub numdigits: Option<String>,
    pub numdx: Option<String>,
}

fn match_template_url(url: Option<&str>) -> Vec<TemplateMatch> {
    let Some(url) = url else {
        return Vec::new();
    };
    template_regex()
        .captures_iter(url)
        .map(|captures| TemplateMatch {
            variable: captures
                .get(1)
                .map(|m| m.as_str().to_string())
                .unwrap_or_default(),
            timedigits: captures.name("timedigits").map(|m| m.as_str().to_string()),
            timedx: captures.name("timedx").map(|m| m.as_str().to_string()),
            numdigits: captures.name("numdigits").map(|m| m.as_str().to_string()),
            numdx: captures.name("numdx").map(|m| m.as_str().to_string()),
        })
        .collect()
}

fn format_digit(digit: i64, item: &TemplateMatch, number: bool) -> String {
    let digit_width = if number {
        item.numdigits.as_deref()
    } else {
        item.timedigits.as_deref()
    };
    let dx = if number {
        item.numdx.as_deref()
    } else {
        item.timedx.as_deref()
    };
    let width = match digit_width {
        None | Some("") => 0usize,
        Some(text) => text
            .parse::<usize>()
            .map(|width| width.min(MAX_DIGIT_WIDTH))
            .unwrap_or(MAX_DIGIT_WIDTH),
    };
    if width == 0 {
        return digit.to_string();
    }
    match dx.unwrap_or("d") {
        "x" => format!("{:0width$x}", digit as u64, width = width),
        _ => format!("{:0width$}", digit, width = width),
    }
}

/// 对应上游 `parseTemplate`。
pub fn parse_template(
    matches: &[TemplateMatch],
    template_url_in: &str,
    number: i64,
    time: i64,
    bandwidth: &str,
    representation_id: &str,
) -> String {
    let mut template_url = template_url_in.to_string();
    for item in matches {
        let variable = item.variable.as_str();
        if variable.starts_with("Number") {
            if variable == "Number" {
                template_url = template_url.replace("$Number$", &number.to_string());
            } else {
                let formatted = format_digit(number, item, true);
                template_url = template_url.replace(&format!("${variable}$"), &formatted);
            }
        } else if variable.starts_with("Time") {
            if variable == "Time" {
                template_url = template_url.replace("$Time$", &time.to_string());
            } else {
                let formatted = format_digit(time, item, false);
                template_url = template_url.replace(&format!("${variable}$"), &formatted);
            }
        } else if variable == "RepresentationID" {
            template_url = template_url.replace("$RepresentationID$", representation_id);
        } else if variable == "Bandwidth" {
            template_url = template_url.replace("$Bandwidth$", bandwidth);
        }
    }
    template_url
}

fn parse_segment_list(
    xml_segment_list: &XmlNode,
    base_url: &str,
    width: i32,
    height: i32,
    codec: &str,
    bandwidth: i64,
    period_duration: i64,
    mime_type: &str,
    lang: &str,
    budget: &SegmentBudget,
) -> Result<Option<Representation>, String> {
    let segment_url_nodes = xml_segment_list.descendants("SegmentURL");
    budget.check(segment_url_nodes.len() as u64 + 1)?;
    let mut segments = Vec::new();
    if let Some(xml_init) =
        xml_segment_list.first_tag_in(&["Initialization", "RepresentationIndex"])
    {
        let source_url = xml_init.attr("sourceURL");
        let init_range = parse_range_attr(xml_init.attr("range"));
        if let Some(source_url) = source_url {
            segments.push(DashSegment {
                url: resolve_uri(base_url, source_url)?,
                range: init_range,
                duration: 0.0,
                init: true,
            });
        } else if let Some(init_range) = init_range {
            segments.push(DashSegment {
                url: base_url.to_string(),
                range: Some(init_range),
                duration: 0.0,
                init: true,
            });
        }
    }
    let list_timescale = xml_segment_list
        .attr("timescale")
        .and_then(|value| value.parse::<i64>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(1);
    let list_duration = xml_segment_list
        .attr("duration")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0) as f64
        / list_timescale as f64;
    for segment_node in segment_url_nodes {
        let media = segment_node.attr("media");
        let media_range = parse_range_attr(segment_node.attr("mediaRange"));
        if let Some(media) = media {
            segments.push(DashSegment {
                url: resolve_uri(base_url, media)?,
                range: media_range,
                duration: list_duration,
                init: false,
            });
        } else if let Some(media_range) = media_range {
            segments.push(DashSegment {
                url: base_url.to_string(),
                range: Some(media_range),
                duration: list_duration,
                init: false,
            });
        }
    }
    if segments.is_empty() {
        return Ok(None);
    }
    Ok(Some(Representation {
        width,
        height,
        codec: codec.to_string(),
        bandwidth,
        duration: period_duration,
        segments,
        mime_type: mime_type.to_string(),
        language: lang.to_string(),
    }))
}

#[allow(clippy::too_many_arguments)]
fn parse_segment_time_line_simple(
    xml_segment_template: &XmlNode,
    attrs: &BTreeMap<String, String>,
    base_url: &str,
    width: i32,
    height: i32,
    codec: &str,
    bandwidth: i64,
    bandwidth_str: &str,
    period_duration: i64,
    mime_type: &str,
    lang: &str,
    budget: &SegmentBudget,
) -> Result<Option<Representation>, String> {
    let timescale = xml_segment_template
        .attr("timescale")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(1);
    let duration = xml_segment_template
        .attr("duration")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(1);
    let start_number = xml_segment_template
        .attr("startNumber")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(1);
    if timescale <= 0 || duration <= 0 {
        return Ok(None);
    }
    let count = ((period_duration as f64 / 1000.0) / (duration as f64 / timescale as f64)).ceil();
    if count.is_nan() || count < 0.0 {
        return Ok(None);
    }
    budget.check(count as u64)?;
    let segment_count = count as usize;
    let representation_id = attrs.get("id").map(String::as_str).unwrap_or("");
    let mut number = start_number;
    let mut time = 0i64;
    let init_url = xml_segment_template
        .attr("initialization")
        .map(|value| value.replace("$$", "\u{0}"));
    let media_url = xml_segment_template
        .attr("media")
        .map(|value| value.replace("$$", "\u{0}"));
    let media_matches = match_template_url(media_url.as_deref());
    let mut segments: Vec<DashSegment> =
        Vec::with_capacity(segment_count + usize::from(init_url.is_some()));
    if let Some(init_url) = init_url.as_deref() {
        let init_matches = match_template_url(Some(init_url));
        let initialization_url = parse_template(
            &init_matches,
            init_url,
            number,
            time,
            bandwidth_str,
            representation_id,
        )
        .replace('\u{0}', "$");
        segments.push(DashSegment {
            url: resolve_uri(base_url, &initialization_url)?,
            range: None,
            duration: 0.0,
            init: true,
        });
    }
    let Some(media_url) = media_url.as_deref() else {
        return Ok(None);
    };
    for _ in 0..segment_count {
        let segment_url = parse_template(
            &media_matches,
            media_url,
            number,
            time,
            bandwidth_str,
            representation_id,
        )
        .replace('\u{0}', "$");
        segments.push(DashSegment {
            url: resolve_uri(base_url, &segment_url)?,
            range: None,
            duration: duration as f64 / timescale as f64,
            init: false,
        });
        number += 1;
        time += duration;
    }
    if segments.is_empty() {
        return Ok(None);
    }
    Ok(Some(Representation {
        width,
        height,
        codec: codec.to_string(),
        bandwidth,
        duration: period_duration,
        segments,
        mime_type: mime_type.to_string(),
        language: lang.to_string(),
    }))
}

fn next_segment_start_time(xml_ss: &[&XmlNode], index: usize) -> Option<i64> {
    xml_ss
        .get(index + 1)
        .and_then(|node| node.attr("t"))
        .and_then(|value| value.parse::<i64>().ok())
}

#[allow(clippy::too_many_arguments)]
fn parse_segment_time_line_explicit(
    xml_segment_template: &XmlNode,
    xml_ss: &[&XmlNode],
    attrs: &BTreeMap<String, String>,
    base_url: &str,
    width: i32,
    height: i32,
    codec: &str,
    bandwidth: i64,
    bandwidth_str: &str,
    period_duration: i64,
    mime_type: &str,
    lang: &str,
    budget: &SegmentBudget,
) -> Result<Option<Representation>, String> {
    let representation_id = attrs.get("id").map(String::as_str).unwrap_or("");
    let timescale = xml_segment_template
        .attr("timescale")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(1);
    let mut number = xml_segment_template
        .attr("startNumber")
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(1);
    let mut time = 0i64;
    let init_url = xml_segment_template
        .attr("initialization")
        .map(|value| value.replace("$$", "\u{0}"));
    let media_url = xml_segment_template
        .attr("media")
        .map(|value| value.replace("$$", "\u{0}"));
    let media_matches = match_template_url(media_url.as_deref());
    let mut segments = Vec::new();
    if let Some(init_url) = init_url.as_deref() {
        let init_matches = match_template_url(Some(init_url));
        let initialization_url = parse_template(
            &init_matches,
            init_url,
            number,
            time,
            bandwidth_str,
            representation_id,
        )
        .replace('\u{0}', "$");
        segments.push(DashSegment {
            url: resolve_uri(base_url, &initialization_url)?,
            range: None,
            duration: 0.0,
            init: true,
        });
    }
    let Some(media_url) = media_url.as_deref() else {
        return Ok(None);
    };
    let period_end_ticks = (period_duration as f64 / 1000.0 * timescale as f64) as i64;
    for (index, xml_s) in xml_ss.iter().enumerate() {
        let d = xml_s
            .attr("d")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        let t = xml_s
            .attr("t")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(-1);
        let r = xml_s
            .attr("r")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0);
        if t >= 0 {
            time = t;
        }
        budget.check(segments.len() as u64 + 1)?;
        let seconds = if timescale > 0 {
            d as f64 / timescale as f64
        } else {
            0.0
        };
        let mut segment_url = parse_template(
            &media_matches,
            media_url,
            number,
            time,
            bandwidth_str,
            representation_id,
        )
        .replace('\u{0}', "$");
        segments.push(DashSegment {
            url: resolve_uri(base_url, &segment_url)?,
            range: None,
            duration: seconds,
            init: false,
        });
        number += 1;
        time += d;
        if r > 0 {
            for _ in 0..r {
                budget.check(segments.len() as u64 + 1)?;
                segment_url = parse_template(
                    &media_matches,
                    media_url,
                    number,
                    time,
                    bandwidth_str,
                    representation_id,
                )
                .replace('\u{0}', "$");
                segments.push(DashSegment {
                    url: resolve_uri(base_url, &segment_url)?,
                    range: None,
                    duration: seconds,
                    init: false,
                });
                number += 1;
                time += d;
            }
        } else if r < 0 && d > 0 {
            let boundary = next_segment_start_time(xml_ss, index).unwrap_or(period_end_ticks);
            while time < boundary {
                budget.check(segments.len() as u64 + 1)?;
                segment_url = parse_template(
                    &media_matches,
                    media_url,
                    number,
                    time,
                    bandwidth_str,
                    representation_id,
                )
                .replace('\u{0}', "$");
                segments.push(DashSegment {
                    url: resolve_uri(base_url, &segment_url)?,
                    range: None,
                    duration: seconds,
                    init: false,
                });
                number += 1;
                time += d;
            }
        }
    }
    if segments.is_empty() {
        return Ok(None);
    }
    Ok(Some(Representation {
        width,
        height,
        codec: codec.to_string(),
        bandwidth,
        duration: period_duration,
        segments,
        mime_type: mime_type.to_string(),
        language: lang.to_string(),
    }))
}

fn self_or_parent_attr<'a>(
    attrs: &'a BTreeMap<String, String>,
    parent_attrs: &'a BTreeMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    attrs
        .get(name)
        .or_else(|| parent_attrs.get(name))
        .map(String::as_str)
}

fn find_self_or_parent_tag<'a>(
    representation: &'a XmlNode,
    adaptation_set: &'a XmlNode,
    period: &'a XmlNode,
    name: &str,
) -> Option<&'a XmlNode> {
    representation
        .direct_child(name)
        .or_else(|| adaptation_set.direct_child(name))
        .or_else(|| period.direct_child(name))
}

fn parse_representation(
    xml_representation: &XmlNode,
    adaptation_set: &XmlNode,
    period: &XmlNode,
    base_url_in: &str,
    period_duration: i64,
    has_parent_segment_base: bool,
    budget: &SegmentBudget,
) -> Result<Option<Representation>, String> {
    let attrs = &xml_representation.attrs;
    let p_attrs = &adaptation_set.attrs;
    let mime_type = self_or_parent_attr(attrs, p_attrs, "mimeType")
        .unwrap_or("")
        .to_ascii_lowercase();
    let width = self_or_parent_attr(attrs, p_attrs, "width")
        .and_then(|value| value.parse::<i32>().ok())
        .unwrap_or(-1);
    let height = self_or_parent_attr(attrs, p_attrs, "height")
        .and_then(|value| value.parse::<i32>().ok())
        .unwrap_or(-1);
    let bw = self_or_parent_attr(attrs, p_attrs, "bandwidth");
    let bandwidth_str = bw.unwrap_or("");
    let bandwidth = bw.and_then(|value| value.parse::<i64>().ok()).unwrap_or(-1);
    let codec = self_or_parent_attr(attrs, p_attrs, "codecs")
        .unwrap_or("")
        .to_ascii_lowercase();
    let lang = self_or_parent_attr(attrs, p_attrs, "lang")
        .unwrap_or("")
        .to_ascii_lowercase();

    let is_vtt = mime_type == TEXT_VTT;
    if !(mime_type.starts_with("audio") || mime_type.starts_with("video") || is_vtt) {
        return Ok(None);
    }
    let base_url = resolve_base_url(xml_representation, base_url_in)?;

    if xml_representation.contains_tag("SegmentBase") || has_parent_segment_base {
        return Ok(Some(Representation {
            width,
            height,
            codec,
            bandwidth,
            duration: period_duration,
            segments: vec![DashSegment {
                url: base_url,
                range: None,
                duration: 0.0,
                init: false,
            }],
            mime_type,
            language: lang,
        }));
    }

    if let Some(xml_segment_list) = xml_representation.first_descendant("SegmentList") {
        return parse_segment_list(
            xml_segment_list,
            &base_url,
            width,
            height,
            &codec,
            bandwidth,
            period_duration,
            &mime_type,
            &lang,
            budget,
        );
    }

    if let Some(xml_segment_template) = find_self_or_parent_tag(
        xml_representation,
        adaptation_set,
        period,
        "SegmentTemplate",
    ) {
        if let Some(xml_segment_timeline) = xml_segment_template.first_descendant("SegmentTimeline")
        {
            let xml_ss = xml_segment_timeline.descendants("S");
            if !xml_ss.is_empty() {
                return parse_segment_time_line_explicit(
                    xml_segment_template,
                    &xml_ss,
                    attrs,
                    &base_url,
                    width,
                    height,
                    &codec,
                    bandwidth,
                    bandwidth_str,
                    period_duration,
                    &mime_type,
                    &lang,
                    budget,
                );
            }
        } else {
            return parse_segment_time_line_simple(
                xml_segment_template,
                attrs,
                &base_url,
                width,
                height,
                &codec,
                bandwidth,
                bandwidth_str,
                period_duration,
                &mime_type,
                &lang,
                budget,
            );
        }
    }

    if is_vtt {
        return Ok(Some(Representation {
            width,
            height,
            codec,
            bandwidth,
            duration: period_duration,
            segments: vec![DashSegment {
                url: base_url,
                range: None,
                duration: 0.0,
                init: false,
            }],
            mime_type,
            language: lang,
        }));
    }
    Ok(None)
}

fn parse_adaptation_set(
    xml_adaptation_set: &XmlNode,
    period: &XmlNode,
    base_url_in: &str,
    period_duration: i64,
    has_parent_segment_base: bool,
    budget: &mut SegmentBudget,
) -> Result<Vec<Representation>, String> {
    let mut base_url = base_url_in.to_string();
    if let Some(value) = xml_adaptation_set.direct_child_value("BaseURL") {
        base_url = resolve_uri(&base_url, &value)?;
    }
    if contains_trick_mode(xml_adaptation_set) {
        return Ok(Vec::new());
    }
    let xml_representations = xml_adaptation_set.descendants("Representation");
    let mut representations = Vec::new();
    for xml_representation in xml_representations {
        if let Some(rep) = parse_representation(
            xml_representation,
            xml_adaptation_set,
            period,
            &base_url,
            period_duration,
            has_parent_segment_base,
            budget,
        )? {
            budget.commit(rep.segments.len());
            representations.push(rep);
        }
    }
    Ok(representations)
}

fn subtitle_track(adaptation_set: &XmlNode, rep: &Representation) -> SubtitleTrack {
    let label = adaptation_set.attr("label").unwrap_or("");
    let label = if label.trim().is_empty() {
        adaptation_set
            .direct_child_value("Label")
            .unwrap_or_default()
    } else {
        label.to_string()
    };
    let roles: Vec<String> = adaptation_set
        .descendants("Role")
        .into_iter()
        .filter_map(|node| node.attr("value").map(str::to_string))
        .collect();
    SubtitleTrack {
        name: label.trim().to_string(),
        language: rep.language.clone(),
        segments: rep.segments.clone(),
        is_default: roles.iter().any(|role| role == "main"),
        forced: roles
            .iter()
            .any(|role| role == "forced-subtitle" || role == "forced_subtitle"),
    }
}

fn parse_period(
    period: &XmlNode,
    base_url: &str,
    media_presentation_duration: i64,
    budget: &mut SegmentBudget,
) -> Result<Vec<MpdEntry>, String> {
    let mut period_duration = media_presentation_duration;
    if let Some(duration_attr) = period.attr("duration") {
        period_duration = parse_xs_duration(duration_attr)?;
    }
    let period_base = resolve_base_url(period, base_url)?;
    let has_parent_segment_base = period.contains_tag("SegmentBase");
    let adaptation_sets = period.descendants("AdaptationSet");
    let mut audio_list = Vec::new();
    let mut video_list = Vec::new();
    let mut subtitles = Vec::new();
    for adaptation_set in adaptation_sets {
        let representations = parse_adaptation_set(
            adaptation_set,
            period,
            &period_base,
            period_duration,
            has_parent_segment_base,
            budget,
        )?;
        if representations.is_empty() {
            continue;
        }
        if representations[0].mime_type == TEXT_VTT {
            for rep in &representations {
                subtitles.push(subtitle_track(adaptation_set, rep));
            }
        } else if representations[0].mime_type.starts_with("audio") {
            audio_list.extend(representations);
        } else {
            video_list.extend(representations);
        }
    }
    let mut media_list = Vec::new();
    if !video_list.is_empty() && !audio_list.is_empty() {
        for video in &video_list {
            for audio in &audio_list {
                media_list.push(MpdEntry {
                    video: Some(video.clone()),
                    audio: Some(audio.clone()),
                    subtitles: subtitles.clone(),
                });
            }
        }
    } else if !video_list.is_empty() {
        for video in video_list {
            media_list.push(MpdEntry {
                video: Some(video),
                audio: None,
                subtitles: subtitles.clone(),
            });
        }
    } else if !audio_list.is_empty() {
        for audio in audio_list {
            media_list.push(MpdEntry {
                video: None,
                audio: Some(audio),
                subtitles: Vec::new(),
            });
        }
    }
    Ok(media_list)
}

/// 对应上游 `parseMpdManifest`。
pub fn parse_mpd_manifest(
    xml: &str,
    playlist_url: &str,
    xlink_resolver: Option<&XlinkResolver<'_>>,
) -> Result<Vec<MpdEntry>, String> {
    let mut root = parse_xml_document(xml)?;
    if root.name != "MPD" {
        return Err(format!("Missing MPD start tag: {}", root.name));
    }
    if root.attr("type") == Some("dynamic") {
        return Err("Manifest type dynamic is not supported".to_string());
    }
    let media_presentation_duration =
        parse_xs_duration(root.attr("mediaPresentationDuration").unwrap_or("0"))?;
    let mut base_url = validate_manifest_url(playlist_url)?;
    if let Some(root_base_url) = root.direct_child_value("BaseURL") {
        base_url = resolve_uri(&base_url, &root_base_url)?;
    }
    resolve_xlinks(&mut root, "Period", &base_url, xlink_resolver, 0);
    resolve_adaptation_xlinks_in_periods(&mut root, &base_url, xlink_resolver)?;
    if root.contains_tag("ContentProtection") {
        return Err("Encrypted manifest".to_string());
    }
    let periods = root.descendants("Period");
    if periods.is_empty() {
        return Err("No period found!".to_string());
    }
    let mut budget = SegmentBudget::new();
    let mut media_list = Vec::new();
    if periods.len() > 1 {
        let period_durations =
            calculate_period_durations_if_missing(&periods, media_presentation_duration)?;
        for (index, period) in periods.iter().enumerate() {
            media_list.extend(parse_period(
                period,
                &base_url,
                period_durations[index],
                &mut budget,
            )?);
        }
    } else {
        media_list.extend(parse_period(
            periods[0],
            &base_url,
            media_presentation_duration,
            &mut budget,
        )?);
    }
    Ok(media_list)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn parse(mpd: &str, url: &str) -> Result<Vec<MpdEntry>, String> {
        let dedented = mpd
            .lines()
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        parse_mpd_manifest(&dedented, url, None)
    }

    fn parse_with(
        mpd: &str,
        url: &str,
        resolver: &XlinkResolver<'_>,
    ) -> Result<Vec<MpdEntry>, String> {
        let dedented = mpd
            .lines()
            .map(str::trim_start)
            .collect::<Vec<_>>()
            .join("\n");
        parse_mpd_manifest(&dedented, url, Some(resolver))
    }

    #[test]
    fn xs_duration_forms() {
        assert_eq!(parse_xs_duration("PT5S").unwrap(), 5000);
        assert_eq!(parse_xs_duration("PT1M30.5S").unwrap(), 90500);
        assert_eq!(parse_xs_duration("P1DT1H").unwrap(), 90_000_000);
        assert_eq!(parse_xs_duration("-PT2S").unwrap(), -2000);
        assert_eq!(parse_xs_duration("1.5").unwrap(), 5_400_000);
        assert_eq!(parse_xs_duration("PT0S").unwrap(), 0);
    }

    #[test]
    fn nested_base_url_does_not_leak_to_other_adaptation_sets() {
        let doc_url = "https://storage.googleapis.com/bitmovin-demos/av1/stream_chrome.mpd";
        let mpd = r#"
<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<MPD profiles="urn:mpeg:dash:profile:full:2011" type="static"
     mediaPresentationDuration="PT8S" minBufferTime="PT2S"
     xmlns="urn:mpeg:dash:schema:mpd:2011">
    <Period start="PT0S">
        <AdaptationSet mimeType="video/webm">
            <Representation id="v0" bandwidth="100000" width="480" height="200" frameRate="24" codecs="av01.0.00M.08">
                <SegmentTemplate media="AV1_480/video/480/segment_$Number$.chk" initialization="AV1_480/video/480/init.hdr" duration="96000" startNumber="0" timescale="24000"/>
            </Representation>
        </AdaptationSet>
        <AdaptationSet lang="en" mimeType="audio/webm">
            <BaseURL>https://audio.example.com/mozillaAV1/base_v1/</BaseURL>
            <Representation id="a0" bandwidth="32000" audioSamplingRate="48000" codecs="opus">
                <SegmentTemplate media="audio/segment_$Number$.chk" initialization="audio/init.hdr" duration="192000" startNumber="0" timescale="48000"/>
            </Representation>
        </AdaptationSet>
    </Period>
</MPD>"#;
        let entries = parse(mpd, doc_url).unwrap();
        let entry = entries.iter().find(|entry| entry.video.is_some()).unwrap();
        let video = entry.video.as_ref().unwrap();
        let audio = entry.audio.as_ref().unwrap();
        for segment in &video.segments {
            assert!(
                segment.url.starts_with(
                    "https://storage.googleapis.com/bitmovin-demos/av1/AV1_480/video/480/"
                ),
                "got {}",
                segment.url
            );
            assert!(!segment.url.contains("audio.example.com"));
        }
        assert!(video
            .segments
            .iter()
            .any(|segment| segment.url.ends_with("/AV1_480/video/480/segment_0.chk")));
        for segment in &audio.segments {
            assert!(segment
                .url
                .starts_with("https://audio.example.com/mozillaAV1/base_v1/audio/"));
        }
    }

    #[test]
    fn segments_carry_durations_and_init_flag() {
        let template = parse(
            r#"
<MPD type="static" mediaPresentationDuration="PT5S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
        <SegmentTemplate initialization="init.mp4" media="seg-$Number$.m4s" duration="2000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            "http://host/path/manifest.mpd",
        )
        .unwrap();
        let segments = &template[0].video.as_ref().unwrap().segments;
        assert!(segments[0].init);
        assert_eq!(segments[0].duration, 0.0);
        let durations: Vec<f64> = segments.iter().skip(1).map(|s| s.duration).collect();
        assert_eq!(durations, vec![2.0, 2.0, 2.0]);
        assert!(segments.iter().skip(1).all(|s| !s.init));

        let timeline = parse(
            r#"
<MPD type="static" mediaPresentationDuration="PT5S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
        <SegmentTemplate initialization="init.mp4" media="seg-$Time$.m4s" timescale="90000">
          <SegmentTimeline><S t="0" d="180000" r="1"/><S d="90000"/></SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            "http://host/path/manifest.mpd",
        )
        .unwrap();
        let timeline_segments = &timeline[0].video.as_ref().unwrap().segments;
        assert_eq!(
            timeline_segments
                .iter()
                .map(|s| s.duration)
                .collect::<Vec<_>>(),
            vec![0.0, 2.0, 2.0, 1.0]
        );
        assert_eq!(
            timeline_segments.iter().map(|s| s.init).collect::<Vec<_>>(),
            vec![true, false, false, false]
        );
    }

    #[test]
    fn escaped_dollar_becomes_literal_dollar() {
        let entries = parse(
            r#"
<MPD type="static" mediaPresentationDuration="PT2S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
        <SegmentTemplate media="seg-$$-$Number$.m4s" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            "http://host/path/manifest.mpd",
        )
        .unwrap();
        let urls: Vec<&str> = entries[0]
            .video
            .as_ref()
            .unwrap()
            .segments
            .iter()
            .map(|s| s.url.as_str())
            .collect();
        assert!(
            urls.iter().any(|url| url.ends_with("/seg-$-0.m4s")),
            "{urls:?}"
        );
        assert!(urls.iter().all(|url| !url.contains(' ')));
    }

    #[test]
    fn brackets_in_manifest_and_base_url_accepted() {
        let entries = parse(
            r#"
<MPD type="static" mediaPresentationDuration="PT2S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <BaseURL>media/[hd]/</BaseURL>
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
        <SegmentTemplate media="seg-$Number$.m4s" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            "http://host/[show]/manifest.mpd",
        )
        .unwrap();
        assert_eq!(
            entries[0].video.as_ref().unwrap().segments[0].url,
            "http://host/[show]/media/[hd]/seg-0.m4s"
        );
    }

    #[test]
    fn simple_time_addressing_starts_at_zero() {
        let entries = parse(
            r#"
<MPD type="static" mediaPresentationDuration="PT3S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
        <SegmentTemplate media="seg-$Time$.m4s" duration="1000" timescale="1000" startNumber="1"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            "http://host/path/manifest.mpd",
        )
        .unwrap();
        let names: Vec<&str> = entries[0]
            .video
            .as_ref()
            .unwrap()
            .segments
            .iter()
            .map(|s| s.url.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(names, vec!["seg-0.m4s", "seg-1000.m4s", "seg-2000.m4s"]);
    }

    #[test]
    fn explicit_timeline_honors_zero_time_and_repeat_to_end() {
        let entries = parse(
            r#"
<MPD type="static" mediaPresentationDuration="PT5S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
        <SegmentTemplate media="seg-$Time$.m4s" timescale="1">
          <SegmentTimeline>
            <S t="0" d="1" r="-1"/>
          </SegmentTimeline>
        </SegmentTemplate>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            "http://host/path/manifest.mpd",
        )
        .unwrap();
        let names: Vec<&str> = entries[0]
            .video
            .as_ref()
            .unwrap()
            .segments
            .iter()
            .map(|s| s.url.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "seg-0.m4s",
                "seg-1.m4s",
                "seg-2.m4s",
                "seg-3.m4s",
                "seg-4.m4s"
            ]
        );
    }

    #[test]
    fn multi_period_durations_resolve() {
        let entries = parse(
            r#"
<MPD type="static" mediaPresentationDuration="PT10S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period duration="PT4S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
        <SegmentTemplate media="p1-$Number$.m4s" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
  </Period>
  <Period start="PT4S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
        <SegmentTemplate media="p2-$Number$.m4s" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            "http://host/path/manifest.mpd",
        )
        .unwrap();
        let durations: std::collections::BTreeSet<i64> = entries
            .iter()
            .filter_map(|entry| entry.video.as_ref().map(|video| video.duration))
            .collect();
        assert!(durations.contains(&4000) && durations.contains(&6000));
        let p1 = entries
            .iter()
            .map(|e| e.video.as_ref().unwrap())
            .find(|v| v.segments[0].url.contains("p1-"))
            .unwrap();
        let p2 = entries
            .iter()
            .map(|e| e.video.as_ref().unwrap())
            .find(|v| v.segments[0].url.contains("p2-"))
            .unwrap();
        assert_eq!(p1.segments.len(), 4);
        assert_eq!(p2.segments.len(), 6);
    }

    const REMOTE_PERIOD: &str = r#"
<Period xmlns="urn:mpeg:dash:schema:mpd:2011">
  <AdaptationSet mimeType="video/mp4">
    <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
      <SegmentTemplate media="remote-$Number$.m4s" duration="1000" timescale="1000" startNumber="0"/>
    </Representation>
  </AdaptationSet>
</Period>"#;

    #[test]
    fn xlink_period_is_resolved_and_spliced() {
        let mpd = r#"
<MPD type="static" mediaPresentationDuration="PT2S" xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink">
  <Period xlink:href="https://cdn.example.com/ad.period" xlink:actuate="onLoad"/>
</MPD>"#;
        let entries = parse_with(mpd, "http://host/path/manifest.mpd", &|url| {
            if url == "https://cdn.example.com/ad.period" {
                Some(REMOTE_PERIOD.to_string())
            } else {
                None
            }
        })
        .unwrap();
        let names: Vec<&str> = entries[0]
            .video
            .as_ref()
            .unwrap()
            .segments
            .iter()
            .map(|s| s.url.rsplit('/').next().unwrap())
            .collect();
        assert_eq!(names, vec!["remote-0.m4s", "remote-1.m4s"]);
    }

    #[test]
    fn xlink_href_resolves_against_document_base() {
        let requested = RefCell::new(None::<String>);
        let mpd = r#"
<MPD type="static" mediaPresentationDuration="PT2S" xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink">
  <Period xlink:href="ads/ad.period"/>
</MPD>"#;
        let _ = parse_with(mpd, "http://host/path/manifest.mpd", &|url| {
            *requested.borrow_mut() = Some(url.to_string());
            Some(REMOTE_PERIOD.to_string())
        });
        assert_eq!(
            requested.borrow().as_deref(),
            Some("http://host/path/ads/ad.period")
        );
    }

    #[test]
    fn xlink_resolve_to_zero_removes_period() {
        let mpd = r#"
<MPD type="static" mediaPresentationDuration="PT4S" xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink">
  <Period xlink:href="urn:mpeg:dash:resolve-to-zero:2013"/>
  <Period duration="PT2S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
        <SegmentTemplate media="local-$Number$.m4s" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let entries = parse_with(mpd, "http://host/path/manifest.mpd", &|_| {
            panic!("resolve-to-zero must not fetch")
        })
        .unwrap();
        for entry in &entries {
            let url = &entry.video.as_ref().unwrap().segments[0].url;
            assert!(url.rsplit('/').next().unwrap().starts_with("local-"));
        }
    }

    #[test]
    fn xlink_without_resolver_drops_placeholder() {
        let mpd = r#"
<MPD type="static" mediaPresentationDuration="PT2S" xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink">
  <Period xlink:href="https://cdn.example.com/ad.period"/>
  <Period duration="PT2S">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v0" bandwidth="1000" codecs="avc1.42c00d">
        <SegmentTemplate media="local-$Number$.m4s" duration="1000" timescale="1000" startNumber="0"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let entries = parse(mpd, "http://host/path/manifest.mpd").unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].video.as_ref().unwrap().segments[0]
            .url
            .ends_with("/local-0.m4s"));
    }

    #[test]
    fn xlink_remote_entity_with_prolog_and_multiple_elements() {
        let two_periods = r#"
<?xml version="1.0" encoding="UTF-8"?>
<Period xmlns="urn:mpeg:dash:schema:mpd:2011" duration="PT1S">
  <AdaptationSet mimeType="video/mp4">
    <Representation id="a" bandwidth="1000" codecs="avc1.42c00d">
      <SegmentTemplate media="a-$Number$.m4s" duration="1000" timescale="1000" startNumber="0"/>
    </Representation>
  </AdaptationSet>
</Period>
<Period xmlns="urn:mpeg:dash:schema:mpd:2011" duration="PT1S">
  <AdaptationSet mimeType="video/mp4">
    <Representation id="b" bandwidth="1000" codecs="avc1.42c00d">
      <SegmentTemplate media="b-$Number$.m4s" duration="1000" timescale="1000" startNumber="0"/>
    </Representation>
  </AdaptationSet>
</Period>"#;
        let mpd = r#"
<MPD type="static" mediaPresentationDuration="PT2S" xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink">
  <Period xlink:href="https://cdn.example.com/ads"/>
</MPD>"#;
        let entries = parse_with(mpd, "http://host/path/manifest.mpd", &|_| {
            Some(two_periods.to_string())
        })
        .unwrap();
        let prefixes: Vec<String> = entries
            .iter()
            .map(|entry| {
                let url = &entry.video.as_ref().unwrap().segments[0].url;
                url.rsplit('/')
                    .next()
                    .unwrap()
                    .split('-')
                    .next()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert!(prefixes.iter().any(|p| p == "a"));
        assert!(prefixes.iter().any(|p| p == "b"));
    }

    #[test]
    fn web_vtt_adaptation_sets_become_subtitles() {
        let mpd = r#"
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v" bandwidth="1000" width="640" height="360" codecs="avc1.4d401e">
        <BaseURL>video.mp4</BaseURL>
        <SegmentBase indexRange="0-100"/>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="en">
      <Representation id="a" bandwidth="128" codecs="mp4a.40.2">
        <BaseURL>audio.mp4</BaseURL>
        <SegmentBase indexRange="0-100"/>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="text/vtt" lang="en" label="English CC">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="main"/>
      <Representation id="s1" bandwidth="100">
        <BaseURL>subs/en.vtt</BaseURL>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="text/vtt" lang="de">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="forced-subtitle"/>
      <Representation id="s2" bandwidth="100">
        <BaseURL>subs/de.vtt</BaseURL>
      </Representation>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="application/mp4" lang="fr">
      <Representation id="s3" bandwidth="100" codecs="stpp">
        <BaseURL>subs/fr.mp4</BaseURL>
        <SegmentBase indexRange="0-100"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let entries = parse(mpd, "http://host/path/manifest.mpd").unwrap();
        let entry = entries.first().unwrap();
        assert_eq!(entry.video.as_ref().unwrap().mime_type, "video/mp4");
        let subs = &entry.subtitles;
        assert_eq!(
            subs.iter().map(|s| s.language.as_str()).collect::<Vec<_>>(),
            vec!["en", "de"]
        );
        assert_eq!(subs[0].name, "English CC");
        assert_eq!(subs[0].segments[0].url, "http://host/path/subs/en.vtt");
        assert!(subs[0].is_default && !subs[0].forced);
        assert!(subs[1].forced);
    }

    #[test]
    fn segment_list_single_file_ranges_and_init() {
        let entries = parse(
            r#"
<MPD type="static" mediaPresentationDuration="PT4S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v" bandwidth="1000" codecs="avc1.42c00d">
        <BaseURL>one.mp4</BaseURL>
        <SegmentList timescale="1000" duration="2000">
          <Initialization range="0-999"/>
          <SegmentURL mediaRange="1000-1999"/>
          <SegmentURL mediaRange="2000-2999"/>
        </SegmentList>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            "http://host/path/manifest.mpd",
        )
        .unwrap();
        let segments = &entries[0].video.as_ref().unwrap().segments;
        assert_eq!(segments.len(), 3);
        assert!(segments[0].init && segments[0].range == Some((0, 1000)));
        assert_eq!(segments[1].url, "http://host/path/one.mp4");
        assert_eq!(segments[1].range, Some((1000, 1000)));
        assert_eq!(segments[1].duration, 2.0);
        assert_eq!(segments[2].range, Some((2000, 1000)));
    }

    #[test]
    fn segment_budget_and_errors() {
        let dynamic = r#"<MPD type="dynamic" mediaPresentationDuration="PT2S"><Period/></MPD>"#;
        assert!(parse(dynamic, "http://host/path/manifest.mpd")
            .unwrap_err()
            .contains("dynamic"));
        let encrypted = r#"<MPD type="static" mediaPresentationDuration="PT2S"><Period><ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011"/></Period></MPD>"#;
        assert_eq!(
            parse(encrypted, "http://host/path/manifest.mpd").unwrap_err(),
            "Encrypted manifest"
        );
        let no_period = r#"<MPD type="static" mediaPresentationDuration="PT2S"></MPD>"#;
        assert_eq!(
            parse(no_period, "http://host/path/manifest.mpd").unwrap_err(),
            "No period found!"
        );
        let not_mpd = r#"<Manifest/>"#;
        assert!(parse(not_mpd, "http://host/path/manifest.mpd")
            .unwrap_err()
            .contains("Missing MPD start tag"));
        let too_many = r#"
<MPD type="static" mediaPresentationDuration="PT999999S"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1"><SegmentTemplate media="s-$Number$.m4s" duration="1" timescale="1" startNumber="0"/></Representation></AdaptationSet></Period></MPD>"#;
        assert!(parse(too_many, "http://host/path/manifest.mpd")
            .unwrap_err()
            .contains("more than"));
        let mut budget = SegmentBudget::new();
        assert!(budget.check(MAX_SEGMENTS_PER_REPRESENTATION + 1).is_err());
        budget.commit(150_000);
        assert!(budget.check(1000).is_ok());
        assert!(budget.check(300_000).is_err());
    }

    #[test]
    fn trick_mode_and_template_formatting() {
        let entries = parse(
            r#"
<MPD type="static" mediaPresentationDuration="PT2S" xmlns="urn:mpeg:dash:schema:mpd:2011">
  <Period>
    <AdaptationSet mimeType="video/mp4">
      <EssentialProperty schemeIdUri="http://dashif.org/guidelines/trickmode"/>
      <Representation id="v" bandwidth="1000"><BaseURL>v.mp4</BaseURL></Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="video/mp4">
      <Representation id="v2" bandwidth="2000">
        <SegmentTemplate media="seg-$Number%03d$-$Time%05x$-$Bandwidth$-$RepresentationID$.m4s" duration="1000" timescale="1000" startNumber="7"/>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#,
            "http://host/path/manifest.mpd",
        )
        .unwrap();
        assert!(entries.iter().all(|entry| entry.video.is_some()));
        let url = &entries[0].video.as_ref().unwrap().segments[0].url;
        assert!(url.ends_with("/seg-007-00000-2000-v2.m4s"), "got {url}");
        let matches = match_template_url(Some("x-$Number%0999999999d$.m4s"));
        let out = parse_template(&matches, "x-$Number%0999999999d$.m4s", 5, 0, "", "");
        assert_eq!(out, format!("x-{:020}.m4s", 5));
    }
}
