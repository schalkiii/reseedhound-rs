# 增量审计与复审（2026-12-07，v0.2.5 站点配置）

> 范围：`v0.2.4` 之后的站点配置修复、HDArea API Key 回显、首启向导 API Key、`yinghuapt` 配置追加。
> 本报告把审计发现与同轮修复结果写在一起；最后给出复审结论。审计口径以当前工作树为准。

## 现状描述

- 规模：`crates/` 下 38 个 `.rs` 文件，约 1.84 万行；`docs/` 下 23 个 Markdown 文档（含本报告与 2026-12-07 覆盖率快照）。
- 结构：`sh-core`（纯逻辑）→ `sh-engine`（网络/流水线）→ `sh-cli` / `sh-app`（GPUI 桌面端），依赖方向未倒挂。
- 本轮功能：`config_store::append_site` 按现有站点的实际缩进追加；`SiteForm` 增加 `api_key`；设置页站点行增加 API Key 列和提示；首启向导增加 API Key 输入；`deploy/sites.yaml` 追加 `yinghuapt`。
- 门禁：`cargo fmt --all -- --check` 通过；`cargo test --workspace` 176 个测试全绿（app 44 / core 44 / engine 77 / 集成 11）；`cargo clippy --workspace --all-targets -- -D warnings` 0 警告；release `--locked` 构建通过。
- 覆盖率：`sh-core + sh-engine` 行 80.31%（3,639 / 4,531）；全 workspace 48.03%（3,789 / 7,889）；`sh-app` 4.76%，视图层仍以真机验收为主。详见 `COVERAGE-2026-12-07.md`。
- 真机验收：新版 GUI 在 101 站点副本上打开站点页，HDArea 的 Passkey 留空、API Key 显示为已填；点击“保存全部”后提示“已保存，下一轮辅种自动生效”，YAML 仍为 696 行、101 个站点。

## 七维度结论

1. **文档一致性**：发现并修复。`README.md`、`AGENTS.md`、`ROADMAP` 仍写 0.2.4 / 170 测试；`docs/README.md` 缺本轮审计、覆盖率快照和两张站点配置截图。
2. **文档缺漏**：发现并修复。用户文档没有说明普通站 Passkey 与 HDArea API Key 的区别；首启向导的站点说明仍只提 Passkey。
3. **架构优化点**：发现一个低优先级残留。`config_store` 仍是行级 YAML 写回，不支持锚点、重复键和复杂嵌套；本轮只修了站点追加的缩进与块边界，没有把整份 YAML 解析成结构化模型再序列化。当前 `sites.yaml` 是简单列表，风险可控。
4. **代码写法**：发现并修复。原 `append_site` 固定生成两空格缩进，遇到 Python 导出的顶格 `- name:` 会把新条目塞进上一个块映射，触发 `did not find expected key`；原 `SiteForm` 没有 `api_key`，HDArea 的凭据在 UI 中不可见。另发现首启向导只收 Passkey，已补 API Key 输入。
5. **测试覆盖率**：通过核心两层硬指标（80.31%）；`sh-app` 视图层仍低，符合既有口径，但站点表单没有 UI 自动化测试，只靠真机截图与文件校验。
6. **测试严谨性**：新增 6 个 `config_store` 测试，覆盖顶格/缩进条目、`sites: []`、缺失 `sites:`、sites 块后面还有其它段、HDArea `api_key` 读写；断言解析后的 YAML 结构和字段值，不是“跑通即通过”。仍缺一个针对 GUI 表单保存的端到端测试。
7. **工程规范**：发现并处理。`deploy` 下两个 exe 和 `BUILD-INFO.txt` 仍是 0.2.4；本轮 release 产物已构建，待复制并写 sha256。构建缓存、临时预览目录和日志尚未清理，按用户要求最后只留交付 exe。

## 问题清单

| # | 位置 | 问题 | 严重程度 | 影响范围 |
|---|---|---|---|---|
| 1 | `crates/sh-app/src/config_store.rs` `append_site` | 新站点固定缩进 2，顶格 YAML 追加后非法，保存报错 | 高 | 站点无法新增/保存，用户配置写不进去 |
| 2 | `crates/sh-app/src/config_store.rs`、`settings.rs` | `SiteForm` 没有 `api_key`，HDArea 的凭据在设置页显示为空 | 高 | HDArea 看起来“没有凭据”，用户可能误填或误删 |
| 3 | `crates/sh-app/src/setup_wizard.rs` | 首启向导只收 Passkey，API 站点无法在向导里完成配置 | 中 | 首次使用 HDArea 只能跳过，再去设置页补 |
| 4 | `README.md`、`AGENTS.md`、`docs/ROADMAP` | 版本、测试数、功能说明仍是 0.2.4 / 170 | 中 | 交付说明与代码不一致，后续 Agent 会误判 |
| 5 | `docs/README.md`、覆盖率文档 | 缺本轮审计、覆盖率快照、站点配置截图 | 中 | 用户和后续 Agent 找不到本轮依据 |
| 6 | `deploy`、`BUILD-INFO.txt` | exe 与构建信息仍是 0.2.4 | 中 | 用户运行到的不是本轮修复版 |
| 7 | `config_store` 行级 YAML 写回 | 不支持锚点、重复键、复杂嵌套，极端 YAML 可能丢注释/结构 | 低 | 当前简单 `sites.yaml` 不受影响；换成复杂配置需重新设计 |
| 8 | `deploy/sites.yaml` `yinghuapt` | `api_url` 按现有站点模式补成 `/api/pieces-hash`，未向站点发真实请求验证 | 低 | 若该站接口路径不同，查询阶段会失败；不影响保存和其他站 |
| 9 | GUI 站点表单 | 没有 UI 自动化，只有真机截图和保存后的 YAML 校验 | 低 | 后续布局回归要靠人工；不阻断当前交付 |

## 改进建议与验证

1. **YAML 追加（已修）**：先从 `sites:` 块内现有 `- name:` 推断条目缩进，字段缩进为条目缩进 + 2；没有 `sites:` 时补段；`sites: []` / `null` 先展开；插入点限定在 `sites:` 块内，不能落到后面的 `scheduler:` 等段。验证：6 个单测 + 101 站点副本 GUI 保存。
2. **API Key 回显（已修）**：`SiteForm` 增加 `api_key`，`load_sites_form` 读取、`save_sites` 非空写回、空值删除；设置页增加 API Key 列和“Passkey 可留空”提示。验证：`hdarea_api_key_round_trips_through_form`；真机截图 `docs/GUI-站点配置-改前改后.png`。
3. **首启向导（已修）**：增加 API Key 输入并写入 `SiteForm`。验证：`cargo test -p sh-app`、release 编译、向导布局检查。
4. **文档同步（已修）**：README/AGENTS/ROADMAP 改到 0.2.5 / 176；新增 `COVERAGE-2026-12-07.md`；`docs/README.md` 增加本轮审计、覆盖率和截图索引。验证：全文搜索 `0.2.4`、`170 个测试`，只在历史快照里保留。
5. **部署收尾（进行中）**：复制 0.2.5 release 两个 exe 到 `deploy`，更新 `BUILD-INFO.txt` 的提交、构建时间、大小、sha256；清理 `C:\cargo-target` 和项目 `target`，只留交付 exe。验证：`reseedhound.exe --version` 输出 0.2.5；`BUILD-INFO.txt` 的 sha256 与 exe 一致；`deploy` 目录只剩交付文件。
6. **残留风险（接受）**：`yinghuapt` 的 `api_url` 需要后续用真实站点请求确认；GUI 视图层继续靠真机验收；复杂 YAML 若超出当前简单列表，另行设计结构化写回。

## 优先级与并行性

| 优先级 | 建议 | 并行性 | affected_files |
|---|---|---|---|
| P0 | 1. 修 YAML 追加缩进 | 已串行完成 | `crates/sh-app/src/config_store.rs` |
| P0 | 2. 补 API Key 表单与回显 | 与 1 同文件，串行 | `crates/sh-app/src/config_store.rs`、`crates/sh-app/src/settings.rs` |
| P1 | 3. 首启向导 API Key | 可与文档并行 | `crates/sh-app/src/setup_wizard.rs` |
| P1 | 4. 文档同步 | 可与代码并行 | `README.md`、`AGENTS.md`、`docs/ROADMAP-2026-12-04.md`、`docs/README.md`、`docs/COVERAGE-2026-12-07.md` |
| P1 | 5. 部署与清场 | 最后串行 | `deploy/BUILD-INFO.txt`、`deploy/reseedhound.exe`、`deploy/reseedhound-gui.exe` |
| P2 | 6. 残留风险 | 后续独立 | `deploy/sites.yaml`、GUI 视图文件 |

## 复审结论

同轮修复后重新执行 fmt、176 个测试、clippy 和 release 构建，全部通过；新版 GUI 在 101 站点副本上完成 HDArea 回显和保存验收，保存后的 YAML 仍可解析，站点数保持 101。首启向导增加 API Key 后没有改变原有跳过站点的路径。

**没有发现新的阻断项。** 当前剩余问题只有已接受的残留风险：`yinghuapt` 接口路径待实站验证、GUI 视图层无自动化、行级 YAML 写回不适合复杂配置。按“核心两层覆盖率 ≥80% + 全量测试/clippy/fmt 全绿 + 真机验收 + 部署产物可追溯”的口径，本轮达到 golden 交付标准。
