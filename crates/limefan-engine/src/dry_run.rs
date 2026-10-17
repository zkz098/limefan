// SPDX-License-Identifier: GPL-3.0-or-later
//! 只读包装：[`DryRunHardware`] 转发全部读取，把写入记下来但不真的写。
//!
//! 存在的理由很直接 —— **写 PWM 是这套软件里唯一有物理后果的操作**。
//! 用户第一次把真实配置指向自己的机器时，应该能先看到"它打算怎么控"，
//! 而不是直接把风扇拉起来：
//!
//! ```text
//! limefan sim --backend lhm            # 空跑：算出并打印，但不写寄存器
//! limefan sim --backend lhm --apply    # 真的开始控
//! ```
//!
//! 它同时也是"引擎只通过 [`Hardware`] 说话"这件事的一次验收：如果引擎偷偷绕过
//! trait 去写硬件，这个包装就挡不住了——而这种设计错误应当在代码评审时被发现。

use std::time::Instant;

use limefan_core::SensorId;

use crate::hardware::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo};

/// 一次被拦下来的写入。
#[derive(Debug, Clone, PartialEq)]
pub struct DryRunWrite {
    pub id: SensorId,
    pub percent: f32,
    pub force: bool,
    /// 相对于包装创建时刻的偏移（便于打印时间线）。
    pub at: std::time::Duration,
}

/// 只读包装。
#[derive(Debug)]
pub struct DryRunHardware<H> {
    inner: H,
    started: Instant,
    writes: Vec<DryRunWrite>,
    restores: Vec<SensorId>,
}

impl<H: Hardware> DryRunHardware<H> {
    #[must_use]
    pub fn new(inner: H) -> Self {
        Self { inner, started: Instant::now(), writes: Vec::new(), restores: Vec::new() }
    }

    /// 被拦下来的写入（按发生顺序）。
    #[must_use]
    pub fn writes(&self) -> &[DryRunWrite] {
        &self.writes
    }

    /// 被拦下来的"交还固件"。
    #[must_use]
    pub fn restores(&self) -> &[SensorId] {
        &self.restores
    }

    #[must_use]
    pub fn into_inner(self) -> H {
        self.inner
    }
}

impl<H: Hardware> Hardware for DryRunHardware<H> {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn open(&mut self) -> Result<(), HwError> {
        self.inner.open()
    }

    fn close(&mut self) {
        self.inner.close();
    }

    fn sensors(&self) -> Vec<SensorInfo> {
        self.inner.sensors()
    }

    fn controls(&self) -> Vec<ControlInfo> {
        self.inner.controls()
    }

    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        self.inner.refresh()
    }

    fn set_percent(&mut self, id: &SensorId, percent: f32, force: bool) -> Result<(), HwError> {
        self.writes.push(DryRunWrite { id: id.clone(), percent, force, at: self.started.elapsed() });
        Ok(())
    }

    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError> {
        self.restores.push(id.clone());
        Ok(())
    }

    fn report(&self) -> String {
        format!(
            "{}\n（空跑模式：{} 次写入与 {} 次交还固件被拦下，没有碰硬件）",
            self.inner.report(),
            self.writes.len(),
            self.restores.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockHardware;

    #[test]
    fn reads_pass_through_and_writes_are_recorded() {
        let mut hardware = DryRunHardware::new(MockHardware::typical());
        hardware.open().unwrap();
        assert_eq!(hardware.sensors().len(), 4, "读取必须原样转发");
        assert_eq!(hardware.controls().len(), 2);
        assert_eq!(hardware.refresh().unwrap().temps.len(), 2);

        let id = "/lpc/nct6687d/control/0".to_string();
        hardware.set_percent(&id, 42.0, true).unwrap();
        hardware.restore_default(&id).unwrap();

        assert_eq!(hardware.writes().len(), 1);
        assert_eq!(hardware.writes()[0].percent, 42.0);
        assert!(hardware.writes()[0].force);
        assert_eq!(hardware.restores(), std::slice::from_ref(&id));

        // 真正的后端一次也没被写过
        let inner = hardware.into_inner();
        assert!(inner.actions().is_empty(), "空跑模式绝不能碰到硬件：{:?}", inner.actions());
        assert_eq!(inner.hardware_percent(&id), Some(0.0), "硬件状态保持原样");
    }

    #[test]
    fn report_says_it_was_a_dry_run() {
        let mut hardware = DryRunHardware::new(MockHardware::typical());
        hardware.open().unwrap();
        hardware.set_percent(&"/a".to_string(), 10.0, false).unwrap();
        let report = hardware.report();
        assert!(report.contains("空跑模式"), "{report}");
        assert!(report.contains('1'), "{report}");
    }
}
