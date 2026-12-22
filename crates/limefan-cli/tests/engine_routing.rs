// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI 与引擎宿主之间的**路由**测试。
//!
//! a4 的全部主张就是一句话：**引擎在跑的时候，CLI 通过它执行，而不是再起一个。**
//! 两个引擎同时写同一批寄存器会互相把对方的写入判成"外部篡改"，风扇会在两个值之间
//! 来回跳 —— 这是最难查的一类故障，所以它必须有测试守着。
//!
//! 这里真的起 `limefan-service`（`--backend fake`，不碰真硬件），再真的跑 `limefan`
//! 命令，断言输出。

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// 找同 profile 输出目录下的可执行文件。
///
/// `limefan` 是本 package 的 bin，Cargo 通过 `CARGO_BIN_EXE_limefan` 给出准确路径
/// （兼容旧的 `deps/` 布局以及新版 Cargo 的 `build/<pkg>/<hash>/out/` 布局）；
/// 同 workspace 的其他 bin（如 `limefan-service`）则位于其同级输出目录下。
fn sibling_binary(name: &str) -> PathBuf {
    let limefan_exe = Path::new(env!("CARGO_BIN_EXE_limefan"));
    if name == "limefan" {
        return limefan_exe.to_path_buf();
    }
    let file_name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let mut last_dir = limefan_exe.parent().expect("limefan 可执行文件应有父目录");
    for dir in limefan_exe.ancestors().skip(1) {
        last_dir = dir;
        let candidate = dir.join(&file_name);
        if candidate.is_file() {
            return candidate;
        }
        if dir.join("build").is_dir() || dir.join("deps").is_dir() {
            break;
        }
    }
    panic!("找不到 {name}（试过 {}）—— 先 `cargo build`", last_dir.join(&file_name).display());
}

struct Harness {
    dir: tempfile::TempDir,
    pipe: String,
    service: Option<Child>,
}

impl Harness {
    fn start(label: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pipe = format!("limefan-ctl-test-{label}-{}", std::process::id());
        let mut harness = Self { dir, pipe, service: None };
        // 先写一份配置
        harness.limefan(&["profile", "init"]).check();
        harness.service = Some(
            Command::new(sibling_binary("limefan-service"))
                .args([
                    "--config-dir",
                    harness.dir.path().to_str().unwrap(),
                    "--daemon",
                    "--backend",
                    "fake",
                    "--tick-ms",
                    "50",
                    "--ctl-pipe",
                    &harness.pipe,
                    "--log",
                    "-",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("起 limefan-service"),
        );
        harness.wait_for_engine();
        harness
    }

    fn limefan(&self, args: &[&str]) -> Output {
        let mut command = Command::new(sibling_binary("limefan"));
        command.args(["--config-dir", self.dir.path().to_str().unwrap(), "--ctl-pipe", &self.pipe]);
        command.args(args);
        let output = command.output().expect("跑 limefan");
        Output {
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        }
    }

    fn wait_for_engine(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.limefan(&["status"]).stdout.contains("引擎：在运行") {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("limefan-service 没能在 10 秒内起来");
    }

    fn engine_running(&self) -> bool {
        self.limefan(&["status"]).stdout.contains("引擎：在运行")
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.service.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Output {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

impl Output {
    /// 断言成功（返回 `&Self` 会让 `let x = f().expect_success();` 借用临时值，
    /// 所以这里返回 `()`，用 `expect_success().stdout` 那种形式需要先绑定）。
    fn check(&self) {
        assert!(
            self.status.success(),
            "命令失败（{}）：\n--- stdout ---\n{}\n--- stderr ---\n{}",
            self.status,
            self.stdout,
            self.stderr
        );
    }

    fn all(&self) -> String {
        format!("{}{}", self.stdout, self.stderr)
    }
}

fn config_dir(harness: &Harness) -> &Path {
    harness.dir.path()
}

/// **一个**测试，一个引擎。
///
/// 刻意不拆成多个 `#[test]`：引擎互斥体是**全局**的（这正是它的意义），
/// 而 `cargo test` 默认并行跑同一个文件里的测试 —— 拆开之后除了第一个之外，
/// 其余的都会因为"已经有一个引擎在运行"而失败。这不是测试写法问题，
/// 而是被测试的性质本身。
#[test]
fn engine_routing_end_to_end() {
    let mut harness = Harness::start("routing");

    // ---- 1) status 说引擎在跑 ----
    let status = harness.limefan(&["status"]);
    status.check();
    assert!(status.stdout.contains("引擎：在运行"), "{}", status.stdout);
    assert!(status.stdout.contains("后端"), "{}", status.stdout);
    assert!(status.stdout.contains("已跑"), "{}", status.stdout);
    assert!(status.stdout.contains("/lpc/nct6687d/control/0"), "{}", status.stdout);

    // ---- 2) 第二个引擎必须被互斥体挡住 ----
    let second = Command::new(sibling_binary("limefan-service"))
        .args([
            "--config-dir",
            config_dir(&harness).to_str().unwrap(),
            "--daemon",
            "--backend",
            "fake",
            "--ctl-pipe",
            &format!("{}-second", harness.pipe),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("起第二个 limefan-service");
    let output = second.wait_with_output().unwrap();
    let text = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(!output.status.success(), "第二个引擎应当起不来：{text}");
    assert!(text.contains("已经有一个 limefan 引擎在运行"), "{text}");

    // ---- 3) 写占空比走引擎 ----
    let control = "/lpc/nct6687d/control/0";
    let dry = harness.limefan(&["hardware", "set", control, "70"]);
    assert!(dry.stdout.contains("通过引擎"), "应当说明会走引擎：{}", dry.stdout);
    assert!(dry.stdout.contains("没有实际写入"), "{}", dry.stdout);

    let done = harness.limefan(&["hardware", "set", control, "70", "--yes"]);
    done.check();
    assert!(done.stdout.contains("已通过引擎设置"), "{}", done.stdout);

    // 引擎应当进入手动模式并（按步进限幅）走到 70%
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut reached = false;
    while Instant::now() < deadline {
        let status = harness.limefan(&["status"]);
        if status.stdout.contains("手动") && status.stdout.contains("70%") {
            reached = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(reached, "引擎应当进入手动模式并到达 70%");

    // ---- 4) sim --apply 临时应用配置，跑完放回去 ----
    let sim = harness.limefan(&["sim", "--backend", "lhm", "--apply", "--ticks", "3"]);
    sim.check();
    let text = sim.all();
    assert!(text.contains("引擎已经在运行，将通过它执行"), "{text}");
    assert!(text.contains("已把引擎原来的配置放回"), "跑完必须放回去：{text}");
    assert!(harness.engine_running(), "引擎应当还在跑");

    // ---- 5) 纯模拟不该走引擎 ----
    let fake = harness.limefan(&["sim", "--backend", "fake", "--ticks", "3"]);
    fake.check();
    assert!(!fake.all().contains("引擎已经在运行"), "纯模拟不该走引擎：{}", fake.all());

    // ---- 6) 交还固件 ----
    let restored = harness.limefan(&["hardware", "restore", control, "--yes"]);
    restored.check();
    assert!(restored.stdout.contains("已通过引擎交还固件"), "{}", restored.stdout);

    harness.stop();
}

/// 没有引擎时 `status` 要给出可执行的下一步，而不是一句"没连上"。
///
/// 这个测试不碰引擎互斥体，所以可以和上面那个并行跑。
#[test]
fn status_without_an_engine_suggests_what_to_do() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(sibling_binary("limefan"))
        .args([
            "--config-dir",
            dir.path().to_str().unwrap(),
            "--ctl-pipe",
            &format!("limefan-ctl-test-none-{}", std::process::id()),
            "status",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).to_string();
    assert!(text.contains("引擎：没有在运行"), "{text}");
    assert!(text.contains("limefan-service --daemon"), "应当告诉用户怎么常驻：{text}");
    assert!(text.contains("sim --backend lhm --apply"), "应当给出临时控制的做法：{text}");
}
