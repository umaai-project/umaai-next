//! 终端前端 bin `scenario`：装配一局样例剧本并打印，或进入在线示例循环
//!
//! 用法：
//! - `scenario [训练员]`：跑局（缺省 `scenario`；可切 `random` / `manual`）；
//! - `scenario online --root <目录>`：在线示例。目录含 `.portable` 时按真机目录监听，
//!   否则按回放目录读帧；每帧输出一行 `protocol::output` JSON；
//! - `scenario --version`：对齐启动器 `--version` 契约。
//!
//! 数据根是代码级配置 [`DATA_ROOT`]，不在命令行暴露。

mod manual;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use scenario_core::{ScenarioConfig, ScenarioData, ScenarioTrainer, build_game};
use umaai::Config;
use umaai::protocol::{FrameKind, FrameSource, connected_payload, final_payload, plugin_dir};
use umaai::runner::Runner;
use umaai_cli::frontend::{PrintFrontend, PrintOptions, Verbosity};
use umaai_cli::logging::init_logger;
use umaai_cli::render::term;
use umaai_core::Data;
use umasim::trainer::RandomTrainer;

/// 统一数据根（代码级配置）：引擎静态数据拷贝 + 剧本资产 + 双配置默认层
const DATA_ROOT: &str = "data";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("错误: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// 参数分派：版本 / 在线示例 / 跑局
fn run() -> Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--version" | "-V") => {
            println!("scenario {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("online") => run_online(args.collect()),
        Some(trainer) => run_game(trainer),
        None => run_game("scenario"),
    }
}

/// 在线示例：真机目录监听或回放目录，逐帧输出 `protocol::output` JSON 行
fn run_online(args: Vec<String>) -> Result<()> {
    let mut root: Option<PathBuf> = None;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--root" => {
                let value = iter.next().ok_or_else(|| anyhow!("--root 需要一个目录"))?;
                root = Some(PathBuf::from(value));
            }
            other => return Err(anyhow!("未知参数 {other}（online 只支持 --root <目录>）")),
        }
    }
    let root = root.unwrap_or_else(|| PathBuf::from("."));
    init_logger("warn")?;
    let mut source = if plugin_dir(&root).is_dir() {
        FrameSource::open_live(&root)?
    } else {
        FrameSource::open_replay(&root)?
    };
    println!("{}", connected_payload(scenario_ai::SCENARIO_KEY));
    while let Some(frame) = source.next_frame(Duration::from_millis(50))? {
        match frame.kind {
            // 真实循环用帧内回合替换示例回合；决策内容由剧本训练员产出
            FrameKind::ThisTurn => println!("{}", scenario_ai::decision_example(0)),
            FrameKind::FinalScore => println!(
                "{}",
                final_payload(0, scenario_ai::SCENARIO_KEY, true, None, None, None)
            ),
        }
    }
    println!(
        "{}",
        final_payload(0, scenario_ai::SCENARIO_KEY, true, None, None, Some("loop_finished"))
    );
    Ok(())
}

/// 装配一局并跑到底
fn run_game(trainer_name: &str) -> Result<()> {
    // 配置两份同名不同位：默认层在数据根、覆盖层在当前目录（与引擎约定一致）
    let cfg = Config::load_with_overlay_file(DATA_ROOT, ".").context("载入配置失败")?;
    Data::init(DATA_ROOT)?;
    let data = Arc::new(ScenarioData::load(DATA_ROOT).context("载入剧本数据失败")?);
    let scenario_cfg = ScenarioConfig::load_with_overlay_file(DATA_ROOT, ".").context("载入剧本配置失败")?;

    let consts = &Data::get()?.consts;
    let mut out = std::io::stdout();
    let opts = PrintOptions {
        verbosity: Verbosity::Normal,
        width: term::resolve_width(None),
        color: false,
    };
    let mut fe = PrintFrontend::new(&mut out, opts, consts);
    let game = build_game(&cfg, data)?;
    // 规则主种子由 Runner 注入（`cfg.sim.seed`）：引擎两轴与剧本策略轴都按它派生
    let mut runner = Runner::new(&cfg, &mut fe)?;
    match trainer_name {
        "scenario" => {
            let trainer = ScenarioTrainer::new(scenario_cfg);
            runner.run_game(game, &trainer, None)?;
        }
        "random" => {
            runner.run_game(game, &RandomTrainer, None)?;
        }
        "manual" => {
            runner.run_game(game, &manual::ManualTrainer, None)?;
        }
        other => {
            return Err(anyhow!("未知训练员: {other}（可选 scenario / random / manual）"));
        }
    }
    Ok(())
}
