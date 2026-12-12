# 文档索引与权威边界

> 2026-12-09。这个文件只解决一件事：同一件事有多份说法时，先看哪一份。

## 当前权威

| 文档 | 负责什么 |
|---|---|
| [README.md](../README.md) | 用户怎么下载、运行、构建、跑测试 |
| [AGENTS.md](../AGENTS.md) | Agent 必须遵守的红线、当前状态、下一步入口 |
| [ROADMAP-2026-12-04.md](ROADMAP-2026-12-04.md) | 尚未实施的后续功能与优先级 |
| [RELEASE.md](RELEASE.md) | 本机出 release 包、覆盖 deploy、写 BUILD-INFO 的流程 |
| [COVERAGE-2026-12-07.md](COVERAGE-2026-12-07.md) | 本轮生产口径覆盖率快照 |
| [PERF-2026-12-09-stage1.md](PERF-2026-12-09-stage1.md) | 阶段1 目录扫描新旧构建对照（43,299 个种子） |
| [PERF-2026-12-09-stage2-negative-cache.md](PERF-2026-12-09-stage2-negative-cache.md) | 阶段2 站点查询负缓存：设计、测试与生产对照 |
| [FIX-2026-12-09-qb-visibility.md](FIX-2026-12-09-qb-visibility.md) | qB 批量添加后的可见性对账（0.2.9） |
| [FIX-2026-12-12-429-throttle.md](FIX-2026-12-12-429-throttle.md) | 阶段2 429 日志规律与自适应限速（0.2.11） |
| [PYTHON-INDEX.md](PYTHON-INDEX.md) | Python 版行为规格基线，Rust 对齐依据 |

`deploy/BUILD-INFO.txt` 是部署产物对应哪次提交、哪个 sha256 的唯一标记，不放进 docs。

## 历史快照

以下文档记录当时的事实和决策，不再代表当前状态。里面的测试数、版本号、待办、性能数字都只属于当时：

- [RUST-PLAN.md](RUST-PLAN.md) — 重写计划（已收口）
- [REALRUN-2026-12-09.md](REALRUN-2026-12-09.md) — 1209 首轮、错误页修复、0.2.7 复核与 b19 清理快照
- [REALRUN-2026-12-09-seeds.md](REALRUN-2026-12-09-seeds.md) — 1209 首轮成功种子的站点详情页清单（78 颗）
- [REALRUN-2026-12-09-1227-seeds.md](REALRUN-2026-12-09-1227-seeds.md) — 0.2.7 复核轮 qB 实际新增种子详情页清单（65 颗）
- [AUDIT-2026-11-16.md](AUDIT-2026-11-16.md) — 前三轮审计
- [REALRUN-2026-12-02.md](REALRUN-2026-12-02.md) — 2026-12-02 真实配置辅种运行快照
- [REALRUN-2026-12-08.md](REALRUN-2026-12-08.md) — 2026-12-08 樱花修复验证与当轮运行快照
- [AUDIT-REPORT-2026-11-17.md](AUDIT-REPORT-2026-11-17.md) — 第四轮审计
- [AUDIT-REPORT-2026-12-02.md](AUDIT-REPORT-2026-12-02.md) — 2026-12-02 审计与配置差异
- [AUDIT-REPORT-2026-12-02-R2.md](AUDIT-REPORT-2026-12-02-R2.md) — 2026-12-02 第二轮审计
- [AUDIT-REPORT-2026-12-04-R3.md](AUDIT-REPORT-2026-12-04-R3.md) — 运行历史增量审计（当轮已修复）
- [AUDIT-REPORT-2026-12-04-R4.md](AUDIT-REPORT-2026-12-04-R4.md) — 首次收进托盘提示增量审计（当轮已修复）
- [AUDIT-REPORT-2026-12-04-R5.md](AUDIT-REPORT-2026-12-04-R5.md) — v0.2.3 发布后复审（无新增阻断项）
- [AUDIT-REPORT-2026-12-04-R6.md](AUDIT-REPORT-2026-12-04-R6.md) — 日志面板增量审计（问题已修复，数字为当轮快照）
- [AUDIT-REPORT-2026-12-04-R7.md](AUDIT-REPORT-2026-12-04-R7.md) — R6 修复后复审（无新增阻断项）
- [AUDIT-REPORT-2026-12-07.md](AUDIT-REPORT-2026-12-07.md) — v0.2.5 站点配置修复审计（含复审结论）
- [AUDIT-REPORT-2026-12-07-R1.md](AUDIT-REPORT-2026-12-07-R1.md) — sh-app 测试覆盖增量审计（含覆盖率口径修正）
- [AUDIT-REPORT-2026-12-07-R2.md](AUDIT-REPORT-2026-12-07-R2.md) — R1 修复后复审（无高/中优先级遗留）
- [COVERAGE-2026-12-04.md](COVERAGE-2026-12-04.md) — 上一轮生产口径行覆盖率快照（核心两层 80.31%）
- [GUI-FIX-2026-11-16.md](GUI-FIX-2026-11-16.md) — 早期 GPUI 适配记录
- [CONFIG-FIX-2026-11-17.md](CONFIG-FIX-2026-11-17.md) — 配置读写与 qB 5.x 修复
- [PERF-2026-11-17.md](PERF-2026-11-17.md) — 性能实测
- [CROSS-AUDIT-PY-RS-2026-11-17.md](CROSS-AUDIT-PY-RS-2026-11-17.md) — Python ↔ Rust 交叉审计
- [BENCHMARK.md](BENCHMARK.md) — 解析性能对照

## 版本历史

不单独维护 `CHANGELOG.md`。版本历史以 `git log`、`git tag` 和 GitHub Releases 为准，避免再维护一份会和代码脱节的平行记录：

```powershell
git log --oneline
git tag --sort=-v:refname
gh release list
```

## GUI 视觉记录

- [日志面板改前改后](GUI-日志面板-改前改后.png)
- [日志面板 · 关键字过滤](GUI-日志面板-过滤.png)
- [日志面板 · 暂停跟随](GUI-日志面板-暂停跟随.png)
- [日志面板 · 导出](GUI-日志面板-导出.png)（截图拍摄于文件名加毫秒之前，当前版本会带 `-mmm` 后缀）
- [应用图标](GUI-应用图标.png)
- [托盘图标改前改后](GUI-托盘图标-改前改后.png)
- [运行历史 · 仪表盘最近](GUI-运行历史-仪表盘.png)
- [运行历史 · 历史页](GUI-运行历史-历史页.png)
- [首次收进托盘提示](GUI-首次收进托盘提示.png)
- [站点配置改前改后](GUI-站点配置-改前改后.png)
- [站点配置 API Key](GUI-站点配置-API-Key.png)

## 维护规则

- 当前状态、测试数、下一步只写在 AGENTS / README / ROADMAP 三处，其他位置只放指针。
- 历史文档不追改当时数字；如果结论已过时，在文首标“历史快照”，不要把它改成第二份现状文档。
- 新增长期文档前先看本索引；同一事实已经有权威文档时，改那一份，不另起一份。
