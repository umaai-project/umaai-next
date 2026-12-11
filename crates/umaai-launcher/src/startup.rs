//! 启动自检：只读比对程序频道与配置频道表里的每份清单。
//!
//! 只做「检查」这一段：并发拉清单 → 逐频道判定 → 汇总成头部一行，
//! 不下载、不写盘、不弹询问、任何失败都不阻断启动。
//! 判定复用 [`super::update`] / [`super::program`] 的清单解析、白名单守卫与本地摘要比对，
//! 与更新子菜单同源，避免「自检说有更新、点进去却拒绝更新」。
//! 顺序口径：程序升级可能抬数据 schema，实际更新仍应先程序后数据（见发布计划 §0.4）。

use std::io::{self, IsTerminal, Write};
use std::path::Path;
use std::thread::{Scope, ScopedJoinHandle};
use std::time::Duration;

use umaai_update::{Channel, HttpTransport, Source, Transport, check};

use crate::channel;
use crate::config::{ChannelSpec, LauncherConfig, ProgramConfig};
use crate::program;
use crate::ui::{Paint, Paths};
use crate::update;

/// 字节到 MB 的换算基数
const MB: f64 = 1024.0 * 1024.0;

/// 单频道自检结论
#[derive(Debug)]
enum ChannelState {
    /// 已是最新（版本）
    Latest(String),
    /// 有更新（远端版本 / 待下载字节）
    Pending { version: String, bytes: u64 },
    /// 未参与本次自检（原因）
    Skipped(&'static str),
    /// 检查失败（原因）
    Failed(String),
}

impl ChannelState {
    /// 是否待更新
    fn pending(&self) -> bool {
        matches!(self, Self::Pending { .. })
    }
}

/// 一次启动自检的汇总：程序频道一条 + 配置频道表逐条
#[derive(Debug)]
pub(super) struct Status {
    /// 程序频道
    program: ChannelState,
    /// 数据频道（与 `LauncherConfig::channels` 同序）
    channels: Vec<ChannelState>,
}

impl Status {
    /// 全部频道跳过（非交互 / 已关闭），`reason` 为展示原因
    fn skipped(reason: &'static str, channels: usize) -> Self {
        Self {
            program: ChannelState::Skipped(reason),
            channels: (0..channels).map(|_| ChannelState::Skipped(reason)).collect(),
        }
    }

    /// 全部频道记为失败（仅用于源不可用这类整体故障）
    fn failed(reason: &str, channels: usize) -> Self {
        let state = || ChannelState::Failed(reason.to_string());
        Self {
            program: state(),
            channels: (0..channels).map(|_| state()).collect(),
        }
    }

    /// 全部跳过时返回展示原因
    fn skip_reason(&self) -> Option<&'static str> {
        let ChannelState::Skipped(reason) = &self.program else {
            return None;
        };
        if self
            .channels
            .iter()
            .all(|state| matches!(state, ChannelState::Skipped(_)))
        {
            Some(*reason)
        } else {
            None
        }
    }

    /// 程序频道是否有更新（更新子菜单后缀用）
    pub(super) fn program_pending(&self) -> bool {
        self.program.pending()
    }

    /// 第 `index` 个数据频道是否有更新
    pub(super) fn channel_pending(&self, index: usize) -> bool {
        self.channels.get(index).is_some_and(ChannelState::pending)
    }

    /// 待更新频道数（主菜单后缀用）
    pub(super) fn pending_count(&self) -> usize {
        usize::from(self.program.pending()) + self.channels.iter().filter(|state| state.pending()).count()
    }

    /// 测试用：按程序与各数据频道是否待更新造一份结论
    #[cfg(test)]
    pub(super) fn for_test(program: bool, channels: &[bool]) -> Self {
        /// 指定是否为待更新
        fn state(pending: bool) -> ChannelState {
            match pending {
                true => ChannelState::Pending {
                    version: "v".to_string(),
                    bytes: 0,
                },
                false => ChannelState::Latest("v".to_string()),
            }
        }
        Self {
            program: state(program),
            channels: channels.iter().map(|pending| state(*pending)).collect(),
        }
    }

    /// 头部「更新」行文本：一行汇总程序与各数据频道，附状态点染色
    pub(super) fn summary(&self, paint: &Paint, config: &LauncherConfig) -> String {
        if let Some(reason) = self.skip_reason() {
            return paint.dim(&format!("－ 已跳过（{reason}）"));
        }
        let mut items: Vec<(&str, &ChannelState)> = Vec::with_capacity(1 + self.channels.len());
        items.push(("程序", &self.program));
        for (spec, state) in config.channels.iter().zip(&self.channels) {
            items.push((spec.label, state));
        }
        let mut pending = Vec::new();
        let mut latest = Vec::new();
        let mut failures = Vec::new();
        for (name, state) in items {
            match state {
                ChannelState::Pending { version, bytes } => {
                    pending.push(format!("{name} {}（{:.1} MB）", short(version), *bytes as f64 / MB));
                }
                ChannelState::Latest(version) => {
                    latest.push(format!("{name} {}", short(version)));
                }
                ChannelState::Skipped(reason) => latest.push(format!("{name} {reason}")),
                ChannelState::Failed(detail) => {
                    failures.push(format!("{name} {}", clip(detail, config.checks.detail_chars)))
                }
            }
        }
        if !pending.is_empty() {
            let mut text = format!(
                "{} {} 项可更新：{}",
                paint.green("●"),
                pending.len(),
                pending.join("、")
            );
            if !failures.is_empty() {
                text.push_str(&format!("；{} 项检查失败", failures.len()));
            }
            return text;
        }
        if let Some(first) = failures.first() {
            return if latest.is_empty() {
                format!("{} 检查失败：{first}（可在更新菜单重试）", paint.red("○"))
            } else {
                format!("{} 部分检查失败：{}", paint.yellow("●"), failures.join("；"))
            };
        }
        if latest.is_empty() {
            return paint.dim("－ 无可检查频道");
        }
        format!("{} 已是最新（{}）", paint.green("●"), latest.join(" · "))
    }
}

/// 启动时跑一次只读自检；`paint` 用于清掉「检查中」提示行
pub(super) fn run(paths: &Paths, paint: &Paint, config: &LauncherConfig) -> Status {
    if let Some(reason) = skip_reason(config) {
        return Status::skipped(reason, config.channels.len());
    }
    let tty = io::stdout().is_terminal();
    if tty {
        print!("检查更新…");
        let _ = io::stdout().flush();
    }
    let status = inspect(paths, config);
    if tty {
        paint.clear();
    }
    status
}

/// 跳过自检的原因（非交互运行或显式关闭）
fn skip_reason(config: &LauncherConfig) -> Option<&'static str> {
    if std::env::var_os(config.checks.disable_env).is_some() {
        return Some(config.checks.disable_env);
    }
    if !io::stdin().is_terminal() {
        return Some("非交互运行");
    }
    None
}

/// 程序与数据频道并发检查（总预算即单请求上限），任一失败只影响自己那一行
fn inspect(paths: &Paths, config: &LauncherConfig) -> Status {
    let Ok(source) = update::source(config) else {
        return Status::failed("更新源不可用", config.channels.len());
    };
    let transport = HttpTransport::with_timeouts(
        Duration::from_secs(config.checks.connect_timeout_secs),
        Duration::from_secs(config.checks.total_timeout_secs),
    );
    let install = paths.install_dir.clone();
    let program = config.program;

    std::thread::scope(|threads| {
        let program_task = {
            let (source, transport, install) = (source.clone(), transport.clone(), install.clone());
            threads.spawn(move || check_program(&install, &source, &transport, &program))
        };
        let tasks: Vec<Task<'_>> = config
            .channels
            .iter()
            .map(|spec| spawn_data(threads, spec, *config, &install, &source, &transport))
            .collect();
        let channels = tasks
            .into_iter()
            .zip(config.channels)
            .map(|(task, spec)| settle(task, spec, config, &install))
            .collect();
        Status {
            program: join(program_task),
            channels,
        }
    })
}

/// 一个数据频道的自检任务：目录不在位 / 声明失败直接给结论，否则起线程
enum Task<'scope> {
    /// 频道目录不在位，不参与自检
    Absent,
    /// 频道声明失败（本地配置读不出等）
    Failed(String),
    /// 线程在跑
    Running(ScopedJoinHandle<'scope, ChannelState>),
}

/// 起一个数据频道的自检线程（目录不在位时不发起任何请求）
fn spawn_data<'scope>(
    threads: &'scope Scope<'scope, '_>,
    spec: &ChannelSpec,
    config: LauncherConfig,
    install: &Path,
    source: &Source,
    transport: &HttpTransport,
) -> Task<'scope> {
    if !channel::ready(spec, &config, install) {
        return Task::Absent;
    }
    let channel = match channel::declare(spec, &config, install) {
        Ok(channel) => channel,
        Err(err) => return Task::Failed(err.to_string()),
    };
    let spec = *spec;
    let (source, transport) = (source.clone(), transport.clone());
    Task::Running(threads.spawn(move || check_data(&spec, channel, &source, &transport)))
}

/// 收线：目录不在位记「跳过」，声明失败与线程 panic 记「失败」；
/// 已是最新时优先显示本地版本标记（离线也读得到）
fn settle(task: Task<'_>, spec: &ChannelSpec, config: &LauncherConfig, install: &Path) -> ChannelState {
    match task {
        Task::Absent => ChannelState::Skipped("目录未就位"),
        Task::Failed(err) => ChannelState::Failed(err),
        Task::Running(handle) => match join(handle) {
            ChannelState::Latest(remote) => {
                ChannelState::Latest(channel::local_version(spec, config, install).unwrap_or(remote))
            }
            other => other,
        },
    }
}

/// 收线：线程 panic 只让本频道失败，不影响其他频道
fn join(handle: ScopedJoinHandle<'_, ChannelState>) -> ChannelState {
    handle
        .join()
        .unwrap_or_else(|_| ChannelState::Failed("自检线程异常退出".to_string()))
}

/// 程序频道：拉清单 + 本地逐文件比对（不下载整包、不验签）
fn check_program(install: &Path, source: &Source, transport: &dyn Transport, program: &ProgramConfig) -> ChannelState {
    let manifest = match program::fetch_manifest(source, transport, program) {
        Ok(manifest) => manifest,
        Err(err) => return ChannelState::Failed(err.to_string()),
    };
    let pending = program::pending_files(install, &manifest, program);
    if pending.is_empty() {
        return ChannelState::Latest(program::version_label(&manifest));
    }
    // 程序频道按整包下载量报体积（逐文件之和是解压后的大小，会明显高估）
    ChannelState::Pending {
        version: program::version_label(&manifest),
        bytes: program::package_size(&manifest),
    }
}

/// 数据频道：`check` + 与更新菜单同一套形态守卫
fn check_data(spec: &ChannelSpec, channel: Channel, source: &Source, transport: &dyn Transport) -> ChannelState {
    let report = check(source, std::slice::from_ref(&channel), transport);
    let Some(item) = report.channels.first() else {
        return ChannelState::Failed("检查结果为空".to_string());
    };
    let outcome = match &item.result {
        Ok(outcome) => outcome,
        // 清单 404 = 该频道还没发布（新频道首次上线的正常中间态），记跳过而不是失败
        Err(err) if missing_channel(err) => return ChannelState::Skipped("频道未上线"),
        Err(err) => return ChannelState::Failed(err.to_string()),
    };
    if let Err(err) = channel::guard(spec, outcome) {
        return ChannelState::Failed(err.to_string());
    }
    if outcome.pending.is_empty() {
        return ChannelState::Latest(outcome.version.clone());
    }
    ChannelState::Pending {
        version: outcome.version.clone(),
        bytes: outcome.pending_bytes,
    }
}

/// 清单 404 判定：远端频道目录还没有 `update.json`（首次发布前属正常态）
fn missing_channel(err: &umaai_update::UpdateError) -> bool {
    matches!(err, umaai_update::UpdateError::Http { detail, .. } if detail.contains("404"))
}

/// 版本串显示用裁剪：时间戳型版本（2026-11-10 12:35:32.912264）只留到秒
fn short(version: &str) -> String {
    match version.find('.') {
        Some(dot) if dot >= 19 => version[..dot].to_string(),
        _ => version.to_string(),
    }
}

/// 失败原因裁剪到头部一行能容纳的长度
fn clip(detail: &str, limit: usize) -> String {
    let mut out: String = detail.chars().take(limit).collect();
    if detail.chars().count() > limit {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testconfig::MATSURI;
    use std::fs;

    /// 测试临时目录：放测试二进制旁边（target 内可写），沙箱下系统临时目录不可写
    fn temp_base() -> std::path::PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
            .map_or_else(std::env::temp_dir, |path| path.join("tmp-tests"))
    }

    /// 造一份指定四频道结论
    fn status(program: ChannelState, channels: Vec<ChannelState>) -> Status {
        Status { program, channels }
    }

    /// 以「已是最新」造一个状态
    fn latest(version: &str) -> ChannelState {
        ChannelState::Latest(version.to_string())
    }

    /// 时间戳型版本只留到秒，非时间戳原样返回
    #[test]
    fn short_trims_micros() {
        assert_eq!(short("2026-11-10 12:35:32.912264"), "2026-11-10 12:35:32");
        assert_eq!(short("0.1.2"), "0.1.2");
        assert_eq!(short("2026-11-10"), "2026-11-10");
    }

    /// 全部最新：一行汇总程序与三个数据频道
    #[test]
    fn summary_all_latest() {
        let paint = Paint::new(false);
        let all = status(
            latest("0.1.2"),
            vec![
                latest("2026-11-10 12:35:32.912264"),
                latest("2026-11-10 13:41:58"),
                latest("20261111"),
            ],
        );
        let text = all.summary(&paint, &MATSURI);
        assert!(text.contains("已是最新"), "{text}");
        assert!(text.contains("程序 0.1.2"), "{text}");
        assert!(text.contains("小黑板插件 20261111"), "{text}");
        assert_eq!(all.pending_count(), 0);
    }

    /// 有更新：列出条数与体量，并按频道置菜单后缀
    #[test]
    fn summary_pending_sets_menu_flags() {
        let paint = Paint::new(false);
        let mixed = status(
            ChannelState::Pending {
                version: "0.1.3".to_string(),
                bytes: 3 * 1024 * 1024,
            },
            vec![
                latest("2026-11-11 09:00:00"),
                latest("2026-11-10 13:41:58"),
                ChannelState::Pending {
                    version: "20261112".to_string(),
                    bytes: 24 * 1024 * 1024,
                },
            ],
        );
        let text = mixed.summary(&paint, &MATSURI);
        assert!(text.contains("2 项可更新"), "{text}");
        assert!(text.contains("程序 0.1.3"), "{text}");
        assert!(text.contains("小黑板插件 20261112"), "{text}");
        assert!(mixed.program_pending() && mixed.channel_pending(2));
        assert!(!mixed.channel_pending(0) && !mixed.channel_pending(1));
        assert_eq!(mixed.pending_count(), 2);
    }

    /// 全部失败：红点 + 首条原因；不全失败时降为黄点
    #[test]
    fn summary_failures() {
        let paint = Paint::new(false);
        let dead = status(
            ChannelState::Failed("连接超时".to_string()),
            vec![
                ChannelState::Failed("连接超时".to_string()),
                ChannelState::Failed("连接超时".to_string()),
                ChannelState::Failed("连接超时".to_string()),
            ],
        );
        assert!(dead.summary(&paint, &MATSURI).contains("检查失败"));
        let mixed = status(
            latest("0.1.2"),
            vec![
                ChannelState::Failed("连接超时".to_string()),
                latest("2026-11-10 13:41:58"),
                ChannelState::Skipped("目录未就位"),
            ],
        );
        let text = mixed.summary(&paint, &MATSURI);
        assert!(text.contains("部分检查失败"), "{text}");
        assert!(text.contains("AI 数据 连接超时"), "{text}");
        assert_eq!(mixed.pending_count(), 0);
        // 「未就位」只在没有失败项时并入「已是最新」一行，避免一行里堆两种语义
        let absent = status(
            latest("0.1.2"),
            vec![
                latest("2026-11-10 12:35:32"),
                ChannelState::Skipped("目录未就位"),
                ChannelState::Skipped("目录未就位"),
            ],
        );
        let text = absent.summary(&paint, &MATSURI);
        assert!(text.contains("已是最新"), "{text}");
        assert!(text.contains("小黑板插件 目录未就位"), "{text}");
    }

    /// 跳过：显示原因，不报「检查失败」
    #[test]
    fn summary_skipped() {
        let paint = Paint::new(false);
        let text = Status::skipped("非交互运行", 3).summary(&paint, &MATSURI);
        assert!(text.contains("已跳过"), "{text}");
        assert!(text.contains("非交互运行"), "{text}");
        assert!(!text.contains("检查失败"), "{text}");
    }

    /// 失败原因按字符裁剪，避免头部一行被协议错误撑爆
    #[test]
    fn clip_limits_width() {
        let long = "连接失败：https://cdn.example/uma/program/update.json 被拒绝";
        let clipped = clip(long, MATSURI.checks.detail_chars);
        assert!(clipped.chars().count() <= MATSURI.checks.detail_chars + 1, "{clipped}");
        assert!(clipped.ends_with('…'), "{clipped}");
        assert_eq!(clip("短", MATSURI.checks.detail_chars), "短");
    }

    /// 插件频道离线往返：本地一致 → 已是最新；改一个字节 → 待更新
    #[test]
    fn plugins_channel_offline_roundtrip() {
        use umaai_update::{Source, TestTransport, sha256_hex};

        let dir = temp_base().join(format!("matsuri-plugins-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let portable = dir.join(MATSURI.layout.portable_dir);
        let plugins = portable.join("Plugins");
        fs::create_dir_all(&plugins).unwrap();
        let body = b"zip-bytes";
        fs::write(plugins.join("A.zip"), body).unwrap();
        let marker = br#"{"version":"20261111"}"#;
        fs::write(portable.join("version.json"), marker).unwrap();

        let manifest = serde_json::json!({
            "protocol": 1,
            "version": "20261111",
            "files": [
                {"path": "Plugins/A.zip", "size": body.len(), "sha256": sha256_hex(body)},
                {"path": "version.json", "size": marker.len(), "sha256": sha256_hex(marker)},
            ],
        });
        let base = "https://cdn.example/uma";
        let transport =
            TestTransport::new().serve_str(format!("{base}/ura_plugins/update.json"), &manifest.to_string());
        let source = Source::new(base).unwrap();
        let spec = &MATSURI.channels[2];
        let channel = channel::declare(spec, &MATSURI, &dir).unwrap();

        let state = check_data(spec, channel.clone(), &source, &transport);
        assert!(matches!(state, ChannelState::Latest(_)), "{state:?}");

        fs::write(plugins.join("A.zip"), b"other").unwrap();
        let state = check_data(spec, channel, &source, &transport);
        assert!(matches!(state, ChannelState::Pending { .. }), "{state:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
