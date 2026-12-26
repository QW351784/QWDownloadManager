//! 逐行移植自 JDownloader 2 `src/jd/controlling/downloadcontroller/SingleDownloadController.java`
//! 的会话文件名/输出目录与 `getFileOutput` 纯逻辑：`sessionDownloadDirectory`、
//! `sessionDownloadFilename`（null-safe 相等判断、变化时触发 NAME 属性通知——通知监听器
//! 未建模，返回是否变化）、会话文件名优先的 `getFileOutput(ignoreUnsafe, ignoreCustom)`。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。
//! 未移植：下载/等待队列调度、插件生命周期、线程中断与事件分发。

use std::path::Path;

use super::contract::DownloadLink;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SingleDownloadSession {
    download_directory: Option<String>,
    download_filename: Option<String>,
}

impl SingleDownloadSession {
    pub fn new() -> Self {
        Self::default()
    }

    /// 对应 `setSessionDownloadDirectory(String downloadDirectory)`（可为 null）。
    pub fn set_session_download_directory(&mut self, download_directory: Option<&str>) {
        self.download_directory = download_directory.map(str::to_string);
    }

    pub fn get_session_download_directory(&self) -> Option<&str> {
        self.download_directory.as_deref()
    }

    /// 对应 `setSessionDownloadFilename(String downloadFilename)`：null-safe 相等时直接返回；
    /// 变化后写入并（上游）广播 `NAME` 属性事件。返回是否发生变化。
    pub fn set_session_download_filename(&mut self, download_filename: Option<&str>) -> bool {
        if self.download_filename.as_deref() == download_filename {
            return false;
        }
        self.download_filename = download_filename.map(str::to_string);
        true
    }

    pub fn get_session_download_filename(&self) -> Option<&str> {
        self.download_filename.as_deref()
    }

    /// 对应 `SingleDownloadController.getFileOutput(ignoreUnsafe, ignoreCustom)`：
    /// 会话文件名非空优先；否则回退 `downloadLink.getName(ignoreUnsafe, true)`，null 返回 null。
    /// `ignoreCustom` 为 false 时临时文件名替换显示名，随后追加 `internalTmpFilenameAppend`。
    pub fn get_file_output(
        &self,
        link: &DownloadLink,
        ignore_unsafe: bool,
        ignore_custom: bool,
    ) -> Option<String> {
        let mut name = match self.download_filename.as_deref() {
            Some(value) if !value.is_empty() => value.to_string(),
            _ => link.get_name_opt_with(ignore_unsafe, true)?,
        };
        if !ignore_custom {
            if let Some(tmp_name) = link.get_internal_tmp_filename() {
                if !tmp_name.is_empty() {
                    name = tmp_name.to_string();
                }
            }
            if let Some(append) = link.get_internal_tmp_filename_append() {
                if !append.is_empty() {
                    name.push_str(append);
                }
            }
        }
        let directory = self.download_directory.as_deref().unwrap_or("");
        Some(
            Path::new(directory)
                .join(name)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::jdownloader::contract::UNKNOWN_FILE_NAME;

    #[test]
    fn session_filename_and_file_output_match_upstream() {
        let link = DownloadLink::new("clip.mp4", "https://example.com/clip.mp4", "example.com");
        let expected =
            |dir: &str, name: &str| Path::new(dir).join(name).to_string_lossy().into_owned();
        let mut link = link;
        let mut session = SingleDownloadSession::new();
        session.set_session_download_directory(Some("/session"));
        assert_eq!(session.get_session_download_directory(), Some("/session"));
        assert_eq!(session.get_session_download_filename(), None);

        // 无会话名：getName(ignoreUnsafe, true) 忽略 forced；
        // ignoreUnsafe=true 且无 final -> null。
        assert!(link.set_forced_file_name(Some("forced;1.mp4")));
        assert!(link.set_internal_tmp_filename(Some("custom.tmp")));
        assert_eq!(
            session.get_file_output(&link, false, false),
            Some(expected("/session", "custom.tmp"))
        );
        assert!(link.set_internal_tmp_filename_append(Some(".part")));
        assert_eq!(
            session.get_file_output(&link, false, true),
            Some(expected("/session", "clip.mp4"))
        );
        assert_eq!(session.get_file_output(&link, true, false), None);

        // 设置 final 名后 ignoreUnsafe 也可返回；临时名+append 规则仍生效。
        link.set_final_file_name("final.mp4");
        assert_eq!(
            session.get_file_output(&link, true, true),
            Some(expected("/session", "final.mp4"))
        );
        assert_eq!(
            session.get_file_output(&link, true, false),
            Some(expected("/session", "custom.tmp.part"))
        );

        // 会话文件名非空时完全优先，且 rejectUnsafe 仍使用会话名。
        assert!(session.set_session_download_filename(Some("session.mp4")));
        assert_eq!(
            session.get_file_output(&link, true, true),
            Some(expected("/session", "session.mp4"))
        );
        assert!(!session.set_session_download_filename(Some("session.mp4")));
        assert_eq!(session.get_session_download_filename(), Some("session.mp4"));

        // 空会话名回退 getName；目录为空/None 时等价相对路径。
        assert!(session.set_session_download_filename(Some("")));
        session.set_session_download_directory(None);
        assert_eq!(
            session.get_file_output(&link, false, true),
            Some("final.mp4".to_string())
        );
        assert_eq!(
            link.get_name_opt_with(true, true),
            Some("final.mp4".to_string())
        );
        let bare = DownloadLink::new("", "https://example.com/", "example.com");
        assert_eq!(bare.get_name_opt_with(true, false), None);
        assert_eq!(bare.get_name_with(true, false), UNKNOWN_FILE_NAME);
        assert_eq!(bare.get_file_output("/downloads", true, false), None);
    }
}
