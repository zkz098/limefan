// SPDX-License-Identifier: GPL-3.0-or-later
//! UI 表单构造与校准引导辅助逻辑（纯函数，可单测）。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use limefan_config::{AutoProfileRule, CustomSensorEntry, RuleTrigger};
use limefan_core::{ChannelRole, CustomSensorConfig, MixFunction};
use limefan_ctl::CalibrationResultPayload;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::bridge::{Bridge, UiCommand};
use crate::ui::{MainWindow, Notice, TrayIcon};

/// 根据对话框输入构造自定义传感器配置。
pub fn build_custom_sensor(
    name: &str,
    kind: &str,
    source: &str,
    param: &str,
) -> Result<CustomSensorEntry, String> {
    let trimmed_name = name.trim();
    if trimmed_name.is_empty() {
        return Err("传感器名称不能为空".into());
    }
    let trimmed_source = source.trim();
    let trimmed_param = param.trim();

    let config = match kind {
        "time_average" => {
            if trimmed_source.is_empty() {
                return Err("请选择基础温度传感器".into());
            }
            let window = trimmed_param.parse::<u32>().unwrap_or(10).max(1);
            CustomSensorConfig::TimeAverage { sensor: trimmed_source.to_string(), window }
        }
        "offset" => {
            if trimmed_source.is_empty() {
                return Err("请选择基础温度传感器".into());
            }
            let offset = trimmed_param.parse::<f32>().map_err(|_| "偏移量必须是数字".to_string())?;
            CustomSensorConfig::Offset { sensor: trimmed_source.to_string(), offset, proportional: false }
        }
        "mix" => {
            if trimmed_source.is_empty() {
                return Err("请选择至少一个基础温度源".into());
            }
            let function = match trimmed_param.to_ascii_lowercase().as_str() {
                "min" => MixFunction::Min,
                "average" | "avg" => MixFunction::Average,
                "sum" => MixFunction::Sum,
                "subtract" | "sub" => MixFunction::Subtract,
                _ => MixFunction::Max,
            };
            let sensors = trimmed_source
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            CustomSensorConfig::Mix { function, sensors, allow_missing: true }
        }
        "file" => {
            if trimmed_param.is_empty() {
                return Err("请输入温度文件路径".into());
            }
            CustomSensorConfig::File { path: PathBuf::from(trimmed_param) }
        }
        other => return Err(format!("未知的自定义传感器类型：{other}")),
    };

    Ok(CustomSensorEntry::new(trimmed_name, config))
}

/// 根据设置页输入构造场景联动规则。
pub fn build_auto_rule(name: &str, profile: &str, kind: &str, arg: &str) -> Result<AutoProfileRule, String> {
    let trimmed_name = name.trim();
    let trimmed_profile = profile.trim();
    let trimmed_arg = arg.trim();
    if trimmed_name.is_empty() || trimmed_profile.is_empty() || trimmed_arg.is_empty() {
        return Err("规则名称、目标配置档和触发参数均不能为空".into());
    }

    let trigger = match kind {
        "process_running" => {
            let names: Vec<String> =
                trimmed_arg.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
            if names.is_empty() {
                return Err("请至少填写一个进程名".into());
            }
            RuleTrigger::ProcessRunning { names }
        }
        "power_source" => {
            let on_ac =
                !matches!(trimmed_arg.to_ascii_lowercase().as_str(), "dc" | "battery" | "false" | "0");
            RuleTrigger::PowerSource { on_ac }
        }
        "time_window" => {
            let (start, end) = trimmed_arg
                .split_once('-')
                .ok_or_else(|| "时间段格式应为 HH:MM-HH:MM，例如 22:00-07:00".to_string())?;
            RuleTrigger::TimeWindow { start: start.trim().to_string(), end: end.trim().to_string() }
        }
        other => return Err(format!("未知的触发条件类型：{other}")),
    };

    Ok(AutoProfileRule {
        name: trimmed_name.to_string(),
        profile: trimmed_profile.to_string(),
        enabled: true,
        priority: 10,
        debounce_seconds: 5,
        trigger,
    })
}

/// 根据刚结束的校准结果生成水泵/空通道引导提示。
#[must_use]
pub fn calibration_role_notice(result: &CalibrationResultPayload) -> Option<Notice> {
    match result {
        CalibrationResultPayload::Done { control, outcome } => match outcome.inferred_role() {
            ChannelRole::Pump => Some(Notice {
                text: format!(
                    "校准完成：{control} 疑似水泵（满载 {} RPM，低占空比不停转）。建议为其绑定独立曲线并保持 0% 停转阈值为禁用。",
                    outcome.max_rpm
                )
                .into(),
                tone: "warning".into(),
            }),
            ChannelRole::Unconnected => Some(Notice {
                text: format!(
                    "校准完成：{control} 全程 0 RPM，疑似未接风扇；可在控制点页将其关闭。"
                )
                .into(),
                tone: "info".into(),
            }),
            ChannelRole::Fan => Some(Notice {
                text: format!(
                    "校准完成：{control}（{} – {} RPM，起步 {}% / 停转 {}%）。",
                    outcome.min_rpm, outcome.max_rpm, outcome.start_percent, outcome.stop_percent
                )
                .into(),
                tone: "info".into(),
            }),
        },
        CalibrationResultPayload::Aborted { control, reason } => Some(Notice {
            text: format!("校准中止：{control}（{reason}）").into(),
            tone: "danger".into(),
        }),
    }
}

/// 绑定水泵/应急/自定义传感器/场景规则/隐藏传感器/首次引导向导相关 UI 回调。
pub fn wire_feature_callbacks(
    window: &MainWindow,
    tray: &TrayIcon,
    bridge: &Bridge,
    rules_cache: Arc<Mutex<Vec<AutoProfileRule>>>,
    snapshot_cache: Arc<Mutex<Option<limefan_engine::Snapshot>>>,
) {
    let b = bridge.clone();
    window.on_emergency_toggled(move |active| b.send(UiCommand::SetEmergencyMode { active }));
    let b = bridge.clone();
    tray.on_emergency_toggled(move |active| b.send(UiCommand::SetEmergencyMode { active }));

    let b = bridge.clone();
    let w = window.as_weak();
    window.on_custom_sensor_created(move |name, kind, source, param| {
        match build_custom_sensor(&name, &kind, &source, &param) {
            Ok(entry) => b.send(UiCommand::CreateCustomSensor { entry }),
            Err(msg) => push_danger_notice(&w, msg),
        }
    });

    let b = bridge.clone();
    window.on_custom_sensor_deleted(move |name| {
        b.send(UiCommand::DeleteCustomSensor { name: name.to_string() });
    });

    let b = bridge.clone();
    let w = window.as_weak();
    let cache = Arc::clone(&rules_cache);
    window.on_rule_created(move |name, profile, kind, arg| {
        match build_auto_rule(&name, &profile, &kind, &arg) {
            Ok(rule) => {
                if let Ok(mut guard) = cache.lock() {
                    guard.retain(|r| r.name != rule.name);
                    guard.push(rule);
                    b.send(UiCommand::SaveRules { rules: guard.clone() });
                }
            }
            Err(msg) => push_danger_notice(&w, msg),
        }
    });

    let b = bridge.clone();
    let cache = Arc::clone(&rules_cache);
    window.on_rule_toggled(move |name, enabled| {
        if let Ok(mut guard) = cache.lock() {
            if let Some(rule) = guard.iter_mut().find(|r| r.name == name.as_str()) {
                rule.enabled = enabled;
            }
            b.send(UiCommand::SaveRules { rules: guard.clone() });
        }
    });

    let b = bridge.clone();
    let cache = rules_cache;
    window.on_rule_deleted(move |name| {
        if let Ok(mut guard) = cache.lock() {
            guard.retain(|r| r.name != name.as_str());
            b.send(UiCommand::SaveRules { rules: guard.clone() });
        }
    });

    let b = bridge.clone();
    window.on_sensor_hidden_toggled(move |id, hidden| {
        b.send(UiCommand::SetSensorHidden { id: id.to_string(), hidden });
    });

    let b = bridge.clone();
    let w = window.as_weak();
    let snaps = snapshot_cache;
    window.on_onboarding_apply_requested(move |include_gpu, hide_suspect| {
        let maybe_snap = snaps.lock().ok().and_then(|g| g.clone());
        if let Some(snap) = maybe_snap {
            let cfg = crate::onboarding::build_onboarding_config(&snap, include_gpu, hide_suspect);
            b.send(UiCommand::ApplyOnboardingConfig { config: cfg });
        } else {
            push_danger_notice(&w, "尚未收到硬件快照，请等待引擎连接后再试。".into());
        }
    });

    let b = bridge.clone();
    let w = window.as_weak();
    window.on_onboarding_import_fancontrol_requested(move |path| {
        let trimmed = path.trim();
        if trimmed.is_empty() {
            push_danger_notice(&w, "请输入 FanControl userConfig.json 的完整路径。".into());
            return;
        }
        b.send(UiCommand::ImportFancontrol {
            path: trimmed.to_string(),
            profile_name: "fancontrol".to_string(),
        });
    });
}

fn push_danger_notice(window: &slint::Weak<MainWindow>, msg: String) {
    if let Some(win) = window.upgrade() {
        let mut notices = win.get_notices().iter().collect::<Vec<_>>();
        notices.push(Notice { text: msg.into(), tone: "danger".into() });
        win.set_notices(ModelRc::new(VecModel::from(notices)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_custom_sensors_and_rules() {
        let sensor = build_custom_sensor("CPU平滑", "time_average", "/cpu/0/temp", "15").unwrap();
        assert_eq!(sensor.name, "CPU平滑");

        let rule = build_auto_rule("游戏", "turbo", "process_running", "cs2.exe, valorant.exe").unwrap();
        assert_eq!(rule.profile, "turbo");
        assert!(matches!(rule.trigger, RuleTrigger::ProcessRunning { names } if names.len() == 2));
    }
}
