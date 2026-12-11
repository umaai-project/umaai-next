//! # 剧本在线决策核心（`scenario-ai`）
//!
//! 本模板把在线侧的引擎零件接成最小可运行示例：
//! - `protocol::output`：决策行 10 字段信封、握手 / 跳帧 / 终局行；
//! - `protocol::final_score`：终局帧解析与终局行；
//! - `umasim::luck`：零漂移运气追踪与 P90 重开快照。
//!
//! 帧循环归宿主（`scenario-cli` 给终端示例；Web / Android 自建循环），本 crate 不持有帧通道、
//! 不打印输出。

use anyhow::Result;
use serde_json::{Value, json};
use umaai::protocol::{DecisionEnvelope, final_payload, parse_final_score};
use umasim::luck::{DecisionInput, DecisionSurface, LuckTracker, P90Config};

/// 信封里的剧本键（模板值；复制后改成自己的剧本名）
pub const SCENARIO_KEY: &str = "scenario";

/// 决策行示例：候选与评分由剧本训练员 / 搜索给出，这里用固定值演示信封形状
#[must_use]
pub fn decision_example(turn: i32) -> Value {
    let scores = [Some(1200.0), None];
    let descriptions = ["训练".to_string(), "休息".to_string()];
    DecisionEnvelope {
        turn,
        scenario: SCENARIO_KEY,
        decision_kind: "train",
        action_index: 0,
        score: 1200.0,
        candidate_scores: &scores,
        candidate_descriptions: &descriptions,
        candidate_n: 16,
        scenario_extra: json!({"note": "template"}),
    }
    .to_json()
}

/// 运气 / P90 快照示例：每个主训练回合调用一次 `observe_decision`
pub fn luck_snapshot_example(total_turns: i32) -> Result<Value> {
    let mut tracker = LuckTracker::new(P90Config::default(), total_turns)?;
    let input = DecisionInput {
        turn: 0,
        surface: DecisionSurface::Train,
        hand_official_score: 1200.0,
        best_official_score: 1260.0,
        rollout_stdev: 90.0,
        career_failed_rate: 0.0,
        hard_quit_triggered: false,
    };
    let snapshot = tracker.observe_decision(input)?;
    Ok(json!({
        "p90_prob": snapshot.p90_prob,
        "luck_z": snapshot.luck_z,
        "quit_status": format!("{:?}", snapshot.quit_status),
    }))
}

/// 终局行示例：解析终局帧并判断是否可用（局号 / 剧本过滤由宿主自己加闸）
pub fn final_example(frame_json: &str, expected_scenario_id: u32) -> Result<Value> {
    let frame = parse_final_score(frame_json, expected_scenario_id)?;
    Ok(final_payload(
        frame.turn,
        SCENARIO_KEY,
        frame.is_usable(),
        None,
        None,
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 决策行固定 10 字段
    #[test]
    fn decision_has_ten_fields() {
        let value = decision_example(3);
        assert_eq!(value.as_object().expect("对象").len(), 10);
        assert_eq!(value["turn"], json!(3));
        assert_eq!(value["scenario"], json!("scenario"));
    }

    /// 运气快照带 P90 概率与 Z 值
    #[test]
    fn luck_snapshot_has_probability() {
        let value = luck_snapshot_example(scenario_core::MAX_TURN).expect("快照");
        assert!(value["p90_prob"].as_f64().is_some_and(f64::is_finite));
        assert!(value["luck_z"].as_f64().is_some_and(f64::is_finite));
    }

    /// 终局帧解析后产终局行（accepted 取 is_usable）
    #[test]
    fn final_frame_produces_final_payload() {
        let frame =
            r#"{"scenarioId":0,"fiveStatus":[1,2,3,4,5],"fiveStatusLimit":[10,10,10,10,10],"skillPt":50,"turn":77}"#;
        let value = final_example(frame, 0).expect("终局帧");
        assert_eq!(value["type"], json!("final"));
        assert_eq!(value["accepted"], json!(true));
    }
}
