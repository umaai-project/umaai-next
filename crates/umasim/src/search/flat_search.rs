//! 扁平蒙特卡洛搜索
//!
//! 对每个合法动作执行多次模拟，统计分数分布后选最优动作。默认按 Race 动态分配，
//! 也支持均匀分配以及用于审计的 UCB / SH。
//!
//! 内核不认识任何剧本：**一次 rollout 怎么跑由调用方以闭包注入**，剧本特判留在
//! 剧本侧；候选分配、CRN 种子、统计与排序全走同一份实现。这样剧本侧的特殊分发不会
//! 静默退化成通用路径（泛型 impl 内调用同名方法时，解析只会落到泛型版本）。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use log::{debug, warn};
use rand::SeedableRng;
use rand::rngs::StdRng;
use umaai_core::RolloutSeeds;
use umaai_core::diag::DiagGuard;

use super::config::{SearchConfig, SearchScheme};
use super::objective::{Objective, RiskContext};
use super::par;
use super::result::{ActionResult, OrderedRollouts, SearchOutput};
use super::searchable::FlatSearchGame;
use super::terminal::{NoTerminal, RolloutOutcome, TerminalRecord};

mod race;
pub use race::{RaceFinish, RaceFirstRound, RacePrimed};

/// 单个候选在一次搜索中的全部累加结果
///
/// 建新类型而非元组：评分统计、终局统计、失败计数与有序缓冲一起被消费，
/// 位置参数已不可读。
struct CandidateAccum<D> {
    /// 本候选的评分分布（参与排序）
    score: ActionResult,
    /// 终局多维统计（不参与排序）
    terminal: D,
    /// rollout 失败次数
    failed: usize,
    /// 已**计划**的 rollout 次数（成功 + 失败；仅供成本探针读取）
    planned: usize,
    /// 按 rollout 序号对齐的原始分（开关关闭时为 `None`，不分配缓冲）
    ordered: Option<Vec<Option<f64>>>,
}

impl<D: Default> CandidateAccum<D> {
    /// 创建空累加器；`record_ordered` 为真时才分配有序缓冲
    fn new(record_ordered: bool) -> Self {
        Self {
            score: ActionResult::new(),
            terminal: D::default(),
            failed: 0,
            planned: 0,
            ordered: if record_ordered { Some(Vec::new()) } else { None },
        }
    }
}

impl<D> CandidateAccum<D> {
    /// 确保有序槽位覆盖到 `idx`（失败序号保持 `None`）
    fn ensure_ordered_slot(&mut self, idx: usize) {
        if let Some(ordered) = self.ordered.as_mut()
            && ordered.len() <= idx
        {
            ordered.resize(idx + 1, None);
        }
    }

    /// 并入一次成功 rollout 的结果
    ///
    /// 评分与终局统计在同一处推进，避免出现「评分记了、终局漏了」的样本集合错位。
    /// 失败项不走本方法，由调用方 [`Self::ensure_ordered_slot`] 留空。
    fn push<T>(&mut self, idx: usize, outcome: &RolloutOutcome<T>)
    where
        T: TerminalRecord<Stats = D>,
    {
        self.score.add(outcome.score);
        outcome.terminal.accumulate_into(&mut self.terminal);
        if let Some(ordered) = self.ordered.as_mut() {
            if ordered.len() <= idx {
                ordered.resize(idx + 1, None);
            }
            ordered[idx] = Some(outcome.score);
        }
    }
}

/// 同次搜索共享的种子及观测元数据
pub(super) struct SearchRoot {
    seeds: RolloutSeeds,
    radical_factor: f64,
    stage_key: u64,
    probe_started: Option<Instant>,
}

/// 探针的三份候选计数（`planned` / `succeeded` / `failed` 同序同长）
pub(super) struct ProbeCounts {
    /// 每候选**计划**的 rollout 次数
    planned: Vec<usize>,
    /// 每候选**成功**的 rollout 次数
    succeeded: Vec<usize>,
    /// 每候选**失败**的 rollout 次数
    failed: Vec<usize>,
}

/// SH 单轮淘汰或终局裁决交给自定义排名器的只读视图（按原始候选下标索引）
#[derive(Debug)]
pub struct ShRoundView<'a, D> {
    /// 当前轮号（从 0 开始）
    pub round: usize,
    /// 当前轮结束后，所有存活者已累计的 planned 样本数（存活者完全相同）
    pub n_planned: usize,
    /// 当前存活候选的原始下标列表（上一轮排序顺序）
    pub alive: &'a [usize],
    /// 全部候选累计聚合结果（下标与根 `actions` 对齐）
    pub action_results: &'a [ActionResult],
    /// 全部候选累计终局观测统计（下标与根 `actions` 对齐）
    pub terminal_results: &'a [D],
    /// 全部候选按 rollout 序号对齐的原始分（失败槽位为 `None`，同轮存活者长度一致）
    pub ordered_scores: &'a [Vec<Option<f64>>],
    /// 本次搜索激进度因子
    pub radical_factor: f64,
}

/// 自定义排名器对本轮存活集的裁决结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShRanking {
    /// 按优到劣排序后的存活候选下标（必须是 `view.alive` 的完整排列）
    pub ordered_alive: Vec<usize>,
    /// 本轮是否应用引擎内建的均值置信保留（`eliminate_z`）与决赛配对均值翻转守卫（`final_z`）
    ///
    /// 默认均值排名传 `true`；自定义非均值目标排名器可传 `false` 跳过纯均值守卫。
    pub apply_mean_racing_guards: bool,
}

/// SH 运行参数（从 [`SearchScheme::Sh`] 解包，供内部调度使用）
#[derive(Debug, Clone, Copy)]
#[cfg(feature = "audit-arms")]
struct ShParams {
    target_n: usize,
    eliminate_z: f64,
    final_z: f64,
}

/// SH 搜索的内部完整结果
#[cfg(feature = "audit-arms")]
struct ShOutcome<D> {
    action_results: Vec<ActionResult>,
    terminal_results: Vec<D>,
    ordered_scores: Vec<Vec<Option<f64>>>,
    planned: Vec<usize>,
    failed: Vec<usize>,
    best_action_idx: usize,
    sh_rounds: Vec<Vec<usize>>,
}

/// 一次搜索内核调用的成本记录（仅测量用）
///
/// 内核不暴露候选累加器（`CandidateAccum`），「每候选计划 / 成功 / 失败次数」正是预算核实要看的
/// 量。本结构把这些观测量原样带出，**不参与**任何判据。
#[derive(Debug, Clone)]
pub struct SearchProbe {
    /// 根局面回合
    pub turn: usize,
    /// 剧本阶段键
    pub stage_key: u64,
    /// 进入搜索的候选数
    pub candidates: usize,
    /// 每候选**计划**的 rollout 次数（成功 + 失败）
    pub planned: Vec<usize>,
    /// 每候选**成功**的 rollout 次数
    pub succeeded: Vec<usize>,
    /// 每候选**失败**的 rollout 次数
    pub failed: Vec<usize>,
    /// 本次搜索的激进度因子
    pub radical_factor: f64,
    /// 搜索内核中选的下标（观测量，不保证等于调用方实际执行的动作）
    pub best_action_idx: usize,
    /// SH 或 Race 每轮结束后的存活候选下标序列（UCB / 均匀分配下为空）
    pub sh_rounds: Vec<Vec<usize>>,
    /// 内核开始时刻（与外层链路对齐用）
    pub started: Instant,
    /// 内核墙钟耗时
    pub elapsed: Duration,
}

impl SearchProbe {
    /// 计划 rollout 总数
    pub fn total_planned(&self) -> usize {
        self.planned.iter().sum()
    }

    /// 成功 rollout 总数
    pub fn total_succeeded(&self) -> usize {
        self.succeeded.iter().sum()
    }

    /// 失败 rollout 总数
    pub fn total_failed(&self) -> usize {
        self.failed.iter().sum()
    }
}

/// rollout 批次归约与探针写出的共享部件
///
/// UCB / SH / Race 三条调度路径共用同一份「批次 → 累加器」和探针实现；
/// 独立成类型后，Race 子模块只认识本部件，不再反向引用 [`FlatSearch`]。
pub(super) struct RolloutRuntime {
    /// 是否并行执行 rollout
    parallel: bool,
    /// rollout 失败是否让整次搜索失败
    strict: bool,
    /// 成本探针出口（仅测量用；`Arc` 克隆，未挂探针时为零成本 `None`）
    probe: Option<Arc<Mutex<Vec<SearchProbe>>>>,
}

impl RolloutRuntime {
    /// 是否并行执行 rollout
    pub(super) fn is_parallel(&self) -> bool {
        self.parallel
    }

    /// 归约一批 rollout：保序累加成功项，失败按 strict 策略处理
    ///
    /// 失败槽位写 `None` 不压缩，成功项按传入顺序累加，浮点求和顺序与旧实现逐项一致。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_batch<T: TerminalRecord>(
        &self,
        stage: &str,
        candidate_idx: usize,
        offset: usize,
        outcomes: impl IntoIterator<Item = Result<RolloutOutcome<T>>>,
        action_result: &mut ActionResult,
        terminal_result: &mut T::Stats,
        ordered: &mut Vec<Option<f64>>,
        failed: &mut usize,
    ) -> Result<()> {
        for (k, outcome) in outcomes.into_iter().enumerate() {
            let slot = offset + k;
            match outcome {
                Ok(v) => {
                    action_result.add(v.score);
                    v.terminal.accumulate_into(terminal_result);
                    ordered.push(Some(v.score));
                }
                Err(e) => {
                    if self.strict {
                        return Err(e).with_context(|| {
                            format!("候选 {candidate_idx} rollout {slot} 失败（strict_rollout 已开启）")
                        });
                    }
                    debug!("[搜索][{stage}] 候选 {candidate_idx} rollout {slot} 失败: {e}");
                    *failed += 1;
                    ordered.push(None);
                }
            }
        }
        Ok(())
    }

    /// 搜索成功结束时向已挂载的探针写入一次完整记录
    pub(super) fn emit_probe(
        &self,
        turn: usize,
        root: &SearchRoot,
        counts: Option<ProbeCounts>,
        best_action_idx: usize,
        sh_rounds: Vec<Vec<usize>>,
    ) {
        if let (Some(sink), Some(counts), Some(started)) = (self.probe.as_ref(), counts, root.probe_started) {
            let probe = SearchProbe {
                turn,
                stage_key: root.stage_key,
                candidates: counts.planned.len(),
                planned: counts.planned,
                succeeded: counts.succeeded,
                failed: counts.failed,
                radical_factor: root.radical_factor,
                best_action_idx,
                sh_rounds,
                started,
                elapsed: started.elapsed(),
            };
            match sink.lock() {
                Ok(mut v) => v.push(probe),
                Err(e) => warn!("[搜索][探针] 记录失败（锁中毒）: {e}"),
            }
        }
    }
}

/// 汇总 rollout 失败次数并告警
///
/// 不中断搜索（避免偶发失败拖垮实时通道层），但必须在日志里留下痕迹：
/// 静默丢弃会把「跑失败」混同于「跑出来分低」。
pub(super) fn warn_rollout_failures(total_failed: usize, stage: &str) {
    if total_failed > 0 {
        warn!("[搜索][{stage}] {total_failed} 次 rollout 失败，对应候选的样本数少于计划值");
    }
}

/// Racing 的 Z 阈值：随累计样本量递增收紧
///
/// 触发淘汰所需的最小配对数见 `RACE_MIN_PAIRED`；本函数只定显著性倍数。
pub fn race_z_threshold(n_planned: usize) -> f64 {
    if n_planned < 128 {
        3.5
    } else if n_planned < 256 {
        3.25
    } else if n_planned < 1024 {
        3.0
    } else {
        2.75
    }
}

/// 在共同有效且有限的 CRN 槽位上计算 `a - b` 的配对差分统计
///
/// 返回 `(有效配对数, 差分均值, 配对标准误)`：只统计两侧都是 `Some` 且有限的槽位
/// （CRN 失败样本不成对，不能按 0 参与）；两遍法算方差，保持小差分下的数值精度。
pub fn race_paired_diff(a: &[Option<f64>], b: &[Option<f64>]) -> (usize, f64, f64) {
    let mut count = 0usize;
    let mut sum = 0.0;
    for (va, vb) in a.iter().zip(b.iter()) {
        if let (Some(x), Some(y)) = (*va, *vb)
            && x.is_finite()
            && y.is_finite()
        {
            sum += x - y;
            count += 1;
        }
    }
    if count == 0 {
        return (0, 0.0, 0.0);
    }
    let mean = sum / count as f64;
    if count == 1 {
        return (1, mean, 0.0);
    }
    let mut ss = 0.0;
    for (va, vb) in a.iter().zip(b.iter()) {
        if let (Some(x), Some(y)) = (*va, *vb)
            && x.is_finite()
            && y.is_finite()
        {
            let diff = (x - y) - mean;
            ss += diff * diff;
        }
    }
    let se = (ss / ((count - 1) as f64 * count as f64)).max(0.0).sqrt();
    (count, mean, se)
}
/// 计算 `ceil(log2(n))`（`n <= 1` 时返回 `0`）
#[cfg(feature = "audit-arms")]
fn ceil_log2(n: usize) -> usize {
    if n <= 1 {
        return 0;
    }
    (usize::BITS - (n - 1).leading_zeros()) as usize
}

/// 单个候选均值的标准误（样本数 `<= 1` 时返回 `0.0`）
#[cfg(feature = "audit-arms")]
fn action_se(result: &ActionResult) -> f64 {
    let n = result.count();
    if n <= 1 {
        return 0.0;
    }
    result.stdev() / (n as f64).sqrt()
}

/// 校验自定义排名器返回的 `ordered_alive` 是否为当前 `alive` 的精确排列
#[cfg(feature = "audit-arms")]
fn validate_sh_permutation(alive: &[usize], ordered: &[usize], num_actions: usize) -> Result<()> {
    ensure!(
        ordered.len() == alive.len(),
        "SH 自定义排名器返回的存活集长度 ({}) 与当前存活数 ({}) 不一致",
        ordered.len(),
        alive.len()
    );
    let mut expected = vec![false; num_actions];
    for &idx in alive {
        expected[idx] = true;
    }
    let mut seen = vec![false; num_actions];
    for &idx in ordered {
        ensure!(
            idx < num_actions && expected[idx],
            "SH 自定义排名器返回了不在当前存活集中的候选下标 {idx}"
        );
        ensure!(!seen[idx], "SH 自定义排名器返回了重复的候选下标 {idx}");
        seen[idx] = true;
    }
    Ok(())
}

/// SH 默认均值排序（按 `weighted_mean` 降序，平局保持上一轮顺序）
#[cfg(feature = "audit-arms")]
fn default_sh_ranking(alive: &[usize], action_results: &[ActionResult], radical_factor: f64) -> ShRanking {
    let mut ordered_alive = alive.to_vec();
    ordered_alive.sort_by(|&a, &b| {
        let wa = action_results[a].weighted_mean(radical_factor);
        let wb = action_results[b].weighted_mean(radical_factor);
        wb.partial_cmp(&wa).unwrap_or(std::cmp::Ordering::Equal)
    });
    ShRanking {
        ordered_alive,
        apply_mean_racing_guards: true,
    }
}

/// 本次搜索已收集样本的合并样本标准差（贝塞尔校正）
///
/// 每个候选各自持有一组样本，合并口径用「组内平方和之和 / (总样本数 − 组数)」。
/// 组数不足或样本退化时回落到 `1.0`：探索项不能取 0，否则 UCB 退化成贪心。
#[cfg(feature = "audit-arms")]
fn pooled_stdev<D>(collected: &[CandidateAccum<D>]) -> f64 {
    let mut ss = 0.0;
    let mut n = 0u64;
    let mut groups = 0u64;
    for acc in collected {
        let k = acc.score.count() as u64;
        if k == 0 {
            continue;
        }
        ss += acc.score.sample_ss();
        n += k;
        groups += 1;
    }
    if n <= groups || ss <= 0.0 {
        return 1.0;
    }
    (ss / (n - groups) as f64).sqrt()
}

/// 扁平蒙特卡洛搜索
pub struct FlatSearch<G: FlatSearchGame>
where
    G::Action: Send + Sync + Clone,
{
    /// rollout 决策器（由剧本指定）
    rollout_trainer: G::RolloutTrainer,
    /// 搜索配置
    config: SearchConfig,
    /// rollout 失败是否让整次搜索失败（默认 `false`，只计数并告警）
    ///
    /// ❗**换过 rollout 基策的实验必须打开**：失败若与状态相关，剩下的样本就是
    /// 「以成功为条件」的分布，各候选条件还互不相同，排序会被系统性污染而分数上看不出来。
    strict_rollout: bool,
    /// 是否并行执行 rollout；关闭后串行执行，结果逐位一致（对照与调试用）
    ///
    /// 未编入并行后端（crate 特性 `parallel` 关闭）时恒为 `false`。
    parallel: bool,
    /// 成本探针出口（仅测量用，默认 `None`）
    probe: Option<Arc<Mutex<Vec<SearchProbe>>>>,
    /// 排序目标（默认纯均值；`Risk` 仅在 `Race` 分配下生效）
    objective: Objective,
    /// 风险上下文（`objective = Risk` 时必需；由调用方冻结后传入）
    risk_ctx: Option<RiskContext>,
}

impl<G: FlatSearchGame> FlatSearch<G>
where
    G::Action: Send + Sync + Clone,
{
    /// 创建搜索器
    pub fn new(config: SearchConfig) -> Self {
        Self {
            rollout_trainer: G::default_rollout_trainer(),
            config,
            strict_rollout: false,
            parallel: par::supported(),
            probe: None,
            objective: Objective::Mean,
            risk_ctx: None,
        }
    }

    /// 用默认配置创建搜索器
    pub fn default_search() -> Self {
        Self::new(SearchConfig::default())
    }

    /// 替换 rollout 基策
    ///
    /// 搜索出的分数是**对 rollout 基策的**动作价值，换掉它就是换掉整个教师；
    /// 换过基策的结果与旧基线不可比。
    pub fn with_rollout_trainer(mut self, trainer: G::RolloutTrainer) -> Self {
        self.rollout_trainer = trainer;
        self
    }

    /// 就地改写当前 rollout 基策（不整体替换，调用顺序无关）
    pub fn map_rollout_trainer(mut self, f: impl FnOnce(G::RolloutTrainer) -> G::RolloutTrainer) -> Self {
        let old = std::mem::replace(&mut self.rollout_trainer, G::default_rollout_trainer());
        self.rollout_trainer = f(old);
        self
    }

    /// 设置 rollout 失败时是否让整次搜索失败
    pub fn with_strict_rollout(mut self, strict: bool) -> Self {
        self.strict_rollout = strict;
        self
    }

    /// 设置是否并行执行 rollout（关闭后串行，结果与并行逐位一致）
    ///
    /// 未编入并行后端时（crate 特性 `parallel` 关闭）请求并行会被**降级为串行**；
    /// 当前构建是否编入并行后端见 [`parallel_supported`](super::parallel_supported)。
    pub fn with_parallel(mut self, parallel: bool) -> Self {
        self.parallel = parallel && par::supported();
        self
    }

    /// 当前是否走并行 rollout（未编入并行后端时恒为 `false`）
    pub fn is_parallel(&self) -> bool {
        self.parallel
    }

    /// 挂上成本探针出口（仅测量用；不改决策语义）
    pub fn with_probe(mut self, sink: Arc<Mutex<Vec<SearchProbe>>>) -> Self {
        self.probe = Some(sink);
        self
    }

    /// 摘出批次归约与探针部件（探针 `Arc` 克隆，未挂探针时为零成本）
    fn runtime(&self) -> RolloutRuntime {
        RolloutRuntime {
            parallel: self.parallel,
            strict: self.strict_rollout,
            probe: self.probe.clone(),
        }
    }

    /// 设置排序目标（`Risk` 需要配合 [`Self::with_risk_context`]）
    pub fn with_objective(mut self, objective: Objective) -> Self {
        self.objective = objective;
        self
    }

    /// 设置风险上下文（冻结值：运气 Z、剩余不确定度与门控）
    pub fn with_risk_context(mut self, ctx: RiskContext) -> Self {
        self.risk_ctx = Some(ctx);
        self
    }

    /// 搜索配置
    pub fn config(&self) -> &SearchConfig {
        &self.config
    }

    /// rollout 决策器
    pub fn rollout_trainer(&self) -> &G::RolloutTrainer {
        &self.rollout_trainer
    }

    /// 无终局观测的搜索入口（rollout 由闭包注入）
    pub fn search_with<F>(
        &self,
        game: &G,
        actions: &[G::Action],
        rng: &mut StdRng,
        rollout: F,
    ) -> Result<SearchOutput<G::Action>>
    where
        F: Fn(&G, &G::Action, u64) -> Result<f64> + Sync,
    {
        self.search_with_terminal(game, actions, rng, |g, a, seed| {
            Ok(RolloutOutcome {
                score: rollout(g, a, seed)?,
                terminal: NoTerminal,
            })
        })
    }

    /// 通用搜索入口：rollout 走通用路径，终局就地提取观测记录
    ///
    /// 剧本若有专属 rollout 路径（特殊动作分发、阶段重播种），改用
    /// [`Self::search_with_terminal`] 自行注入闭包。
    pub fn search<T, E>(
        &self,
        game: &G,
        actions: &[G::Action],
        rng: &mut StdRng,
        extract: E,
    ) -> Result<SearchOutput<G::Action, T::Stats>>
    where
        T: TerminalRecord,
        E: Fn(&G) -> T + Sync,
    {
        self.search_with_terminal(game, actions, rng, |g, a, seed| {
            self.simulate_common_extract(g, a, seed, seed, &extract)
        })
    }

    /// 通用搜索入口（带 SH 自定义排名器）：rollout 走通用路径，终局就地提取观测记录
    ///
    /// 当 `scheme` 为 [`SearchScheme::Ucb`] 时忽略 `ranker`，与 [`Self::search`] 行为一致。
    pub fn search_with_ranker<T, E, R>(
        &self,
        game: &G,
        actions: &[G::Action],
        rng: &mut StdRng,
        extract: E,
        ranker: R,
    ) -> Result<SearchOutput<G::Action, T::Stats>>
    where
        T: TerminalRecord,
        E: Fn(&G) -> T + Sync,
        R: FnMut(&ShRoundView<'_, T::Stats>) -> Result<ShRanking>,
    {
        self.search_with_terminal_and_ranker(
            game,
            actions,
            rng,
            |g, a, seed| self.simulate_common_extract(g, a, seed, seed, &extract),
            Some(ranker),
        )
    }

    /// 带终局多维记录的搜索入口（候选为动作列表）
    ///
    /// 与 [`Self::search_with`] 共用同一份实现（只差闭包多返回一个终局记录）：
    /// 候选分配、CRN 种子、失败处理与排序口径不会分叉。终局记录不参与中选判定。
    pub fn search_with_terminal<F, T>(
        &self,
        game: &G,
        actions: &[G::Action],
        rng: &mut StdRng,
        rollout: F,
    ) -> Result<SearchOutput<G::Action, T::Stats>>
    where
        T: TerminalRecord,
        F: Fn(&G, &G::Action, u64) -> Result<RolloutOutcome<T>> + Sync,
    {
        self.search_with_terminal_and_ranker(
            game,
            actions,
            rng,
            rollout,
            None::<fn(&ShRoundView<'_, T::Stats>) -> Result<ShRanking>>,
        )
    }

    /// 索引候选搜索入口（候选不是 [`G::Action`] 时用）
    ///
    /// 候选只以 `0..num_candidates` 的下标参与分配与排序，`rollout` 收到下标后自行解释
    /// （事件选项、计划项等）。返回的 `actions` 字段即下标列表，与各结果逐项对齐。
    pub fn search_indices<F>(
        &self,
        game: &G,
        num_candidates: usize,
        rng: &mut StdRng,
        rollout: F,
    ) -> Result<SearchOutput<usize>>
    where
        F: Fn(&G, usize, u64) -> Result<f64> + Sync,
    {
        self.search_indices_with_terminal(game, num_candidates, rng, |g, idx, seed| {
            Ok(RolloutOutcome {
                score: rollout(g, idx, seed)?,
                terminal: NoTerminal,
            })
        })
    }

    /// 索引候选搜索入口（带终局多维记录）
    pub fn search_indices_with_terminal<F, T>(
        &self,
        game: &G,
        num_candidates: usize,
        rng: &mut StdRng,
        rollout: F,
    ) -> Result<SearchOutput<usize, T::Stats>>
    where
        T: TerminalRecord,
        F: Fn(&G, usize, u64) -> Result<RolloutOutcome<T>> + Sync,
    {
        self.search_indices_with_terminal_and_ranker(
            game,
            num_candidates,
            rng,
            rollout,
            None::<fn(&ShRoundView<'_, T::Stats>) -> Result<ShRanking>>,
        )
    }

    /// 带终局多维记录与可选 SH 自定义排名器的搜索入口（候选为动作列表）
    ///
    /// 当 `scheme` 为 [`SearchScheme::Ucb`] 时忽略 `ranker`，走既有 UCB / 均匀分配路径（逐位不变）；
    /// 当 `scheme` 为 [`SearchScheme::Sh`] 时，每轮结束后在主线程调用 `ranker` 对存活集排序。
    pub fn search_with_terminal_and_ranker<F, T, R>(
        &self,
        game: &G,
        actions: &[G::Action],
        rng: &mut StdRng,
        rollout: F,
        ranker: Option<R>,
    ) -> Result<SearchOutput<G::Action, T::Stats>>
    where
        T: TerminalRecord,
        F: Fn(&G, &G::Action, u64) -> Result<RolloutOutcome<T>> + Sync,
        R: FnMut(&ShRoundView<'_, T::Stats>) -> Result<ShRanking>,
    {
        let core = self.search_indices_with_terminal_and_ranker(
            game,
            actions.len(),
            rng,
            |g, idx, seed| rollout(g, &actions[idx], seed),
            ranker,
        )?;
        Ok(SearchOutput {
            actions: actions.to_vec(),
            action_results: core.action_results,
            terminal_results: core.terminal_results,
            best_action_idx: core.best_action_idx,
            radical_factor: core.radical_factor,
            ordered_rollouts: core.ordered_rollouts,
        })
    }

    /// 索引候选的搜索内核（分配、CRN、失败处理与排序的唯一实现）
    pub fn search_indices_with_terminal_and_ranker<F, T, R>(
        &self,
        game: &G,
        num_candidates: usize,
        rng: &mut StdRng,
        rollout: F,
        ranker: Option<R>,
    ) -> Result<SearchOutput<usize, T::Stats>>
    where
        T: TerminalRecord,
        F: Fn(&G, usize, u64) -> Result<RolloutOutcome<T>> + Sync,
        R: FnMut(&ShRoundView<'_, T::Stats>) -> Result<ShRanking>,
    {
        let root = self.begin_search(game, num_candidates, rng)?;
        let seeds = &root.seeds;
        let radical_factor = root.radical_factor;
        // rollout 期间静默诊断输出（RAII，Err 提前返回同样恢复）
        let _diag_guard = DiagGuard::suppress();
        let record = self.config.record_ordered_rollouts;

        let (out, probe_counts, sh_rounds) = match self.config.scheme {
            SearchScheme::Ucb => {
                let collected = if self.config.use_ucb {
                    #[cfg(feature = "audit-arms")]
                    {
                        self.search_ucb(game, num_candidates, radical_factor, seeds, &rollout)?
                    }
                    #[cfg(not(feature = "audit-arms"))]
                    {
                        bail!(
                            "分配方案 ucb 未编入本构建（需 --features audit-arms）；生产请用 Race，或 use_ucb = false 的均匀分配"
                        );
                    }
                } else {
                    self.search_uniform(game, num_candidates, seeds, &rollout)?
                };

                // 某候选一次都没跑成功时统计全空，继续用下去等于拿垃圾数据排序
                for (i, acc) in collected.iter().enumerate() {
                    if acc.score.count() == 0 {
                        bail!("候选动作 {i} 的全部 rollout 均失败，搜索结果不可用");
                    }
                }

                let probe_counts: Option<ProbeCounts> = self.probe.as_ref().map(|_| ProbeCounts {
                    planned: collected.iter().map(|acc| acc.planned).collect(),
                    succeeded: collected.iter().map(|acc| acc.score.count() as usize).collect(),
                    failed: collected.iter().map(|acc| acc.failed).collect(),
                });
                let mut action_results = Vec::with_capacity(collected.len());
                let mut terminal_results = Vec::with_capacity(collected.len());
                let mut per_candidate = if record {
                    Some(Vec::with_capacity(collected.len()))
                } else {
                    None
                };
                for acc in collected {
                    action_results.push(acc.score);
                    terminal_results.push(acc.terminal);
                    if let Some(ref mut rows) = per_candidate {
                        rows.push(acc.ordered.unwrap_or_default());
                    }
                }

                let mut out = SearchOutput::with_terminals(
                    (0..num_candidates).collect(),
                    action_results,
                    terminal_results,
                    radical_factor,
                );
                if let Some(per_candidate) = per_candidate {
                    out.ordered_rollouts = Some(OrderedRollouts {
                        root_seed: seeds.root(),
                        per_candidate,
                    });
                }
                (out, probe_counts, Vec::new())
            }
            SearchScheme::Sh { target_n, eliminate_z, final_z } => {
                #[cfg(not(feature = "audit-arms"))]
                {
                    let _ = (target_n, eliminate_z, final_z);
                    let _ = ranker;
                    bail!("分配方案 sh 未编入本构建（需 --features audit-arms）");
                }
                #[cfg(feature = "audit-arms")]
                {
                    let params = ShParams { target_n, eliminate_z, final_z };
                    let outcome =
                        self.search_sh(game, num_candidates, radical_factor, seeds, &rollout, params, ranker)?;
                    let probe_counts = self.probe.as_ref().map(|_| ProbeCounts {
                        planned: outcome.planned,
                        succeeded: outcome.action_results.iter().map(|r| r.count() as usize).collect(),
                        failed: outcome.failed,
                    });
                    let mut out = SearchOutput::with_terminals_and_best(
                        (0..num_candidates).collect(),
                        outcome.action_results,
                        outcome.terminal_results,
                        radical_factor,
                        outcome.best_action_idx,
                    )?;
                    if record {
                        out.ordered_rollouts = Some(OrderedRollouts {
                            root_seed: seeds.root(),
                            per_candidate: outcome.ordered_scores,
                        });
                    }
                    (out, probe_counts, outcome.sh_rounds)
                }
            }
            SearchScheme::Race => {
                // 旧入口沿用搜索器预配的上下文；没有上下文时保持纯均值。
                let risk = match (&self.objective, self.risk_ctx) {
                    (Objective::Risk(config), Some(context)) => Some((config, context)),
                    _ => None,
                };
                let primed = RacePrimed::start(
                    self.runtime(),
                    game,
                    num_candidates,
                    root,
                    rollout,
                    self.config.search_n.max(1),
                    self.config.record_ordered_rollouts,
                )?;
                return Ok(primed.finish(risk)?.output);
            }
        };

        self.runtime().emit_probe(
            game.turn() as usize,
            &root,
            probe_counts,
            out.best_action_idx,
            sh_rounds,
        );
        Ok(out)
    }

    /// 采样 Race 首轮并保序归约，剔除零成功候选后暂停在统计淘汰前。
    ///
    /// 候选以原始下标传入 rollout；所有候选的同序号 rollout 共用同一 CRN 种子。
    /// 仅在 Race 方案下可用。开始采样时从决策 RNG 取一字，续跑不再访问 RNG。
    pub fn sample_race_first<'a, F, T>(
        &'a self,
        game: &'a G,
        num_candidates: usize,
        rng: &mut StdRng,
        rollout: F,
    ) -> Result<RacePrimed<'a, G, F, T>>
    where
        T: TerminalRecord,
        F: Fn(&G, usize, u64) -> Result<RolloutOutcome<T>> + Sync,
    {
        ensure!(self.config.scheme == SearchScheme::Race, "首轮暂停仅支持 Race 分配方案");
        let root = self.begin_search(game, num_candidates, rng)?;
        let _diag_guard = DiagGuard::suppress();
        RacePrimed::start(
            self.runtime(),
            game,
            num_candidates,
            root,
            rollout,
            self.config.search_n.max(1),
            self.config.record_ordered_rollouts,
        )
    }

    fn begin_search(&self, game: &G, num_candidates: usize, rng: &mut StdRng) -> Result<SearchRoot> {
        if num_candidates == 0 {
            bail!("没有可用动作");
        }
        ensure!(
            G::SUPPORTS_TRUNCATED_LEAF || self.config.max_depth == 0,
            "本剧本没有 leaf 估值器，max_depth 必须为 0（当前 {}）",
            self.config.max_depth
        );

        let radical_factor = self.compute_radical_factor(game);
        // 本次搜索的 rollout 种子表：所有候选共享，由传入 rng 派生（可复现性入口）
        let seeds = RolloutSeeds::from_rng(rng);
        // 阶段键只求值一次：探针与重播种共用同一值，避免「挂探针会改变行为」
        let stage_key = game.crn_stage_key();
        debug!(
            "[回合 {}] 开始搜索: {} 个动作, search_n={}, max_depth={}, radical_factor={:.1}, scheme={:?}, ucb={}, 根种子={:#018x}",
            game.turn(),
            num_candidates,
            self.config.search_n,
            self.config.max_depth,
            radical_factor,
            self.config.scheme,
            self.config.use_ucb,
            seeds.root()
        );

        Ok(SearchRoot {
            seeds,
            radical_factor,
            stage_key,
            probe_started: self.probe.as_ref().map(|_| Instant::now()),
        })
    }

    /// 单次 rollout，并在终局就地提取观测记录
    ///
    /// `extract` 在**终局局面尚存活时**调用：局面跑完即弃，多维事实无法事后补取。
    /// 决策 RNG 与规则层 `rule_master` 分开传入，生产路径两者相同。
    pub fn simulate_common_extract<T, E>(
        &self,
        game: &G,
        action: &G::Action,
        decision_seed: u64,
        rule_master: u64,
        extract: E,
    ) -> Result<RolloutOutcome<T>>
    where
        T: TerminalRecord,
        E: Fn(&G) -> T,
    {
        let rng = &mut StdRng::seed_from_u64(decision_seed);
        let mut sim_game = game.fork_for_rollout(rule_master);
        // 必须走剧本的真实对局路径，不能用通用 apply_action 顶替
        sim_game.apply_root_action(action, rng)?;
        // 根动作可能停在阶段中途（如教诲分配），由剧本补完剩余阶段逻辑
        sim_game.finish_root_stage(action, &self.rollout_trainer, rng)?;
        while sim_game.next() {
            sim_game.run_stage(&self.rollout_trainer, rng)?;
        }
        sim_game.on_simulation_end(&self.rollout_trainer, rng)?;
        Ok(RolloutOutcome {
            score: sim_game.search_score(self.config.pt_favor_rate)?,
            terminal: extract(&sim_game),
        })
    }

    /// 双种子 rollout：决策 RNG 与规则层 `rule_master` 可分开
    ///
    /// 生产路径 [`Self::simulate_common`] 传入相同的两个值，保持既有 CRN。
    pub fn simulate_common_with_seeds(
        &self,
        game: &G,
        action: &G::Action,
        decision_seed: u64,
        rule_master: u64,
    ) -> Result<f64> {
        Ok(self
            .simulate_common_extract(game, action, decision_seed, rule_master, |_| NoTerminal)?
            .score)
    }

    /// 通用单次 rollout：执行动作后跑到终局
    ///
    /// 决策 RNG 与规则层 `rule_master` 使用同一 `seed`（生产 CRN：各候选第 j 次
    /// rollout 共享 `seed_at(j)`）。对照实验请走 [`Self::simulate_common_with_seeds`]。
    pub fn simulate_common(&self, game: &G, action: &G::Action, seed: u64) -> Result<f64> {
        self.simulate_common_with_seeds(game, action, seed, seed)
    }

    /// 计算激进度因子（确定式，无随机性）
    ///
    /// `(剩余回合 / 总回合)^0.5 × 上限`，总回合取 `max_turn() + 1`（78 回合下与既有
    /// 基准逐位一致；直接用 `max_turn()` 会让全表偏移并改变近似平局的决策）。
    fn compute_radical_factor(&self, game: &G) -> f64 {
        let total = game.max_turn() as usize + 1;
        let remain = total.saturating_sub(game.turn() as usize) as f64;
        (remain / total as f64).powf(0.5) * self.config.radical_factor_max
    }

    /// 均匀分配搜索：每个候选都从 rollout 0 开始，天然完全配对
    fn search_uniform<F, T>(
        &self,
        game: &G,
        num_candidates: usize,
        seeds: &RolloutSeeds,
        rollout: &F,
    ) -> Result<Vec<CandidateAccum<T::Stats>>>
    where
        T: TerminalRecord,
        F: Fn(&G, usize, u64) -> Result<RolloutOutcome<T>> + Sync,
    {
        let n = self.config.search_n;
        let record = self.config.record_ordered_rollouts;
        let run = |candidate: usize| -> Result<CandidateAccum<T::Stats>> {
            let mut acc = CandidateAccum::<T::Stats>::new(record);
            self.simulate_many(game, candidate, n, seeds, 0, &mut acc, rollout, "")?;
            Ok(acc)
        };

        let collected: Vec<CandidateAccum<T::Stats>> = if self.parallel {
            par::try_map_range(num_candidates, run)?
        } else {
            (0..num_candidates).map(run).collect::<Result<Vec<_>>>()?
        };

        Self::warn_failures(&collected, "均匀分配");
        Ok(collected)
    }

    /// UCB 动态分配搜索
    ///
    /// `search_value = value + cpuct × expected_stdev × sqrt(total_n) / n`。
    /// 分配决策是串行的（保确定性），每组模拟内部可并行。
    #[cfg(feature = "audit-arms")]
    fn search_ucb<F, T>(
        &self,
        game: &G,
        num_candidates: usize,
        radical_factor: f64,
        seeds: &RolloutSeeds,
        rollout: &F,
    ) -> Result<Vec<CandidateAccum<T::Stats>>>
    where
        T: TerminalRecord,
        F: Fn(&G, usize, u64) -> Result<RolloutOutcome<T>> + Sync,
    {
        let num_actions = num_candidates;
        let record = self.config.record_ordered_rollouts;
        ensure!(
            self.config.search_group_size > 0,
            "search_group_size 不能为 0（UCB 分配会死循环）"
        );
        // 首组不得越过 search_n：只收紧本函数的局部步长，不改配置对象
        let group_size = self.config.search_group_size.min(self.config.search_n).max(1);

        // 种子偏移用**计划**次数而非成功次数：后者会因失败而少计，导致同一 rollout
        // 序号在不同候选上错位，破坏配对
        let mut planned = vec![group_size; num_actions];

        let run_initial = |candidate: usize| -> Result<CandidateAccum<T::Stats>> {
            let mut acc = CandidateAccum::<T::Stats>::new(record);
            self.simulate_many(game, candidate, group_size, seeds, 0, &mut acc, rollout, "")?;
            Ok(acc)
        };
        let mut collected: Vec<CandidateAccum<T::Stats>> = if self.parallel {
            par::try_map_range(num_candidates, run_initial)?
        } else {
            (0..num_candidates).map(run_initial).collect::<Result<Vec<_>>>()?
        };

        let mut total_n = (group_size * num_actions) as f64;

        loop {
            // 终止判据用计划次数：用成功次数会在稳定失败时死循环
            let max_planned = planned.iter().copied().max().unwrap_or(0);
            if max_planned >= self.config.search_n {
                break;
            }
            let best_action_idx = self.select_ucb_action(&collected, radical_factor, total_n);
            // 该候选已计划 offset 次，本组取 seeds[offset..offset+group_size]：两个候选
            // 在 0..min(n_a, n_b) 上完全配对（不等样本数下 CRN 的标准做法）
            let offset = planned[best_action_idx];
            self.simulate_many(
                game,
                best_action_idx,
                group_size,
                seeds,
                offset,
                &mut collected[best_action_idx],
                rollout,
                "[UCB]",
            )?;
            planned[best_action_idx] += group_size;
            total_n += group_size as f64;
        }

        Self::warn_failures(&collected, "UCB");
        Ok(collected)
    }

    /// 按 UCB 公式选下一个要搜索的候选（平局取最小下标，与历史行为一致）
    #[cfg(feature = "audit-arms")]
    fn select_ucb_action<D>(&self, collected: &[CandidateAccum<D>], radical_factor: f64, total_n: f64) -> usize {
        let sqrt_total = total_n.sqrt();
        let cpuct = self.config.search_cpuct;
        // 探索项的量纲：`expected_search_stdev > 0` 用配置常数；`0` 用**本次搜索实测的
        // 合并样本标准差**。评分标准差随剩余回合大幅变化（下游实测早期约 3300、末期约
        // 900），单一常数必然在其中一端错配；实测口径让探索项与当前分数尺度同步。
        let expected_stdev = if self.config.expected_search_stdev > 0.0 {
            self.config.expected_search_stdev
        } else {
            pooled_stdev(collected)
        };

        let mut best_idx = 0;
        let mut best_search_value = f64::NEG_INFINITY;
        for (i, acc) in collected.iter().enumerate() {
            let n = acc.score.count() as f64;
            if n == 0.0 {
                // 未搜索的动作优先级最高
                return i;
            }
            let value = acc.score.weighted_mean(radical_factor);
            let delta = cpuct * expected_stdev * sqrt_total / n;
            let search_value = value + delta;
            if search_value > best_search_value {
                best_search_value = search_value;
                best_idx = i;
            }
        }
        best_idx
    }

    /// 固定组 CRN 配对 Successive Halving / Racing 搜索
    ///
    /// 每轮所有存活候选共享同一段 `seeds[offset..offset+g]`，终局只在同 `n` 的存活候选间裁决，
    /// 彻底避免不等样本数终局比较带来的倒挂。
    #[allow(clippy::too_many_arguments)]
    #[cfg(feature = "audit-arms")]
    fn search_sh<F, T, R>(
        &self,
        game: &G,
        num_candidates: usize,
        radical_factor: f64,
        seeds: &RolloutSeeds,
        rollout: &F,
        params: ShParams,
        mut ranker: Option<R>,
    ) -> Result<ShOutcome<T::Stats>>
    where
        T: TerminalRecord,
        F: Fn(&G, usize, u64) -> Result<RolloutOutcome<T>> + Sync,
        R: FnMut(&ShRoundView<'_, T::Stats>) -> Result<ShRanking>,
    {
        ensure!(params.target_n > 0, "SH target_n 必须大于 0");
        ensure!(
            params.eliminate_z.is_finite() && params.eliminate_z >= 0.0,
            "SH eliminate_z 必须为有限非负数（当前 {}）",
            params.eliminate_z
        );
        ensure!(
            params.final_z.is_finite() && params.final_z >= 0.0,
            "SH final_z 必须为有限非负数（当前 {}）",
            params.final_z
        );

        let num_actions = num_candidates;
        let mut action_results: Vec<ActionResult> = (0..num_actions).map(|_| ActionResult::new()).collect();
        let mut terminal_results: Vec<T::Stats> = (0..num_actions).map(|_| T::Stats::default()).collect();
        let mut ordered_scores: Vec<Vec<Option<f64>>> = (0..num_actions).map(|_| Vec::new()).collect();
        let mut planned = vec![0usize; num_actions];
        let mut failed = vec![0usize; num_actions];

        // 单候选：直接跑 target_n 次，不做淘汰
        if num_actions == 1 {
            let outcomes = self.simulate_batch(game, 0, params.target_n, seeds, 0, rollout);
            planned[0] += params.target_n;
            self.runtime().apply_batch(
                "SH",
                0,
                0,
                outcomes,
                &mut action_results[0],
                &mut terminal_results[0],
                &mut ordered_scores[0],
                &mut failed[0],
            )?;
            if action_results[0].count() == 0 {
                bail!("候选动作 0 的全部 rollout 均失败，搜索结果不可用");
            }
            warn_rollout_failures(failed[0], "SH");
            return Ok(ShOutcome {
                action_results,
                terminal_results,
                ordered_scores,
                planned,
                failed,
                best_action_idx: 0,
                sh_rounds: vec![vec![0]],
            });
        }

        let (rounds, group_size) = if num_actions == 2 {
            (1, params.target_n)
        } else {
            let align = self.config.search_group_size.max(1);
            let r = ceil_log2(num_actions);
            let raw_g = (params.target_n / r).max(1);
            let g = if raw_g >= align { (raw_g / align) * align } else { raw_g };
            (r, g)
        };
        let final_min_n = rounds.saturating_mul(group_size);
        let max_rounds = rounds.saturating_add(2);

        let mut alive: Vec<usize> = (0..num_actions).collect();
        let mut n_planned = 0usize;
        let mut round = 0usize;
        let mut incumbent: Option<usize> = None;
        let mut sh_rounds: Vec<Vec<usize>> = Vec::new();
        let best_action_idx: usize;

        loop {
            let offset = n_planned;
            let batches: Vec<Vec<Result<RolloutOutcome<T>>>> = if self.parallel {
                par::try_map_range(alive.len(), |i| {
                    Ok(self.simulate_batch(game, alive[i], group_size, seeds, offset, rollout))
                })?
            } else {
                alive
                    .iter()
                    .map(|&idx| self.simulate_batch(game, idx, group_size, seeds, offset, rollout))
                    .collect()
            };
            for (&idx, outcomes) in alive.iter().zip(batches) {
                planned[idx] += group_size;
                self.runtime().apply_batch(
                    "SH",
                    idx,
                    offset,
                    outcomes,
                    &mut action_results[idx],
                    &mut terminal_results[idx],
                    &mut ordered_scores[idx],
                    &mut failed[idx],
                )?;
            }
            n_planned += group_size;

            // 剔除本轮后仍零成功的存活候选；全部失败则报错
            alive.retain(|&idx| action_results[idx].count() > 0);
            if alive.is_empty() {
                bail!("所有存活候选动作的 rollout 均失败，搜索结果不可用");
            }
            if let Some(inc) = incumbent
                && !alive.contains(&inc)
            {
                incumbent = None;
            }
            if alive.len() == 1 {
                sh_rounds.push(alive.clone());
                best_action_idx = alive[0];
                break;
            }

            let ranking = match ranker.as_mut() {
                Some(f) => {
                    let view = ShRoundView {
                        round,
                        n_planned,
                        alive: &alive,
                        action_results: &action_results,
                        terminal_results: &terminal_results,
                        ordered_scores: &ordered_scores,
                        radical_factor,
                    };
                    let r = f(&view)?;
                    validate_sh_permutation(&alive, &r.ordered_alive, num_actions)?;
                    r
                }
                None => default_sh_ranking(&alive, &action_results, radical_factor),
            };

            let ordered = ranking.ordered_alive;
            if ordered.len() > 2 {
                let base_keep = ordered.len().div_ceil(2);
                let mut keep = base_keep;
                if ranking.apply_mean_racing_guards
                    && params.eliminate_z > 0.0
                    && n_planned < params.target_n
                    && round + 1 < max_rounds
                {
                    while keep + 1 < ordered.len() {
                        let prev = ordered[keep - 1];
                        let next = ordered[keep];
                        let gap = (action_results[prev].weighted_mean(radical_factor)
                            - action_results[next].weighted_mean(radical_factor))
                        .abs();
                        let indep_se = action_se(&action_results[prev]).hypot(action_se(&action_results[next]));
                        if gap < params.eliminate_z * indep_se {
                            keep += 1;
                        } else {
                            break;
                        }
                    }
                }
                if n_planned >= params.target_n || round + 1 >= max_rounds {
                    keep = base_keep;
                }
                alive = ordered[..keep].to_vec();
                incumbent = Some(alive[0]);
                sh_rounds.push(alive.clone());
                round += 1;
                continue;
            }

            // 恰好 2 名存活者
            alive = ordered;
            sh_rounds.push(alive.clone());
            if round + 1 < rounds && n_planned < final_min_n {
                incumbent = Some(alive[0]);
                round += 1;
                continue;
            }

            let leader = alive[0];
            best_action_idx = if !ranking.apply_mean_racing_guards {
                leader
            } else if let Some(inc) = incumbent
                && inc != leader
                && params.final_z > 0.0
            {
                let (pair_count, mean_d, paired_se) = race_paired_diff(&ordered_scores[leader], &ordered_scores[inc]);
                if pair_count > 0 && mean_d > 0.0 && mean_d >= params.final_z * paired_se {
                    leader
                } else {
                    inc
                }
            } else {
                leader
            };
            break;
        }

        let total_failed: usize = failed.iter().sum();
        warn_rollout_failures(total_failed, "SH");

        Ok(ShOutcome {
            action_results,
            terminal_results,
            ordered_scores,
            planned,
            failed,
            best_action_idx,
            sh_rounds,
        })
    }

    /// 对单个候选保序执行一批 `n` 次 rollout（供 SH 轮次并行调度复用）
    #[cfg(feature = "audit-arms")]
    fn simulate_batch<F, T>(
        &self,
        game: &G,
        candidate: usize,
        n: usize,
        seeds: &RolloutSeeds,
        offset: usize,
        rollout: &F,
    ) -> Vec<Result<RolloutOutcome<T>>>
    where
        T: TerminalRecord,
        F: Fn(&G, usize, u64) -> Result<RolloutOutcome<T>> + Sync,
    {
        let run_one = |k: usize| rollout(game, candidate, seeds.seed_at(offset + k));
        if self.parallel {
            par::map_range(n, run_one)
        } else {
            (0..n).map(run_one).collect()
        }
    }

    /// 对同一候选执行 `n` 次 rollout，保序收集后累加进 `acc`
    ///
    /// 第 k 次取 `seeds.seed_at(offset + k)` 播种。并行收集必须保序、逐项累加：
    /// 顺序变化会改变浮点求和顺序，让所有历史基准失效。
    // 参数多但每个都是独立引用，聚成结构体只会在热路径上多一层间接；保持签名直观
    #[allow(clippy::too_many_arguments)]
    fn simulate_many<F, T>(
        &self,
        game: &G,
        candidate: usize,
        n: usize,
        seeds: &RolloutSeeds,
        offset: usize,
        acc: &mut CandidateAccum<T::Stats>,
        rollout: &F,
        log_context: &str,
    ) -> Result<()>
    where
        T: TerminalRecord,
        F: Fn(&G, usize, u64) -> Result<RolloutOutcome<T>> + Sync,
    {
        // 只在挂了探针时记账：关闭时这里是每组一次的分支，而非每条 rollout
        if self.probe.is_some() {
            acc.planned += n;
        }
        let run_one = |k: usize| rollout(game, candidate, seeds.seed_at(offset + k));
        let outcomes: Vec<Result<RolloutOutcome<T>>> = if self.parallel {
            par::map_range(n, run_one)
        } else {
            (0..n).map(run_one).collect()
        };
        for (k, outcome) in outcomes.into_iter().enumerate() {
            let idx = offset + k;
            match outcome {
                Ok(v) => acc.push(idx, &v),
                Err(e) => {
                    if self.strict_rollout {
                        return Err(e).with_context(|| format!("rollout {idx} 失败（strict_rollout 已开启）"));
                    }
                    debug!("[搜索]{log_context} rollout {idx} 失败: {e}");
                    acc.failed += 1;
                    acc.ensure_ordered_slot(idx);
                }
            }
        }
        Ok(())
    }

    /// 汇总 rollout 失败次数并告警
    ///
    /// 不中断搜索（避免偶发失败拖垮实时通道层），但必须在日志里留下痕迹：
    /// 静默丢弃会把「跑失败」混同于「跑出来分低」。
    fn warn_failures<D>(collected: &[CandidateAccum<D>], stage: &str) {
        let total_failed: usize = collected.iter().map(|acc| acc.failed).sum();
        warn_rollout_failures(total_failed, stage);
    }
}

#[cfg(test)]
mod tests;
