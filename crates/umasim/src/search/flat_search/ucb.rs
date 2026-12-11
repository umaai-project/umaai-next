use super::*;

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

impl<G: FlatSearchGame> FlatSearch<G>
where
    G::Action: Send + Sync + Clone,
{
    /// UCB 动态分配搜索
    ///
    /// `search_value = value + cpuct × expected_stdev × sqrt(total_n) / n`。
    /// 分配决策是串行的（保确定性），每组模拟内部可并行。
    #[cfg(feature = "audit-arms")]
    pub(super) fn search_ucb<F, T>(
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
}
