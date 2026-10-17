# 贡献指南

## 许可与签名

本项目以 **GPL-3.0-or-later** 发布。提交补丁即表示你同意以同一许可发布你的贡献。
我们使用 **DCO**（Developer Certificate of Origin）而不是 CLA，因此每次提交都要签名：

```bash
git commit -s -m "core: 修正 stop% 在 start% 为 0 时的行为"
```

## 开发环境

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
# 我们的目标平台是 Windows，改动后请确认交叉编译仍然通过：
rustup target add x86_64-pc-windows-gnu
cargo check --workspace --target x86_64-pc-windows-gnu
```

## 改动控制语义时

`docs/control-semantics.md` 是**规格**，`crates/limefan-core/tests/semantics.rs` 是它的
可执行版本。任何影响控制行为的改动必须同时更新这两处，并在 PR 描述里说明"哪个编号的语义变了、
为什么"。评审者会按这个清单检查。

## 加新的硬件后端

1. 在 `limefan-engine` 之外新建 crate（例如 `limefan-backend-pawnio`），实现 `Hardware` trait；
2. **不要**在 `limefan-core` 里引入任何平台相关依赖；
3. 提供一份 `docs/hardware-support.md` 条目：芯片型号、主板、验证过的功能、已知问题；
4. 为芯片寄存器表补单元测试（用录制下来的快照，不需要真机）；
5. 写入硬件前先确认 `--read-only` 模式可用。

## 关于安全

* 任何写寄存器的代码都必须先能被 `--read-only` 关闭；
* 不要在错误路径上把 Super I/O 留在配置模式（参考 `LpcIo` 的实现）；
* 不允许引入 `WinRing0`（`deny.toml` 已禁止）；
* 新增依赖前确认许可在白名单内，并跑 `cargo deny check`。
