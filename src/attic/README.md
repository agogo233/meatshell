# src/attic — 未接线的历史模块（决策④：两阶段清理的归档层）

本目录保存从 `src/` 移出、**不参与任何编译单元** 的上游拆分模块与旧死代码。
rustc 对没有任何 `mod` 引用的 `.rs` 文件完全无视（零告警、零报错），这正是
此前合并上游时"取回文件但不接线"造成功能静默失效的机制。

2026-11 清理：`settings_callbacks.rs`（7 个函数已内联 `open_window`）、
`misc_callbacks.rs`（`wire_downloads_and_links`/`set_about_libraries` 本地已有同名
实现）为过时副本，已删除；`open_window.rs` 已由 `src/app/open_window.rs` 启用。

## 内容与去向

| 文件 | 说明 | 处理 |
| --- | --- | --- |
| ~~`drag_out.rs`~~ | #504 拖文件到资源管理器（Windows OLE + macOS AppKit 文件承诺，`drag_out_mac.rs` 为 `#[path]` 兄弟文件） | 已启用（2026-12）：移回 `src/app/drag_out.rs`（+ `drag_out_mac.rs`），`app.rs` 声明 `mod drag_out`，`sftp_callbacks.rs` 接线 `on_sftp_drag_out`，`sftp_ui.rs` 提供 `drag_out_items`，界面手势由停靠的 `ui/sftp_panel.slint` 触发；自带测试移回 `tests/app/drag_out/mod.rs` |
| ~~`session_test.rs`~~ | `EditorTest`（上游对话框测试票据机制） | 已启用（2026-11）：移回 `src/app/session_test.rs`，替换 session_callbacks 的 ActiveTest 为 EditorTest/TestTicket 票据 |

2026-12 清理：旧编辑器高亮副本（`editor/`，与活跃的 `app::editor_syntax` 二选一）
与 `tests/ui_auth_prompts.rs`（测的是未接线的 `*_scoped` 弹窗队列，与现役
`EditorTest` 票据互斥）已删除，本目录现只剩本说明文件。

## 复活流程（显式决策）

1. `git mv src/attic/<file>.rs src/app/`（或其它目标位置）
2. 在对应模块树加 `mod` 声明
3. 补齐 `use super::*` 依赖与本地实现的重复符号冲突
4. 跑一次 `cargo test --locked`（本地不编译约定见 AGENTS.md，由 CI 兜底）

直接复制代码回 `src/` 而不删 attic 副本也可以，但**不要**两边同时
`mod` 声明 —— 重复符号与重复回调注册会立即编译失败。
