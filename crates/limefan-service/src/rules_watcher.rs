// SPDX-License-Identifier: GPL-3.0-or-later
//! 场景联动规则的后台评估器：低频采集系统上下文并触发配置档切换。

#![allow(unsafe_code)]

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use limefan_config::{ProfileStore, RuleContext, RuleEvaluator, load_rules};
use limefan_engine::Engine;

use crate::log::Logger;

const POLL_INTERVAL: Duration = Duration::from_secs(3);

pub(crate) struct RulesWatcher {
    store: ProfileStore,
    evaluator: RuleEvaluator,
    active_rule: Arc<Mutex<Option<String>>>,
    paused: Arc<AtomicBool>,
    last_check: Instant,
}

impl RulesWatcher {
    pub(crate) fn new(
        store: ProfileStore,
        active_rule: Arc<Mutex<Option<String>>>,
        paused: Arc<AtomicBool>,
    ) -> Self {
        Self { store, evaluator: RuleEvaluator::default(), active_rule, paused, last_check: Instant::now() }
    }

    pub(crate) fn poll(&mut self, engine: &Arc<Mutex<Engine>>, logger: &Logger) {
        if self.paused.load(Ordering::Relaxed) {
            return;
        }
        let elapsed = self.last_check.elapsed();
        if elapsed < POLL_INTERVAL {
            return;
        }
        self.last_check = Instant::now();

        let Ok(rules_cfg) = load_rules(self.store.root()) else {
            return;
        };
        if rules_cfg.rules.is_empty() && self.evaluator.active_rule().is_none() {
            return;
        }

        let ctx = collect_context();
        let current = self.store.current().ok().flatten();
        let elapsed_secs = elapsed.as_secs().clamp(1, u64::from(u32::MAX)) as u32;

        let Some(transition) =
            self.evaluator.evaluate(&rules_cfg.rules, &ctx, current.as_deref(), elapsed_secs)
        else {
            return;
        };

        let Ok(config) = self.store.load(&transition.target_profile) else {
            logger.warn(format!("场景规则试图切换到不存在的配置档：{}", transition.target_profile));
            return;
        };

        let applied = {
            let mut guard = engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.apply_config(config)
        };
        match applied {
            Ok(_) => {
                let _ = self.store.set_current(Some(&transition.target_profile));
                if let Ok(mut slot) = self.active_rule.lock() {
                    *slot = transition.active_rule.clone();
                }
                match &transition.active_rule {
                    Some(rule) => logger.info(format!(
                        "场景规则「{rule}」命中，已切换配置档 → {}",
                        transition.target_profile
                    )),
                    None => {
                        logger.info(format!("场景规则退出，已恢复基准配置档 → {}", transition.target_profile))
                    }
                }
            }
            Err(error) => {
                logger.warn(format!("场景规则切换配置档 {} 失败：{error}", transition.target_profile));
            }
        }
    }
}

fn collect_context() -> RuleContext {
    RuleContext {
        running_processes: running_processes(),
        on_ac: power_on_ac(),
        minute_of_day: local_minute_of_day(),
    }
}

#[cfg(windows)]
fn running_processes() -> BTreeSet<String> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };

    let mut set = BTreeSet::new();
    // SAFETY: 标准 Win32 ToolHelp 快照枚举进程，缓冲区固定大小且以 NUL 结尾。
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return set;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if !name.is_empty() {
                    set.insert(name.to_ascii_lowercase());
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
    }
    set
}

#[cfg(not(windows))]
fn running_processes() -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().chars().all(|c| c.is_ascii_digit())
                && let Ok(comm) = std::fs::read_to_string(entry.path().join("comm"))
            {
                let trimmed = comm.trim();
                if !trimmed.is_empty() {
                    set.insert(trimmed.to_ascii_lowercase());
                }
            }
        }
    }
    set
}

#[cfg(windows)]
fn power_on_ac() -> Option<bool> {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    // SAFETY: 传入已清零的 `SYSTEM_POWER_STATUS`。
    unsafe {
        let mut status: SYSTEM_POWER_STATUS = std::mem::zeroed();
        if GetSystemPowerStatus(&mut status) == 0 {
            return None;
        }
        match status.ACLineStatus {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
}

#[cfg(not(windows))]
fn power_on_ac() -> Option<bool> {
    None
}

#[cfg(windows)]
fn local_minute_of_day() -> u16 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    // SAFETY: `GetLocalTime` 写入有效 `SYSTEMTIME` 结构。
    unsafe {
        let mut st: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut st);
        st.wHour * 60 + st.wMinute
    }
}

#[cfg(not(windows))]
fn local_minute_of_day() -> u16 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `localtime_r` 写入线程安全的栈上 `tm`。
    unsafe {
        if libc::localtime_r(&secs, &mut tm).is_null() {
            return 0;
        }
    }
    (tm.tm_hour.max(0) as u16) * 60 + (tm.tm_min.max(0) as u16)
}
