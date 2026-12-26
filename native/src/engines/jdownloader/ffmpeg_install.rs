//! 逐行移植自 JDownloader 2 `src/org/jdownloader/controlling/ffmpeg/FFMpegInstallThread.java`：
//! 内置 ffmpeg/ffprobe 扩展包选择（`ExtensionPackages` 顺序与支持条件）、按 OS/架构拼 bundled
//! binary 路径（Windows x64 文件探测、Linux/BSD 通用目录）、`BINARY` 小写文件名与
//! `getFFmpegExtensionName`。GUI/Extension 安装确认与 `JsonConfig` 写回由调用方负责。
//! 上游 Copyright (C) 2009 JD-Team support@jdownloader.org（GPL-3.0，按 AGPL-3.0-or-later 兼容移植）。

use std::path::Path;

use super::skip_reason::SkipReason;

/// 对应 `FFMpegInstallThread.BINARY`：`name().toLowerCase(Locale.ENGLISH)` 用作可执行文件名。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FfmpegInstallBinary {
    Ffmpeg,
    Ffprobe,
}

impl FfmpegInstallBinary {
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::Ffprobe => "ffprobe",
        }
    }
}

/// 对应 `CrossSystem.OperatingSystem` 中参与扩展包判断的档位；`WindowsVista` 代表 Vista 及以上，
/// `MacLeopard` 代表 10.5，其余 macOS 档位同理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FfmpegInstallOs {
    Other,
    WindowsXp,
    WindowsVista,
    MacLeopard,
    MacSnowLeopard,
    MacYosemite,
    MacBigSur,
    Linux,
    Bsd,
}

impl FfmpegInstallOs {
    fn family(self) -> u8 {
        match self {
            Self::Other => 0,
            Self::WindowsXp | Self::WindowsVista => 1,
            Self::MacLeopard | Self::MacSnowLeopard | Self::MacYosemite | Self::MacBigSur => 2,
            Self::Linux | Self::Bsd => 3,
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Other => 0,
            Self::WindowsXp => 1,
            Self::WindowsVista => 2,
            Self::MacLeopard => 1,
            Self::MacSnowLeopard => 2,
            Self::MacYosemite => 3,
            Self::MacBigSur => 4,
            Self::Linux => 1,
            Self::Bsd => 2,
        }
    }

    /// 对应 `OperatingSystem.isMinimum`：仅同一系统族内比较版本档位。
    pub fn is_minimum(self, minimum: Self) -> bool {
        self.family() == minimum.family() && self.rank() >= minimum.rank()
    }

    pub fn is_windows(self) -> bool {
        matches!(self, Self::WindowsXp | Self::WindowsVista)
    }

    pub fn is_mac(self) -> bool {
        matches!(
            self,
            Self::MacLeopard | Self::MacSnowLeopard | Self::MacYosemite | Self::MacBigSur
        )
    }

    pub fn is_linux(self) -> bool {
        matches!(self, Self::Linux)
    }

    pub fn is_bsd(self) -> bool {
        matches!(self, Self::Bsd)
    }
}

/// 对应 `CrossSystem.ARCHFamily` 中扩展包用到的档位。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FfmpegInstallArch {
    X86,
    Arm,
    Ppc,
    Riscv,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FfmpegInstallPlatform {
    pub os: FfmpegInstallOs,
    pub arch: FfmpegInstallArch,
    /// 对应 `CrossSystem.is64BitOperatingSystem()`。
    pub is_64_bit: bool,
}

impl FfmpegInstallPlatform {
    pub fn new(os: FfmpegInstallOs, arch: FfmpegInstallArch, is_64_bit: bool) -> Self {
        Self {
            os,
            arch,
            is_64_bit,
        }
    }
}

/// 对应 `FFMpegInstallThread.ExtensionPackages`（声明顺序即 `getExtension()` 优先级）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FfmpegExtensionPackage {
    MacBigSurAs,
    MacYosemite,
    MacSnowLeopard,
    MacLeopard,
    Linux,
    Windows,
    WindowsXp,
    Generic,
}

impl FfmpegExtensionPackage {
    pub const ALL: [Self; 8] = [
        Self::MacBigSurAs,
        Self::MacYosemite,
        Self::MacSnowLeopard,
        Self::MacLeopard,
        Self::Linux,
        Self::Windows,
        Self::WindowsXp,
        Self::Generic,
    ];

    /// 对应 `extensionID` 字段（如 `ffmpeg_10.10+`、`ffmpeg`、`null`）。
    pub fn extension_id(self) -> Option<&'static str> {
        match self {
            Self::MacBigSurAs => Some("ffmpeg_as_11+"),
            Self::MacYosemite => Some("ffmpeg_10.10+"),
            Self::MacSnowLeopard => Some("ffmpeg_10.6+"),
            Self::MacLeopard => Some("ffmpeg_10.5.x-"),
            Self::Linux | Self::Windows => Some("ffmpeg"),
            Self::WindowsXp | Self::Generic => None,
        }
    }

    /// 对应各枚举常量的 `isSupported()`；`MAC_BIG_SUR_AS` 上游固定返回 false。
    pub fn is_supported(self, platform: FfmpegInstallPlatform) -> bool {
        match self {
            Self::MacBigSurAs => false,
            Self::MacYosemite => platform.os.is_minimum(FfmpegInstallOs::MacYosemite),
            Self::MacSnowLeopard => platform.os.is_minimum(FfmpegInstallOs::MacSnowLeopard),
            Self::MacLeopard => {
                platform.os.is_mac()
                    && (!platform.os.is_minimum(FfmpegInstallOs::MacSnowLeopard)
                        || !platform.is_64_bit)
            }
            Self::Linux => platform.os.is_linux() && platform.arch == FfmpegInstallArch::X86,
            Self::Windows => {
                platform.os.is_windows() && platform.os.is_minimum(FfmpegInstallOs::WindowsVista)
            }
            Self::WindowsXp => platform.os == FfmpegInstallOs::WindowsXp,
            Self::Generic => platform.os.is_linux() || platform.os.is_bsd(),
        }
    }

    /// 对应 `getExtension()`：按声明顺序返回首个支持的扩展包。
    pub fn get_extension(platform: FfmpegInstallPlatform) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|extension| extension.is_supported(platform))
    }

    /// 对应 `getBundledBinaryPath(BINARY)`；`is_file` 仅用于 Windows x64 探测
    /// （上游 `x64Path.isFile()`），返回相对资源根目录的路径（正斜杠）。
    pub fn bundled_binary_path<F>(
        self,
        platform: FfmpegInstallPlatform,
        binary: FfmpegInstallBinary,
        mut is_file: F,
    ) -> Option<String>
    where
        F: FnMut(&str) -> bool,
    {
        let name = binary.file_name();
        match self {
            Self::MacBigSurAs | Self::MacYosemite | Self::MacSnowLeopard | Self::MacLeopard => {
                let extension_id = self.extension_id()?;
                Some(format!("tools/mac/{extension_id}/{name}"))
            }
            Self::Linux => Self::Generic.bundled_binary_path(platform, binary, is_file),
            Self::Windows | Self::WindowsXp => {
                if platform.arch != FfmpegInstallArch::X86 {
                    return None;
                }
                if platform.is_64_bit {
                    let x64 = format!("tools/Windows/ffmpeg/x64/{name}.exe");
                    if is_file(&x64) {
                        return Some(x64);
                    }
                }
                Some(format!("tools/Windows/ffmpeg/i386/{name}.exe"))
            }
            Self::Generic => {
                let os = if platform.os.is_linux() {
                    "linux"
                } else if platform.os.is_bsd() {
                    "bsd"
                } else {
                    return None;
                };
                let arch_dir = match platform.arch {
                    FfmpegInstallArch::X86 => {
                        if platform.is_64_bit {
                            "x64"
                        } else {
                            "i386"
                        }
                    }
                    FfmpegInstallArch::Arm => {
                        if platform.is_64_bit {
                            "arm64"
                        } else {
                            "arm"
                        }
                    }
                    FfmpegInstallArch::Ppc => {
                        if platform.is_64_bit {
                            "ppc64"
                        } else {
                            "ppc"
                        }
                    }
                    FfmpegInstallArch::Riscv => {
                        if platform.is_64_bit {
                            "riscv64"
                        } else {
                            "riscv32"
                        }
                    }
                    FfmpegInstallArch::Other => return None,
                };
                Some(format!("tools/{os}/ffmpeg/{arch_dir}/{name}"))
            }
        }
    }
}

/// 对应 `FFMpegInstallThread.getFFmpegExtensionName()`。
pub fn get_ffmpeg_extension_name(platform: FfmpegInstallPlatform) -> Option<&'static str> {
    FfmpegExtensionPackage::get_extension(platform).and_then(FfmpegExtensionPackage::extension_id)
}

/// 对应 `run()` 中“按扩展包生成 bundled 路径并按 isFile 过滤”的纯逻辑结果；
/// 两条路径都非空即等价于上游 `success = ffmpeg != null && ffprobe != null`。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BundledFfmpegBinaries {
    pub extension: Option<FfmpegExtensionPackage>,
    pub ffmpeg: Option<String>,
    pub ffprobe: Option<String>,
}

impl BundledFfmpegBinaries {
    pub fn is_successful(&self) -> bool {
        self.ffmpeg.is_some() && self.ffprobe.is_some()
    }
}

/// 对应 `run()`：先取扩展包，再分别拼 ffmpeg/ffprobe 路径；文件不存在置 None。
pub fn resolve_bundled_binaries<F>(
    platform: FfmpegInstallPlatform,
    mut is_file: F,
) -> BundledFfmpegBinaries
where
    F: FnMut(&str) -> bool,
{
    let extension = FfmpegExtensionPackage::get_extension(platform);
    let ffmpeg = extension
        .and_then(|ext| {
            ext.bundled_binary_path(platform, FfmpegInstallBinary::Ffmpeg, &mut is_file)
        })
        .filter(|path| is_file(path));
    let ffprobe = extension
        .and_then(|ext| {
            ext.bundled_binary_path(platform, FfmpegInstallBinary::Ffprobe, &mut is_file)
        })
        .filter(|path| is_file(path));
    BundledFfmpegBinaries {
        extension,
        ffmpeg,
        ffprobe,
    }
}

/// 对应 `PluginForHost.checkFFmpeg(DownloadLink, String)` / `checkFFProbe(...)` 的纯判定部分。
///
/// 上游流程：
/// 1. 已可用且兼容 -> 通过；已可用但不兼容 -> 直接 `SkipReason.*_MISSING`；
/// 2. 不可用：无 UpdateHandler -> `*_MISSING`（并记录 `Please set ...: BinaryPath in advanced options`）；
/// 3. 有 UpdateHandler 时触发安装并重设路径，重设后仍不可用：
///    请求安装列表包含对应扩展包 ID -> `UPDATE_RESTART_REQUIRED`，否则 `*_MISSING`。
///    注意上游在“安装后”分支只检查 `isAvailable` 不复查兼容性，这里保留该行为。
///
/// 调用方负责真正执行安装与设置新路径；本函数参数表示安装后的可用性。
pub fn evaluate_ffmpeg_check(
    binary: FfmpegInstallBinary,
    available_before: bool,
    compatible_before: bool,
    handler_present: bool,
    available_after_install: bool,
    requested_install_contains_extension: bool,
) -> Result<(), SkipReason> {
    let missing = match binary {
        FfmpegInstallBinary::Ffmpeg => SkipReason::FfmpegMissing,
        FfmpegInstallBinary::Ffprobe => SkipReason::FfprobeMissing,
    };
    if available_before {
        return if compatible_before {
            Ok(())
        } else {
            Err(missing)
        };
    }
    if !handler_present {
        // 上游记录 warning：Please set FFmpeg/FFProbe: BinaryPath in advanced options。
        return Err(missing);
    }
    if available_after_install {
        return Ok(());
    }
    if requested_install_contains_extension {
        Err(SkipReason::UpdateRestartRequired)
    } else {
        Err(missing)
    }
}

/// 对应 `isFile(File)` 的 macOS 变体：`exists() && !isDirectory()`。
pub fn is_file_like_upstream(path: Option<&Path>, is_mac: bool) -> bool {
    let Some(path) = path else {
        return false;
    };
    if is_mac {
        path.exists() && !path.is_dir()
    } else {
        path.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_files(_: &str) -> bool {
        false
    }

    #[test]
    fn ffmpeg_check_paths_match_plugin_for_host_flow() {
        // 已可用且兼容直接通过。
        assert_eq!(
            evaluate_ffmpeg_check(FfmpegInstallBinary::Ffmpeg, true, true, false, false, false),
            Ok(())
        );
        // 已可用但不兼容：FFMPEG_MISSING，不触发安装。
        assert_eq!(
            evaluate_ffmpeg_check(FfmpegInstallBinary::Ffmpeg, true, false, true, true, false),
            Err(SkipReason::FfmpegMissing)
        );
        // 不可用且没有 UpdateHandler。
        assert_eq!(
            evaluate_ffmpeg_check(
                FfmpegInstallBinary::Ffprobe,
                false,
                false,
                false,
                true,
                true
            ),
            Err(SkipReason::FfprobeMissing)
        );
        // 安装后仍不可用但扩展包在 pending installs 中 -> 需要重启更新。
        assert_eq!(
            evaluate_ffmpeg_check(FfmpegInstallBinary::Ffmpeg, false, false, true, false, true),
            Err(SkipReason::UpdateRestartRequired)
        );
        // 安装后仍不可用且无 pending install -> 缺失。
        assert_eq!(
            evaluate_ffmpeg_check(
                FfmpegInstallBinary::Ffprobe,
                false,
                false,
                true,
                false,
                false
            ),
            Err(SkipReason::FfprobeMissing)
        );
        // 安装后可用即通过，上游此分支不复查兼容性。
        assert_eq!(
            evaluate_ffmpeg_check(
                FfmpegInstallBinary::Ffprobe,
                false,
                false,
                true,
                true,
                false
            ),
            Ok(())
        );
    }

    #[test]
    fn extension_selection_order_and_ids_match_upstream() {
        let mac_arm =
            FfmpegInstallPlatform::new(FfmpegInstallOs::MacBigSur, FfmpegInstallArch::Arm, true);
        // MAC_BIG_SUR_AS 上游固定 false，落到 Yosemite 包。
        assert_eq!(
            FfmpegExtensionPackage::get_extension(mac_arm),
            Some(FfmpegExtensionPackage::MacYosemite)
        );
        assert_eq!(get_ffmpeg_extension_name(mac_arm), Some("ffmpeg_10.10+"));
        assert_eq!(
            FfmpegExtensionPackage::MacLeopard.bundled_binary_path(
                mac_arm,
                FfmpegInstallBinary::Ffmpeg,
                no_files
            ),
            Some("tools/mac/ffmpeg_10.5.x-/ffmpeg".to_string())
        );

        let mac_snow_leopard_32 = FfmpegInstallPlatform::new(
            FfmpegInstallOs::MacSnowLeopard,
            FfmpegInstallArch::X86,
            false,
        );
        assert_eq!(
            FfmpegExtensionPackage::get_extension(mac_snow_leopard_32),
            Some(FfmpegExtensionPackage::MacSnowLeopard)
        );
        let mac_leopard =
            FfmpegInstallPlatform::new(FfmpegInstallOs::MacLeopard, FfmpegInstallArch::X86, false);
        assert_eq!(
            FfmpegExtensionPackage::get_extension(mac_leopard),
            Some(FfmpegExtensionPackage::MacLeopard)
        );

        let linux_x86 =
            FfmpegInstallPlatform::new(FfmpegInstallOs::Linux, FfmpegInstallArch::X86, false);
        assert_eq!(
            FfmpegExtensionPackage::get_extension(linux_x86),
            Some(FfmpegExtensionPackage::Linux)
        );
        assert_eq!(
            FfmpegExtensionPackage::Linux.bundled_binary_path(
                linux_x86,
                FfmpegInstallBinary::Ffprobe,
                no_files
            ),
            Some("tools/linux/ffmpeg/i386/ffprobe".to_string())
        );

        // Linux ARM 不在 LINUX 分支（仅 X86），落到 GENERIC。
        let linux_arm64 =
            FfmpegInstallPlatform::new(FfmpegInstallOs::Linux, FfmpegInstallArch::Arm, true);
        assert_eq!(
            FfmpegExtensionPackage::get_extension(linux_arm64),
            Some(FfmpegExtensionPackage::Generic)
        );
        assert_eq!(
            FfmpegExtensionPackage::Generic.bundled_binary_path(
                linux_arm64,
                FfmpegInstallBinary::Ffmpeg,
                no_files
            ),
            Some("tools/linux/ffmpeg/arm64/ffmpeg".to_string())
        );
        assert_eq!(get_ffmpeg_extension_name(linux_arm64), None);

        let bsd_riscv32 =
            FfmpegInstallPlatform::new(FfmpegInstallOs::Bsd, FfmpegInstallArch::Riscv, false);
        assert_eq!(
            FfmpegExtensionPackage::Generic.bundled_binary_path(
                bsd_riscv32,
                FfmpegInstallBinary::Ffprobe,
                no_files
            ),
            Some("tools/bsd/ffmpeg/riscv32/ffprobe".to_string())
        );

        let windows_arm =
            FfmpegInstallPlatform::new(FfmpegInstallOs::WindowsVista, FfmpegInstallArch::Arm, true);
        assert_eq!(
            FfmpegExtensionPackage::get_extension(windows_arm),
            Some(FfmpegExtensionPackage::Windows)
        );
        assert_eq!(
            FfmpegExtensionPackage::Windows.bundled_binary_path(
                windows_arm,
                FfmpegInstallBinary::Ffmpeg,
                no_files
            ),
            None
        );

        let windows_xp =
            FfmpegInstallPlatform::new(FfmpegInstallOs::WindowsXp, FfmpegInstallArch::X86, false);
        assert_eq!(
            FfmpegExtensionPackage::get_extension(windows_xp),
            Some(FfmpegExtensionPackage::WindowsXp)
        );
        assert_eq!(get_ffmpeg_extension_name(windows_xp), None);

        let other =
            FfmpegInstallPlatform::new(FfmpegInstallOs::Other, FfmpegInstallArch::X86, true);
        assert_eq!(FfmpegExtensionPackage::get_extension(other), None);
    }

    #[test]
    fn windows_and_resolve_bundled_binaries_match_run_filtering() {
        let win64 =
            FfmpegInstallPlatform::new(FfmpegInstallOs::WindowsVista, FfmpegInstallArch::X86, true);
        // x64 文件存在则选 x64。
        let x64_exists = |path: &str| path.contains("/x64/");
        assert_eq!(
            FfmpegExtensionPackage::Windows.bundled_binary_path(
                win64,
                FfmpegInstallBinary::Ffmpeg,
                x64_exists
            ),
            Some("tools/Windows/ffmpeg/x64/ffmpeg.exe".to_string())
        );
        // x64 不存在回退 i386。
        assert_eq!(
            FfmpegExtensionPackage::Windows.bundled_binary_path(
                win64,
                FfmpegInstallBinary::Ffmpeg,
                no_files
            ),
            Some("tools/Windows/ffmpeg/i386/ffmpeg.exe".to_string())
        );

        let win32 = FfmpegInstallPlatform::new(
            FfmpegInstallOs::WindowsVista,
            FfmpegInstallArch::X86,
            false,
        );
        assert_eq!(
            FfmpegExtensionPackage::Windows.bundled_binary_path(
                win32,
                FfmpegInstallBinary::Ffprobe,
                |_| true
            ),
            Some("tools/Windows/ffmpeg/i386/ffprobe.exe".to_string())
        );

        // 只存在 ffmpeg：ffprobe 被过滤为 None，success=false。
        let only_ffmpeg = |path: &str| path.ends_with("/x64/ffmpeg.exe");
        let resolved = resolve_bundled_binaries(win64, only_ffmpeg);
        assert_eq!(resolved.extension, Some(FfmpegExtensionPackage::Windows));
        assert_eq!(
            resolved.ffmpeg.as_deref(),
            Some("tools/Windows/ffmpeg/x64/ffmpeg.exe")
        );
        assert_eq!(resolved.ffprobe, None);
        assert!(!resolved.is_successful());

        let linux_x64 =
            FfmpegInstallPlatform::new(FfmpegInstallOs::Linux, FfmpegInstallArch::X86, true);
        let resolved = resolve_bundled_binaries(linux_x64, |_| true);
        assert_eq!(resolved.extension, Some(FfmpegExtensionPackage::Linux));
        assert_eq!(
            resolved.ffmpeg.as_deref(),
            Some("tools/linux/ffmpeg/x64/ffmpeg")
        );
        assert_eq!(
            resolved.ffprobe.as_deref(),
            Some("tools/linux/ffmpeg/x64/ffprobe")
        );
        assert!(resolved.is_successful());

        let unsupported =
            FfmpegInstallPlatform::new(FfmpegInstallOs::Other, FfmpegInstallArch::X86, true);
        let resolved = resolve_bundled_binaries(unsupported, |_| true);
        assert_eq!(resolved.extension, None);
        assert!(!resolved.is_successful());
    }
}
