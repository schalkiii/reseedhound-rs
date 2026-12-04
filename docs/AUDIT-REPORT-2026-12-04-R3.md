# 增量审计：运行历史（2026-12-04 R3）

> 历史快照：本报告记录 2026-12-04 当轮的发现，代码已在同一轮修复；后续以 AGENTS / ROADMAP 为准。

审计范围：本次新增的 `run_history` 表、调度器落盘、仪表盘“最近”一栏，以及相关文档。
项目基线：36 个 Rust 文件、14,181 行；审计时 104 个测试，修复后 106 个测试；clippy 0 警告；fmt 通过。

## 现状描述

- `sh-core/src/cache.rs` 新增 `run_history` 表、`RunRecord`、`insert_run`、`recent_runs`。
- `sh-engine/src/scheduler.rs` 每轮结束写入一条摘要，`CycleReport` 增加开始时间、触发方式、模式和演练标记。
- `sh-app/src/main.rs` 启动时读最近 20 条，每轮回调追加一条；`dashboard.rs` 在数据条下显示最近 3 条。
- 老库打开时自动建表，不改动 `pieces_cache` / `reseed_history` / `dead_torrents`。

## 问题清单

| # | 位置 | 问题 | 严重度 | 影响 |
|---|------|------|--------|------|
| 1 | `crates/sh-core/src/cache.rs` `insert_run` | 只追加、不裁剪，长期运行会让 `run_history` 无限增长 | 中 | 数据库逐年变大，备份和查询成本上升 |
| 2 | `crates/sh-engine/src/scheduler.rs` `record_run` 与 `crates/sh-app/src/main.rs` `on_report` | `CycleReport` → `RunRecord` 的字段映射写了两遍 | 中 | 新增字段时容易漏改一处，GUI 与落盘数据不一致 |
| 3 | `crates/sh-app/src/main.rs` 启动加载 | 读历史失败时 `unwrap_or_default()` 静默吞掉错误 | 低 | 数据库损坏时用户只看到空白“最近”，没有日志线索 |
| 4 | `docs/AGENTS.md`、`README.md`、`docs/ROADMAP-2026-12-04.md` | 仍写 103 个测试，也没有运行历史说明 | 中 | 下一次接手会按旧基线判断，文档与代码不一致 |
| 5 | `crates/sh-core/src/cache.rs` 测试 | 只测了正常写入与重开，未测保留上限、空表、错误字段边界 | 中 | 裁剪逻辑一旦写错不会被发现 |

## 改进建议

### A1. 给运行历史加保留上限（优先）

- 做法：`insert_run` 成功后只保留最近 200 条；常量放在 `cache.rs` 顶部并写注释。
- 文件：`crates/sh-core/src/cache.rs`、`crates/sh-core/src/cache.rs` 测试。
- 验证：插入 205 条后 `recent_runs(500)` 只返回 200 条，最旧一条被删除，最新一条仍是最后插入的记录。

### A2. 提取唯一的 `CycleReport → RunRecord` 转换

- 做法：在 `sh-engine/src/scheduler.rs` 给 `CycleReport` 加 `to_run_record()`；`record_run` 和 GUI 回调都调用它。
- 文件：`crates/sh-engine/src/scheduler.rs`、`crates/sh-app/src/main.rs`。
- 验证：`cargo test --workspace`；GUI 最近一栏字段与数据库记录一致。

### A3. 启动读取失败写日志

- 做法：把 `TorrentCache::open(...).and_then(...)` 的 `Err` 用 `tracing::warn!` 记录，再退回空列表。
- 文件：`crates/sh-app/src/main.rs`。
- 验证：把 `db.path` 指到不可写目录启动 GUI，日志出现告警且窗口仍能打开。

### A4. 同步文档基线

- 做法：测试数改 104；在 AGENTS 当前状态、README 功能列表、ROADMAP 已落地项补“运行历史”。
- 文件：`AGENTS.md`、`README.md`、`docs/ROADMAP-2026-12-04.md`。
- 验证：全仓库搜索 `103 个测试` / `103 测试` 无残留（历史快照除外）。

## 优先级与并行性

1. A1（高，先做；只改 `cache.rs` 与其测试）
2. A2（中，A1 完成后做；改 `scheduler.rs` 与 `main.rs`）
3. A3（低，可与 A2 同批；改 `main.rs`）
4. A4（中，代码稳定后做；只改文档）

A1 与 A4 文件不重叠，可并行；A2 与 A3 都改 `main.rs`，需串行或合并为一次改动。
