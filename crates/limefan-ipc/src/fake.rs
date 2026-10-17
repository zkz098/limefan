// SPDX-License-Identifier: GPL-3.0-or-later
//! 假的 LHM sidecar。
//!
//! 这是让 M1.5 能在 Linux 上被完整验证的关键：协议、客户端、LHM 后端、甚至引擎接上
//! 真实后端的行为，全部可以在没有 Windows、没有 .NET、没有风扇的情况下跑出来。
//!
//! 它有两点不是"桩"而是"模型"：
//!
//! * **占空比 → 转速的分段线性响应**，默认直接采用配置里的校准表，
//!   所以 RPM 模式与校准校验会像在真机上一样工作；
//! * **`force` 语义**：模拟"部分芯片忽略与缓存值相同的写入"，因此
//!   `set(50, force=false)` 重复调用只产生一次真实写入，而 `force=true` 每次都产生。
//!   这条契约同时写在 `lhm-sidecar/README.md` 里，由 C# 侧实现同样的规则。

use std::collections::BTreeMap;

use crate::protocol::{ErrorKind, PROTOCOL_VERSION, Request, Response, SensorDto, SnapshotPayload};
use crate::server::SidecarHandler;

/// 假的 sidecar 状态机。
#[derive(Debug)]
pub struct FakeSidecar {
    sensors: Vec<SensorDto>,
    temps: BTreeMap<String, Option<f32>>,
    rpms: BTreeMap<String, Option<f32>>,
    duties: BTreeMap<String, Option<f32>>,
    /// 控制点 id → `(percent, rpm)` 点集。
    fan_maps: BTreeMap<String, Vec<(f32, f32)>>,
    /// 控制点 id → 配对风扇 id。
    paired: BTreeMap<String, String>,
    requests: Vec<Request>,
    /// "真实写入"的计数：值发生变化或 `force` 才计一次。
    effective_writes: u32,
    /// 下一次请求直接失败（用于测试错误路径）。
    fail_next: Option<(ErrorKind, String)>,
    /// 握手时谎报的协议版本（用于测试版本不匹配）。
    protocol_override: Option<u32>,
    /// 脚本化的温度序列，每次 `snapshot` 消费一帧。
    script: Vec<BTreeMap<String, Option<f32>>>,
    script_cursor: usize,
    driver: String,
    report: String,
}

impl Default for FakeSidecar {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeSidecar {
    #[must_use]
    pub fn new() -> Self {
        Self {
            sensors: Vec::new(),
            temps: BTreeMap::new(),
            rpms: BTreeMap::new(),
            duties: BTreeMap::new(),
            fan_maps: BTreeMap::new(),
            paired: BTreeMap::new(),
            requests: Vec::new(),
            effective_writes: 0,
            fail_next: None,
            protocol_override: None,
            script: Vec::new(),
            script_cursor: 0,
            driver: format!("FakeLhm {PROTOCOL_VERSION}"),
            report: "fake sidecar report\n  Nuvoton NCT6687D\n".to_string(),
        }
    }

    /// 一块 NCT6687D 主板 + 一个 AMD CPU，id 与 `MockHardware::typical()` 一致，
    /// 这样两个后端可以共用同一套配置与期望值。
    #[must_use]
    pub fn with_typical_hardware() -> Self {
        let mut sidecar = Self::new();
        sidecar.add_temperature("/amdcpu/0/temperature/0", "Core (Tctl/Tdie)", "AMD Ryzen 7", 45.0);
        sidecar.add_temperature("/lpc/nct6687d/temperature/0", "System", "Nuvoton NCT6687D", 35.0);
        sidecar.add_fan("/lpc/nct6687d/fan/0", "CPU Fan", "Nuvoton NCT6687D", 900.0);
        sidecar.add_fan("/lpc/nct6687d/fan/1", "System Fan #1", "Nuvoton NCT6687D", 600.0);
        sidecar.add_control(
            "/lpc/nct6687d/control/0",
            "CPU Fan",
            "Nuvoton NCT6687D",
            Some("/lpc/nct6687d/fan/0"),
            900.0,
            2200.0,
        );
        sidecar.add_control(
            "/lpc/nct6687d/control/1",
            "System Fan #1",
            "Nuvoton NCT6687D",
            Some("/lpc/nct6687d/fan/1"),
            600.0,
            1500.0,
        );
        sidecar
    }

    pub fn add_temperature(&mut self, id: &str, name: &str, hardware: &str, value: f32) {
        self.sensors.push(SensorDto {
            id: id.into(),
            name: name.into(),
            hardware: hardware.into(),
            kind: "Temperature".into(),
            controllable: false,
        });
        self.temps.insert(id.into(), Some(value));
    }

    pub fn add_fan(&mut self, id: &str, name: &str, hardware: &str, rpm: f32) {
        self.sensors.push(SensorDto {
            id: id.into(),
            name: name.into(),
            hardware: hardware.into(),
            kind: "Fan".into(),
            controllable: false,
        });
        self.rpms.insert(id.into(), Some(rpm));
    }

    pub fn add_control(
        &mut self,
        id: &str,
        name: &str,
        hardware: &str,
        paired_fan: Option<&str>,
        rpm_at_zero: f32,
        rpm_at_full: f32,
    ) {
        self.sensors.push(SensorDto {
            id: id.into(),
            name: name.into(),
            hardware: hardware.into(),
            kind: "Control".into(),
            controllable: true,
        });
        self.duties.insert(id.into(), Some(0.0));
        self.fan_maps.insert(id.into(), vec![(0.0, rpm_at_zero), (100.0, rpm_at_full)]);
        if let Some(fan) = paired_fan {
            self.paired.insert(id.into(), fan.into());
        }
    }

    /// 追加一个只读的 `Control` 传感器（`sensor.Control == null` 的情形）。
    pub fn add_read_only_control(&mut self, id: &str, name: &str, hardware: &str) {
        self.sensors.push(SensorDto {
            id: id.into(),
            name: name.into(),
            hardware: hardware.into(),
            kind: "Control".into(),
            controllable: false,
        });
        self.duties.insert(id.into(), Some(12.0));
    }

    /// 从清单里彻底移除一个传感器（模拟硬件被拔掉 / 驱动换了 id）。
    pub fn remove_sensor(&mut self, id: &str) {
        self.sensors.retain(|sensor| sensor.id != id);
        self.temps.remove(id);
        self.rpms.remove(id);
        self.duties.remove(id);
        self.fan_maps.remove(id);
        self.paired.remove(id);
    }

    pub fn set_temperature(&mut self, id: &str, value: Option<f32>) {
        self.temps.insert(id.into(), value);
    }

    /// 直接指定风扇的 %→RPM 响应（分段线性）。
    pub fn set_fan_map(&mut self, id: &str, mut points: Vec<(f32, f32)>) {
        points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        self.fan_maps.insert(id.into(), points);
    }

    /// 装入温度脚本，每次 `snapshot` 消费一帧，用完后保持最后一帧。
    pub fn set_script(&mut self, script: Vec<BTreeMap<String, Option<f32>>>) {
        self.script = script;
        self.script_cursor = 0;
    }

    pub fn fail_next(&mut self, kind: ErrorKind, message: impl Into<String>) {
        self.fail_next = Some((kind, message.into()));
    }

    pub fn override_protocol(&mut self, protocol: u32) {
        self.protocol_override = Some(protocol);
    }

    #[must_use]
    pub fn requests(&self) -> &[Request] {
        &self.requests
    }

    #[must_use]
    pub fn effective_writes(&self) -> u32 {
        self.effective_writes
    }

    #[must_use]
    pub fn duty(&self, id: &str) -> Option<f32> {
        self.duties.get(id).copied().flatten()
    }

    #[must_use]
    pub fn snapshot_payload(&self) -> SnapshotPayload {
        SnapshotPayload { temps: self.temps.clone(), rpms: self.rpms.clone(), duties: self.duties.clone() }
    }

    fn advance_script(&mut self) {
        if self.script.is_empty() || self.script_cursor >= self.script.len() {
            return;
        }
        let frame = self.script[self.script_cursor].clone();
        self.script_cursor += 1;
        for (id, value) in frame {
            self.temps.insert(id, value);
        }
    }

    fn apply_duty(&mut self, id: &str, percent: f32, force: bool) {
        let previous = self.duties.get(id).copied().flatten();
        // 模拟"芯片忽略与缓存值相同的写入"：值没变且没有 force 时不产生真实写入。
        let changed = previous != Some(percent);
        if changed || force {
            self.effective_writes += 1;
            self.duties.insert(id.to_string(), Some(percent));
        }
        let Some(map) = self.fan_maps.get(id) else {
            return;
        };
        let rpm = interpolate(map, percent);
        if let Some(fan) = self.paired.get(id).cloned() {
            self.rpms.insert(fan, Some(rpm));
        }
    }
}

/// 分段线性插值：`(percent, rpm)` 点集。
fn interpolate(map: &[(f32, f32)], percent: f32) -> f32 {
    let Some(first) = map.first() else {
        return 0.0;
    };
    if percent <= first.0 {
        return first.1;
    }
    for window in map.windows(2) {
        let (a, b) = (window[0], window[1]);
        if percent <= b.0 {
            let span = b.0 - a.0;
            if span.abs() < f32::EPSILON {
                return b.1;
            }
            return a.1 + (b.1 - a.1) * (percent - a.0) / span;
        }
    }
    map.last().map_or(0.0, |point| point.1)
}

impl SidecarHandler for FakeSidecar {
    fn handle(&mut self, request: Request) -> Response {
        if let Some((kind, message)) = self.fail_next.take() {
            self.requests.push(request);
            return Response::failure(kind, message);
        }
        self.requests.push(request.clone());

        match request {
            Request::Hello { .. } => match self.protocol_override {
                Some(protocol) => Response {
                    ok: true,
                    protocol: Some(protocol),
                    driver: Some(self.driver.clone()),
                    ..Default::default()
                },
                None => Response {
                    ok: true,
                    protocol: Some(PROTOCOL_VERSION),
                    driver: Some(self.driver.clone()),
                    ..Default::default()
                },
            },
            Request::List => Response { ok: true, sensors: Some(self.sensors.clone()), ..Default::default() },
            Request::Snapshot => {
                self.advance_script();
                Response::with_payload(self.snapshot_payload())
            }
            Request::Set { id, percent, force } => {
                let Some(sensor) = self.sensors.iter().find(|sensor| sensor.id == id) else {
                    return Response::failure(ErrorKind::UnknownSensor, format!("no such sensor: {id}"));
                };
                if !sensor.is_writable_control() {
                    return Response::failure(
                        ErrorKind::Unsupported,
                        format!("{id} is a {} sensor and cannot be written", sensor.kind),
                    );
                }
                if !(0.0..=100.0).contains(&percent) || !percent.is_finite() {
                    return Response::failure(
                        ErrorKind::InvalidRequest,
                        format!("percent must be within 0..=100, got {percent}"),
                    );
                }
                self.apply_duty(&id, percent, force);
                Response::ok()
            }
            Request::Restore { id } => {
                let Some(sensor) = self.sensors.iter().find(|sensor| sensor.id == id) else {
                    return Response::failure(ErrorKind::UnknownSensor, format!("no such sensor: {id}"));
                };
                if !sensor.is_writable_control() {
                    return Response::failure(
                        ErrorKind::Unsupported,
                        format!("{id} is a {} sensor and cannot be restored", sensor.kind),
                    );
                }
                // 交还固件：占空比变成"未知"，控制权不在我们手上。
                self.duties.insert(id.clone(), None);
                self.effective_writes += 1;
                Response::ok()
            }
            Request::Report => Response { ok: true, report: Some(self.report.clone()), ..Default::default() },
            Request::Shutdown => Response::ok(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_updates_duty_and_paired_rpm() {
        let mut sidecar = FakeSidecar::with_typical_hardware();
        let response = sidecar.handle(Request::Set {
            id: "/lpc/nct6687d/control/0".into(),
            percent: 50.0,
            force: false,
        });
        assert!(response.ok);
        assert_eq!(sidecar.duty("/lpc/nct6687d/control/0"), Some(50.0));
        assert_eq!(sidecar.rpms["/lpc/nct6687d/fan/0"], Some(1550.0));
    }

    #[test]
    fn force_is_required_to_rewrite_an_unchanged_duty() {
        let mut sidecar = FakeSidecar::with_typical_hardware();
        let id = "/lpc/nct6687d/control/0";
        let set = |sidecar: &mut FakeSidecar, force| {
            sidecar.handle(Request::Set { id: id.into(), percent: 50.0, force })
        };
        set(&mut sidecar, false);
        assert_eq!(sidecar.effective_writes(), 1);
        set(&mut sidecar, false);
        assert_eq!(sidecar.effective_writes(), 1, "值没变且没有 force，不应产生真实写入");
        set(&mut sidecar, true);
        assert_eq!(sidecar.effective_writes(), 2, "force 必须产生真实写入");
    }

    #[test]
    fn writing_a_read_only_sensor_is_unsupported() {
        let mut sidecar = FakeSidecar::with_typical_hardware();
        let response = sidecar.handle(Request::Set {
            id: "/amdcpu/0/temperature/0".into(),
            percent: 50.0,
            force: false,
        });
        assert!(!response.ok);
        assert_eq!(response.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn read_only_control_sensor_is_rejected_too() {
        let mut sidecar = FakeSidecar::with_typical_hardware();
        sidecar.add_read_only_control("/lpc/nct6687d/control/9", "Locked Fan", "Nuvoton NCT6687D");
        let response = sidecar.handle(Request::Set {
            id: "/lpc/nct6687d/control/9".into(),
            percent: 50.0,
            force: false,
        });
        assert_eq!(response.kind(), ErrorKind::Unsupported);
    }

    #[test]
    fn unknown_sensor_is_reported() {
        let mut sidecar = FakeSidecar::with_typical_hardware();
        let response = sidecar.handle(Request::Set { id: "/nope".into(), percent: 10.0, force: false });
        assert_eq!(response.kind(), ErrorKind::UnknownSensor);
    }

    #[test]
    fn percent_out_of_range_is_rejected() {
        let mut sidecar = FakeSidecar::with_typical_hardware();
        let response = sidecar.handle(Request::Set {
            id: "/lpc/nct6687d/control/0".into(),
            percent: 150.0,
            force: false,
        });
        assert_eq!(response.kind(), ErrorKind::InvalidRequest);
    }

    #[test]
    fn restore_hands_control_back_to_the_firmware() {
        let mut sidecar = FakeSidecar::with_typical_hardware();
        let id = "/lpc/nct6687d/control/0";
        sidecar.handle(Request::Set { id: id.into(), percent: 50.0, force: false });
        let response = sidecar.handle(Request::Restore { id: id.into() });
        assert!(response.ok);
        assert_eq!(sidecar.duty(id), None, "交还固件后占空比应当是未知，而不是 0");
    }

    #[test]
    fn script_is_consumed_one_frame_per_snapshot() {
        let mut sidecar = FakeSidecar::with_typical_hardware();
        let frame = |value: f32| [("/amdcpu/0/temperature/0".to_string(), Some(value))].into_iter().collect();
        sidecar.set_script(vec![frame(50.0), frame(80.0)]);
        let first = sidecar.handle(Request::Snapshot);
        assert_eq!(first.payload().temps["/amdcpu/0/temperature/0"], Some(50.0));
        let second = sidecar.handle(Request::Snapshot);
        assert_eq!(second.payload().temps["/amdcpu/0/temperature/0"], Some(80.0));
        let third = sidecar.handle(Request::Snapshot);
        assert_eq!(third.payload().temps["/amdcpu/0/temperature/0"], Some(80.0), "用完后保持最后一帧");
    }
}
