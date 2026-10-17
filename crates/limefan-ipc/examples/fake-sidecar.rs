// SPDX-License-Identifier: GPL-3.0-or-later
//!
//! 一个假的 LHM sidecar 可执行文件。
//!
//! 用途：在没有 Windows、没有 .NET、没有一块 LHM 支持的主板的情况下，
//! 把整套控制链路跑起来看：
//!
//! ```text
//! # 终端 1
//! cargo run -p limefan-ipc --example fake-sidecar -- --pipe limefan-lhm
//!
//! # 终端 2
//! cargo run -p limefan-cli -- hardware --sidecar-pipe limefan-lhm list
//! cargo run -p limefan-cli -- hardware --sidecar-pipe limefan-lhm set /lpc/nct6687d/control/0 60 --yes
//! cargo run -p limefan-cli -- hardware --sidecar-pipe limefan-lhm snapshot
//! ```
//!
//! 也支持脚本化温度，便于演示曲线跟随：
//!
//! ```text
//! cargo run -p limefan-ipc --example fake-sidecar -- --temp 40,40,55,70,85,85,60,45
//! ```

use std::process::ExitCode;
use std::time::Duration;

use limefan_ipc::{FakeSidecar, PipeName, SidecarServer};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut pipe = PipeName::lhm();
    let mut temperatures: Vec<f32> = Vec::new();

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pipe" => {
                let Some(value) = args.next() else {
                    eprintln!("--pipe 需要一个名字");
                    return ExitCode::FAILURE;
                };
                match PipeName::new(value) {
                    Ok(name) => pipe = name,
                    Err(error) => {
                        eprintln!("管道名不合法：{error}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--temp" => {
                let Some(value) = args.next() else {
                    eprintln!("--temp 需要一串逗号分隔的温度");
                    return ExitCode::FAILURE;
                };
                temperatures = value.split(',').filter_map(|item| item.trim().parse::<f32>().ok()).collect();
            }
            "--help" | "-h" => {
                println!(
                    "用法：fake-sidecar [--pipe NAME] [--temp 40,55,70]\n\
                     \n\
                     起一个假的 LHM sidecar（内存硬件模型，含占空比→转速响应）。"
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("无法识别的参数：{other}（用 --help 看用法）");
                return ExitCode::FAILURE;
            }
        }
    }

    let mut sidecar = FakeSidecar::with_typical_hardware();
    if !temperatures.is_empty() {
        // 只动 CPU 温度，其余传感器保持不变（脚本里没提到的键不会被动）
        let script = temperatures
            .iter()
            .map(|value| [("/amdcpu/0/temperature/0".to_string(), Some(*value))].into_iter().collect())
            .collect();
        sidecar.set_script(script);
    }

    eprintln!("假 sidecar 正在监听 `{pipe}`（Ctrl-C 退出）");
    let server = SidecarServer::new(pipe, Box::new(sidecar));
    match server.run(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))) {
        Ok(()) => {
            eprintln!("收到 shutdown，退出");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("sidecar 出错：{error}");
            let _ = Duration::from_millis(0);
            ExitCode::FAILURE
        }
    }
}
