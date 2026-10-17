// SPDX-License-Identifier: GPL-3.0-or-later
//! LHM sidecar 后端：实现 [`Hardware`]，把引擎与管道客户端接起来。
//!
//! 这里没有 FFI、没有 .NET 依赖、没有 unsafe —— 只是"通过管道说话"。
//! （这也是我们不用现成 `lhm-sys` 的原因之一，见 `docs/adr/0001-lhm-integration.md`。）

use std::time::Duration;

use limefan_core::SensorId;
use limefan_engine::hardware::{ControlInfo, Hardware, HwError, HwSnapshot, SensorInfo};
use limefan_ipc::{DEFAULT_TIMEOUT, IpcError, PipeName, SidecarClient, SnapshotPayload, connect_with_retry};

use crate::inventory::{Inventory, build_inventory};

/// `open()` 时的连接重试次数：启动路径可以多等一会儿（sidecar 首次枚举硬件
/// 要花几百毫秒到几秒）。
pub const CONNECT_ATTEMPTS: u32 = 10;
/// `refresh()` 里重连的重试次数：**必须少**。控制环是 1 Hz 的，重连等待会直接
/// 吃掉 tick 的预算；坏掉的 sidecar 应该尽快让引擎把它摘掉，而不是每 tick 卡 2 秒。
pub const RECONNECT_ATTEMPTS: u32 = 3;
pub const CONNECT_DELAY: Duration = Duration::from_millis(200);

#[derive(Debug, thiserror::Error)]
pub enum BackendError {
    #[error("无法连接 LHM sidecar：{0}")]
    Ipc(#[from] IpcError),
    #[error("sidecar 没有报告任何传感器")]
    EmptyInventory,
    #[error("{0}")]
    Hw(HwError),
}

impl From<BackendError> for HwError {
    fn from(error: BackendError) -> Self {
        match error {
            BackendError::Ipc(IpcError::Connect { pipe, .. }) => {
                HwError::Backend(format!("无法连接 LHM sidecar `{pipe}`"))
            }
            BackendError::Ipc(other) => HwError::Backend(other.to_string()),
            BackendError::EmptyInventory => HwError::Backend("sidecar 没有报告任何传感器".into()),
            BackendError::Hw(error) => error,
        }
    }
}

/// 通过命名管道与 `lhm-sidecar.exe` 通信的硬件后端。
///
/// [`Hardware::open`] 之前 [`Hardware::sensors`] / [`Hardware::controls`] 是空的：
/// 清单来自 sidecar，必须先建立连接。
#[derive(Debug)]
pub struct LhmHardware {
    pipe: PipeName,
    timeout: Duration,
    /// 非空表示已连接。
    client: Option<SidecarClient>,
    /// 上层要求过 `open()`，且还没有 `close()`。
    ///
    /// 与 `client.is_some()` 分开是必要的：重连失败之后 `client` 会变成 `None`，
    /// 但"这个后端应该在工作"这个意图没有变，下一次 `refresh` 还得继续试着连回来。
    /// 否则一次网络/驱动抖动就会让后端永久性失效，用户只能重启程序。
    wanted_open: bool,
    inventory: Inventory,
    failures: u32,
    /// 上一次重连时清单发生了变化（热插拔 GPU、驱动重启…）。
    inventory_changed: bool,
}

impl LhmHardware {
    /// 构造（**不**连接）。真正的连接发生在 [`Hardware::open`]。
    #[must_use]
    pub fn new(pipe: PipeName) -> Self {
        Self::with_timeout(pipe, DEFAULT_TIMEOUT)
    }

    #[must_use]
    pub fn with_timeout(pipe: PipeName, timeout: Duration) -> Self {
        Self {
            pipe,
            timeout,
            client: None,
            wanted_open: false,
            inventory: Inventory::default(),
            failures: 0,
            inventory_changed: false,
        }
    }

    /// 用一个已经握好手的客户端构造（`process` 模块拉起子进程后走这条路）。
    #[must_use]
    pub fn from_client(mut client: SidecarClient) -> Self {
        // 握手已经完成了，接下来是控制环里的高频调用：收紧超时，
        // 别让一个慢 sidecar 吃掉 1 Hz 的 tick 预算。
        let timeout = DEFAULT_TIMEOUT.min(client.timeout());
        client.set_timeout(timeout);
        Self {
            pipe: client.pipe().clone(),
            timeout,
            client: Some(client),
            wanted_open: true,
            inventory: Inventory::default(),
            failures: 0,
            inventory_changed: false,
        }
    }

    #[must_use]
    pub fn pipe(&self) -> &PipeName {
        &self.pipe
    }

    #[must_use]
    pub fn inventory(&self) -> &Inventory {
        &self.inventory
    }

    /// sidecar 自述（连上之后才有）。
    #[must_use]
    pub fn driver(&self) -> Option<&str> {
        self.client.as_ref().and_then(SidecarClient::driver)
    }

    /// 连续失败次数（引擎用它决定是否摘除后端）。
    #[must_use]
    pub const fn failures(&self) -> u32 {
        self.failures
    }

    /// 上一次重连是否带来了不同的传感器清单。
    #[must_use]
    pub fn take_inventory_change(&mut self) -> bool {
        std::mem::take(&mut self.inventory_changed)
    }

    /// 拉取 sidecar 的完整诊断报告（LHM 自己会遍历全部硬件）。
    ///
    /// 刻意不放进 [`Hardware::report`]：那是个 `&self` 的诊断字符串，不该在这里
    /// 触发一次可能很重的跨进程请求，而且 `report()` 在引擎的错误路径上也会被调用。
    pub fn fetch_report(&mut self) -> Result<String, HwError> {
        let client = self.client.as_mut().ok_or(HwError::NotOpen)?;
        client.report().map_err(to_hw)
    }

    /// 重新枚举传感器；返回清单是否变化。
    pub fn relist(&mut self) -> Result<bool, HwError> {
        let client = self.client.as_mut().ok_or_else(|| HwError::Backend("尚未连接".into()))?;
        let sensors = client.list().map_err(to_hw)?;
        let inventory = build_inventory(&sensors);
        let changed =
            inventory.sensors != self.inventory.sensors || inventory.controls != self.inventory.controls;
        self.inventory = inventory;
        Ok(changed)
    }

    /// 重连并重新枚举。仅仅"重连"是不够的——sidecar 重启往往意味着驱动也重启了，
    /// 传感器 id 可能整体换了一批。
    fn reconnect(&mut self) -> Result<(), BackendError> {
        self.client = None;
        let client = connect_with_retry(&self.pipe, self.timeout, RECONNECT_ATTEMPTS, CONNECT_DELAY)?;
        self.client = Some(client);
        if self.relist().map_err(BackendError::Hw)? {
            self.inventory_changed = true;
        }
        Ok(())
    }

    /// 需要连着，而且上层确实要求它连着。
    /// `open()` 的实现：连着 + 枚举清单。已经连上时只补枚举。
    fn establish(&mut self) -> Result<(), HwError> {
        if self.client.is_none() {
            let client = connect_with_retry(&self.pipe, self.timeout, CONNECT_ATTEMPTS, CONNECT_DELAY)
                .map_err(|error| HwError::from(BackendError::Ipc(error)))?;
            self.client = Some(client);
        }
        // 每次都补枚举：`from_client` 构造出来的对象虽然已经连着，但清单是空的。
        if self.inventory.is_empty() {
            self.relist()?;
        }
        if self.inventory.is_empty() {
            return Err(BackendError::EmptyInventory.into());
        }
        self.failures = 0;
        Ok(())
    }

    fn require_open(&self) -> Result<(), HwError> {
        if self.wanted_open { Ok(()) } else { Err(HwError::NotOpen) }
    }

    fn to_snapshot(&self, payload: SnapshotPayload) -> HwSnapshot {
        let mut snapshot = HwSnapshot::default();
        // 以**清单**为准补齐键：sidecar 省略的（读不到）也留下 `None`，
        // 这样引擎能区分"这个传感器不存在"和"这一 tick 读不到"。
        for id in &self.inventory.temp_ids {
            snapshot.temps.insert(id.clone(), payload.temps.get(id).copied().flatten());
        }
        for id in &self.inventory.rpm_ids {
            snapshot.rpms.insert(id.clone(), payload.rpms.get(id).copied().flatten());
        }
        for id in &self.inventory.control_ids {
            snapshot.controls.insert(id.clone(), payload.duties.get(id).copied().flatten());
        }
        snapshot
    }
}

fn to_hw(error: IpcError) -> HwError {
    match error {
        IpcError::Remote { kind: limefan_ipc::ErrorKind::UnknownSensor, message } => {
            HwError::UnknownSensor(message)
        }
        IpcError::Remote { message, .. } => HwError::Backend(message),
        other => HwError::Backend(other.to_string()),
    }
}

impl Hardware for LhmHardware {
    fn name(&self) -> &str {
        "LibreHardwareMonitor (sidecar)"
    }

    /// 握手时 sidecar 会自报"设备可用 / 不可用"。设备不可用时重启进程毫无意义 ——
    /// 那只会把同一句警告刷五遍。监督者据此**不重启**，直接摘除后端。
    fn device_ready(&self) -> bool {
        // 判据是 sidecar 自己报的那几句（见 `lhm-sidecar/README.md` 的握手约定）。
        // 用关键词而不是整句匹配：文案改过几次，而这几个词是稳定的。
        !self.warnings().iter().any(|warning| {
            warning.contains("设备不可用") || warning.contains("未提权") || warning.contains("未安装")
        })
    }

    fn open(&mut self) -> Result<(), HwError> {
        self.wanted_open = true;
        let result = self.establish();
        if result.is_err() {
            // 失败的 `open()` 不应该留下"半开"状态：否则后面每一次 `refresh`
            // 都会以为自己在工作并反复重连，错误信息还会被 `NotOpen` 盖掉。
            self.client = None;
            self.wanted_open = false;
            self.inventory = Inventory::default();
        }
        result
    }

    fn close(&mut self) {
        self.client = None;
        self.wanted_open = false;
    }

    fn sensors(&self) -> Vec<SensorInfo> {
        self.inventory.sensors.clone()
    }

    fn controls(&self) -> Vec<ControlInfo> {
        self.inventory.controls.clone()
    }

    fn refresh(&mut self) -> Result<HwSnapshot, HwError> {
        self.require_open()?;
        // 上一次重连失败留下的空连接：先连回来再说。
        if self.client.is_none() {
            self.reconnect().map_err(HwError::from)?;
        }

        let first = self.client.as_mut().expect("connected above").snapshot();
        let payload = match first {
            Ok(payload) => {
                self.failures = 0;
                payload
            }
            Err(error) => {
                self.failures = self.failures.saturating_add(1);
                // 管道断了/超时了：值得重连一次再试。sidecar 是子进程，
                // 它重启（或驱动重启）之后我们不该等到引擎把后端摘掉才发现。
                if !error.is_transient() {
                    return Err(to_hw(error));
                }
                let transient = to_hw(error);
                match self.reconnect() {
                    Ok(()) => {
                        let payload = self
                            .client
                            .as_mut()
                            .expect("reconnect sets the client")
                            .snapshot()
                            .map_err(to_hw)?;
                        self.failures = 0;
                        payload
                    }
                    // 重连也失败：把**第一次**的错误报上去，它更能说明问题。
                    Err(_) => return Err(transient),
                }
            }
        };
        Ok(self.to_snapshot(payload))
    }

    fn set_percent(&mut self, id: &SensorId, percent: f32, force: bool) -> Result<(), HwError> {
        if !percent.is_finite() {
            return Err(HwError::Unsupported(format!("{percent} is not a valid duty")));
        }
        let percent = percent.clamp(0.0, 100.0);
        self.require_open()?;
        if self.client.is_none() {
            self.reconnect().map_err(HwError::from)?;
        }
        self.client.as_mut().expect("connected above").set_percent(id, percent, force).map_err(to_hw)
    }

    fn restore_default(&mut self, id: &SensorId) -> Result<(), HwError> {
        self.require_open()?;
        if self.client.is_none() {
            self.reconnect().map_err(HwError::from)?;
        }
        self.client.as_mut().expect("connected above").restore_default(id).map_err(to_hw)
    }

    fn warnings(&self) -> &[String] {
        self.client.as_ref().map_or(&[], SidecarClient::warnings)
    }

    fn report(&self) -> String {
        let mut text = String::new();
        match self.driver() {
            Some(driver) => text.push_str(&format!("LHM sidecar：{driver}\n")),
            None => text.push_str("LHM sidecar：尚未连接\n"),
        }
        let (temps, rpms, controls) = self.inventory.counts();
        text.push_str(&format!("清单：{temps} 个温度源、{rpms} 个转速传感器、{controls} 个控制点\n"));
        for control in &self.inventory.controls {
            text.push_str(&format!(
                "  {} ({}) → 配对转速 {}\n",
                control.id,
                control.name,
                control.paired_rpm.as_deref().unwrap_or("—")
            ));
        }
        for warning in self.warnings() {
            text.push_str(&format!("⚠ {warning}\n"));
        }
        text.push_str("（`limefan hardware report` 可以拉取 sidecar 的完整硬件报告）\n");
        text
    }
}
