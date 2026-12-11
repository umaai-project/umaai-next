//! 数据更新：按配置的频道表逐个更新（频道各自独立清单、独立目标、独立守卫）。
//!
//! 源来自 `LauncherConfig::source`；清单走引擎 `umaai-update` 的 `update.json` 协议
//! （逐文件 sha256、全量校验后才替换、失败回滚）。频道的落地目录与形态守卫由
//! `ChannelSpec` 声明，本模块只做「检查 → 确认 → 下载 → 报告」。

use std::io::{self, IsTerminal, Write};

use umaai_update::{
    ChannelCheck, ChannelUpdate, ChannelUpdateOutcome, HttpTransport, Options, Progress, Source, check, update,
};

use crate::channel;
use crate::config::{ChannelSpec, LauncherConfig};
use crate::ui::{Paint, Paths, Result, fail};

/// 按配置构造更新源（数据与程序更新共用，剧本不再各自拼 URL）
pub(super) fn source(config: &LauncherConfig) -> Result<Source> {
    let mut source = Source::new(config.source.base_url)?;
    for (name, value) in config.source.headers {
        source = source.with_header(*name, *value);
    }
    Ok(source)
}

/// 执行单个频道的检查、确认与更新；返回后由菜单统一 `pause`
pub(super) fn run(paths: &Paths, paint: &Paint, spec: &ChannelSpec, config: &LauncherConfig) -> Result<()> {
    let source = source(config)?;
    let channels = [channel::declare(spec, config, &paths.install_dir)?];
    let transport = HttpTransport::new();

    println!();
    println!("提示：更新前请退出在线模式与小黑板，避免文件占用导致替换失败。");
    println!("{}", paint.bold(&format!("检查更新：{}", spec.label)));
    let report = check(&source, &channels, &transport);
    if !report_checked(spec, &report.channels, paint) {
        return Err(fail("频道清单不符合约定或检查失败，未做任何更新。"));
    }
    if report.pending() == 0 {
        println!("{}", paint.green("已是最新。"));
        return Ok(());
    }
    if !confirm()? {
        println!("已取消，未做任何更新。");
        return Ok(());
    }

    println!();
    println!("{}", paint.bold("开始更新（临时目录 .umaai-update/，失败自动回滚）…"));
    let tty = io::stdout().is_terminal();
    let mut on_progress = |p: Progress<'_>| {
        let pct = p.done.saturating_mul(100).checked_div(p.total).unwrap_or(100) as u8;
        if tty {
            print!("\r  下载 {}/{} {pct:>3}%", p.channel, p.path);
            let _ = io::stdout().flush();
        } else if pct == 100 {
            println!("  下载 {}/{} 完成", p.channel, p.path);
        }
    };
    let report = update(
        &source,
        &channels,
        &transport,
        &Options::new(&paths.install_dir),
        &mut on_progress,
    );
    if tty {
        println!();
    }
    if !report_updated(&report.channels, paint) {
        return Err(fail("更新失败；临时目录已保留，排查后可重试。"));
    }
    println!("提示：重新进入在线模式 / 重启小黑板后，新数据才会被载入。");
    Ok(())
}

/// 打印检查结果；返回 `false` 表示该频道不可更新（清单守卫或网络失败）
fn report_checked(spec: &ChannelSpec, items: &[ChannelCheck], paint: &Paint) -> bool {
    let Some(item) = items.first() else {
        println!("{} {}：检查结果为空", paint.red("○"), spec.label);
        return false;
    };
    let outcome = match &item.result {
        Ok(outcome) => {
            if let Err(err) = channel::guard(spec, outcome) {
                println!("{} {}：{err}", paint.red("○"), spec.label);
                return false;
            }
            outcome
        }
        Err(err) => {
            println!("{} {}：检查失败：{err}", paint.red("○"), spec.label);
            return false;
        }
    };
    if outcome.up_to_date() {
        println!(
            "{} {}：已是最新（远端 {}）",
            paint.green("●"),
            spec.label,
            outcome.version
        );
    } else {
        println!(
            "{} {}：{} 个文件待更新，共 {:.1} MB（远端 {}）",
            paint.yellow("●"),
            spec.label,
            outcome.pending.len(),
            outcome.pending_bytes as f64 / 1024.0 / 1024.0,
            outcome.version
        );
    }
    true
}

/// 打印更新结果；返回 `false` 表示失败
fn report_updated(items: &[ChannelUpdate], paint: &Paint) -> bool {
    let Some(item) = items.first() else {
        println!("{} 更新结果为空", paint.red("○"));
        return false;
    };
    match &item.result {
        Ok(ChannelUpdateOutcome::UpToDate { version }) => {
            println!("{} {}：已是最新（{version}）", paint.green("●"), item.name);
        }
        Ok(ChannelUpdateOutcome::Updated { version, files, bytes }) => {
            println!(
                "{} {}：已更新 {} 个文件，{:.1} MB（{version}）",
                paint.green("●"),
                item.name,
                files.len(),
                *bytes as f64 / 1024.0 / 1024.0
            );
        }
        Err(err) => {
            println!("{} {}：更新失败：{err}", paint.red("○"), item.name);
            return false;
        }
    }
    true
}

/// 更新前确认；空行 / `y` 视为确认，EOF 或其它输入视为取消
pub(super) fn confirm() -> Result<bool> {
    print!("确认更新？[Y/n] ");
    io::stdout().flush()?;
    let mut line = String::new();
    if io::stdin().read_line(&mut line)? == 0 {
        return Ok(false);
    }
    let answer = line.trim().to_ascii_lowercase();
    Ok(answer.is_empty() || answer == "y" || answer == "yes")
}

#[cfg(test)]
mod tests {
    use crate::channel;
    use crate::testconfig::MATSURI;
    use std::fs;
    use std::path::Path;

    /// 测试临时目录：放测试二进制旁边（target 内可写），沙箱下系统临时目录不可写
    fn temp_base() -> std::path::PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .map_or_else(std::env::temp_dir, |path| path.join("tmp-tests"))
    }

    /// 插件频道离线安装：只落子目录包与版本标记，运行时目录一字不动
    #[test]
    fn plugins_channel_install_offline() {
        use umaai_update::{Options, Source, TestTransport, sha256_hex, update};

        let dir = temp_base().join(format!("matsuri-plugin-inst-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let portable = dir.join(MATSURI.layout.portable_dir);
        let plugins = portable.join("Plugins");
        let runtime = portable.join("PluginData").join(MATSURI.layout.plugin_name);
        fs::create_dir_all(&plugins).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::write(plugins.join("old.zip"), b"old").unwrap();
        fs::write(runtime.join(MATSURI.frames.this_turn), b"{}").unwrap();

        let marker = br#"{"version":"20261111"}"#;
        let body = b"new-zip";
        let manifest = serde_json::json!({
            "protocol": 1,
            "version": "20261111",
            "files": [
                {"path": "version.json", "size": marker.len(), "sha256": sha256_hex(marker)},
                {"path": "Plugins/new.zip", "size": body.len(), "sha256": sha256_hex(body)},
            ],
        });
        let base = "https://cdn.example/uma";
        let transport = TestTransport::new()
            .serve_str(format!("{base}/ura_plugins/update.json"), &manifest.to_string())
            .serve(format!("{base}/ura_plugins/version.json"), marker.to_vec())
            .serve(format!("{base}/ura_plugins/Plugins/new.zip"), body.to_vec());
        let source = Source::new(base).unwrap();
        let spec = &MATSURI.channels[2];
        let channel = channel::declare(spec, &MATSURI, &dir).unwrap();

        let report = update(
            &source,
            std::slice::from_ref(&channel),
            &transport,
            &Options::new(&dir),
            &mut |_| {},
        );
        assert!(report.all_ok(), "{report:?}");
        assert_eq!(fs::read(plugins.join("new.zip")).unwrap(), body);
        assert_eq!(
            fs::read(portable.join("version.json")).unwrap(),
            marker,
            "版本标记随包落地"
        );
        assert_eq!(
            fs::read(runtime.join(MATSURI.frames.this_turn)).unwrap(),
            b"{}",
            "运行时目录不得被触碰"
        );
        assert!(
            plugins.join("old.zip").is_file(),
            "逐文件协议不表达删除，旧插件仍在（已知缺口）"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
