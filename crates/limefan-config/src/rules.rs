// SPDX-License-Identifier: GPL-3.0-or-later
//! 场景联动与自动切换配置档规则。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{ConfigError, write_atomic};

/// 规则文件名（存放在 [`crate::ProfileStore`] 根目录）。
pub const RULES_FILE: &str = "rules.toml";

/// 场景触发条件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RuleTrigger {
    /// 目标进程之一正在运行时触发（不区分大小写，匹配可执行文件名）。
    ProcessRunning { names: Vec<String> },
    /// 电源状态触发（`true` = 交流电源 AC，`false` = 电池 DC）。
    PowerSource { on_ac: bool },
    /// 每日时间段触发（本地时间 `HH:MM` 闭开区间，支持跨零点如 `22:00`..`07:00`）。
    TimeWindow { start: String, end: String },
}

const fn default_true() -> bool {
    true
}

const fn default_debounce_seconds() -> u32 {
    5
}

/// 一条自动切换配置档规则。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct AutoProfileRule {
    pub name: String,
    pub profile: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub priority: i32,
    #[serde(default = "default_debounce_seconds")]
    pub debounce_seconds: u32,
    pub trigger: RuleTrigger,
}

/// 规则集合（对应 `rules.toml`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RulesConfig {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<AutoProfileRule>,
}

/// 规则文件在配置根目录的路径。
#[must_use]
pub fn rules_path(root: &Path) -> PathBuf {
    root.join(RULES_FILE)
}

/// 读取规则文件；不存在时返回空规则集。
pub fn load_rules(root: &Path) -> Result<RulesConfig, ConfigError> {
    let path = rules_path(root);
    if !path.exists() {
        return Ok(RulesConfig::default());
    }
    let text =
        std::fs::read_to_string(&path).map_err(|source| ConfigError::Read { path: path.clone(), source })?;
    toml::from_str(&text).map_err(|source| ConfigError::Parse { path, source: Box::new(source) })
}

/// 原子写入规则文件。
pub fn save_rules(root: &Path, rules: &RulesConfig) -> Result<PathBuf, ConfigError> {
    let path = rules_path(root);
    let body = toml::to_string_pretty(rules)?;
    write_atomic(&path, &body)?;
    Ok(path)
}

/// 规则评估所需的系统上下文快照。
#[derive(Debug, Clone, Default)]
pub struct RuleContext {
    /// 小写进程名集合（例如 `"cyberpunk2077.exe"`）。
    pub running_processes: BTreeSet<String>,
    /// 当前是否接通交流电源；未知时为 `None`。
    pub on_ac: Option<bool>,
    /// 当天本地分钟数（`0..1440`）。
    pub minute_of_day: u16,
}

/// 规则匹配产生的配置档切换建议。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleTransition {
    pub target_profile: String,
    pub active_rule: Option<String>,
}

/// 带防抖与基准配置档恢复的纯状态机评估器。
#[derive(Debug, Default)]
pub struct RuleEvaluator {
    baseline_profile: Option<String>,
    active_rule: Option<String>,
    pending_target: Option<(Option<String>, String)>,
    pending_elapsed_secs: u32,
}

impl RuleEvaluator {
    /// 当用户手动切换配置档时重置当前规则状态并更新基准配置档。
    pub fn reset_baseline(&mut self, profile: Option<String>) {
        self.baseline_profile = profile;
        self.active_rule = None;
        self.pending_target = None;
        self.pending_elapsed_secs = 0;
    }

    #[must_use]
    pub fn active_rule(&self) -> Option<&str> {
        self.active_rule.as_deref()
    }

    /// 推进一次评估（`elapsed_secs` 为距离上次评估经过的秒数）。
    pub fn evaluate(
        &mut self,
        rules: &[AutoProfileRule],
        ctx: &RuleContext,
        current_profile: Option<&str>,
        elapsed_secs: u32,
    ) -> Option<RuleTransition> {
        let matched = highest_priority_match(rules, ctx);
        let desired_rule = matched.map(|rule| rule.name.clone());

        if desired_rule == self.active_rule {
            self.pending_target = None;
            self.pending_elapsed_secs = 0;
            return None;
        }

        let desired_profile = match matched {
            Some(rule) => rule.profile.clone(),
            None => self.baseline_profile.clone()?,
        };
        let debounce = matched.map_or(default_debounce_seconds(), |rule| rule.debounce_seconds);

        let candidate = (desired_rule.clone(), desired_profile.clone());
        if self.pending_target.as_ref() == Some(&candidate) {
            self.pending_elapsed_secs = self.pending_elapsed_secs.saturating_add(elapsed_secs);
        } else {
            self.pending_target = Some(candidate);
            self.pending_elapsed_secs = elapsed_secs;
        }

        if self.pending_elapsed_secs < debounce {
            return None;
        }

        if self.active_rule.is_none() && desired_rule.is_some() {
            self.baseline_profile = current_profile.map(str::to_string);
        }
        self.active_rule = desired_rule.clone();
        self.pending_target = None;
        self.pending_elapsed_secs = 0;
        if self.active_rule.is_none() {
            self.baseline_profile = None;
        }

        Some(RuleTransition { target_profile: desired_profile, active_rule: desired_rule })
    }
}

fn highest_priority_match<'a>(
    rules: &'a [AutoProfileRule],
    ctx: &RuleContext,
) -> Option<&'a AutoProfileRule> {
    rules
        .iter()
        .filter(|rule| rule.enabled && trigger_matches(&rule.trigger, ctx))
        .max_by_key(|rule| rule.priority)
}

fn trigger_matches(trigger: &RuleTrigger, ctx: &RuleContext) -> bool {
    match trigger {
        RuleTrigger::ProcessRunning { names } => names
            .iter()
            .any(|name| !name.is_empty() && ctx.running_processes.contains(&name.to_ascii_lowercase())),
        RuleTrigger::PowerSource { on_ac } => ctx.on_ac == Some(*on_ac),
        RuleTrigger::TimeWindow { start, end } => {
            let (Some(start_min), Some(end_min)) = (parse_hhmm(start), parse_hhmm(end)) else {
                return false;
            };
            if start_min <= end_min {
                ctx.minute_of_day >= start_min && ctx.minute_of_day < end_min
            } else {
                ctx.minute_of_day >= start_min || ctx.minute_of_day < end_min
            }
        }
    }
}

fn parse_hhmm(raw: &str) -> Option<u16> {
    let (h, m) = raw.trim().split_once(':')?;
    let hour: u16 = h.parse().ok()?;
    let minute: u16 = m.parse().ok()?;
    if hour < 24 && minute < 60 { Some(hour * 60 + minute) } else { None }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn process_rule(name: &str, profile: &str, priority: i32, debounce: u32) -> AutoProfileRule {
        AutoProfileRule {
            name: name.into(),
            profile: profile.into(),
            enabled: true,
            priority,
            debounce_seconds: debounce,
            trigger: RuleTrigger::ProcessRunning { names: vec!["game.exe".into()] },
        }
    }

    #[test]
    fn process_rule_switches_after_debounce_and_restores_baseline() {
        let rules = vec![process_rule("Game", "performance", 10, 4)];
        let mut eval = RuleEvaluator::default();
        let mut ctx = RuleContext::default();
        ctx.running_processes.insert("game.exe".into());

        // 未达防抖时间不切换
        assert_eq!(eval.evaluate(&rules, &ctx, Some("quiet"), 2), None);
        // 达到防抖时间切换到 performance
        let transition = eval.evaluate(&rules, &ctx, Some("quiet"), 2).expect("should switch");
        assert_eq!(transition.target_profile, "performance");
        assert_eq!(transition.active_rule.as_deref(), Some("Game"));

        // 进程退出后经过默认防抖（5s）恢复基准 quiet
        ctx.running_processes.clear();
        assert_eq!(eval.evaluate(&rules, &ctx, Some("performance"), 3), None);
        let back = eval.evaluate(&rules, &ctx, Some("performance"), 3).expect("should restore");
        assert_eq!(back.target_profile, "quiet");
        assert_eq!(back.active_rule, None);
    }

    #[test]
    fn overnight_time_window_matches_correctly() {
        let rule = AutoProfileRule {
            name: "Night".into(),
            profile: "silent".into(),
            enabled: true,
            priority: 1,
            debounce_seconds: 0,
            trigger: RuleTrigger::TimeWindow { start: "22:00".into(), end: "07:00".into() },
        };
        let mut ctx = RuleContext { minute_of_day: 23 * 60, ..Default::default() };
        assert!(trigger_matches(&rule.trigger, &ctx));
        ctx.minute_of_day = 6 * 60 + 30;
        assert!(trigger_matches(&rule.trigger, &ctx));
        ctx.minute_of_day = 12 * 60;
        assert!(!trigger_matches(&rule.trigger, &ctx));
    }

    #[test]
    fn higher_priority_wins_when_multiple_rules_match() {
        let rules = vec![
            AutoProfileRule {
                name: "AC".into(),
                profile: "balanced".into(),
                enabled: true,
                priority: 1,
                debounce_seconds: 0,
                trigger: RuleTrigger::PowerSource { on_ac: true },
            },
            process_rule("Game", "turbo", 10, 0),
        ];
        let mut ctx = RuleContext { on_ac: Some(true), ..Default::default() };
        ctx.running_processes.insert("game.exe".into());
        let mut eval = RuleEvaluator::default();
        let transition = eval.evaluate(&rules, &ctx, Some("default"), 1).unwrap();
        assert_eq!(transition.target_profile, "turbo");
        assert_eq!(transition.active_rule.as_deref(), Some("Game"));
    }
}
