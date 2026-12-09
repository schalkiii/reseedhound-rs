# qB 批量添加后的可见性对账（2026-12-09）

> 记录 0.2.9 对阶段3 “qB 返回 add 成功但短轮询找不到” 的处理，不承诺消除所有失败。

## 问题

0.2.9 之前的 0.2.8 生产第二轮（`run_history.id=13`）里，阶段3 匹配 323 颗，
成功 11、失败 39。日志里有一批：

```text
qB 返回添加成功但多次回查仍未找到目标种子，按失败计: ... (站点: yinghuapt)
```

qB 的 `torrents/add` 已经返回成功，但 16×250ms = 4 秒内 `torrents/info?hashes=...`
还看不到。批量添加几百颗时，qB 处理队列变长，4 秒不够；这些种子实际可能已经在
qB 里，只是被记成失败，下一轮又会被当成“待辅种”重新查。

## 改了什么

- `TaskOutcome` 新增 `pending_verify`。add 成功但 4 秒不可见时，不再立即计失败，
  而是记下 `pieces_hash / site_name / torrent_id / info_hash / file_name`。
- 一颗种子如果已通过别的站点成功，或确认已在下载器，它的待对账项直接丢弃，
  不影响统计。
- 阶段3 所有添加任务结束后，按 `pieces_hash` 分组对账：
  - 每个待对账 hash 先单查一次 qB；没有就等 300ms 再查一次；
  - 任一 hash 在 qB 里，这颗种子补记成功、写 `reseed_history`，需要时执行 resume；
  - 两次都查不到，才计失败；
  - 同一颗种子在多个站点都待对账时，只按一颗种子计一次，避免重复成功。
- 对账用逐颗单查，不重新拉 90 MB 的 `torrents/info` 全量快照；待对账通常只有
  几十颗，单查 16–54ms，成本远低于全量快照。

## 验证

新增集成测试 `pipeline_reconciles_add_success_not_visible_in_short_poll`：

- mock qB 前 16 次单 hash 查询都看不到新种子；
- 第 17 次（阶段末对账）才可见；
- 断言 `succeeded_count=1`、`failed_count=0`；
- 断言只做 1 次启动全量快照，阶段末不再拉全量快照；
- 断言单 hash 查询至少 17 次（16 次短轮询 + 1 次对账）。

门禁：`cargo test --workspace` 216 个测试全过（app 75 / core 45 / engine 82 /
集成 14），`cargo clippy --workspace --all-targets -- -D warnings` 0 警告，
`cargo fmt --all -- --check` 通过。

## 边界

- 如果 qB 确实没有写入（不是延迟），两次补查仍会失败，不会被误记成功。
- 对账只覆盖“add 返回成功”的种子；`AddOutcome::Failed` 仍按失败计。
- 单颗种子在多个站点都 add 成功时，只补记第一个在 qB 里看到的站点，其他站点
  不重复计成功。
- 没有解决下载配额导致的“跳过”；那是站点策略，不是可见性问题。

## 下一步

构建 0.2.9、覆盖 deploy、跑一轮生产，重点看：

- `阶段末对账补记成功` 的数量；
- `阶段末对账确认失败` 的数量；
- 总失败数是否从 39 降下来；
- 阶段3 耗时是否只增加少量单查时间。
