//! 逐行移植自 XDM `media/subtitle/Ttml.kt`：TTML / DFXP 文档读取为字幕 cue，
//! 支持 `begin`/`end`/`dur` 级联、时钟/偏移/帧/tick 时间、文本样式与 `<br/>`，拒绝 DOCTYPE。
//!
//! 上游：XDM https://github.com/subhra74/xdm
//! Copyright 2026 Subhra Das Gupta
//! SPDX-License-Identifier: GPL-3.0-or-later WITH AdditionRef-XDM-Android-Official-Store-Builds
//! 本项目按 AGPL-3.0-or-later 兼容方式并入，保留上游版权与许可声明。

use std::collections::BTreeMap;
use std::sync::OnceLock;

use quick_xml::escape::{resolve_xml_entity, unescape};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use regex::Regex;

use super::subtitle::Cue;

const TTP: &str = "http://www.w3.org/ns/ttml#parameter";
const TTS: &str = "http://www.w3.org/ns/ttml#styling";
const XML_NS: &str = "http://www.w3.org/XML/1998/namespace";

#[derive(Clone, Debug)]
enum TtmlContent {
    Text(String),
    Element(TtmlElement),
}

#[derive(Clone, Debug)]
struct TtmlElement {
    local: String,
    attrs: BTreeMap<String, String>,
    namespaces: BTreeMap<String, String>,
    children: Vec<TtmlContent>,
}

fn local_name_from_qname(name: &str) -> String {
    name.rsplit(':').next().unwrap_or(name).to_string()
}

fn element_from_start(
    event: &BytesStart<'_>,
    parent_namespaces: &BTreeMap<String, String>,
) -> Option<TtmlElement> {
    let name = event.name();
    let local = local_name_from_qname(name.as_ref());
    let mut attrs = BTreeMap::new();
    for attribute in event.attributes().with_checks(false) {
        let attribute = attribute.ok()?;
        let key = attribute.key.as_ref().to_string();
        let value = attribute
            .unescape_value()
            .map(|v| v.into_owned())
            .unwrap_or_else(|_| attribute.value.as_ref().to_string());
        attrs.insert(key, value);
    }
    let mut namespaces = parent_namespaces.clone();
    for (key, value) in &attrs {
        if key == "xmlns" {
            namespaces.insert(String::new(), value.clone());
        } else if let Some(prefix) = key.strip_prefix("xmlns:") {
            namespaces.insert(prefix.to_string(), value.clone());
        }
    }
    Some(TtmlElement {
        local,
        attrs,
        namespaces,
        children: Vec::new(),
    })
}

fn push_text(stack: &mut [TtmlElement], text: String) {
    if let Some(current) = stack.last_mut() {
        if let Some(TtmlContent::Text(existing)) = current.children.last_mut() {
            existing.push_str(&text);
        } else {
            current.children.push(TtmlContent::Text(text));
        }
    }
}

fn parse_document(text: &str) -> Option<TtmlElement> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut reader = Reader::from_str(text);
    reader.config_mut().check_end_names = false;
    let mut stack: Vec<TtmlElement> = Vec::new();
    let mut root: Option<TtmlElement> = None;
    loop {
        match reader.read_event() {
            Err(_) => return None,
            Ok(Event::Eof) => break,
            Ok(Event::DocType(_)) => return None,
            Ok(Event::Start(event)) => {
                let empty_namespaces = BTreeMap::new();
                let parent = stack
                    .last()
                    .map(|element| &element.namespaces)
                    .unwrap_or(&empty_namespaces);
                stack.push(element_from_start(&event, parent)?);
            }
            Ok(Event::Empty(event)) => {
                let empty_namespaces = BTreeMap::new();
                let parent = stack
                    .last()
                    .map(|element| &element.namespaces)
                    .unwrap_or(&empty_namespaces);
                let node = element_from_start(&event, parent)?;
                if let Some(current) = stack.last_mut() {
                    current.children.push(TtmlContent::Element(node));
                } else if root.is_none() {
                    root = Some(node);
                } else {
                    return None;
                }
            }
            Ok(Event::End(_)) => {
                let node = stack.pop()?;
                if let Some(current) = stack.last_mut() {
                    current.children.push(TtmlContent::Element(node));
                } else if root.is_none() {
                    root = Some(node);
                } else {
                    return None;
                }
            }
            Ok(Event::Text(event)) => {
                let raw = event.as_ref();
                let decoded = unescape(raw).ok()?.into_owned();
                push_text(&mut stack, decoded);
            }
            Ok(Event::CData(event)) => {
                let raw = event.as_ref().to_string();
                push_text(&mut stack, raw);
            }
            Ok(Event::GeneralRef(event)) => {
                let resolved = match event.resolve_char_ref() {
                    Ok(Some(ch)) => ch.to_string(),
                    Ok(None) => resolve_xml_entity(event.as_ref())?.to_string(),
                    Err(_) => return None,
                };
                push_text(&mut stack, resolved);
            }
            _ => {}
        }
    }
    if !stack.is_empty() {
        return None;
    }
    root
}

fn attr_ns<'a>(element: &'a TtmlElement, namespace: &str, local: &str) -> Option<&'a str> {
    for (key, value) in &element.attrs {
        if key == "xmlns" || key.starts_with("xmlns:") {
            continue;
        }
        let (prefix, name) = match key.split_once(':') {
            Some((prefix, name)) => (prefix, name),
            None => ("", key.as_str()),
        };
        if name != local {
            continue;
        }
        let resolved = if prefix == "xml" {
            Some(XML_NS)
        } else if prefix.is_empty() {
            element.namespaces.get("").map(String::as_str)
        } else {
            element.namespaces.get(prefix).map(String::as_str)
        };
        if resolved == Some(namespace) {
            return Some(value.as_str());
        }
    }
    None
}

fn plain_attr<'a>(element: &'a TtmlElement, name: &str) -> Option<&'a str> {
    element.attrs.get(name).map(String::as_str)
}

/// 上游 `Ttml.language`：文档的 `xml:lang`，空白则 `None`。
pub fn ttml_language(text: &str) -> Option<String> {
    let root = parse_document(text)?;
    if root.local != "tt" {
        return None;
    }
    attr_ns(&root, XML_NS, "lang")
        .filter(|value| !value.trim().is_empty())
        .map(str::to_string)
}

#[derive(Clone, Copy, Debug)]
pub struct TtmlRates {
    pub frame_rate: f64,
    pub frame_rate_multiplier: f64,
    pub tick_rate: f64,
}

impl Default for TtmlRates {
    fn default() -> Self {
        Self {
            frame_rate: 30.0,
            frame_rate_multiplier: 1.0,
            tick_rate: 1.0,
        }
    }
}

fn clock_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"^(\d+):(\d{2}):(\d{2})(?:\.(\d+)|:(\d+(?:\.\d+)?))?$").unwrap()
    })
}

fn offset_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"^(\d+(?:\.\d+)?)(h|m|s|ms|f|t)$").unwrap())
}

/// Java `Math.round(double)`。
fn java_round(value: f64) -> i64 {
    (value + 0.5).floor() as i64
}

/// 上游 `Ttml.time`：TTML 时间表达式换算为毫秒，空白或格式错误返回 `None`。
pub fn ttml_time(value: Option<&str>, rates: TtmlRates) -> Option<i64> {
    let text = value.unwrap_or("").trim();
    if text.is_empty() {
        return None;
    }
    if let Some(captures) = clock_regex().captures(text) {
        let hours: i64 = captures[1].parse().ok()?;
        let minutes: i64 = captures[2].parse().ok()?;
        let seconds: i64 = captures[3].parse().ok()?;
        let mut ms = ((hours * 60 + minutes) * 60 + seconds) as f64 * 1000.0;
        if let Some(fraction) = captures.get(4) {
            ms += format!("0.{}", fraction.as_str()).parse::<f64>().ok()? * 1000.0;
        }
        if let Some(frames) = captures.get(5) {
            ms += frames.as_str().parse::<f64>().ok()? * 1000.0
                / (rates.frame_rate * rates.frame_rate_multiplier);
        }
        return Some(java_round(ms));
    }
    if let Some(captures) = offset_regex().captures(text) {
        let value: f64 = captures[1].parse().ok()?;
        let unit = &captures[2];
        let ms = match unit {
            "h" => value * 3_600_000.0,
            "m" => value * 60_000.0,
            "s" => value * 1000.0,
            "ms" => value,
            "f" => value * 1000.0 / (rates.frame_rate * rates.frame_rate_multiplier),
            _ => value * 1000.0 / rates.tick_rate,
        };
        return Some(java_round(ms));
    }
    None
}

fn element_children(element: &TtmlElement) -> impl Iterator<Item = &TtmlElement> {
    element.children.iter().filter_map(|content| match content {
        TtmlContent::Element(child) => Some(child),
        TtmlContent::Text(_) => None,
    })
}

fn whitespace_regex() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(r"\s+").unwrap())
}

fn style_tags(element: &TtmlElement) -> Vec<&'static str> {
    let mut tags = Vec::new();
    let font_style = attr_ns(element, TTS, "fontStyle").unwrap_or("");
    if font_style.eq_ignore_ascii_case("italic") || font_style.eq_ignore_ascii_case("oblique") {
        tags.push("i");
    }
    if attr_ns(element, TTS, "fontWeight")
        .map(|value| value.eq_ignore_ascii_case("bold"))
        .unwrap_or(false)
    {
        tags.push("b");
    }
    if attr_ns(element, TTS, "textDecoration")
        .map(|value| value.to_ascii_lowercase().contains("underline"))
        .unwrap_or(false)
    {
        tags.push("u");
    }
    tags
}

fn append_text(element: &TtmlElement, output: &mut String) {
    for content in &element.children {
        match content {
            TtmlContent::Text(text) => {
                output.push_str(&whitespace_regex().replace_all(text, " "));
            }
            TtmlContent::Element(child) => match child.local.as_str() {
                "br" => output.push('\n'),
                "span" => {
                    let tags = style_tags(child);
                    for tag in &tags {
                        output.push('<');
                        output.push_str(tag);
                        output.push('>');
                    }
                    append_text(child, output);
                    for tag in tags.iter().rev() {
                        output.push_str("</");
                        output.push_str(tag);
                        output.push('>');
                    }
                }
                _ => append_text(child, output),
            },
        }
    }
}

fn interval(
    element: &TtmlElement,
    parent_begin: i64,
    parent_end: Option<i64>,
    rates: TtmlRates,
) -> (i64, Option<i64>) {
    let begin = parent_begin + ttml_time(plain_attr(element, "begin"), rates).unwrap_or(0);
    let end = ttml_time(plain_attr(element, "end"), rates)
        .map(|value| parent_begin + value)
        .or_else(|| ttml_time(plain_attr(element, "dur"), rates).map(|value| begin + value))
        .or(parent_end);
    let end = match (parent_end, end) {
        (Some(parent), Some(value)) => Some(value.min(parent)),
        (_, value) => value,
    };
    (begin, end)
}

fn walk(
    element: &TtmlElement,
    parent_begin: i64,
    parent_end: Option<i64>,
    rates: TtmlRates,
    out: &mut Vec<Cue>,
) {
    let (begin, end) = interval(element, parent_begin, parent_end, rates);
    if element.local == "p" {
        let Some(end) = end else {
            return;
        };
        let mut raw = String::new();
        append_text(element, &mut raw);
        let body = raw
            .lines()
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string();
        if !body.is_empty() && end > begin {
            out.push(Cue {
                start_ms: begin,
                end_ms: end,
                text: body,
            });
        }
        return;
    }
    for child in element_children(element) {
        if child.local == "div" || child.local == "p" {
            walk(child, begin, end, rates, out);
        }
    }
}

/// 上游 `Ttml.parse`：按文档顺序返回字幕 cue；非 TTML 或无定时文本时为空。
pub fn parse_ttml(text: &str) -> Vec<Cue> {
    let Some(root) = parse_document(text) else {
        return Vec::new();
    };
    if root.local != "tt" {
        return Vec::new();
    }
    let declared_frame_rate = attr_ns(&root, TTP, "frameRate")
        .and_then(|value| value.parse::<f64>().ok())
        .filter(|value| *value > 0.0);
    let multiplier = attr_ns(&root, TTP, "frameRateMultiplier")
        .and_then(|value| {
            let values: Vec<f64> = value
                .split(' ')
                .filter_map(|part| part.parse::<f64>().ok())
                .collect();
            (values.len() == 2 && values[0] > 0.0 && values[1] > 0.0).then(|| values[0] / values[1])
        })
        .unwrap_or(1.0);
    let rates = TtmlRates {
        frame_rate: declared_frame_rate.unwrap_or(30.0),
        frame_rate_multiplier: multiplier,
        tick_rate: attr_ns(&root, TTP, "tickRate")
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| *value > 0.0)
            .or_else(|| declared_frame_rate.map(|value| value * multiplier))
            .unwrap_or(1.0),
    };
    let Some(body) = element_children(&root).find(|child| child.local == "body") else {
        return Vec::new();
    };
    let mut cues = Vec::new();
    walk(body, 0, None, rates, &mut cues);
    cues
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_times_spans_and_breaks() {
        let ttml = r#"<?xml version="1.0" encoding="UTF-8"?>
<tt xmlns="http://www.w3.org/ns/ttml" xmlns:tts="http://www.w3.org/ns/ttml#styling" xml:lang="de">
  <body><div>
    <p begin="00:00:01.500" end="00:00:03.000">Erste<br/>Zeile</p>
    <p begin="00:00:04.000" dur="2s"><span tts:fontStyle="italic">kursiv</span>   und
       normal</p>
  </div></body>
</tt>"#;
        assert_eq!(ttml_language(ttml).as_deref(), Some("de"));
        assert_eq!(
            parse_ttml(ttml),
            vec![
                Cue {
                    start_ms: 1_500,
                    end_ms: 3_000,
                    text: "Erste\nZeile".into()
                },
                Cue {
                    start_ms: 4_000,
                    end_ms: 6_000,
                    text: "<i>kursiv</i> und normal".into()
                },
            ]
        );
    }

    #[test]
    fn ticks_and_nested_offsets() {
        let ttml = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" ttp:tickRate="10000000">
  <body><div begin="10s">
    <p begin="10000000t" end="25000000t">Ticks</p>
  </div></body>
</tt>"#;
        assert_eq!(
            parse_ttml(ttml),
            vec![Cue {
                start_ms: 11_000,
                end_ms: 12_500,
                text: "Ticks".into()
            }]
        );
    }

    #[test]
    fn frame_times_use_declared_frame_rate() {
        let ttml = r#"<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttp="http://www.w3.org/ns/ttml#parameter" ttp:frameRate="25">
  <body><div><p begin="00:00:01:12" end="00:00:02:00">Frames</p></div></body>
</tt>"#;
        assert_eq!(
            parse_ttml(ttml),
            vec![Cue {
                start_ms: 1_480,
                end_ms: 2_000,
                text: "Frames".into()
            }]
        );
    }

    #[test]
    fn doctype_is_refused() {
        let evil = r#"<?xml version="1.0"?><!DOCTYPE tt [<!ENTITY x SYSTEM "file:///etc/passwd">]>
<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="0s" end="1s">&x;</p></div></body></tt>"#;
        assert_eq!(parse_ttml(evil), Vec::new());
    }

    #[test]
    fn styles_bold_underline_numbered_entities_and_prefixes() {
        let ttml = r#"<tt:tt xmlns:tt="http://www.w3.org/ns/ttml" xmlns:s="http://www.w3.org/ns/ttml#styling" xmlns:p="http://www.w3.org/ns/ttml#parameter" p:frameRateMultiplier="1000 1001">
  <tt:body><tt:div>
    <tt:p begin="1s" end="3s"><tt:span s:fontWeight="bold" s:textDecoration="underline">A &amp; B</tt:span><tt:span s:fontStyle="oblique">C</tt:span></tt:p>
    <tt:p begin="2s" end="4s">No end</tt:p>
    <tt:p begin="5s">No end and no parent end</tt:p>
  </tt:div></tt:body>
</tt:tt>"#;
        let cues = parse_ttml(ttml);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "<b><u>A & B</u></b><i>C</i>");
        assert_eq!(cues[1].text, "No end");
        assert_eq!(cues[1].end_ms, 4_000);
    }
}
