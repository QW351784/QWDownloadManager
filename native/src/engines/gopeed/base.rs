//! Gopeed 基础请求模型，对应上游 `pkg/base/model.go` 的 Request/Proxy/Resource 部分。
//!
//! 只保留 HTTP 引擎当前需要的字段；JSON 字段名与上游一致，后续任务记录
//! 直接按这套结构读写，避免两套命名。

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Request {
    #[serde(rename = "rawUrl", default)]
    pub raw_url: String,
    #[serde(default)]
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<crate::engines::gopeed::http::ReqExtra>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<RequestProxy>,
    #[serde(rename = "skipVerifyCert", default)]
    pub skip_verify_cert: bool,
}

impl Request {
    /// 上游 `Validate`：只要求 URL 非空。
    pub fn validate(&self) -> Result<(), String> {
        if self.url.is_empty() {
            return Err("invalid request url".to_string());
        }
        Ok(())
    }

    pub fn set_labels(&mut self, labels: std::collections::BTreeMap<String, String>) {
        self.labels = Some(labels);
    }

    pub fn put_label(&mut self, key: &str, value: &str) {
        self.labels
            .get_or_insert_with(Default::default)
            .insert(key.to_string(), value.to_string());
    }

    pub fn del_label(&mut self, key: &str) {
        if let Some(labels) = self.labels.as_mut() {
            labels.remove(key);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestProxyMode {
    Follow,
    None,
    Custom,
}

impl Default for RequestProxyMode {
    fn default() -> Self {
        Self::Follow
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RequestProxy {
    #[serde(default)]
    pub mode: RequestProxyMode,
    #[serde(default)]
    pub scheme: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub usr: String,
    #[serde(default)]
    pub pwd: String,
}

/// 下载资源；`name` 非空表示整个文件夹。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Resource {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default)]
    pub range: bool,
    #[serde(default)]
    pub files: Vec<FileInfo>,
    #[serde(default)]
    pub hash: String,
}

impl Resource {
    pub fn validate(&self) -> Result<(), String> {
        if self.files.is_empty() {
            return Err("invalid resource files".to_string());
        }
        if self.files.iter().any(|file| file.name.is_empty()) {
            return Err("invalid resource file name".to_string());
        }
        Ok(())
    }

    /// 上游 `CalcSize`：空选择列表表示全部文件。
    pub fn calc_size(&mut self, select_files: &[usize]) {
        self.size = self
            .files
            .iter()
            .enumerate()
            .filter(|(index, _)| select_files.is_empty() || select_files.contains(index))
            .map(|(_, file)| file.size)
            .sum();
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct FileInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub size: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ctime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub req: Option<Request>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_validation_matches_upstream() {
        assert!(Request::default().validate().is_err());
        let mut req = Request::default();
        req.url = "https://example.com/a.bin".into();
        assert!(req.validate().is_ok());
    }

    #[test]
    fn resource_calc_size_respects_selection() {
        let mut res = Resource {
            files: vec![
                FileInfo {
                    size: 10,
                    ..Default::default()
                },
                FileInfo {
                    size: 20,
                    ..Default::default()
                },
                FileInfo {
                    size: 30,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        res.calc_size(&[]);
        assert_eq!(res.size, 60);
        res.calc_size(&[1, 2]);
        assert_eq!(res.size, 50);
    }

    #[test]
    fn labels_follow_upstream_helpers() {
        let mut req = Request::default();
        req.put_label("engine", "gopeed");
        assert_eq!(
            req.labels.as_ref().unwrap().get("engine").unwrap(),
            "gopeed"
        );
        req.del_label("engine");
        assert!(req.labels.as_ref().unwrap().is_empty());
    }
}
