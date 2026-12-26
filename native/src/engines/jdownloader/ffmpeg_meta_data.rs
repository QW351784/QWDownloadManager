//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/ffmpeg/FFmpegMetaData.java`：
//! `KEY` 枚举、`MetaDataEntry` 有序字段表、`setYear`/`getYear` 与标题/艺术家/专辑/注释访问器、
//! `addEntry` 空项过滤、`toEscapedString` 上游正则转义链与 `getFFmpegMetaData` 文本生成。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：Swing/GUI 元数据编辑器；Java `Calendar` 对象以 `Option<i32>` 年份参数替代。

use std::fmt;

/// 对应 `FFmpegMetaData.KEY`（声明顺序与 `values()` 输出顺序一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FfmpegMetaDataKey {
    Title,
    Artist,
    Album,
    Comment,
    Date,
}

impl FfmpegMetaDataKey {
    pub const ALL: [Self; 5] = [
        Self::Title,
        Self::Artist,
        Self::Album,
        Self::Comment,
        Self::Date,
    ];

    /// 对应 `KEY.getKey()`。
    pub fn get_key(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::Comment => "comment",
            Self::Date => "date",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Title => 0,
            Self::Artist => 1,
            Self::Album => 2,
            Self::Comment => 3,
            Self::Date => 4,
        }
    }
}

/// 对应 `FFmpegMetaData.MetaDataEntry extends LinkedHashMap<String, Object>`：
/// 保持字段插入顺序；值为 `None` 等价 Java `null`（输出空串）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FfmpegMetaDataEntry {
    type_name: Option<String>,
    fields: Vec<(String, Option<String>)>,
}

impl FfmpegMetaDataEntry {
    /// 对应 `MetaDataEntry(String type)`；`type` 可为 `None`（Java null），
    /// 输出时 null 类型条目会被跳过，而空串类型仍输出 `[]`（上游仅判 `type != null`）。
    pub fn new(type_name: Option<&str>) -> Self {
        Self {
            type_name: type_name.map(str::to_string),
            fields: Vec::new(),
        }
    }

    pub fn get_type(&self) -> Option<&str> {
        self.type_name.as_deref()
    }

    /// 对应 `LinkedHashMap.put`：已存在键保留原位置并返回旧值，新键追加到末尾。
    pub fn put(&mut self, key: impl Into<String>, value: Option<&str>) -> Option<String> {
        let key = key.into();
        let value = value.map(str::to_string);
        if let Some((_, old)) = self
            .fields
            .iter_mut()
            .find(|(entry_key, _)| *entry_key == key)
        {
            return std::mem::replace(old, value);
        }
        self.fields.push((key, value));
        None
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(entry_key, _)| entry_key == key)
            .and_then(|(_, value)| value.as_deref())
    }

    /// 对应 `size()`：含值为 null 的键。
    pub fn size(&self) -> usize {
        self.fields.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }

    pub fn entries(&self) -> &[(String, Option<String>)] {
        &self.fields
    }
}

/// 对应 `FFmpegMetaData`。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FfmpegMetaData {
    values: [Option<String>; 5],
    entries: Vec<FfmpegMetaDataEntry>,
}

impl FfmpegMetaData {
    pub fn new() -> Self {
        Self::default()
    }

    /// 对应 `getValue(KEY key)`。
    pub fn get_value(&self, key: FfmpegMetaDataKey) -> Option<&str> {
        self.values[key.index()].as_deref()
    }

    /// 对应 `setYear(Calendar year)`：保留 `String.valueOf(year.get(YEAR))` 语义；
    /// `None` 等价 Java null，调用 `setValue(DATE, null)` 删除键。
    pub fn set_year(&mut self, year: Option<i32>) -> Option<String> {
        match year {
            Some(year) => self.set_value(FfmpegMetaDataKey::Date, Some(&year.to_string())),
            None => self.set_value(FfmpegMetaDataKey::Date, None),
        }
    }

    /// 对应 `getYear()` / `getValue(DATE)`。
    pub fn get_year(&self) -> Option<&str> {
        self.get_value(FfmpegMetaDataKey::Date)
    }

    /// 对应 `isEmpty()`：values 与 entries 均为空时为 true。
    pub fn is_empty(&self) -> bool {
        self.values.iter().all(Option::is_none) && self.entries.is_empty()
    }

    /// 对应 `setComment(String comment)`；`None` 删除键并返回旧值。
    pub fn set_comment(&mut self, comment: Option<&str>) -> Option<String> {
        self.set_value(FfmpegMetaDataKey::Comment, comment)
    }

    pub fn get_comment(&self) -> Option<&str> {
        self.get_value(FfmpegMetaDataKey::Comment)
    }

    pub fn set_artist(&mut self, artist: Option<&str>) -> Option<String> {
        self.set_value(FfmpegMetaDataKey::Artist, artist)
    }

    pub fn get_artist(&self) -> Option<&str> {
        self.get_value(FfmpegMetaDataKey::Artist)
    }

    pub fn set_title(&mut self, title: Option<&str>) -> Option<String> {
        self.set_value(FfmpegMetaDataKey::Title, title)
    }

    pub fn get_title(&self) -> Option<&str> {
        self.get_value(FfmpegMetaDataKey::Title)
    }

    /// 对应 `addEntry(MetaDataEntry entry)`：null 或 `size() == 0` 的条目忽略。
    pub fn add_entry(&mut self, entry: Option<FfmpegMetaDataEntry>) {
        if let Some(entry) = entry {
            if entry.size() > 0 {
                self.entries.push(entry);
            }
        }
    }

    /// 对应 `setValue(KEY key, String value)`：null 删除键；非 null 覆盖并返回旧值。
    pub fn set_value(&mut self, key: FfmpegMetaDataKey, value: Option<&str>) -> Option<String> {
        match value {
            None => self.remove_key(key),
            Some(value) => {
                std::mem::replace(&mut self.values[key.index()], Some(value.to_string()))
            }
        }
    }

    /// 对应 `removeKey(KEY key)`。
    pub fn remove_key(&mut self, key: FfmpegMetaDataKey) -> Option<String> {
        self.values[key.index()].take()
    }

    /// 对应 `toEscapedString(Object value)` 的转义链：
    /// 1. `null` -> `""`；
    /// 2. `\n` 先替换为 `\r`；
    /// 3. 正则 `(=|;|#|\r)` 逐字符前置反斜杠；
    /// 4. 正则 `(\\[^=;#\r]{1})` 给“反斜杠 + 非特殊字符”整体再前置一个反斜杠。
    fn to_escaped_string(value: Option<&str>) -> String {
        let Some(value) = value else {
            return String::new();
        };
        let replaced = value.replace('\n', "\r");
        let mut first_pass = String::with_capacity(replaced.len() + 8);
        for ch in replaced.chars() {
            if matches!(ch, '=' | ';' | '#' | '\r') {
                first_pass.push('\\');
            }
            first_pass.push(ch);
        }
        let chars: Vec<char> = first_pass.chars().collect();
        let mut escaped = String::with_capacity(first_pass.len() + 8);
        let mut index = 0;
        while index < chars.len() {
            let ch = chars[index];
            if ch == '\\' && index + 1 < chars.len() {
                let next = chars[index + 1];
                if !matches!(next, '=' | ';' | '#' | '\r') {
                    escaped.push('\\');
                    escaped.push('\\');
                    escaped.push(next);
                    index += 2;
                    continue;
                }
            }
            escaped.push(ch);
            index += 1;
        }
        escaped
    }

    /// 对应 `getFFmpegMetaData()`：固定头 `;FFMETADATA1\n`，按 `KEY.values()` 顺序输出，
    /// 随后输出每个非 null 类型且非空的 `MetaDataEntry`。
    pub fn get_ffmpeg_metadata(&self) -> String {
        let mut ret = String::from(";FFMETADATA1\n");
        for key in FfmpegMetaDataKey::ALL {
            if let Some(value) = self.get_value(key) {
                ret.push_str(key.get_key());
                ret.push('=');
                ret.push_str(&Self::to_escaped_string(Some(value)));
                ret.push('\n');
            }
        }
        for entry in &self.entries {
            if let Some(type_name) = entry.get_type() {
                if entry.size() > 0 {
                    ret.push('[');
                    ret.push_str(type_name);
                    ret.push_str("]\n");
                    for (key, value) in entry.entries() {
                        ret.push_str(key);
                        ret.push('=');
                        ret.push_str(&Self::to_escaped_string(value.as_deref()));
                        ret.push('\n');
                    }
                }
            }
        }
        ret
    }

    /// 对应 `toString()`。
    pub fn to_upstream_string(&self) -> String {
        self.get_ffmpeg_metadata()
    }
}

impl fmt::Display for FfmpegMetaData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.get_ffmpeg_metadata())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_metadata_keys_order_and_accessors_match_upstream() {
        let mut metadata = FfmpegMetaData::new();
        assert!(metadata.is_empty());
        assert_eq!(metadata.get_title(), None);
        assert_eq!(metadata.set_title(Some("Title")), None);
        assert_eq!(metadata.set_artist(Some("Artist")), None);
        assert_eq!(
            metadata.set_value(FfmpegMetaDataKey::Album, Some("Album")),
            None
        );
        assert_eq!(metadata.set_comment(Some("Comment")), None);
        assert_eq!(metadata.set_year(Some(2026)), None);
        assert!(!metadata.is_empty());
        assert_eq!(metadata.get_title(), Some("Title"));
        assert_eq!(metadata.get_artist(), Some("Artist"));
        assert_eq!(metadata.get_comment(), Some("Comment"));
        assert_eq!(metadata.get_year(), Some("2026"));
        assert_eq!(
            metadata.get_ffmpeg_metadata(),
            ";FFMETADATA1\ntitle=Title\nartist=Artist\nalbum=Album\ncomment=Comment\ndate=2026\n"
        );
        assert_eq!(
            metadata.to_upstream_string(),
            metadata.get_ffmpeg_metadata()
        );

        // 覆盖保留原位置并返回旧值；null 删除键并返回旧值。
        assert_eq!(metadata.set_title(Some("New")), Some("Title".to_string()));
        assert_eq!(metadata.set_comment(None), Some("Comment".to_string()));
        assert_eq!(metadata.get_comment(), None);
        assert_eq!(metadata.set_comment(None), None);
        assert_eq!(metadata.set_year(None), Some("2026".to_string()));
        assert_eq!(metadata.get_year(), None);
        assert_eq!(
            metadata.get_ffmpeg_metadata(),
            ";FFMETADATA1\ntitle=New\nartist=Artist\nalbum=Album\n"
        );

        metadata.remove_key(FfmpegMetaDataKey::Title);
        metadata.remove_key(FfmpegMetaDataKey::Artist);
        metadata.remove_key(FfmpegMetaDataKey::Album);
        assert!(metadata.is_empty());
    }

    #[test]
    fn ffmpeg_metadata_escaping_matches_upstream_regex_chain() {
        let mut metadata = FfmpegMetaData::new();
        metadata.set_title(Some("A=B;C#D\nE\\F\\=G"));
        metadata.set_comment(Some("plain\\path"));
        metadata.set_artist(Some("two\\\\slashes"));
        let out = metadata.get_ffmpeg_metadata();
        assert_eq!(
            out,
            ";FFMETADATA1\n\
title=A\\=B\\;C\\#D\\\rE\\\\F\\\\\\=G\n\
artist=two\\\\\\slashes\n\
comment=plain\\\\path\n"
        );
        // 关键逐字符断言：\n 先变 \r 再被转义为反斜杠 + \r；单个 \F 变为 \\F。
        let title_line = out.lines().nth(1).unwrap();
        assert_eq!(
            title_line.chars().collect::<Vec<_>>(),
            vec![
                't', 'i', 't', 'l', 'e', '=', 'A', '\\', '=', 'B', '\\', ';', 'C', '\\', '#', 'D',
                '\\', '\r', 'E', '\\', '\\', 'F', '\\', '\\', '\\', '=', 'G'
            ]
        );
    }

    #[test]
    fn ffmpeg_metadata_entries_filter_empty_and_keep_insertion_order() {
        let mut metadata = FfmpegMetaData::new();
        metadata.add_entry(None);
        metadata.add_entry(Some(FfmpegMetaDataEntry::new(Some("chapter"))));
        metadata.add_entry(Some(FfmpegMetaDataEntry::new(None)));

        let mut chapter = FfmpegMetaDataEntry::new(Some("chapter"));
        assert_eq!(chapter.put("TIMEBASE", Some("1/1000")), None);
        assert_eq!(chapter.put("START", Some("0")), None);
        assert_eq!(chapter.put("END", Some("1000")), None);
        assert_eq!(chapter.put("START", Some("5")), Some("0".to_string()));
        metadata.add_entry(Some(chapter));

        // null 类型条目跳过；空串类型按上游只判 type != null，仍然输出 []。
        let mut null_type = FfmpegMetaDataEntry::new(None);
        null_type.put("ignored", Some("x"));
        metadata.add_entry(Some(null_type));
        let mut empty_type = FfmpegMetaDataEntry::new(Some(""));
        empty_type.put("NULLVALUE", None);
        metadata.add_entry(Some(empty_type));

        assert_eq!(
            metadata.get_ffmpeg_metadata(),
            ";FFMETADATA1\n\
[chapter]\n\
TIMEBASE=1/1000\n\
START=5\n\
END=1000\n\
[]\n\
NULLVALUE=\n"
        );
        let entries = &metadata.entries;
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].get("TIMEBASE"), Some("1/1000"));
        assert_eq!(entries[0].get_type(), Some("chapter"));
        assert_eq!(entries[1].get_type(), None);
        assert_eq!(entries[1].get("ignored"), Some("x"));
        assert_eq!(entries[2].get("NULLVALUE"), None);
        assert_eq!(entries[2].entries(), &[("NULLVALUE".to_string(), None)]);
    }
}
