# 合入审查卡（渐进式披露）与分层并行验收

合入仍由主控把关（不做 autoApply）；本能力通过 L0–L3 渐进式披露与分层并行验收让审查更快、更准。

## 渐进式披露（L0 → L3）

- **L0（一行）**：出现在 `status`、`wait` 与 `events` 交付通知中，由宿主零锁零 git 子进程直读（结合纯文件系统 `HEAD` 比对）：包含验收结果（含跑/跳层）、审查结论、改动文件与增删行数（开启 `git diff -M -C -l0` 重命名/复制检测，目录整体搬家按 rename 仅计内容差异并在有重命名时标注 `含重命名 N`；合入/冲突/保护路径仍严格保持 `--no-renames`）、风险项计数（如 `风险 3：模型可见文字 2、迁移/Schema 1`）、快进状态（`预合并中` / `快进 ✓（基于 <short>）` / `快进 ✗ 主干已前进` / `预合并冲突：<文件>` / `预合并失败` / 未就绪时 `快进 —`）与下一步命令 `delegate card <run>`。
- **L1（一屏审查卡）**：`delegate card [run] [--json] [--round]`，首行仅展示 `代码 +a/-b（测试 +c/-d）`（基于 `-M -C -l0` 与改动分类，兼容旧 `card.json` 回退总计）：
  1. **做了什么**：宿主跳过 `# 总结` 等泛标题并优先从结论段截取 `result.md` 前 3 行、附原文路径与总行/字数（不修改原文；若代码已改动并跑完验收但回复含待确认问题，另附一行事实提示）；存在多轮返工（`round-N-result.md`）或 `reply` 续做链（含已归档祖先）时紧挨摘要列出每轮原文路径、行/字数与 `delegate result <run> --round <1..=N> / --all` 入口（`--round` 仅看本 run 轮次），另附实际审查模型、审查员一句结论与 `verdictFile` 路径；若审查模型不可用回退则另行写 `审查改用 <别名>（原因）`，开头未识别出明确通过/返工结论时不补问而是原样保留 `review.md`、落 `NEEDS_CONTROLLER` 并附事实提示，配置 `review.extra` 且命中条件时附补充审查结论（不一致标 `意见不一致` 并升 `NEEDS_CONTROLLER`）或额度跳过行 `补充审查跳过：Claude 池剩余 5 小时 N% / 本周 M%`。
  2. **风险项**：按严重度（严重 > 高 > 中 > 低）排序，逐条给出 `文件:行`、规则/来源与一句原因（只指出该看哪里，不做裁决；无则写 `无`）；并与审查员 `## 主控重点看` 清单按同 hunk / ±5 行去重合并（标明 `规则`、`审查员` 或 `规则+审查员`）。
  3. **测试与验收**（旁注本轮审查范围：`全量` / `增量（N 个文件）` / `同步轮未审`）：确定性统计新增/修改/删除测试数，以及验收各层执行结果与跳过/复用/兜底原因；纯同步轮（`git range-diff` 为空且无同文件重叠，或 `--sync=agent` 仅改动冲突块内行）在验收全绿后跳过审查并标「同步轮，沿用上一轮审查 PASS」。
  4. **其余改动**：汇总折叠非代码/测试类（快照与 fixtures、生成物、文档、`.delegate.json` 自定义 `diffCategories.extra` 及纯重命名/复制计数），并将未命中风险项的文件按目录折叠成一行一组（目录 + 文件数 + `+A/-D`）。
  5. **下一步**：`delegate diff <run> --risky`、`delegate diff <run> --total`、`delegate apply <run>`（需签字时附 `delegate sign <run>`）。
- **L2（仅看风险 hunk）**：`delegate diff <run> --risky [--round] [-- paths...]` 只输出命中规则或审查员提示的 hunk，前后各带 5 行上下文及 `# 风险命中:` 标注。
- **L3（完整 diff）**：`delegate diff <run> [--total]` 保持原样。

## 风险规则（内置 + `.delegate.json` `riskRules`）

内置 10 类确定性规则（均由宿主基于 `-M -C -l0` diff 计算；纯重命名/复制及仅版本号路径搬家且内容仅替换该版本号的文件直接跳过，只对真正发生内容变动的行告警）：
1. `model_visible`（模型可见文字，高）：沿用 `controllerReviewPaths`。
2. `migration_schema`（迁移/Schema，高）：`migrations/**`、`*.sql`、`schema.*`、`*.proto`、`*.graphql` 或 SQL DDL。
3. `weakened_test`（测试减弱，高）：删除测试文件/测试定义、净删减断言或按语言与语法识别新增跳过标记（Rust `#[ignore]`、Python `@pytest.mark.skip`/`@unittest.skip`、JS/TS `it.skip`/`xit(`、Go `t.Skip`，不误命 `sys.exit`）。
4. `dependency`（依赖/Lockfile，中）：lockfile 变更（仅本包自身版本号变化除外）或清单文件新增依赖。
5. `protected_path`（受保护路径，高）：命中 `protect` / `defaults.protect`（含 `--allow` 放开项）。
6. `config_constant`（配置/常量，中）：`const`/`static` 数值定义（不含 `[&str; N]` 数组类型长度）、配置限额或含 `timeout`/`limit`/`max`/`default`/`threshold` 等配置词的默认值/超时变更（不含 `7.min(len)` 切片截取与普通字段回退）。
7. `concurrency_unsafe`（锁/并发/unsafe，高/中）：`unsafe`、`Mutex`/`RwLock`/`flock`/原子或线程原语。
8. `secret_internal`（敏感信息/内网，严重）：私钥、常见 Token/硬编码凭据、内网 IP 或内网主机名。
9. `large_deletion`（大段删除，中）：单 hunk 删除 ≥40 行且净删明显，或整文件删除。
10. `size_budget`（体量，中/低）：比对改动前后文件总行数（`maxLines`）、单测试函数行数（`maxTestFnLines`）与估算 token（`maxTokens`，自动读取目标仓 `.repo-governance.json` `budgets` 并可由 `.delegate.json` `riskRules.sizeBudgets` 覆盖或补充）；**仅在本次改动使文件或测试函数跨过阈值（中）或已超且继续增长（低）时标出**，已超但未碰或缩小的不标。

仓库可在 `.delegate.json` 配 `riskRules` 定制：

```json
{
  "riskRules": {
    "disable": ["config_constant"],
    "largeDeletionLines": 50,
    "sizeBudgets": [
      {"paths": ["crates/**/*.rs", "!**/generated/**"], "maxLines": 1000, "maxTestFnLines": 150},
      {"paths": ["skills/*/SKILL.md"], "maxTokens": 4000}
    ],
    "extra": [
      {
        "id": "sandbox_policy",
        "label": "沙箱策略",
        "severity": "high",
        "paths": ["crates/sandbox/**"],
        "content": ["seccomp", "cgroup"],
        "reason": "涉及沙箱隔离策略改动"
      }
    ]
  }
}
```

## 改动行数分类（内置 + `.delegate.json` `diffCategories`）

审查卡按路径将改动分为 5 类：代码 / 测试 / 快照与 fixtures（`*.golden.*`、`*.golden`、`FIXTURES/`、`__snapshots__`、`*.snap`）/ 生成物（`src/generated/`、`**/generated/**`、各类 lockfile 及 `.delegate.json` `generated.paths`）/ 文档（`.md`/`.txt`/`.rst`/`docs/`）。首行仅报「代码 +a/-b（测试 +c/-d）」，其余折叠入「4. 其余改动」；仓库可通过 `diffCategories` 补充路径规则（支持 `!` 排除）或自定义分组（优先级：自定义 `diffCategories` > 快照 > 生成物 > 文档 > 测试 > 代码）：

```json
{
  "diffCategories": {
    "snapshot": ["harnesses/*.harness/FIXTURES/**"],
    "extra": [{"label": "生成翻译", "paths": ["harnesses/locales/**"]}]
  }
}
```

## 分层验收（`acceptRules`）与并行审查

`.delegate.json` 支持可选 `acceptRules`（按 glob 匹配改动文件，支持 `!` 排除），与单条 `accept` 向后兼容：

```json
{
  "accept": "full-check-cmd",
  "acceptRules": [
    {"name": "rust-fast", "tier": "fast", "paths": ["crates/**/*.rs"], "command": "cargo fmt --all -- --check"},
    {"name": "rust-slow", "tier": "slow", "paths": ["crates/**/*.rs"], "command": "cargo clippy --workspace --all-targets -- -D warnings"},
    {"name": "web", "tier": "fast", "paths": ["apps/web/**"], "command": "pnpm check:web"}
  ]
}
```

- **Fail-closed 全量兜底**：若改动为空/未知、有任意改动文件未命中任何规则、或命中构建配置（`Cargo.*`、`xtask/**`、`package.json`、各类 lockfile、`tsconfig*.json`、`Makefile`、`.delegate.json` 等），自动回退跑全量 `accept`（未设 `accept` 则跑全部 `acceptRules`）。
- **快层 → 慢层与审查并行**：先串行跑命中的 `fast` 层（失败直接 `rejected`，不起慢层与审查员）；`fast` 通过后，命中的 `slow` 层与独立只读审查员（在隔离 `review-ro` 目录）并行执行。
- **任一失败即互相取消**：慢层失败立停审查员并标为 `cancelled`（绝不记成 `PASS`，状态为 `rejected`）；审查员判 `REWORK` 立停慢层进入返工；仅两者都通过才进入 `delivered`。
- **返工增量重跑**：返工后仅重跑本轮增量改动命中的层与尚未通过的层；未受影响且已通过的层标记 `reused` 直接复用并在 `accept.layers` 与审查卡里注明原因。

## 后台预合并（`_merge-worker`）与快进 `apply`

合入仍由主控审查后手动 `delegate apply`（不做 `autoApply`，不自动 rebase/续做）：

1. **事件驱动 `_merge-worker`**：每仓库单实例短命后台进程（`<state>/premerge/<repo-key>.lock` 非阻塞 `LOCK_NB` + `.wake` 无丢唤醒标记），在 run 进入 `delivered`（审查 `PASS` 或未开审查，且无未签字 `controllerReviewPaths`）、`delegate sign` 成功、或主控提交后由零锁 `status`/`card` 读路径发现过期时自动拉起；多 run 排队时按「沿 `parent` 链归并到根 run 后的传递阻塞下游数」降序优先预合并。
2. **持久化集成 worktree**：放在 `<cache>/premerge/<repo-key>/worktree`（绝不放进源仓库，worker 永远不碰源工作区），复用 `target/` 与 `node_modules/`；每次先 `git reset --hard <源 HEAD>`，再对源 HEAD 与本 run 净 diff 做三方合并。
3. **按层验收与产物**：集成树与原已验树完全一致时直接复用原验收结果，否则只跑命中的 `acceptRules` 层（未配时跑 `accept`，无超时/轮数上限，停滞沿用 `stall_warning`）；成功后在源仓钉 `refs/delegate/premerge/<run>` 并原子写 `premerge.json`（含 `baseHead`、`mergedTree`、`changedPaths`、跑过的层与耗时）；冲突或验收失败则写 `premerge_conflict` / `premerge_failed` 事件（带冲突文件与 `premerge.log` 指针），交主控决定 `reply`。
4. **快进 `apply`（<2s）**：所有写源工作区操作严格发生在 `apply.lock` 内。命中「源 `HEAD == baseHead` 且源工作树在 `changedPaths` 上无脏改」时，直接把 `mergedTree` 的这些路径写入源工作区（保持未提交语义，不碰 git index）并跳过重跑验收；任一条件不满足则失败关闭回退到三方合并，并输出一行原因（如「主干已前进 2 个提交，走三方合并」）。
5. **展示联动**：L0（`status`/`wait`/`events`）、L1（`card`）以及 `delegate-tui` 的 run 行、详情栏和工作表「此刻在干什么」列实时展示 `预合并中`、`快进 ✓（基于 <short>）`、`快进 ✗ 主干已前进`、`预合并冲突：<文件>` 与 `预合并失败`。

## 漏网缺陷记账（`Fixes-Run`）

合入后才发现由某个已合入委派任务引入的缺陷时，在修复提交的提交说明末尾追加 `Fixes-Run: <原 run-id>` trailer（一次修复涉及多个原任务时可写多行）；`delegate apply --commit` 不自动添加该 trailer，手动写在提交说明里时原样保留。

用 `delegate escapes [--since 30d] [--repo PATH] [--json]` 扫描仓库 `git log` 中的 `Delegate-Run:` 与 `Fixes-Run:`，按原 run（含已清理后的归档记录）汇总各审查模型、写手模型与任务类别的合入数、漏出数及比例，找不到 meta 的单独计入「未知 run」。
