// SPDX-License-Identifier: GPL-3.0-or-later
//! 看门狗：引擎**被硬杀**时，把控制权交还固件。
//!
//! # 为什么必须有这个
//!
//! 服务的所有正常退出路径都会交还固件（`Engine::drop`、`Shutdown`、Ctrl+C、
//! panic 恢复）。但有一条路挡不住：**`TerminateProcess`**（任务管理器"结束任务"、
//! 计划任务的"结束"、`taskkill /F`）。这种情况下 `Drop` 不会运行，风扇就**锁在
//! 我们最后写入的转速上** —— 而用户以为程序已经关了。
//!
//! 这是这类软件最糟糕的失败方式：用户看不到任何提示，风扇却一直转（或者一直不转）。
//!
//! # 怎么做
//!
//! 一个**独立的进程**，靠引擎互斥体判断引擎还在不在：
//!
//! ```text
//!   引擎活着        → 拿不到锁（AlreadyRunning）→ 继续等
//!   引擎干净退出    → 拿到锁，且 outcome == Acquired            → 什么都不做
//!   引擎被硬杀      → 拿到锁，且 outcome == RecoveredFromCrash  → **交还固件**
//! ```
//!
//! 两个平台都能给出这个信号（Windows 是 `WAIT_ABANDONED`，Unix 是锁文件里的
//! 标记，见 [`limefan_ctl::singleton`]），所以**整套逻辑能在 Linux 上测**。
//!
//! 看门狗自己不去猜"哪些控制点被改过"——它把配置里**全部启用的控制点**都交还一遍。
//! 多交还几个是安全的（`Control.SetDefault()` 幂等），少交还一个就是风扇锁死。
//!
//! # 谁启动它
//!
//! 服务自己：启动时作为**子进程**拉起 `limefan-service --watchdog`。
//! 子进程不会被父进程的死带走（Windows 默认不是 job object），所以服务被硬杀时
//! 它活着；而服务正常退出时它会自己看到 `Acquired` 然后退出。

use std::time::{Duration, Instant};

use limefan_config::LimefanConfig;
use limefan_ctl::{EngineLock, LockError, LockOutcome};

use crate::log::Logger;

/// 轮询间隔。看门狗每秒看一眼锁 —— 它平时什么都不做，这点开销可以忽略。
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// 启动后先等一会儿再开始判断。
///
/// 引擎刚起来时可能还没拿锁（它要先开硬件、枚举传感器，那要几百毫秒到几秒）。
/// 不等的话看门狗会立刻看到"锁是空的"而误判成"引擎干净退出了"。
pub const STARTUP_GRACE: Duration = Duration::from_secs(10);

/// 看门狗看到的结局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchdogExit {
    /// 引擎干净退出了（风扇已经交还），看门狗什么都不用做。
    Clean,
    /// 引擎被硬杀，看门狗已经交还了固件。
    RecoveredFromCrash,
    /// 交还失败了（要告诉用户手动处理）。
    RestoreFailed(String),
    /// 看门狗自己出了状况（拿不到锁之类）。
    Error(String),
}

impl WatchdogExit {
    /// 退出码：让计划任务/脚本能区分"没事"和"出过事"。
    #[must_use]
    pub const fn code(&self) -> i32 {
        match self {
            Self::Clean => 0,
            Self::RecoveredFromCrash => 0,
            Self::RestoreFailed(_) | Self::Error(_) => 1,
        }
    }

    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Clean => "引擎干净退出，无需处理".to_string(),
            Self::RecoveredFromCrash => "引擎被硬杀，已交还全部控制权".to_string(),
            Self::RestoreFailed(reason) => format!("交还控制权失败：{reason}"),
            Self::Error(reason) => format!("看门狗出错：{reason}"),
        }
    }
}

/// 看门狗。
pub struct Watchdog {
    logger: Logger,
    /// 轮询间隔（测试里调小）。
    interval: Duration,
    /// 启动宽限期（测试里调小）。
    grace: Duration,
}

impl std::fmt::Debug for Watchdog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watchdog").field("interval", &self.interval).field("grace", &self.grace).finish()
    }
}

impl Watchdog {
    #[must_use]
    pub fn new(logger: Logger) -> Self {
        Self { logger, interval: POLL_INTERVAL, grace: STARTUP_GRACE }
    }

    /// 用自定义的时间参数构造（测试用）。
    #[must_use]
    pub fn with_timings(logger: Logger, interval: Duration, grace: Duration) -> Self {
        Self { logger, interval, grace }
    }

    /// 守着，直到引擎退出。
    ///
    /// `restore` 是"怎么交还固件"——注入进来是为了能在 Linux 上测：
    /// 真机上是"打开后端、对每个启用的控制点 `restore_default`"，
    /// 测试里是一个记账的闭包。
    ///
    /// `should_stop` 让调用方（测试）能在需要时把它叫停。
    pub fn run(
        &mut self,
        config: &LimefanConfig,
        restore: &mut dyn FnMut(&LimefanConfig) -> Result<(), String>,
        should_stop: &dyn Fn() -> bool,
    ) -> WatchdogExit {
        let started = Instant::now();
        loop {
            if should_stop() {
                self.logger.info("看门狗收到停止信号");
                return WatchdogExit::Clean;
            }
            match EngineLock::try_acquire() {
                // 引擎还在跑：这是常态，什么都不做
                Err(LockError::AlreadyRunning) => {}
                Err(error) => {
                    self.logger.error(format!("看门狗拿不到引擎锁：{error}"));
                    return WatchdogExit::Error(error.to_string());
                }
                Ok(lock) => {
                    // 拿到锁 = 引擎不在了。但要注意两种"看起来一样"的情况：
                    //
                    // * 宽限期内拿到 → 引擎可能还没起来（服务刚启动、硬件还在枚举）
                    // * 宽限期后拿到 → 引擎真的没了
                    if started.elapsed() < self.grace {
                        self.logger.info("引擎还没起来（宽限期内），继续等");
                        drop(lock);
                        std::thread::sleep(self.interval);
                        continue;
                    }
                    return match lock.outcome() {
                        LockOutcome::Acquired => {
                            self.logger.info("引擎干净退出，风扇已经交还固件");
                            drop(lock);
                            WatchdogExit::Clean
                        }
                        LockOutcome::RecoveredFromCrash => {
                            self.logger.warn(
                                "引擎没有正常退出（被硬杀？）—— 风扇可能还锁在我们最后写入的转速上，现在交还",
                            );
                            // 交还期间**继续持有锁**：这样别的引擎不会在我们交还到一半时
                            // 插进来抢硬件。
                            let result = restore(config);
                            drop(lock);
                            match result {
                                Ok(()) => {
                                    self.logger.info("已交还全部控制权");
                                    WatchdogExit::RecoveredFromCrash
                                }
                                Err(reason) => {
                                    self.logger.error(format!("交还失败：{reason}"));
                                    WatchdogExit::RestoreFailed(reason)
                                }
                            }
                        }
                    };
                }
            }
            std::thread::sleep(self.interval);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex};

    fn config_with_one_control() -> LimefanConfig {
        let mut config = limefan_engine::demo_config();
        if let Some(control) = config.controls.first_mut() {
            control.enabled = true;
        }
        config
    }

    /// **一个**测试，四个场景。
    ///
    /// 刻意不拆开：看门狗靠的是**全局**引擎互斥体（这正是它的意义），
    /// 而 `cargo test` 默认并行跑同一个文件里的测试 —— 拆开之后它们会互相干扰
    /// （一个测试持有锁，另一个就以为"引擎在跑"）。这不是测试写法问题，
    /// 而是被测试的性质本身。
    #[test]
    fn the_watchdog_reacts_correctly_to_every_engine_outcome() {
        let config = config_with_one_control();
        let quick = |logger: Logger| {
            Watchdog::with_timings(logger, Duration::from_millis(5), Duration::from_millis(0))
        };

        // ---- 场景 1：引擎还在跑 → 一直等，不交还 ----
        {
            let calls = Arc::new(AtomicU32::new(0));
            let engine = EngineLock::try_acquire().expect("引擎拿锁");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = Arc::clone(&stop);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                stop_thread.store(true, Ordering::Relaxed);
            });
            let calls_for_restore = Arc::clone(&calls);
            let result = quick(Logger::silent()).run(
                &config,
                &mut |_| {
                    calls_for_restore.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                },
                &|| stop.load(Ordering::Relaxed),
            );
            assert_eq!(result, WatchdogExit::Clean, "{}", result.describe());
            assert_eq!(calls.load(Ordering::Relaxed), 0, "引擎活着就不该交还");
            // 收尾：干净退出，让下一个场景的起点确定
            engine.mark_clean_shutdown();
            drop(engine);
        }

        // ---- 场景 2：干净退出 → 什么都不做 ----
        {
            let calls = Arc::new(AtomicU32::new(0));
            let engine = EngineLock::try_acquire().expect("引擎拿锁");
            engine.mark_clean_shutdown();
            drop(engine);
            let calls_for_restore = Arc::clone(&calls);
            let result = quick(Logger::silent()).run(
                &config,
                &mut |_| {
                    calls_for_restore.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                },
                &|| false,
            );
            assert_eq!(result, WatchdogExit::Clean, "{}", result.describe());
            assert_eq!(calls.load(Ordering::Relaxed), 0, "干净退出不该交还");
        }

        // ---- 场景 3：被硬杀 → 必须交还固件 ----
        {
            let calls = Arc::new(AtomicU32::new(0));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let engine = EngineLock::try_acquire().expect("引擎拿锁");
            drop(engine); // 不写标记 = 被硬杀
            let calls_for_restore = Arc::clone(&calls);
            let seen_for_restore = Arc::clone(&seen);
            let result = quick(Logger::silent()).run(
                &config,
                &mut |config| {
                    calls_for_restore.fetch_add(1, Ordering::Relaxed);
                    seen_for_restore.lock().unwrap().push(format!("交还 {} 个控制点", config.controls.len()));
                    Ok(())
                },
                &|| false,
            );
            assert_eq!(result, WatchdogExit::RecoveredFromCrash, "{}", result.describe());
            assert_eq!(calls.load(Ordering::Relaxed), 1, "必须交还一次");
            assert_eq!(seen.lock().unwrap().len(), 1);
            assert_eq!(result.code(), 0, "救回来了就算成功");
        }

        // ---- 场景 4：交还失败要报出来，而不是假装成功 ----
        {
            let engine = EngineLock::try_acquire().expect("引擎拿锁");
            drop(engine); // 又是被硬杀
            let result =
                quick(Logger::silent()).run(&config, &mut |_| Err("测试：打不开硬件".into()), &|| false);
            assert!(matches!(result, WatchdogExit::RestoreFailed(_)), "{}", result.describe());
            assert!(result.describe().contains("打不开硬件"), "{}", result.describe());
            assert_eq!(result.code(), 1, "失败要有非零退出码");
        }

        // ---- 场景 5：宽限期内锁是空的 → 不能误判成"干净退出" ----
        {
            let calls = Arc::new(AtomicU32::new(0));
            // 让锁处于干净状态，然后模拟"引擎还没起来"
            let lock = EngineLock::try_acquire().expect("拿锁");
            lock.mark_clean_shutdown();
            drop(lock);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = Arc::clone(&stop);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                stop_thread.store(true, Ordering::Relaxed);
            });
            let calls_for_restore = Arc::clone(&calls);
            let mut watchdog = Watchdog::with_timings(
                Logger::silent(),
                Duration::from_millis(5),
                Duration::from_secs(5), // 宽限期比"叫停"更长
            );
            let result = watchdog.run(
                &config,
                &mut |_| {
                    calls_for_restore.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                },
                &|| stop.load(Ordering::Relaxed),
            );
            assert_eq!(result, WatchdogExit::Clean, "{}", result.describe());
            assert_eq!(calls.load(Ordering::Relaxed), 0, "宽限期内不该交还");
        }
    }
}
