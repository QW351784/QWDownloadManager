// qwget_mcp —— 把 QW 下载器接到任意 MCP 客户端（Claude / Cursor / VS Code）
// 依赖主程序已经运行（本地 REST 服务 127.0.0.1:18765）。

use std::io::{self, BufRead, Write};

fn api(path: &str) -> String {
    let url = format!("http://127.0.0.1:18765{path}");
    match reqwest::blocking::Client::new().get(&url).send() {
        Ok(r) => r.text().unwrap_or_else(|_| "{}".into()),
        Err(e) => format!(
            "{{\"ok\":false,\"error\":\"{}\"}}",
            e.to_string().replace('"', "'")
        ),
    }
}

fn tools() -> serde_json::Value {
    serde_json::json!([
        {"name":"qw_list","description":"列出所有下载任务与进度","inputSchema":{"type":"object","properties":{}}},
        {"name":"qw_add","description":"添加并开始一个下载任务","inputSchema":{"type":"object","properties":{
            "url":{"type":"string"},"dir":{"type":"string"},"name":{"type":"string"},
            "conns":{"type":"integer"},"kind":{"type":"string","enum":["http","video"]},
            "engine":{"type":"string","description":"A=builtin；B-M 对应目录 id，如 ghost/gopeed/ab/idm"}},"required":["url"]}},
        {"name":"qw_pause","description":"暂停任务","inputSchema":{"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}},
        {"name":"qw_resume","description":"继续任务","inputSchema":{"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}}
    ])
}

fn quote(s: &str) -> String {
    s.replace('%', "%25")
        .replace('&', "%26")
        .replace('=', "%3D")
        .replace(' ', "%20")
}

fn main() {
    let stdin = io::stdin();
    let mut out = io::stdout();
    for line in stdin.lock().lines().flatten() {
        let v: serde_json::Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = v.get("id").cloned().unwrap_or(serde_json::Value::Null);
        let method = v.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let result = match method {
            "initialize" => serde_json::json!({
                "protocolVersion":"2024-11-05","capabilities":{"tools":{}},
                "serverInfo":{"name":"qwget","version":"1.1.0"}
            }),
            "tools/list" => serde_json::json!({"tools":tools()}),
            "tools/call" => {
                let name = v["params"]["name"].as_str().unwrap_or("");
                let args = &v["params"]["arguments"];
                let text = match name {
                    "qw_list" => api("/api/tasks"),
                    "qw_add" => {
                        let url = args["url"].as_str().unwrap_or("");
                        let dir = args["dir"].as_str().unwrap_or("");
                        let nm = args["name"].as_str().unwrap_or("");
                        let conns = args["conns"].as_i64().unwrap_or(8);
                        let kind = args["kind"].as_str().unwrap_or("http");
                        let engine = args["engine"].as_str().unwrap_or("builtin");
                        api(&format!(
                            "/api/add?url={}&dir={}&name={}&conns={}&kind={}&engine={}",
                            quote(url),
                            quote(dir),
                            quote(nm),
                            conns,
                            quote(kind),
                            quote(engine)
                        ))
                    }
                    "qw_pause" => api(&format!(
                        "/api/pause?id={}",
                        args["id"].as_i64().unwrap_or(0)
                    )),
                    "qw_resume" => api(&format!(
                        "/api/resume?id={}",
                        args["id"].as_i64().unwrap_or(0)
                    )),
                    _ => "{\"ok\":false}".into(),
                };
                serde_json::json!({"content":[{"type":"text","text":text}]})
            }
            _ => serde_json::Value::Null,
        };
        if result.is_null() {
            continue;
        }
        let msg = serde_json::json!({"jsonrpc":"2.0","id":id,"result":result});
        let _ = writeln!(out, "{}", msg);
        let _ = out.flush();
    }
}
