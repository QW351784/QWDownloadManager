//! 逐行移植自 Motrix `src/core/engine/aria2/aria2-process-inspector.ts`（MIT License，
//! Copyright (c) 2018-present Dr_rOot）。

use regex::Regex;
use std::path::Path;
use std::process::Command;
use std::sync::LazyLock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedProcess {
    pub pid: u32,
    pub name: String,
    pub executable_path: Option<String>,
    pub command_line: Option<String>,
}

static LSOF_PID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^p(\d+)$").unwrap());
static SS_PID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"pid=(\d+)").unwrap());
static FIRST_COMMAND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^"([^"]+)"|^(\S+)"#).unwrap());

pub fn parse_lsof_pid(output: &str) -> Option<u32> {
    let captures = LSOF_PID.captures(output)?;
    captures
        .get(1)?
        .as_str()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 0)
}

pub fn parse_ss_pid(output: &str) -> Option<u32> {
    let captures = SS_PID.captures(output)?;
    captures
        .get(1)?
        .as_str()
        .parse::<u32>()
        .ok()
        .filter(|pid| *pid > 0)
}

pub fn parse_netstat_pid(output: &str, port: u16) -> Option<u32> {
    for line in output.split(['\r', '\n']) {
        let columns: Vec<&str> = line.split_whitespace().collect();
        if columns.len() < 5 {
            continue;
        }
        if !columns[0].eq_ignore_ascii_case("TCP") {
            continue;
        }
        if !columns[3].eq_ignore_ascii_case("LISTENING") {
            continue;
        }
        if !columns[1].ends_with(&format!(":{port}")) {
            continue;
        }
        if let Ok(pid) = columns[4].parse::<u32>() {
            if pid > 0 {
                return Some(pid);
            }
        }
    }
    None
}

fn exec_for_output(file: &str, args: &[&str]) -> Result<String, String> {
    let output = Command::new(file)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn command_name(command_line: Option<&str>) -> String {
    let Some(command_line) = command_line.filter(|c| !c.is_empty()) else {
        return "unknown".into();
    };
    let captures = FIRST_COMMAND.captures(command_line);
    let value = captures
        .as_ref()
        .and_then(|c| c.get(1).or_else(|| c.get(2)))
        .map(|m| m.as_str());
    match value {
        Some(value) => Path::new(value)
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| "unknown".into()),
        None => "unknown".into(),
    }
}

pub struct Aria2ProcessInspector {
    platform: String,
}

impl Default for Aria2ProcessInspector {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Aria2ProcessInspector {
    pub fn new(platform: Option<&str>) -> Self {
        Self {
            platform: platform.unwrap_or(std::env::consts::OS).to_string(),
        }
    }

    pub fn inspect_listening_port(&self, port: u16) -> Option<InspectedProcess> {
        let pid = self.find_listening_pid(port)?;
        self.inspect_pid(pid)
    }

    pub fn inspect_pid(&self, pid: u32) -> Option<InspectedProcess> {
        if pid == 0 {
            return None;
        }
        match self.platform.as_str() {
            "win32" => Some(self.inspect_windows_process(pid)),
            "linux" => Some(self.inspect_linux_process(pid)),
            _ => Some(self.inspect_posix_process(pid)),
        }
    }

    pub fn is_alive(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        #[cfg(windows)]
        {
            let filter = format!("PID eq {pid}");
            return exec_for_output("tasklist.exe", &["/FI", &filter, "/NH", "/FO", "CSV"])
                .ok()
                .map(|out| {
                    out.lines().any(|line| {
                        line.split(',')
                            .nth(1)
                            .map(|value| value.trim().trim_matches('"') == pid.to_string())
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
        }
        #[cfg(not(windows))]
        {
            let status = Command::new("kill").args(["-0", &pid.to_string()]).status();
            match status {
                Ok(status) => status.success(),
                Err(_) => false,
            }
        }
    }

    pub fn force_terminate(&self, pid: u32) -> Result<(), String> {
        if pid == 0 || pid == std::process::id() {
            return Err("Refusing to terminate an invalid or current process".into());
        }
        #[cfg(windows)]
        {
            let status = Command::new("taskkill.exe")
                .args(["/PID", &pid.to_string(), "/F", "/T"])
                .status()
                .map_err(|e| e.to_string())?;
            return if status.success() {
                Ok(())
            } else {
                Err(format!("Failed to terminate process {pid}"))
            };
        }
        #[cfg(not(windows))]
        {
            let status = Command::new("kill")
                .args(["-KILL", &pid.to_string()])
                .status()
                .map_err(|e| e.to_string())?;
            if status.success() {
                Ok(())
            } else {
                Err(format!("Failed to terminate process {pid}"))
            }
        }
    }

    fn find_listening_pid(&self, port: u16) -> Option<u32> {
        if self.platform == "win32" {
            return exec_for_output("netstat.exe", &["-ano", "-p", "tcp"])
                .ok()
                .and_then(|out| parse_netstat_pid(&out, port));
        }
        let port_arg = format!("-iTCP:{port}");
        match exec_for_output("lsof", &["-nP", &port_arg, "-sTCP:LISTEN", "-Fp"]) {
            Ok(out) => {
                if let Some(pid) = parse_lsof_pid(&out) {
                    return Some(pid);
                }
            }
            Err(_) => {
                if self.platform != "linux" {
                    return None;
                }
            }
        }
        let filter = format!("sport = :{port}");
        exec_for_output("ss", &["-ltnp", &filter])
            .ok()
            .and_then(|out| parse_ss_pid(&out))
    }

    fn inspect_linux_process(&self, pid: u32) -> InspectedProcess {
        let executable_path = std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .map(|path| path.to_string_lossy().into_owned());
        let command_line = std::fs::read(format!("/proc/{pid}/cmdline"))
            .ok()
            .map(|bytes| {
                String::from_utf8_lossy(&bytes)
                    .replace('\0', " ")
                    .trim()
                    .to_string()
            })
            .filter(|s| !s.is_empty());
        let name = executable_path
            .as_deref()
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| command_name(command_line.as_deref()));
        InspectedProcess {
            pid,
            name,
            executable_path,
            command_line,
        }
    }

    fn inspect_posix_process(&self, pid: u32) -> InspectedProcess {
        let pid_s = pid.to_string();
        let executable_path = exec_for_output("ps", &["-p", &pid_s, "-o", "comm="]).ok();
        let command_line = exec_for_output("ps", &["-p", &pid_s, "-o", "args="]).ok();
        let name = executable_path
            .as_deref()
            .and_then(|path| Path::new(path).file_name())
            .and_then(|name| name.to_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| command_name(command_line.as_deref()));
        InspectedProcess {
            pid,
            name,
            executable_path,
            command_line,
        }
    }

    fn inspect_windows_process(&self, pid: u32) -> InspectedProcess {
        let script = format!(
            "Get-CimInstance Win32_Process -Filter 'ProcessId = {pid}' | Select-Object Name,ExecutablePath,CommandLine | ConvertTo-Json -Compress"
        );
        let parsed = exec_for_output(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", &script],
        )
        .ok()
        .and_then(|output| serde_json::from_str::<serde_json::Value>(&output).ok());
        if let Some(value) = parsed {
            let name = value
                .get("Name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| command_name(value.get("CommandLine").and_then(|v| v.as_str())));
            return InspectedProcess {
                pid,
                name,
                executable_path: value
                    .get("ExecutablePath")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                command_line: value
                    .get("CommandLine")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
            };
        }
        InspectedProcess {
            pid,
            name: "unknown".into(),
            executable_path: None,
            command_line: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lsof_ss_and_netstat() {
        assert_eq!(parse_lsof_pid("p123\nf3\n"), Some(123));
        assert_eq!(parse_lsof_pid("p0\n"), None);
        assert_eq!(
            parse_ss_pid(r#"tcp LISTEN 0 128 127.0.0.1:6800 *:* users:(("aria2c",pid=456,fd=7))"#),
            Some(456)
        );
        let netstat = "TCP 127.0.0.1:6800 0.0.0.0:0 LISTENING 789\r\nTCP 127.0.0.1:6801 0.0.0.0:0 LISTENING 790\n";
        assert_eq!(parse_netstat_pid(netstat, 6800), Some(789));
        assert_eq!(parse_netstat_pid(netstat, 6801), Some(790));
        assert_eq!(parse_netstat_pid(netstat, 9999), None);
    }

    #[test]
    fn inspects_current_process_on_linux() {
        let inspector = Aria2ProcessInspector::default();
        assert!(inspector.is_alive(std::process::id()));
        assert!(!inspector.is_alive(0));
        let process = inspector.inspect_pid(std::process::id()).unwrap();
        assert_eq!(process.pid, std::process::id());
        assert!(!process.name.is_empty());
        assert!(inspector.force_terminate(0).is_err());
    }
}
