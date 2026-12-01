---
name: delegate
description: 把可独立验收的任务交给 Pi 或 agy 同事在后台并行完成，按结果把关。需大范围只读调研、改动前要第二意见/看图审查、或有两个以上可并行且可命令验收的子任务时主动使用；按 scout（侦察）/ review（审查）/ write（写入带验收）三档派发，过程不进主控上下文，只回结论与下一步。Use to proactively delegate or parallelize verifiable scout/review/write tasks to Pi or agy colleagues and review by results.
license: MIT
compatibility: Linux x86_64 或 aarch64；入口是安装时下载的静态二进制 bin/delegate，不需要 Python；需要 pi CLI（pi-kit 的 rpi 通道下 `pi` 即 rpi）。
metadata:
  version: "6.66.0"
  binary: delegate
  extra-binaries: delegate-tui
---

# Delegate（按结果委派）

你是主控：把边界清楚的任务交给同事（Pi 或 agy），自己继续推进，回来看结果并决定是否采纳。同事不能再委派。

## 用法

```bash
D=<本技能目录>/bin/delegate

$D board --resume                                             # 新会话/压缩后一屏恢复全局进度
$D start --read-only "目标与需核实结论"                        # 只读侦察（显式档位用 --tier scout|review，看图加 --image）
$D start --worktree --accept "测试命令" --card "卡片标题" "目标与范围"  # 隔离写入并自动建卡（已有卡用 --work Wxx；复用地图加 --map <run>）
$D work add "下游任务" --after-applied Wxx                    # 串起工作表 DAG，上游合入后解锁
$D work ask nod "问题" --rec "建议" --if-undecided "后果" --cost "成本" [--blocks Wxx]  # 登记所有者案头 Qxx（默认 nod；--blocks 原子挂阻塞；答复后 close/drop）
$D wait                                                       # 后台等结论（agy 设 WaitMsBeforeAsync=500；Codex/pi 分段 wait --max 5m；勿 sleep 轮询）
$D reply <run> "决定或修改意见"                                # 追问/答复提问/返工（运行中直接追加，结束自动续接）
$D card <run> && $D land <run> -m "提交说明"                   # 审查卡核对后一站式合入、验收、提交并清 worktree（完整 diff 用 $D diff <run>）
$D colab status                                               # Colab 多账号算力与空转检查（隔离登录 login / 导入 import / 选号 pick / 停机 stop）
```

## 规则

1. 默认档位、思考深度、只读探路、基线同步与合入清理均已自动选好，常规任务勿传多余选项；多行说明用 `--prompt-file -` 加 heredoc，设计稿加 `--class design`。
2. 同事看不到你的上下文：写清目标、范围、验收命令和已知事实；看到 `提问` 状态用 `reply` 回答（不算返工）。
3. `land`/`apply` 末行是结论，`FAILED（未合入）` 按提示处理，勿在旧代码上跑测试，勿套短 `timeout`。
4. 主控亲自排查某条 run/工作项时用 `$D work claim <run|Wxx> --note "<在做什么>"` 暂标「主控处理中」（免 Stop 催促，合入/续作/结项或 `work unclaim` 自动清除）。
5. 凡需所有者点头、动手、看卡或拍板的事（push、发版、花钱、方向取舍），**发问同时必先登记 `Qxx` 进所有者案头**（`$D work ask nod "问句" --rec "…" --if-undecided "…" --cost "…" [--blocks Wxx]`），绝不只留在聊天里或误用 `work defer`；所有者一答复立即 `work close/drop Qxx`，确保 `status`/`board --resume`/`work --owner` 永不漏项。
6. 凡商定后续要做、分阶段延后（如 Phase 1/2/3、Gen-2）、或由侦察/审查拆出的下游工程任务，**当回合即用 `$D work add` 入表并串好前置依赖**（`--after-work` / `--after-applied` / `--after-delivered`），绝不只留在聊天里；拆分完成后再收尾当前母项。
7. **大小分级派发**：边界清楚、低风险的小问题直接派默认 `write` 档落地；涉及架构、协议、安全边界、提示词/训练方案或大范围取舍的大问题，先派参谋（高价审阅模型 `--tier review --model <参谋别名> --thinking high`）做第二视角审阅定案，再拆批派 `write` 档执行。

> 快照对象钉在 `refs/delegate/<run-id>/*`（`clean` 时移除），普通 `git gc` 安全；切勿执行 `git prune` 或 `git gc --prune=now|all`。

## 按需参考

- 命令与收结果：[命令与选项](references/commands.md)、[示例](references/recipes.md)、[收结果与状态](references/reading-results.md)、[目录与产物](references/output-and-files.md)（另见 `$D --help`）
- 路由、配置与账号：[模型路由与适配卡](references/model-routing.md)、[配置](references/configuration.md)、[运行与远端](references/runtime.md)、[agy 账号与用量](references/agy-accounts.md)
- 审查、合入与工作表：[审查卡与预合并](references/review-card.md)、[审查要点](references/review-rubric.md)、[并行合入](references/parallel-safety.md)、[合入员与 Radar](references/merge-and-radar.md)、[工作表](references/worktable.md)、[外挂表](references/tables.md)
- 运维与长跑：[清理与回收](references/cleanup.md)、[磁盘健康](references/disk-health.md)、[容量与工期](references/capacity.md)、[续接与长跑](references/practice.md)、[长时间推进](references/long-run.md)
