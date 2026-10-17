// SPDX-License-Identifier: GPL-3.0-or-later
//! 子进程监督：sidecar 挂了要自己爬起来，但不能无限爬起来。
//!
//! # 为什么需要
//!
//! M1.5 阶段 sidecar 由 CLI 拉起，"谁需要谁拉起，谁拉起谁负责关掉"。服务化之后
//! 这条规则不再成立：引擎要常驻，sidecar 就是它的**依赖**，依赖死了没人发现就等于
//! "风扇再也不受控了，用户自己去看才知道"。
//!
//! # 策略
//!
//! * 发现子进程没了 → 退避后重启（1s、2s、4s、8s…… 上限 30s）；
//! * **60 秒内最多重启 5 次**；超了就放弃（`GaveUp`），把后端摘除并把原因暴露给
//!   `status` —— 无限重启只会刷屏日志、并把"设备根本不可用"这种问题藏起来；
//! * 连续稳定运行超过 60 秒 → 重启计数清零（"偶发一次"不该累积成"放弃了"）；
//! * 设备不可用（PawnIO 没装 / 没提权）这种**起来也没用**的情况由调用方决定
//!   （见 [`Supervisor::note_unusable`]），不由这里猜。
//!
//! # 可测性
//!
//! 时间由调用方通过 [`Supervisor::poll`] 的 `now` 参数注入，子进程通过
//! [`ChildProcess`] trait 注入 —— 于是"60 秒内 5 次"这种策略能在 Linux 上
//! 用假时钟在一毫秒内跑完，不用真的去杀进程。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 一个可被监督的子进程。刻意只暴露"活着吗 / 关掉"两件事。
pub trait ChildProcess: Send {
    /// 进程还在吗？（实现里应当是非阻塞的 `try_wait`，不要 `wait`。）
    fn is_alive(&mut self) -> bool;
    /// 关掉它。实现必须能在进程已经死掉的情况下安全调用。
    fn terminate(&mut self);
    /// 诊断用的描述（pid 之类）。
    fn describe(&self) -> String {
        "子进程".to_string()
    }
}

/// 启动子进程的闭包。失败时返回人类可读的原因。
pub type SpawnFn = Box<dyn FnMut() -> Result<Box<dyn ChildProcess>, String> + Send>;

/// 重启策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartPolicy {
    /// 统计重启次数的时间窗口。
    pub window: Duration,
    /// 窗口内允许的最大重启次数，超过就放弃。
    pub max_in_window: usize,
    /// 第一次重启前的等待。
    pub base_backoff: Duration,
    /// 退避上限。
    pub max_backoff: Duration,
    /// 连续存活超过这个时长就算"恢复了"，计数清零。
    pub healthy_after: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(60),
            max_in_window: 5,
            base_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(30),
            healthy_after: Duration::from_secs(60),
        }
    }
}

/// 监督者当前在做什么。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorState {
    /// 子进程在跑。
    Running,
    /// 正在等待下一次重启尝试。
    WaitingToRestart { attempt: u32, at: Instant },
    /// 放弃了（窗口内重启次数超限）。后端应当被摘除。
    GaveUp { reason: String },
    /// 被显式停掉了。
    Stopped,
}

impl SupervisorState {
    /// 后端现在可用吗？（正在重启或已放弃时不可用。）
    #[must_use]
    pub fn backend_available(&self) -> bool {
        matches!(self, Self::Running)
    }
}

/// 一次 `poll` 产生的事件。调用方据此更新引擎状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupervisorEvent {
    /// 什么都没发生。
    None,
    /// 第一次启动成功。
    Started,
    /// 重启成功。
    Restarted { attempt: u32 },
    /// 子进程没了，已安排重启。
    Died { next_attempt_in: Duration },
    /// 重启尝试本身失败了（spawn 报错）。
    SpawnFailed { error: String, next_attempt_in: Duration },
    /// 放弃重启。
    GaveUp { reason: String },
    /// 从"正在重启"回到"在跑"，且已经稳定超过 `healthy_after`：计数清零。
    Recovered,
}

/// 监督一个子进程。
pub struct Supervisor {
    spawn: SpawnFn,
    policy: RestartPolicy,
    child: Option<Box<dyn ChildProcess>>,
    /// 窗口内的重启**尝试**时刻（成功的和失败的都算）。
    ///
    /// 只统计成功的那次是不够的：一个永远起不来的子进程会无限重试、把日志刷爆，
    /// 而这恰恰是这条策略最该拦住的场景。
    restarts: VecDeque<Instant>,
    /// 连续失败次数（决定退避长度）。
    consecutive_failures: u32,
    /// 当前这个子进程是什么时候起来的（用来判断"稳定运行"）。
    alive_since: Option<Instant>,
    /// 下一次尝试重启的时刻。
    next_attempt: Option<Instant>,
    state: SupervisorState,
    /// 已经上报过 Recovered 的那个子进程，避免每秒重复上报。
    recovery_reported: bool,
    /// 调用方已经告知"起来了也没用"（设备不可用），别再重启了。
    unusable: Option<String>,
    /// 是否已经成功启动过至少一次（首次启动不该占用重启预算）。
    started_once: bool,
}

impl std::fmt::Debug for Supervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Supervisor")
            .field("state", &self.state)
            .field("consecutive_failures", &self.consecutive_failures)
            .field("restarts_in_window", &self.restarts.len())
            .field("child", &self.child.as_ref().map(|c| c.describe()))
            .finish()
    }
}

impl Supervisor {
    /// 立刻尝试启动一次（不等待退避）。失败的话返回的监督者处于"等待重启"状态。
    pub fn start(spawn: SpawnFn) -> Self {
        let now = Instant::now();
        let mut this = Self {
            spawn,
            policy: RestartPolicy::default(),
            child: None,
            restarts: VecDeque::new(),
            consecutive_failures: 0,
            alive_since: None,
            next_attempt: Some(now),
            state: SupervisorState::WaitingToRestart { attempt: 1, at: now },
            recovery_reported: false,
            unusable: None,
            started_once: false,
        };
        // 立刻试一次：服务启动时不该等一秒才开始连 sidecar。
        let _ = this.poll(now);
        this
    }

    /// 用给定的策略构造，但**不**立刻启动（由 `poll` 驱动）。
    pub fn with_policy(spawn: SpawnFn, policy: RestartPolicy, now: Instant) -> Self {
        Self {
            spawn,
            policy,
            child: None,
            restarts: VecDeque::new(),
            consecutive_failures: 0,
            alive_since: None,
            next_attempt: Some(now),
            state: SupervisorState::WaitingToRestart { attempt: 1, at: now },
            recovery_reported: false,
            unusable: None,
            started_once: false,
        }
    }

    /// 收养一个**已经在跑**的子进程。
    ///
    /// 服务启动时先起 sidecar 并连上（引擎构造需要清单），之后才把子进程交给监督者。
    /// 没有这个的话，监督者会以为"还没有子进程"而再起一个 —— 两个 sidecar 抢同一个
    /// 管道名，其中一个必然失败。
    #[must_use]
    pub fn with_initial_child(mut self, child: Box<dyn ChildProcess>) -> Self {
        let now = Instant::now();
        self.child = Some(child);
        self.alive_since = Some(now);
        self.started_once = true;
        self.next_attempt = None;
        self.state = SupervisorState::Running;
        self
    }

    /// 推进一次监督。`now` 由调用方给（测试用假时钟）。
    pub fn poll(&mut self, now: Instant) -> SupervisorEvent {
        // 被显式停掉之后什么都不做。
        if matches!(self.state, SupervisorState::Stopped) {
            return SupervisorEvent::None;
        }
        // 已经放弃了：不再尝试（但保留状态供 status 显示）。
        if matches!(self.state, SupervisorState::GaveUp { .. }) {
            return SupervisorEvent::None;
        }
        // 已知"起来也没用"：保持摘除状态，不重启。
        if let Some(reason) = self.unusable.clone() {
            if self.child.is_some() {
                self.kill_child();
            }
            self.state = SupervisorState::GaveUp { reason: reason.clone() };
            return SupervisorEvent::GaveUp { reason };
        }

        // 1) 在跑：检查还活着吗；顺手判断"稳定运行"。
        if let Some(child) = self.child.as_mut() {
            if child.is_alive() {
                let mut event = SupervisorEvent::None;
                if let Some(since) = self.alive_since
                    && now.duration_since(since) >= self.policy.healthy_after
                    && (self.consecutive_failures > 0 || !self.recovery_reported)
                {
                    self.consecutive_failures = 0;
                    self.restarts.clear();
                    if !self.recovery_reported {
                        self.recovery_reported = true;
                        event = SupervisorEvent::Recovered;
                    }
                }
                self.state = SupervisorState::Running;
                return event;
            }
            // 死了。
            self.child = None;
            // 稳定运行过就不算"连续失败"。
            if let Some(since) = self.alive_since
                && now.duration_since(since) >= self.policy.healthy_after
            {
                self.consecutive_failures = 0;
                self.restarts.clear();
            }
            self.alive_since = None;
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            return self.schedule_restart(now, None);
        }

        // 2) 没在跑：到点了吗？
        match self.next_attempt {
            Some(at) if now >= at => match (self.spawn)() {
                Ok(child) => {
                    let attempt = self.consecutive_failures.max(1);
                    self.child = Some(child);
                    self.alive_since = Some(now);
                    self.next_attempt = None;
                    self.recovery_reported = false;
                    self.state = SupervisorState::Running;
                    // 首次启动不占用重启预算：预算说的是"重启"。
                    // （重启**尝试**在 `schedule_restart` 里就已经记账了。）
                    if !self.started_once {
                        self.started_once = true;
                        SupervisorEvent::Started
                    } else {
                        SupervisorEvent::Restarted { attempt }
                    }
                }
                Err(error) => {
                    self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                    self.schedule_restart(now, Some(error))
                }
            },
            Some(_) => SupervisorEvent::None,
            None => SupervisorEvent::None,
        }
    }

    /// 安排一次重启；窗口内次数超限就放弃。
    fn schedule_restart(&mut self, now: Instant, spawn_error: Option<String>) -> SupervisorEvent {
        self.prune_window(now);
        if self.restarts.len() >= self.policy.max_in_window {
            let reason = format!(
                "{} 秒内已经重启 {} 次，不再重启（子进程可能起不来或设备不可用）",
                self.policy.window.as_secs(),
                self.restarts.len()
            );
            self.state = SupervisorState::GaveUp { reason: reason.clone() };
            return SupervisorEvent::GaveUp { reason };
        }
        // 记一次尝试（成功的、失败的都算）。
        self.restarts.push_back(now);
        let backoff = self.backoff();
        let at = now + backoff;
        self.next_attempt = Some(at);
        self.state = SupervisorState::WaitingToRestart { attempt: self.consecutive_failures.max(1), at };
        match spawn_error {
            Some(error) => SupervisorEvent::SpawnFailed { error, next_attempt_in: backoff },
            None => SupervisorEvent::Died { next_attempt_in: backoff },
        }
    }

    /// 指数退避，带上限。
    fn backoff(&self) -> Duration {
        let shift = self.consecutive_failures.saturating_sub(1).min(16);
        let factor = 1u32 << shift;
        self.policy.base_backoff.saturating_mul(factor).min(self.policy.max_backoff)
    }

    /// 丢掉窗口之外的重启记录。
    fn prune_window(&mut self, now: Instant) {
        while let Some(front) = self.restarts.front() {
            if now.duration_since(*front) > self.policy.window {
                self.restarts.pop_front();
            } else {
                break;
            }
        }
    }

    fn kill_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.terminate();
        }
        self.alive_since = None;
        self.next_attempt = None;
    }

    /// 子进程起来了、但设备不可用（PawnIO 没装 / 没提权）。
    ///
    /// 这种"起来也没用"的情况重启是没意义的：重启 5 次也只是把同样的警告刷 5 遍。
    /// 调用方（服务）从 sidecar 的握手 warnings 里判断出来之后告诉这里。
    pub fn note_unusable(&mut self, reason: String) {
        self.unusable = Some(reason);
    }

    /// 设备又可用了（用户装了 PawnIO）：清掉不可用标记，允许重新拉起。
    ///
    /// `now` 由调用方给，与 `poll` 一致（测试用假时钟）。
    pub fn note_usable(&mut self, now: Instant) {
        self.unusable = None;
        if matches!(self.state, SupervisorState::GaveUp { .. }) {
            self.consecutive_failures = 0;
            self.restarts.clear();
            self.next_attempt = Some(now);
            self.state = SupervisorState::WaitingToRestart { attempt: 1, at: now };
        }
    }

    /// 停掉监督（服务退出时调用）：杀掉子进程，之后不再重启。
    pub fn stop(&mut self) {
        self.kill_child();
        self.state = SupervisorState::Stopped;
    }

    #[must_use]
    pub fn state(&self) -> &SupervisorState {
        &self.state
    }

    /// 后端现在可用吗？
    #[must_use]
    pub fn backend_available(&self) -> bool {
        self.state.backend_available()
    }

    /// 窗口内已经重启**尝试**了几次（成功的和失败的都算，诊断用）。
    #[must_use]
    pub fn restarts_in_window(&self) -> usize {
        self.restarts.len()
    }

    /// 下一次重启计划在什么时候（诊断用）。
    #[must_use]
    pub const fn next_attempt(&self) -> Option<Instant> {
        self.next_attempt
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// 假子进程：存活与否由测试控制。
    struct FakeChild {
        alive: Arc<Mutex<bool>>,
        terminated: Arc<Mutex<bool>>,
    }

    impl ChildProcess for FakeChild {
        fn is_alive(&mut self) -> bool {
            *self.alive.lock().unwrap()
        }
        fn terminate(&mut self) {
            *self.terminated.lock().unwrap() = true;
            *self.alive.lock().unwrap() = false;
        }
        fn describe(&self) -> String {
            "假子进程".into()
        }
    }

    /// 一个可编程的 spawner：按脚本返回成功/失败。
    struct Harness {
        alive: Arc<Mutex<bool>>,
        terminated: Arc<Mutex<bool>>,
        spawns: Arc<Mutex<u32>>,
        /// 接下来 n 次 spawn 应当失败。
        fail_next: Arc<Mutex<u32>>,
        now: Instant,
    }

    impl Harness {
        fn new() -> Self {
            Self {
                alive: Arc::new(Mutex::new(true)),
                terminated: Arc::new(Mutex::new(false)),
                spawns: Arc::new(Mutex::new(0)),
                fail_next: Arc::new(Mutex::new(0)),
                now: Instant::now(),
            }
        }

        fn spawner(&self) -> SpawnFn {
            let alive = Arc::clone(&self.alive);
            let spawns = Arc::clone(&self.spawns);
            let fail_next = Arc::clone(&self.fail_next);
            let terminated = Arc::clone(&self.terminated);
            Box::new(move || {
                *spawns.lock().unwrap() += 1;
                {
                    let mut left = fail_next.lock().unwrap();
                    if *left > 0 {
                        *left -= 1;
                        return Err("起不来（测试）".to_string());
                    }
                }
                *alive.lock().unwrap() = true;
                *terminated.lock().unwrap() = false;
                Ok(Box::new(FakeChild { alive: Arc::clone(&alive), terminated: Arc::clone(&terminated) })
                    as Box<dyn ChildProcess>)
            })
        }

        fn kill_child(&self) {
            *self.alive.lock().unwrap() = false;
        }

        fn advance(&mut self, duration: Duration) {
            self.now += duration;
        }
    }

    fn policy() -> RestartPolicy {
        RestartPolicy::default()
    }

    #[test]
    fn a_healthy_child_is_left_alone() {
        let harness = Harness::new();
        let mut supervisor = Supervisor::with_policy(harness.spawner(), policy(), harness.now);
        assert_eq!(supervisor.poll(harness.now), SupervisorEvent::Started);
        assert!(supervisor.backend_available());
        for _ in 0..10 {
            assert_eq!(supervisor.poll(harness.now), SupervisorEvent::None);
        }
        assert_eq!(*harness.spawns.lock().unwrap(), 1, "不该重复启动");
    }

    #[test]
    fn a_dead_child_is_restarted_after_the_backoff() {
        let mut harness = Harness::new();
        let mut supervisor = Supervisor::with_policy(harness.spawner(), policy(), harness.now);
        supervisor.poll(harness.now);

        harness.kill_child();
        // 第一次发现死亡：安排 1 秒后重启
        assert_eq!(
            supervisor.poll(harness.now),
            SupervisorEvent::Died { next_attempt_in: Duration::from_secs(1) }
        );
        assert!(!supervisor.backend_available(), "重启期间后端不可用");

        // 还没到点
        harness.advance(Duration::from_millis(999));
        assert_eq!(supervisor.poll(harness.now), SupervisorEvent::None);
        // 到点了
        harness.advance(Duration::from_millis(1));
        assert_eq!(supervisor.poll(harness.now), SupervisorEvent::Restarted { attempt: 1 });
        assert!(supervisor.backend_available());
        assert_eq!(*harness.spawns.lock().unwrap(), 2);
    }

    /// 退避翻倍与上限。
    ///
    /// 用一个"不会先触发放弃"的策略：默认策略下 5 次/分钟的上限会先到，
    /// 而 1s 起步的翻倍在 5 次之内根本到不了 30s 上限 —— 上限是兜底，
    /// 不是常规路径。
    #[test]
    fn backoff_doubles_and_is_capped() {
        let mut harness = Harness::new();
        *harness.fail_next.lock().unwrap() = 100; // 一直起不来
        let policy = RestartPolicy {
            window: Duration::from_secs(600),
            max_in_window: 100,
            base_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(80),
            healthy_after: Duration::from_secs(60),
        };
        let mut supervisor = Supervisor::with_policy(harness.spawner(), policy, harness.now);

        let mut delays = Vec::new();
        for _ in 0..12 {
            match supervisor.poll(harness.now) {
                SupervisorEvent::SpawnFailed { next_attempt_in, .. } => {
                    delays.push(next_attempt_in);
                    harness.advance(next_attempt_in);
                }
                other => panic!("意外事件：{other:?}"),
            }
        }
        assert_eq!(
            &delays[..4],
            &[
                Duration::from_millis(10),
                Duration::from_millis(20),
                Duration::from_millis(40),
                Duration::from_millis(80)
            ],
            "退避应当翻倍：{delays:?}"
        );
        assert!(delays.windows(2).all(|w| w[0] <= w[1]), "退避应当单调不减：{delays:?}");
        assert_eq!(delays.last(), Some(&Duration::from_millis(80)), "应当停在上限：{delays:?}");
    }

    /// 一个**永远起不来**的子进程也必须触发放弃 —— 否则日志会被无限重试刷爆。
    #[test]
    fn a_child_that_never_starts_gives_up() {
        let mut harness = Harness::new();
        *harness.fail_next.lock().unwrap() = 1000;
        let mut supervisor = Supervisor::with_policy(harness.spawner(), policy(), harness.now);

        let mut gave_up = None;
        for _ in 0..12 {
            match supervisor.poll(harness.now) {
                SupervisorEvent::SpawnFailed { next_attempt_in, .. } => harness.advance(next_attempt_in),
                SupervisorEvent::GaveUp { reason } => {
                    gave_up = Some(reason);
                    break;
                }
                other => panic!("意外事件：{other:?}"),
            }
        }
        let reason = gave_up.expect("一直起不来时应当放弃");
        assert!(reason.contains("不再重启"), "{reason}");
        assert!(!supervisor.backend_available());
    }

    #[test]
    fn too_many_restarts_in_the_window_gives_up() {
        let mut harness = Harness::new();
        let mut supervisor = Supervisor::with_policy(harness.spawner(), policy(), harness.now);
        supervisor.poll(harness.now);

        // 反复杀：每次都要等退避，但退避最长 30s —— 为了在 60 秒窗口内凑够 5 次，
        // 我们把时间推得刚好够（每次 1 秒）。
        let mut gave_up = None;
        for _ in 0..8 {
            harness.kill_child();
            match supervisor.poll(harness.now) {
                SupervisorEvent::Died { next_attempt_in } => harness.advance(next_attempt_in),
                SupervisorEvent::GaveUp { reason } => {
                    gave_up = Some(reason);
                    break;
                }
                other => panic!("意外事件：{other:?}"),
            }
            if let SupervisorEvent::GaveUp { reason } = supervisor.poll(harness.now) {
                gave_up = Some(reason);
                break;
            }
        }
        let reason = gave_up.expect("窗口内重启超限时应当放弃");
        assert!(reason.contains("不再重启"), "{reason}");
        assert!(!supervisor.backend_available());
        assert!(matches!(supervisor.state(), SupervisorState::GaveUp { .. }));
        // 放弃之后不再尝试
        let before = *harness.spawns.lock().unwrap();
        harness.advance(Duration::from_secs(600));
        assert_eq!(supervisor.poll(harness.now), SupervisorEvent::None);
        assert_eq!(*harness.spawns.lock().unwrap(), before);
    }

    #[test]
    fn a_long_healthy_run_resets_the_counter() {
        let mut harness = Harness::new();
        let mut supervisor = Supervisor::with_policy(harness.spawner(), policy(), harness.now);
        supervisor.poll(harness.now);

        // 先死几次（3 次），但每次之间都稳定运行超过 60 秒
        for _ in 0..3 {
            harness.advance(Duration::from_secs(120));
            supervisor.poll(harness.now); // 报告 Recovered / 清零
            harness.kill_child();
            assert!(matches!(supervisor.poll(harness.now), SupervisorEvent::Died { .. }));
            harness.advance(Duration::from_secs(1));
            supervisor.poll(harness.now);
        }
        // 再稳定跑一段，计数应当被清零
        harness.advance(Duration::from_secs(120));
        supervisor.poll(harness.now);
        assert_eq!(supervisor.restarts_in_window(), 0, "稳定运行过就不该累积");
        assert!(supervisor.backend_available());
    }

    #[test]
    fn recovery_is_reported_once() {
        let mut harness = Harness::new();
        let mut supervisor = Supervisor::with_policy(harness.spawner(), policy(), harness.now);
        supervisor.poll(harness.now);
        harness.advance(Duration::from_secs(61));
        assert_eq!(supervisor.poll(harness.now), SupervisorEvent::Recovered);
        // 第二次 poll 不该再报
        assert_eq!(supervisor.poll(harness.now), SupervisorEvent::None);
    }

    #[test]
    fn an_unusable_device_is_not_restarted() {
        let mut harness = Harness::new();
        let mut supervisor = Supervisor::with_policy(harness.spawner(), policy(), harness.now);
        supervisor.poll(harness.now);
        supervisor.note_unusable("PawnIO 未安装".into());
        assert!(matches!(supervisor.poll(harness.now), SupervisorEvent::GaveUp { .. }));
        let before = *harness.spawns.lock().unwrap();
        harness.advance(Duration::from_secs(300));
        assert_eq!(supervisor.poll(harness.now), SupervisorEvent::None);
        assert_eq!(*harness.spawns.lock().unwrap(), before, "起来也没用就别反复起");
        // 用户装好了 → 允许再来
        supervisor.note_usable(harness.now);
        harness.advance(Duration::from_secs(1));
        assert_eq!(supervisor.poll(harness.now), SupervisorEvent::Restarted { attempt: 1 });
    }

    #[test]
    fn stopping_terminates_the_child_and_stops_restarting() {
        let mut harness = Harness::new();
        let mut supervisor = Supervisor::with_policy(harness.spawner(), policy(), harness.now);
        supervisor.poll(harness.now);
        supervisor.stop();
        assert!(*harness.terminated.lock().unwrap(), "stop 应当真的关掉子进程");
        assert!(!supervisor.backend_available());
        let before = *harness.spawns.lock().unwrap();
        harness.advance(Duration::from_secs(600));
        supervisor.poll(harness.now);
        assert_eq!(*harness.spawns.lock().unwrap(), before);
    }
}
