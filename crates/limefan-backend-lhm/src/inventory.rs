// SPDX-License-Identifier: GPL-3.0-or-later
//! 把 sidecar 报上来的传感器清单翻译成**我们的**硬件模型。
//!
//! 这一层刻意全部是纯函数：sidecar 只负责"把 LHM 看到的东西原样说出来"，
//! 而"哪些算温度源""哪个控制点和哪个转速传感器配对""哪些控制点可写"这类语义
//! 全部在这里决定——因为这里能在 Linux 上跑测试，C# 那边只能靠手工验。

use std::collections::{BTreeMap, BTreeSet};

use limefan_core::{SensorId, SensorKind};
use limefan_engine::hardware::{ControlInfo, SensorInfo};
use limefan_ipc::SensorDto;

/// sidecar 的传感器清单，翻译之后的样子。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    /// 只读传感器（温度 + 转速 + 其它）。
    pub sensors: Vec<SensorInfo>,
    /// 可写的控制点。
    pub controls: Vec<ControlInfo>,
    /// 控制点 → 配对的转速传感器。
    pub paired: BTreeMap<SensorId, SensorId>,
    pub temp_ids: BTreeSet<SensorId>,
    pub rpm_ids: BTreeSet<SensorId>,
    pub control_ids: BTreeSet<SensorId>,
}

impl Inventory {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.sensors.is_empty() && self.controls.is_empty()
    }

    #[must_use]
    pub fn counts(&self) -> (usize, usize, usize) {
        (self.temp_ids.len(), self.rpm_ids.len(), self.control_ids.len())
    }
}

/// LHM 的 `SensorType` 名字 → 我们的种类。
///
/// `Control` 单独处理：它只有在 `sensor.Control != null` 时才是可写的控制点，
/// 否则只是一个只读的百分比读数，归到 `Other`。
#[must_use]
pub fn sensor_kind(dto: &SensorDto) -> SensorKind {
    match dto.kind.as_str() {
        "Temperature" => SensorKind::Temperature,
        "Fan" => SensorKind::Rpm,
        "Control" if dto.controllable => SensorKind::Control,
        _ => SensorKind::Other,
    }
}

/// 从控制点 id 推出配对的转速传感器 id。
///
/// LHM 的命名是规律的：`/lpc/nct6687d/control/0` 对应 `/lpc/nct6687d/fan/0`，
/// 显卡上则是 `/gpu-nvidia/0/control/0` ↔ `/gpu-nvidia/0/fan/0`。
/// 只替换路径里 `control` 那一段，不做字符串搜索——否则
/// `/lpc/controler/temperature/0` 这种 id 会被误伤。
#[must_use]
pub fn paired_fan_id(control_id: &str) -> Option<String> {
    let (head, index) = control_id.rsplit_once('/')?;
    let (prefix, segment) = head.rsplit_once('/')?;
    (segment == "control").then(|| format!("{prefix}/fan/{index}"))
}

/// 翻译清单。
#[must_use]
pub fn build_inventory(sensors: &[SensorDto]) -> Inventory {
    let mut inventory = Inventory::default();

    // 第一遍：只读传感器
    for dto in sensors {
        let kind = sensor_kind(dto);
        if kind == SensorKind::Control {
            continue; // 控制点单独处理
        }
        if kind == SensorKind::Temperature {
            inventory.temp_ids.insert(dto.id.clone());
        } else if kind == SensorKind::Rpm {
            inventory.rpm_ids.insert(dto.id.clone());
        }
        inventory.sensors.push(SensorInfo {
            id: dto.id.clone(),
            name: dto.name.clone(),
            origin: dto.hardware.clone(),
            kind,
        });
    }

    // 第二遍：控制点（配对需要先知道全部转速传感器）
    for dto in sensors {
        if sensor_kind(dto) != SensorKind::Control {
            continue;
        }
        inventory.control_ids.insert(dto.id.clone());
        // `restore_default` 对 LHM 总是可用的：`Control.SetDefault()` 会把
        // 控制权交还给 BIOS / 显卡固件。真正麻烦的是"什么时候不该写 0%"
        // （NVIDIA 的 zero-RPM），那是控制配置的事，不是硬件能力。
        inventory.controls.push(ControlInfo {
            id: dto.id.clone(),
            name: dto.name.clone(),
            origin: dto.hardware.clone(),
            paired_rpm: None,
            supports_restore: true,
        });
        if let Some(fan_id) = paired_fan_id(&dto.id)
            && inventory.rpm_ids.contains(&fan_id)
        {
            inventory.paired.insert(dto.id.clone(), fan_id.clone());
            if let Some(control) = inventory.controls.last_mut() {
                control.paired_rpm = Some(fan_id);
            }
        }
    }

    // 输出顺序稳定，UI 与测试都依赖它。
    inventory.sensors.sort_by(|a, b| a.id.cmp(&b.id));
    inventory.controls.sort_by(|a, b| a.id.cmp(&b.id));
    inventory
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dto(id: &str, kind: &str, controllable: bool) -> SensorDto {
        SensorDto {
            id: id.into(),
            name: id.rsplit('/').next().unwrap_or(id).into(),
            hardware: "测试硬件".into(),
            kind: kind.into(),
            controllable,
        }
    }

    #[test]
    fn kind_mapping() {
        assert_eq!(sensor_kind(&dto("/a", "Temperature", false)), SensorKind::Temperature);
        assert_eq!(sensor_kind(&dto("/a", "Fan", false)), SensorKind::Rpm);
        assert_eq!(sensor_kind(&dto("/a", "Control", true)), SensorKind::Control);
        assert_eq!(sensor_kind(&dto("/a", "Control", false)), SensorKind::Other);
        assert_eq!(sensor_kind(&dto("/a", "Voltage", false)), SensorKind::Other);
        assert_eq!(sensor_kind(&dto("/a", "Power", false)), SensorKind::Other);
    }

    #[test]
    fn pairing_replaces_only_the_control_segment() {
        assert_eq!(paired_fan_id("/lpc/nct6687d/control/0").as_deref(), Some("/lpc/nct6687d/fan/0"));
        assert_eq!(paired_fan_id("/gpu-nvidia/0/control/1").as_deref(), Some("/gpu-nvidia/0/fan/1"));
        assert_eq!(paired_fan_id("/lpc/controler/control/0").as_deref(), Some("/lpc/controler/fan/0"));
        assert_eq!(paired_fan_id("/lpc/controler/temperature/0"), None);
        assert_eq!(paired_fan_id("/lpc/nct6687d/control"), None);
        assert_eq!(paired_fan_id("control/0"), None);
        assert_eq!(paired_fan_id(""), None);
    }

    #[test]
    fn inventory_pairs_control_with_its_fan() {
        let sensors = vec![
            dto("/lpc/nct6687d/temperature/0", "Temperature", false),
            dto("/lpc/nct6687d/fan/0", "Fan", false),
            dto("/lpc/nct6687d/control/0", "Control", true),
        ];
        let inventory = build_inventory(&sensors);
        assert_eq!(inventory.counts(), (1, 1, 1));
        assert_eq!(inventory.paired["/lpc/nct6687d/control/0"], "/lpc/nct6687d/fan/0");
        assert_eq!(inventory.controls[0].paired_rpm.as_deref(), Some("/lpc/nct6687d/fan/0"));
    }

    #[test]
    fn control_without_a_matching_fan_has_no_pair() {
        let sensors =
            vec![dto("/lpc/nct6687d/fan/0", "Fan", false), dto("/lpc/nct6687d/control/3", "Control", true)];
        let inventory = build_inventory(&sensors);
        assert!(inventory.paired.is_empty());
        assert_eq!(inventory.controls[0].paired_rpm, None);
        assert!(inventory.controls[0].supports_restore);
    }

    #[test]
    fn read_only_control_sensors_are_not_controls() {
        let sensors = vec![dto("/lpc/x/control/9", "Control", false)];
        let inventory = build_inventory(&sensors);
        assert!(inventory.controls.is_empty());
        assert!(inventory.control_ids.is_empty());
        // 但它仍然作为一个读数存在，只是种类是 Other
        assert_eq!(inventory.sensors.len(), 1);
        assert_eq!(inventory.sensors[0].kind, SensorKind::Other);
    }

    #[test]
    fn inventory_order_is_stable() {
        let sensors = vec![
            dto("/z/temperature/0", "Temperature", false),
            dto("/a/temperature/0", "Temperature", false),
            dto("/m/control/0", "Control", true),
            dto("/b/control/0", "Control", true),
        ];
        let inventory = build_inventory(&sensors);
        let sensor_ids: Vec<&str> = inventory.sensors.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(sensor_ids, vec!["/a/temperature/0", "/z/temperature/0"]);
        let control_ids: Vec<&str> = inventory.controls.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(control_ids, vec!["/b/control/0", "/m/control/0"]);
    }

    #[test]
    fn empty_input_gives_empty_inventory() {
        assert!(build_inventory(&[]).is_empty());
    }

    #[test]
    fn fan_inventory_reports_the_identifier_verbatim() {
        // 配置里的主键就是 LHM 的 identifier，一个字符都不能改
        let sensors = vec![dto("/amdcpu/0/temperature/2", "Temperature", false)];
        assert_eq!(build_inventory(&sensors).sensors[0].id, "/amdcpu/0/temperature/2");
    }
}
