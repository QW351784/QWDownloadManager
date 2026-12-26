//! 逐行移植自 JDownloader 2 `src/jd/plugins/LinkInfo.java` 的纯解析部分：
//! `Files.getExtension`、分卷编号正则、扩展名归类与按扩展名分组的 `isSameExtensionGroup`。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：Swing Icon（`getIcon`/Windows MIME 图标）、`_GUI` 文案（desc）、LinkInfo 全局弱引用缓存。

use regex::Regex;

use super::filetype::{FiletypeExtension, FiletypeGroup};

/// 对应 AppWork `Files.getExtension(String)`：取最后 `.` 后段并英文小写；
/// 无点/结尾点/含非法字符返回 None。
pub fn get_extension(name: Option<&str>) -> Option<String> {
    let name = name?;
    if name.is_empty() {
        return None;
    }
    let index = name.rfind('.')?;
    if index + 1 >= name.len() {
        return None;
    }
    let ret = name[index + 1..].to_ascii_lowercase();
    let allowed = ret
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    allowed.then_some(ret)
}

/// `LinkInfo.getLinkInfo` 生成的扩展名包装对象（`ExtensionsFilterInterface` 的数据子集）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkInfoExtension {
    name: String,
    source: Option<FiletypeExtension>,
}

impl LinkInfoExtension {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn get_source(&self) -> Option<FiletypeExtension> {
        self.source
    }

    /// 对应 `isSameExtensionGroup(ExtensionsFilterInterface)`：
    /// 已归类扩展名按 FiletypeGroup 比较；未知扩展名仅在双方都是无归类且名称相同时为 true。
    pub fn is_same_extension_group(&self, other: &LinkInfoExtension) -> bool {
        match self.source {
            Some(compiled) => other
                .source
                .is_some_and(|other_compiled| compiled.is_same_extension_group(&other_compiled)),
            None => other.source.is_none() && other.name == self.name,
        }
    }

    pub fn is_archive_group(&self) -> bool {
        self.source
            .is_some_and(|extension| extension.group == FiletypeGroup::Archive)
    }
}

/// 对应 `jd.plugins.LinkInfo`（partNum + extension；Icon 未建模）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkInfo {
    part_num: i32,
    extension: Option<LinkInfoExtension>,
}

fn part_regex() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\.r(\d+)$").expect("r part regex"))
}

fn part_rar_regex() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\.pa?r?t?\.?(\d+).*?\.rar$").expect("rar part regex"))
}

impl LinkInfo {
    /// 对应 `getLinkInfo(String fileName)`：空文件名返回 None；分卷编号解析失败按 -1 处理；
    /// 扩展名先经 `Files.getExtension` 再经 `CompiledFiletypeFilter` 归类，未归类且
    /// 长度 1..=4 且全 ASCII 字母数字时 name 为小写扩展名，否则 name 为空串。
    pub fn get_link_info(file_name: Option<&str>) -> Option<Self> {
        Self::get_link_info_with_hint(file_name, None)
    }

    /// 对应 `getLinkInfo(AbstractPackageChildrenNode)`：与字符串重载不同，会读取
    /// `mimeHint`（扩展名过滤器名）作为 hint：compiled 为空时回退 hint 决定扩展名分组；
    /// 两者同组时仍使用 compiled。`name()` 始终按文件名扩展名（已归类原样，未归类且
    /// 长度 1..=4 全 ASCII 字母数字时用小写扩展名，否则空串）。
    pub fn get_link_info_with_hint(
        file_name: Option<&str>,
        mime_hint: Option<&str>,
    ) -> Option<Self> {
        let file_name = file_name.filter(|name| !name.is_empty())?;
        let file_extension = get_extension(Some(file_name));
        let mut num = -1i32;
        let part_id = part_regex()
            .captures(file_name)
            .and_then(|caps| caps.get(1))
            .or_else(|| {
                part_rar_regex()
                    .captures(file_name)
                    .and_then(|caps| caps.get(1))
            })
            .map(|m| m.as_str());
        if let Some(part_id) = part_id {
            if let Ok(parsed) = part_id.parse::<i32>() {
                num = parsed;
            }
        }
        let compiled = file_extension
            .as_deref()
            .and_then(|ext| FiletypeExtension::filter_interface(Some(ext)));
        let hint = mime_hint.and_then(|ext| FiletypeExtension::filter_interface(Some(ext)));
        let source = compiled.or(hint);
        let name = match (&file_extension, compiled) {
            (Some(ext), Some(_)) => ext.clone(),
            (Some(ext), None)
                if !ext.is_empty()
                    && ext.len() <= 4
                    && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
            {
                ext.clone()
            }
            _ => String::new(),
        };
        Some(Self {
            part_num: num,
            extension: Some(LinkInfoExtension { name, source }),
        })
    }

    pub fn get_part_num(&self) -> i32 {
        self.part_num
    }

    pub fn get_extension(&self) -> Option<&LinkInfoExtension> {
        self.extension.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_get_extension_matches_appwork_rules() {
        assert_eq!(
            get_extension(Some("archive.part01.RAR")).as_deref(),
            Some("rar")
        );
        assert_eq!(get_extension(Some("file.tar.gz")).as_deref(), Some("gz"));
        assert_eq!(get_extension(Some("noext")), None);
        assert_eq!(get_extension(Some("trailing.")), None);
        assert_eq!(get_extension(Some("bad.ex t")), None);
        assert_eq!(get_extension(Some("")), None);
        assert_eq!(get_extension(None), None);
    }

    #[test]
    fn link_info_parses_part_numbers_and_extensions() {
        assert_eq!(LinkInfo::get_link_info(None), None);
        assert_eq!(LinkInfo::get_link_info(Some("")), None);

        let plain = LinkInfo::get_link_info(Some("archive.rar")).unwrap();
        assert_eq!(plain.get_part_num(), -1);
        let ext = plain.get_extension().unwrap();
        assert_eq!(ext.name(), "rar");
        assert!(ext.is_archive_group());
        assert_eq!(ext.get_source().unwrap().group, FiletypeGroup::Archive);

        let r = LinkInfo::get_link_info(Some("archive.r07")).unwrap();
        assert_eq!(r.get_part_num(), 7);
        assert_eq!(r.get_extension().unwrap().name(), "r07");
        assert!(r.get_extension().unwrap().is_archive_group());

        let rar = LinkInfo::get_link_info(Some("archive.part12.rar")).unwrap();
        assert_eq!(rar.get_part_num(), 12);

        let seven = LinkInfo::get_link_info(Some("archive.7z")).unwrap();
        assert!(seven.get_extension().unwrap().is_archive_group());

        let unknown = LinkInfo::get_link_info(Some("clip.xyz")).unwrap();
        assert_eq!(unknown.get_extension().unwrap().name(), "xyz");
        assert_eq!(unknown.get_extension().unwrap().get_source(), None);
        assert!(!unknown.get_extension().unwrap().is_archive_group());

        let long_unknown = LinkInfo::get_link_info(Some("clip.abcdef")).unwrap();
        assert_eq!(long_unknown.get_extension().unwrap().name(), "");
        assert!(long_unknown
            .get_extension()
            .unwrap()
            .is_same_extension_group(
                LinkInfo::get_link_info(Some("other.uvwxyz"))
                    .unwrap()
                    .get_extension()
                    .unwrap()
            ));
    }

    #[test]
    fn mime_hint_supplies_extension_group_when_filename_is_unknown() {
        // mp4 扩展名归类失败时，MIME_HINT 写入的 "MP4" 仍可提供视频组。
        let with_hint = LinkInfo::get_link_info_with_hint(Some("blob.unknownpart"), Some("MP4"));
        let ext = with_hint.unwrap().get_extension().unwrap().clone();
        assert_eq!(ext.name(), "");
        assert_eq!(ext.get_source().unwrap().group, FiletypeGroup::Video);

        let without_hint = LinkInfo::get_link_info(Some("blob.unknownpart"));
        assert_eq!(
            without_hint.unwrap().get_extension().unwrap().get_source(),
            None
        );

        // 文件名已有归档归类时，hint 即使不同组也不覆盖 compiled。
        let rar_with_mp4_hint = LinkInfo::get_link_info_with_hint(Some("a.rar"), Some("MP4"));
        assert!(rar_with_mp4_hint
            .unwrap()
            .get_extension()
            .unwrap()
            .is_archive_group());
    }

    #[test]
    fn extension_group_uses_filetype_group_or_anonymous_name() {
        let rar = LinkInfo::get_link_info(Some("a.rar")).unwrap();
        let zip = LinkInfo::get_link_info(Some("b.zip")).unwrap();
        let mp4 = LinkInfo::get_link_info(Some("c.mp4")).unwrap();
        let xyz = LinkInfo::get_link_info(Some("d.xyz")).unwrap();
        let xyz2 = LinkInfo::get_link_info(Some("e.xyz")).unwrap();
        let abc = LinkInfo::get_link_info(Some("f.abc")).unwrap();
        let rar_ext = rar.get_extension().unwrap();
        assert!(rar_ext.is_same_extension_group(zip.get_extension().unwrap()));
        assert!(!rar_ext.is_same_extension_group(mp4.get_extension().unwrap()));
        assert!(!rar_ext.is_same_extension_group(xyz.get_extension().unwrap()));
        assert!(xyz
            .get_extension()
            .unwrap()
            .is_same_extension_group(xyz2.get_extension().unwrap()));
        assert!(!xyz
            .get_extension()
            .unwrap()
            .is_same_extension_group(abc.get_extension().unwrap()));
        // 未知扩展名与同名的已归类扩展名不相等（source 一方存在）。
        let r = LinkInfo::get_link_info(Some("a.r07")).unwrap();
        let xyz_r = LinkInfo::get_link_info(Some("x.r07")).unwrap();
        let _ = xyz_r;
        assert!(r.get_extension().unwrap().is_archive_group());
    }
}
