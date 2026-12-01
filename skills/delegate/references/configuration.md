# 用户与仓库配置、检查拦截

`XDG_CONFIG_HOME` 未设时使用系统约定的用户配置目录。

## Remote：重命令转到构建机

SSH host 只认用户配置；仓库 `remote.host` 始终报错。

```json
{"remote":{"host":"ci","root":"build/delegate","programs":["cargo"],"maxHeavy":4,
 "profile":"env.sh","slice":"build.slice","forwardEnv":["RUST_LOG"],
 "light":["uv run --frozen pytest","uv run --frozen python scripts/verify_*"],"maxLight":4}}
```

无 host 即关闭。仓库可逐字段覆盖（数组整体替换），但不能设置 host；`remote: false` 关闭本仓库，`--no-remote`（`start`/`reply`/`work add --auto -- <start-args>` 与 `queue add` 均支持，启动回显标「远程：关」）或 `DELEGATE_REMOTE=0` 关闭且随 reply 继承，显式环境变量可覆盖。`remote.light` 为可选的 argv 前缀/通配模式数组（支持空格串或 token 数组，单 token 内支持 `*`/`?`），命中命令仍在远端执行但改走独立轻队列（宽度 `remote.maxLight`，默认 4，0 不限），不占 `remote.maxHeavy`；未配置时行为不变。`config`/`--help` 展示生效值（含主机），`remote check` 一行检测 SSH/rsync/程序版本，失败 75。

环境、profile、依赖与限制见 [runtime.md](runtime.md)。

## 用户与仓库配置

用户配置 `${XDG_CONFIG_HOME}/delegate/config.json` 支持 `remote`、`disk`、`agentDeny`、`measure`、`measureCpus`、`env`、`maxRework`、默认 `accept`/`acceptTimeout`/`evidence`、`maxActive`、`maxHeavy`、`heavyJobs`、`repoMaxActive`、`models`/`tiers`/`classModels`/`thinking`、`sourceBuild.paths`、`standing`、`defaults`、`resultChars`、`cleanupKeepExecutables`、`agy`。仓库根 `.delegate.json` 使用相同字段并保存仓库事实（`disk` 与 `remote.host` 仅限用户配置）。

`measure` 是 argv 前缀数组，例如 `{"measure":[["cargo","xtask","bench-concurrency"]]}`；仓库配置覆盖用户配置。`measureCpus` 是预约核列表（如 `"8-11"`），未设置时取最后 `max(2, nproc/3)` 个在线逻辑核。匹配的同事、验收、证据和 lane 命令自动排队到机器级测量预约；预约开始时在跑的 lane 命令会让出预约核，预约期间普通 lane 命令使用其余核。

- 标量：仓库 > 用户 > 内置默认；`DELEGATE_MAX_ACTIVE`/`MAX_HEAVY`/`HEAVY_JOBS`/`REPO_MAX_ACTIVE` 最高，`0` 不限（`heavyJobs` 须 ≥1）。整机/仓库默认 32/0；编译并发按可用线程自动推导（`budget = max(1, 线程 − 2)`，`maxHeavy` 默认 `max(2, budget / 12)`），由 `<state>/jobserver.fifo` 共享令牌池按资历权重动态公平分配给各 `lane` 进程（注入 `MAKEFLAGS`/`CARGO_MAKEFLAGS`/`CARGO_BUILD_JOBS`，显式上限用 `heavyJobs`；远端按远端线程 `budget / remote.maxHeavy` 注入，不含 `cargo test`/链接器线程）。写入默认 `accept`/`acceptTimeout`/`evidence` 仓库优先、CLI 覆盖或关闭；只读不继承。
- 模型选择分为 `tiers.scout/review/write`、`models` 别名、`classModels`（如 `{"design":"carbon"}`，按键合并，显式 `--model` 永远优先）与 `thinking`；models/tiers/classModels 按键合并，详见 [用途、模型与思维长度](model-routing.md)。
- 任务测试用可重复的 `--accept-also COMMAND` 以 `&&` 追加到生效 `--accept` 或默认命令（与 `--no-accept` 冲突退出 2）；`--accept` 替换默认命令时 start 提示原命令。
- `env` 按键合并（仓库优先）；`agentDeny` 按 `(argv, exact)` 去重（缺省 `exact: false`），仓库同键覆盖 hint，仓库可用 `allow: true` 撤销完全匹配的用户规则（用户级禁用 `allow`）。
- `sourceBuild` 整对象按仓库 > 用户 > 默认覆盖（`paths: []` 关闭），相对路径独立校验越界与外部符号链接（退出 2）；仅写入收尾测一次，阈值 `DELEGATE_SOURCE_BUILD_WARN_GIB`（默认 60 GiB，0 关闭），见 [清理](cleanup.md)。
- `standing` 支持字符串、数组或 `{"all","write","readOnly"}`，按字段仓库覆盖用户，附在任务末尾并列生效 deny；reply 沿用会话，`--fresh` 重读。
- `defaults` 按字段仓库覆盖用户，含 `worktree`、`keepCommits`、`protect`/`acceptAlso`、`timeout`、`evidence`；CLI 覆盖默认。`--allow <path>` 在保护范围内按次放行（reply/fresh 继承），正文提受保护路径仅提示补 `--allow`；`worktree.cleanOnApply`（默认 true）控制 apply 后清理。
- `resources` 按资源名仓库覆盖用户（前缀匹配同 `agentDeny`），只登记占用不加锁，`busy` 按 `/proc` 剔除已退出进程。
- `acceptBlind`（glob 数组，仓库覆盖用户）：交付命中仍可交付，但短行、JSON 与 apply 末行提示最多 5 个文件及余数。
- `resultChars`（正整数，默认 20000，`DELEGATE_RESULT_CHARS` 优先）：答复超 1.25 倍才截断显示头尾；`--max-answer N` 超 1.5 倍自动续接压缩，不计返工。
- `cleanupKeepExecutables` 追加去重（内置 `sccache`），按可执行文件名豁免回收，不能配路径。
- `worktree`、`generated`、`applyVerify`、`board`、`mergeAccept`、`autoMerge`、`radar`、`areas`、`fill`、`hotspots`、`designPaths`（如 `["apps/ui-sandbox/"]`，任务说明路径命中时自动推断 `--class design`）、`tables`（仓库级只读外挂表协议，详见 [外挂表](tables.md)）只认仓库；用户级忽略并 stderr 提示。`ownerDrop`（仓库级相对路径数组，如 `["tmp/"]`，拒绝绝对路径、`..`、空串与用户级配置）：仅读 `lstat` 元数据（绝不读文件内容、不跟随符号链接、不设深度/文件数上限，单次扫 ≥1000 文件在 `status` 提醒一行），首次静默建基线，基线后新增/变更经 `hook check`/`work`/`snapshot` 零锁实时可见并在写路径落盘 `owner_drop` 事件与高置信唤醒 `deferred` 所有者项。
- 两份文件独立校验，错指文件与字段退出 2；meta/summary/`--json` 记 `configSources`。普通 reply 沿用 env/deny/验收/证据，fresh 更新 deny/standing，返工与容量读当前配置。

用户级示例：

```json
{"maxActive":32,"repoMaxActive":0,"maxRework":1,
 "models":{"cheap-a":{"model":"provider/fast-model","cost":"low"},
           "main":{"model":"provider/code-model","thinking":"medium","cost":"main"},
           "advisor":{"model":"provider/deep-model","cost":"high"}},
 "thinking":"high",
 "tiers":{"scout":"cheap-a","review":"main","write":[{"model":"main","maxActive":10},"cheap-a"]},
 "env":{"CUDA_VISIBLE_DEVICES":""},
 "agentDeny":[{"argv":["cargo","xtask","check"],"hint":"主控合入后跑全量；同事改跑 cargo test -p <crate>"}]}
```

## 模型价位（cost）

`models.<alias>` 支持可选相对价位档 `cost`（`"low" | "main" | "high"`，不写金额）；旧的字符串写法照常可用，非法值在配置校验时直接报错（退出 2，不静默回退）。`delegate fit`、`delegate tiers` 在每个别名旁显示价位（未设显示 `—`），`delegate fit --json` 带 `cost` 字段；`start`/`reply` 启动回显在模型旁附 `〔<cost>〕`，仅显示不自动换模型、不拦截。四类适配卡与路由规则见 [model-routing.md](model-routing.md)。

## 同事全量检查拦截（agentDeny）

仓库根 `.delegate.json` 示例：

```json
{"agentDeny": [
  {"argv": ["cargo", "xtask", "check"], "hint": "全量检查由主控合入后跑；改跑 cargo test -p <crate>"},
  {"argv": ["cargo", "xtask", "infra-test"], "exact": true, "hint": "带过滤参数只测相关用例"}
]}
```

默认按完整 argv 大小写敏感前缀匹配；`exact: true` 要求 argv 完全相等（不忽略或重排 `+toolchain`/`--locked`）。规则 `argv` 非空、首项为程序名、`hint` 非空、无 NUL，同程序按序匹配首条。

启动时在 `agent-shims/` 生成 shell shim 并插入同事 PATH 前端（reply 继承）；命中输出 hint 到 stderr 并退出 77，未命中透传 exec。同事的 `lane` 同样继承 shim PATH。`denied.log` 累计次数，结论记 `denied: N`；进程匹配三个 shim 始终生成。验收、证据、setup、生成核对、apply 与主控 `lane` 不注入 shim。威胁模型是防误用，非安全沙箱。

- `stall`：`{"idle":"30m","command":"90m","accept":"10m"}`，`"0"` 关闭；`DELEGATE_STALL_IDLE`/`COMMAND`/`ACCEPT` 优先，均只发 `stall_warning` 不杀进程。远端 `ssh` / `remoteExec` 执行不以本地 `ssh` 进程 CPU `<1%` 判卡，改按远端输出流/心跳与显著放宽的静默阈值判定（`DELEGATE_LANE_REMOTE_STALL_SILENT`，默认 ≥30m，`"0"` 关闭）。
- `autoCard` / `work.autoCard`（用户与仓库均支持，仓库优先，`DELEGATE_AUTO_CARD` 覆盖）：控制写任务未传 `--work`/`--no-card` 时是否自动创建 `Wxxx` 工作项（合入后自动关闭）；未显式配置时对 `--card "<标题>"` 与 `--tier write` 自动建卡。
- `checkIn`：wait 检查线时长，`"0"` 关闭；`DELEGATE_CHECK_IN` 优先。未设置时 Claude Code 与 agy（`ANTIGRAVITY_CONVERSATION_ID`）使用 50m，其它调用方不设默认。
- `agy`：`{"agent":"<名>"}` 为 agy 同事附加 `--agent <名>`（新会话、续做与 `probe` 生效），名称非空且无空白/控制字符，未设不变。agy 1.5.17 起自定义 agent 的对话按更高费率扣额度（上游实测约 4 倍，官方称有意为之），默认不设；同事规则写进 `~/.gemini/GEMINI.md`。
- `review`（默认关）：`true` 或 `{"enabled"?,"tier"?:"review"|"scout","model"?,"thinking"?,"rubric"?,"extra"?}`（仓库按字段覆盖用户）。模型按 `--review-model` > 仓库 > 用户 > review 档选，快层过与慢层并行审查（[review-rubric.md](review-rubric.md)），`review.extra` 命中条件且额度够时并行给第二意见，详见 [review-card.md](review-card.md)。
- `acceptRules` / `riskRules` / `diffCategories`（可选，向后兼容单条 `accept`）：按路径分快/慢验收层、定制审查卡风险/体量预算规则，以及补充审查卡改动行数分类（`code`/`test`/`snapshot`/`generated`/`docs` 与 `extra` 自定义类），详见 [review-card.md](review-card.md)。
- `controllerReviewPaths`：glob 数组（`*`/`?`/`**`/末尾 `/`），仓库优先。命中一律升 `NEEDS_CONTROLLER` 并附 diff 与 SHA-256，主控 `delegate sign <run>` 签字（改一字即失效，`sign --check` 验签），并作为审查卡「模型可见文字」规则源。
- `mergeAccept` / `autoMerge`（仓库级）：`mergeAccept` 为 `delegate merge` 终验命令（默认等于 `accept`）；`autoMerge` 为 glob 数组（默认空，支持 `!` 排除与 `add:` 纯新增），全改动命中且审查 `PASS` 标「可自主合入」，详见 [合入员与 Radar](merge-and-radar.md)。
- `radar`（仓库级）：`{"collect":[命令或{"name","command"}],"tier"?:"scout"|"review","model"?,"thinking"?,"timeout"?}`；确定性采集算指纹，未变零 token 退出，变化派只读 scout 更新 `<state>/radar/<repo>/board.md`，见 [合入员与 Radar](merge-and-radar.md)。
- `areas`（仓库级，默认关）：`{"<块名>":{"paths":["前缀",...],"l0":"..."}}`（或单串 `prefix`）；`start` 命中后按 `<state>/area-ab.json` 奇偶交替分 `B`（末尾追加 `l0` 前 3 非空行）与 `A`，写 `area`/`areaGroup`/`areaExperiment` 进 `meta.json`。
- `fill` / `hotspots`（仓库级，默认关）：`fill: {"target":6,"maxInfraDocsShare":0.3}`（`target=0` 关）在 `reconcile` 写链 `< target` 时无模型补位（不计只读）；`hotspots: ["README.md",...]` 仅避让同撞热点的候选项，其余路径不互斥，见 [容量](capacity.md)。

## 主控宿主与钩子安装

主控宿主表由 `delegate hosts [--json]` 统一维护；正式支持 4 个主控（`claude`、`agy`、`codex`、`pi`），Cursor 与 Kilo 只装 Skill、不接钩子、任何钩子调用均静默放行：

- **安装 / 卸载钩子**：`delegate install-hooks --host <claude|agy|codex|pi> [--path PATH] [--stop-only] [--uninstall]`（幂等合并、写前备份 `.bak`、保留用户其他条目）。`scripts/install.sh` 检测到 `~/.claude`、`~/.gemini`、`~/.codex` 时自动调用。
- **Codex（`codex-cli 0.171.0`）**：支持 `~/.codex/hooks.json` 的 `Stop` 与 `PreToolUse`（`--format codex`；无后台唤醒，PreToolUse 不拦前台 `delegate wait`，收结果用前台分段 `delegate wait --max <分钟>`；首次交互启动需确认信任 `hooks.json`）。
- **Pi / rpi（`rpi 0.20.0`）**：扩展需编译 Rust cdylib，只装 Skill（`~/.agents/skills` 与 `~/.rpi/agent/skills`）并标能力位；delegate 启动的 Pi 同事通过 `--no-skills` 与 `DELEGATE_AGENT` 隔离，主控收结果用前台分段 `delegate wait --max <分钟>`。
- **收工拦截范围**：仅拦截本会话自己派的任务（caller 匹配）；跨会话 30 分钟卡链穿透与孤儿接盘只投给本仓库在 `sessions.json` 有记录（用过 delegate）的会话，从没派过活的会话与宿主表外工具（Cursor/Kilo 等）一律静默放行。
