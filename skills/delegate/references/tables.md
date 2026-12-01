# 仓库级外挂表协议（`tables` v1）

让外部业务队列（GPU 训练队列、发版表等）保持单一写入口，同时复用 `delegate` 零锁 Stop Hook、`status`、`board --resume` 与 `delegate table` 渐进式查表。

## 1. `.delegate.json` 声明（仅仓库级，用户级忽略并提示）

```json
{"tables": [{"id": "gpu-queue", "title": "GPU 训练队列",
  "snapshotPath": ".local/run/training-queue-state.json",
  "refreshCmd": "uv run python scripts/train_queue.py sync-snapshot", "hook": "high"}]}
```

- `id`（必填）：`^[a-z0-9][a-z0-9_-]{0,31}$`，同仓唯一（≤8 张，避开 `refresh`/`snooze`）。
- `title`（必填）：非空短标题（建议 ≤24 字）。
- `snapshotPath`（必填）：原子写入的只读 JSON 路径；支持 `~/...`、绝对或仓库相对路径（拒 `..` 与 `\0`）。
- `refreshCmd`（可选）：仅显式 `delegate table refresh [<id>]` / `table <id> --refresh` 在仓库根执行（默认 15s 超时）；`hook`/`status`/`board` 严禁派生子进程。
- `hook`（可选，默认 `"normal"`）：`"off" | "normal" | "high"`，限定最高 Stop Hook 级别（`"normal"` 将 `high` 封顶降为 `normal`）。

## 2. 只读快照 Schema（`version: 1`，硬上限 `256 KiB`）

```json
{"version": 1, "updatedAt": "2026-12-01T20:20:00Z", "staleAfterSeconds": 900,
 "summary": "在训 1 · 待训 3 (P0×1)",
 "alerts": [{"id": "8.18-idle-p0", "severity": "high", "message": "8.18 空闲，P0 就绪待派",
   "next": "uv run python scripts/train_queue.py dispatch --next",
   "workId": "W416", "detailPath": ".local/run/job.yaml", "cooldownSeconds": 1800}],
 "rows": [{"id": "T042", "title": "qwen3-rerank-v2", "state": "ready", "focus": "P0 · ≥24G",
   "next": "uv run python scripts/train_queue.py dispatch T042",
   "workId": "W416", "detail": "lr=2e-5, bs=64", "detailPath": "configs/qwen3.yaml"}]}
```

- 根字段：`version`（`1`）、`updatedAt`（RFC3339）、`summary`（空串静默）、可选 `staleAfterSeconds`（默认 `3600`，`0` 永不过期）、可选 `alerts[]`/`rows[]`。
- `alerts[]`：`id`/`message`/`next` 非空、`severity` 仅 `"high" | "normal"`，可选 `workId`/`detailPath`/`cooldownSeconds`。
- `rows[]`：`state` 复用 7 态 `attention | ready | active | verify | blocked | deferred | done`；`detail` ≤1000 字符；`detailPath` 在 L2 打印 `原文：<detailPath>`。

## 3. 安全红线、Stop Hook 与 CLI

- **绝不回写 `snapshotPath`**：冷却与暂缓仅写 `<state>/table-remind.json`。读取前验普通文件（拒 FIFO/目录）与 `256 KiB` 上限；缺失/坏 JSON/超限不令 `hook`/`status`/`board` 崩溃。
- **过旧抑制**：`now - updatedAt > staleAfterSeconds` 时自动静默 Stop Hook `alerts[]`，仅在 `board --resume`/`table` 标 `(过旧)`。
- **排位与隔离**：`high` 排 Tier 3（卡链后、未读交付与 `waiter` 前，冷却 30m），`normal` 排 Tier 8（6h）。未用过 `delegate` 的会话静默放行；`hook check` 默认隔离他仓表（绑定本会话 `workId` 除外）；`alert.workId` 有 `work claim` 自动豁免。
- **命令**：`delegate table [--json]`（L0）、`table <id> [--all] [--state <态>] [--refresh] [--json]`（L1，折 `blocked/deferred/done`）、`table <id> <row_id> [--json]`（L2）、`table refresh [<id>] [--timeout SECS]`、`table snooze <id>[:<alert_id>] --until <4h|24h|ISO> --reason "…"`（无永久 `ack`，接入 `hook stats` 归因）。
- **看板与 `snapshot`**：`delegate snapshot` 零锁导出 `tables[]` 并将活跃 `high` 告警汇入 `pulse`/`alerts`；`delegate-tui` 维持现有 4 页签，在 `1 总览`「需要关注」展示活跃告警（无告警零占位），在 `2 工作` 底部提供「外挂表」折叠分组与右侧 Markdown/摘要详情（空表隐藏、严禁执行 `refreshCmd`）。
