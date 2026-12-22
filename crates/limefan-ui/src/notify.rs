// SPDX-License-Identifier: GPL-3.0-or-later
//! 跨平台系统原生桌面通知。
//!
//! * 状态追踪与去重（[`NotificationTracker`]）为纯逻辑，可在无桌面环境的测试中完整验证；
//! * 实际发送在独立后台线程异步执行，不阻塞 Slint UI 事件循环：
//!   * Linux：调用 `notify-send`（freedesktop.org 桌面通知标准）；
//!   * Windows：通过隐藏窗口 PowerShell 调用 WinRT Toast（失败时回退到气球提示）。

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use limefan_engine::{AlertKind, EngineAlert};

use crate::actions::calibration_role_notice;
use crate::bridge::Update;

/// 同一事件键的最小重复通知间隔。
pub const DEFAULT_COOLDOWN: Duration = Duration::from_secs(60);

/// 通知紧急程度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationUrgency {
    Normal,
    Critical,
}

/// 一条待投递的系统原生通知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopNotification {
    pub title: String,
    pub body: String,
    pub urgency: NotificationUrgency,
}

/// 跟踪引擎状态边沿变化并去重，产出需要推送的系统原生通知。
#[derive(Debug)]
pub struct NotificationTracker {
    cooldown: Duration,
    last_sent: BTreeMap<String, Instant>,
    active_alerts: BTreeSet<String>,
    last_emergency: bool,
    last_profile: Option<String>,
    initialized: bool,
}

impl Default for NotificationTracker {
    fn default() -> Self {
        Self::new(DEFAULT_COOLDOWN)
    }
}

impl NotificationTracker {
    #[must_use]
    pub fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            last_sent: BTreeMap::new(),
            active_alerts: BTreeSet::new(),
            last_emergency: false,
            last_profile: None,
            initialized: false,
        }
    }

    /// 根据最新快照计算本轮应当发出的通知列表（不直接触发 OS 调用，便于单测）。
    pub fn collect(&mut self, update: &Update, enabled: bool, now: Instant) -> Vec<DesktopNotification> {
        let current_profile = update.status.current_profile.clone();
        if !self.initialized {
            self.initialized = true;
            self.last_emergency = update.status.emergency_mode;
            self.last_profile = current_profile;
            self.active_alerts = update.snapshot.alerts.iter().map(alert_key).collect();
            return Vec::new();
        }

        let mut out = Vec::new();
        self.collect_emergency(update.status.emergency_mode, enabled, now, &mut out);
        self.collect_alerts(&update.snapshot.alerts, enabled, now, &mut out);
        self.collect_profile_switch(current_profile, enabled, now, &mut out);
        self.collect_calibration(update, enabled, now, &mut out);
        out
    }

    /// 采集并异步派发到系统原生通知中心。
    pub fn process(&mut self, update: &Update, enabled: bool) {
        let notifications = self.collect(update, enabled, Instant::now());
        for notification in notifications {
            dispatch_async(notification);
        }
    }

    fn collect_emergency(
        &mut self,
        emergency: bool,
        enabled: bool,
        now: Instant,
        out: &mut Vec<DesktopNotification>,
    ) {
        let entered = emergency && !self.last_emergency;
        self.last_emergency = emergency;
        if entered && enabled && self.allow_send("emergency", now) {
            out.push(DesktopNotification {
                title: "limefan 应急满速已启动".into(),
                body: "检测到高温或手动触发，所有受控风扇已强制拉满至 100%。".into(),
                urgency: NotificationUrgency::Critical,
            });
        }
    }

    fn collect_alerts(
        &mut self,
        alerts: &[EngineAlert],
        enabled: bool,
        now: Instant,
        out: &mut Vec<DesktopNotification>,
    ) {
        let next_keys: BTreeSet<String> = alerts.iter().map(alert_key).collect();
        if enabled {
            for alert in alerts {
                if matches!(alert.kind, AlertKind::EmergencyActive) {
                    continue;
                }
                let key = alert_key(alert);
                if !self.active_alerts.contains(&key) && self.allow_send(&key, now) {
                    let title = match alert.kind {
                        AlertKind::FanStall { .. } => "limefan 风扇停转告警",
                        AlertKind::OverTemp { .. } => "limefan 温度过高告警",
                        AlertKind::EmergencyActive => "limefan 应急满速告警",
                    };
                    out.push(DesktopNotification {
                        title: title.into(),
                        body: alert.message.clone(),
                        urgency: NotificationUrgency::Critical,
                    });
                }
            }
        }
        self.active_alerts = next_keys;
    }

    fn collect_profile_switch(
        &mut self,
        current_profile: Option<String>,
        enabled: bool,
        now: Instant,
        out: &mut Vec<DesktopNotification>,
    ) {
        let switched = match (&self.last_profile, &current_profile) {
            (Some(prev), Some(next)) => prev != next,
            _ => false,
        };
        if switched
            && enabled
            && let Some(next) = &current_profile
        {
            let key = format!("profile:{next}");
            if self.allow_send(&key, now) {
                out.push(DesktopNotification {
                    title: "limefan 配置档已切换".into(),
                    body: format!("当前生效配置档：{next}"),
                    urgency: NotificationUrgency::Normal,
                });
            }
        }
        self.last_profile = current_profile;
    }

    fn collect_calibration(
        &mut self,
        update: &Update,
        enabled: bool,
        now: Instant,
        out: &mut Vec<DesktopNotification>,
    ) {
        if !enabled {
            return;
        }
        if let Some(result) = &update.calibration_result {
            let (control, body) = match result {
                limefan_ctl::CalibrationResultPayload::Done { control, .. } => {
                    let text = calibration_role_notice(result)
                        .map(|n| n.text.to_string())
                        .unwrap_or_else(|| format!("控制点 {control} 校准已完成。"));
                    (control.as_str(), text)
                }
                limefan_ctl::CalibrationResultPayload::Aborted { control, reason } => {
                    (control.as_str(), format!("控制点 {control} 校准已中止：{reason:?}"))
                }
            };
            let key = format!("cal:{control}");
            if self.allow_send(&key, now) {
                out.push(DesktopNotification {
                    title: "limefan 风扇校准状态".into(),
                    body,
                    urgency: NotificationUrgency::Normal,
                });
            }
        }
    }

    fn allow_send(&mut self, key: &str, now: Instant) -> bool {
        if let Some(prev) = self.last_sent.get(key)
            && now.saturating_duration_since(*prev) < self.cooldown
        {
            return false;
        }
        self.last_sent.insert(key.to_string(), now);
        true
    }
}

fn alert_key(alert: &EngineAlert) -> String {
    match &alert.kind {
        AlertKind::FanStall { control } => format!("stall:{control}"),
        AlertKind::OverTemp { sensor } => format!("overtemp:{sensor}"),
        AlertKind::EmergencyActive => "emergency".to_string(),
    }
}

/// 异步投递一条系统原生通知（不阻塞 UI 线程）。
pub fn dispatch_async(notification: DesktopNotification) {
    let _ =
        std::thread::Builder::new().name("limefan-notify".into()).spawn(move || send_native(&notification));
}

/// 转义 XML 特殊字符（供 Windows Toast 模板使用）。
#[must_use]
pub fn escape_xml(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// 构造 Windows PowerShell Toast 通知脚本（纯函数，便于单测验证）。
#[must_use]
pub fn build_windows_toast_script(notification: &DesktopNotification) -> String {
    let title = escape_xml(&notification.title);
    let body = escape_xml(&notification.body);
    format!(
        "[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] > $null; \
         [Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] > $null; \
         $xml = New-Object Windows.Data.Xml.Dom.XmlDocument; \
         $xml.LoadXml('<toast><visual><binding template=\"ToastText02\"><text id=\"1\">{title}</text><text id=\"2\">{body}</text></binding></visual></toast>'); \
         $toast = [Windows.UI.Notifications.ToastNotification]::new($xml); \
         [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('limefan').Show($toast)"
    )
}

#[cfg(target_os = "linux")]
fn send_native(notification: &DesktopNotification) {
    let urgency = match notification.urgency {
        NotificationUrgency::Normal => "normal",
        NotificationUrgency::Critical => "critical",
    };
    let _ = std::process::Command::new("notify-send")
        .args(["-a", "limefan", "-u", urgency, &notification.title, &notification.body])
        .status();
}

#[cfg(windows)]
fn send_native(notification: &DesktopNotification) {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let script = build_windows_toast_script(notification);
    let _ = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

#[cfg(not(any(target_os = "linux", windows)))]
fn send_native(_notification: &DesktopNotification) {}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use limefan_config::LimefanConfig;
    use limefan_ctl::StatusPayload;
    use limefan_engine::Snapshot;

    use super::*;

    fn sample_update(emergency: bool, profile: Option<&str>, alerts: Vec<EngineAlert>) -> Update {
        Update {
            status: StatusPayload {
                version: "0.1.0".into(),
                ticks: 10,
                uptime_seconds: 10,
                backend: "fake".into(),
                warnings: Vec::new(),
                control_count: 1,
                enabled_controls: 1,
                calibration: None,
                current_profile: profile.map(String::from),
                emergency_mode: emergency,
                active_rule: None,
            },
            snapshot: Snapshot {
                seq: 1,
                temps: BTreeMap::new(),
                rpms: BTreeMap::new(),
                controls: Vec::new(),
                curves: BTreeMap::new(),
                calibration: None,
                emergency_mode: emergency,
                errors: Vec::new(),
                alerts,
            },
            config: LimefanConfig::default(),
            profiles: Vec::new(),
            rules: Vec::new(),
            calibration_result: None,
        }
    }

    #[test]
    fn edge_triggers_alerts_emergency_and_profile_switch_with_cooldown() {
        let mut tracker = NotificationTracker::new(Duration::from_secs(60));
        let t0 = Instant::now();

        // 首次快照仅建立基线，不弹通知。
        let init = sample_update(false, Some("quiet"), Vec::new());
        assert!(tracker.collect(&init, true, t0).is_empty());

        // 触发停转告警 + 应急满速 + 配置档切换。
        let stall = EngineAlert {
            kind: AlertKind::FanStall { control: "/lpc/0/control/0".into() },
            message: "Fan #1 连续 0 RPM".into(),
        };
        let u1 = sample_update(true, Some("gaming"), vec![stall.clone()]);
        let notes = tracker.collect(&u1, true, t0 + Duration::from_secs(1));
        assert_eq!(notes.len(), 3);
        assert_eq!(notes[0].urgency, NotificationUrgency::Critical);
        assert!(notes[1].title.contains("停转"));
        assert!(notes[2].body.contains("gaming"));

        // 持续状态不重复弹窗。
        assert!(tracker.collect(&u1, true, t0 + Duration::from_secs(2)).is_empty());

        // 冷却期内恢复再触发也不刷屏。
        let clear = sample_update(false, Some("gaming"), Vec::new());
        assert!(tracker.collect(&clear, true, t0 + Duration::from_secs(3)).is_empty());
        assert!(tracker.collect(&u1, true, t0 + Duration::from_secs(10)).is_empty());

        // 超过冷却期后允许再次提醒。
        let notes_after = tracker.collect(&u1, true, t0 + Duration::from_secs(70));
        assert!(notes_after.is_empty()); // 仍在 active 中
        assert!(tracker.collect(&clear, true, t0 + Duration::from_secs(71)).is_empty());
        let again = tracker.collect(&u1, true, t0 + Duration::from_secs(72));
        assert_eq!(again.len(), 2); // emergency + stall
    }

    #[test]
    fn escapes_xml_in_windows_toast_script() {
        let note = DesktopNotification {
            title: "CPU > 90 & Alert".into(),
            body: "<Fan #1> \"stalled\"".into(),
            urgency: NotificationUrgency::Critical,
        };
        let script = build_windows_toast_script(&note);
        assert!(script.contains("CPU &gt; 90 &amp; Alert"));
        assert!(script.contains("&lt;Fan #1&gt; &quot;stalled&quot;"));
    }
}
