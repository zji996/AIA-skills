# 统一工作表与适时提示

全机唯一协调层保存在 `<state_dir>/work.jsonl`（每行一个 JSON 工作项，ID `W001…` 单调不复用），以「一件事从待派到已生效闭环」为粒度，跨多 run、多条续做链与多仓库统一跟踪；核心路径纯确定性、零模型 token。

## 1. 7 态状态机与预留字段

- **静默三态（不打扰）**：`blocked`（等 `wait_on`）、`active`（运行/排队中，无卡住告警）、`deferred`（显式暂缓且未到 `deferUntil`）。
- **行动三态（按优先级排序）**：`attention`（提问/失败/NEEDS_CONTROLLER/待合入/合入中（有冲突）/卡住/未读答复）> `ready`（前置满足待派）> `verify`（已合入待结项，或已产出但带 `--needs-verify`、`verify_on`、`artifacts[]`、未勾 `followups[]`、仍有活跃/提问子 run、合入被拒 run 或 `apply --keep-open` 尚未闭环；已合入未关项永不退回 `ready`）。
- **终态**：`done`（显式 `close --evidence`、`drop --reason`、或 `apply` 成功后默认自动关闭，文本 `doneWhen` 仅作验收说明不再阻断自动关项）。
- 预留字段：`artifacts[]` 与 `followups[]` 在 6.31 已落盘并支持手动登记与 `note` 映射，供后续自动捕获直接写入。

## 2. 四层渐进式披露

1. **第 0 层**：`delegate work` 首行输出 `工作表：需处理 … · 就绪 … · 待闭环 … · 推进中 … · 等待 … · 暂缓 …`（有开放非暂缓 `nod/act/card` 所有者项时另剥离显 `· 待拍板 N`，不计入主控 `需处理`；0 时不印）。
2. **第 1 层**：6 列紧凑表（`id` / `repo` / `title` / `state` / `focus` / `next`）；未绑定工作项的活跃/待处理 run 自动按续做链折叠合表为完整可粘贴的 `R:<引用>`（唯一 slug 或完整 run id，不截断加省略号），`next` 列命令亦完整可直接复制执行；默认折叠 `blocked`/`deferred` 计数，`--all` 展开，`--state done` 查已关闭。
3. **第 2 层**：`delegate work show <ID>` 展示完整卡片（完成条件、前置逐条 `✓/⏳`、关联运行链、产物、待办、暂缓/关闭依据）与宿主确定性写出的第 3 层原文指针。
4. **第 3 层**：按卡片指针按需读取 `delegate result <run>`、`delegate diff <run> --total`、任务说明文件或 `docs/owner/README.md`。

## 3. 命令速查

- `delegate work [--owner] [--all] [--state <态>] [--repo <名>] [--rebuild] [--json]`：查看工作表；`--owner` 按 动手/点头/看卡/方向 分组（组内有阻塞下游优先→等待久降序，显示 `已等 …`、阻塞下游与 `close`/`drop` 双命令；暂缓项默认折叠并在顶行计 `· 暂缓 N`，`--all` 展开；缺字段 Q 项标「缺建议」并印 `work wait` 补齐命令）。
- `delegate work ask [nod|act|card|direction] "<具体问句>" [--kind <k>] [--title "<短标题>"] --rec "<推荐>" --if-undecided "<后果>" --cost "<成本>" [--blocks Wxx[,Wyy]] [--drop-path <相对路径>] [--brief <文件>] [--repo <目录>] [--class <类>] [--qid Qxx|Dxxx] [--json]`：一等所有者案头登记命令（1 个位置参数默认 `nod`，2 个位置参数严检首参枚举防拼错，省略 `--title` 自动裁剪问句 60 字不自锁，`direction` 免填推荐/后果/成本；`--blocks` 同锁原子挂 `owner:Qxx` 并清目标 `defer_*`/`run_defers` 转 `blocked`，任一目标非法原子报错；同仓重复仅写 stderr 不污染 `--json`）。
- `delegate work show <Wxx|Qxx|Dxxx|R:id> [--json]`：查看工作项或所有者事项卡片（Q 项卡片附「在等它的工作」、缺字段补齐建议与 `close`/`drop` 闭环双命令）。
- `delegate work add "<标题>" [--repo <目录>] [--class feat|unblock|infra|docs] [--files <前缀>] [--done-when "<条件>"] [--needs-verify] [--brief <文件>] [--needs-owner nod|act|card --ask "…" --rec "…" --if-undecided "…" --cost "…"] [--verify-on <条件>] [--after-applied <run|Wxx>] [--after-delivered <run>] [--after-work <Wxx>] [--wait-owner <Qxx>] [--after-time <4h|YYYY-MM-DD|ISO>] [--artifact <路径>] [--owner-kind <k> ...] [--auto -- <start参数>]`：立项或建项（`--brief`/路径指向他仓仅提醒不阻断）。
  - 自动派发仓库优先级：显式 `--repo`（`add`/`wait` 可设可改）> `--after-applied` 最近 run 仓库 > 登记时仓库。
  - `--class feat|unblock|infra|docs`（`add`/`wait`）：价值类别；缺类别不参与补位且行尾标「缺类别」。
  - `--needs-owner` / `--owner-kind`：非 `direction` 须填四字段；`act` 配仓库 `ownerDrop` 或 `--drop-path` 时在 `work show`/`work --owner` 展交付位置。命中拍板/批准/审批/对外/删除/不可逆等词且无前置仅警告并提示 `work ask`。
  - `--needs-verify` / `--verify-on <COND>`：`apply` 默认自动关 `done`；仅显式 `--needs-verify`、未满足 `--verify-on`（`run_applied:`/`work_applied:`/`work_closed:`/`owner:`/`commit_exists:<sha>`/`human:<文字>`，拒 `cmd:`）、`artifacts`、未勾 `followups`、在跑/提问/未过 run、所有者项或 `apply --keep-open` 留 `verify`。无 `runs`/`--brief`/`--auto` 且挂 `human:`/`--needs-verify` 解锁直入 `verify`；无 `--brief`/`--auto`/`runs` 的 `ready` 项 1h 后进 Stop 提醒并标 `缺说明`。
- `delegate work wait <Wxx|Qxx> [--title "<标题>"] [--repo <目录>] [--class <类>] [--files <前缀>] [同上前置] [--needs-verify|--no-needs-verify] [--needs-owner nod|act|card ...] [--ask … --rec … --if-undecided … --cost … --drop-path <相对路径>] [--verify-on <条件>] [--brief <文件>] [--no-auto] [--clear]`：更新字段、前置、闭环策略或补齐 Q 项四字段（`title` 由 `ask` 派生时改 `--ask` 自动同步 `title` 不自锁；`--clear` 仅清 `wait_on`，清自动派发用 `--no-auto`）。
- `delegate work ack-drop [<path>|--all] [--repo <目录>] [--json]`：确认仓库 `ownerDrop` 交接目录的无关新文件为已读（同一 `(mtimeNs, size)` 不再拦截或唤醒 `deferred`）；`work close/drop <Qxx>` 自动确认匹配该项的文件，`events --since` 读过对应 `seq` 亦视为已读。
- `delegate work import-dag <FILE> [--dry-run] [--repo <目录>] [--json]`：读 `{"items":[{"key","title","class","brief","doneWhen","after":[key…],"files":[前缀…],"tier","model","thinking"}]}` 批量建项（`after` 转 `work_closed:`、`files` 存前缀并附 `--auto`）；`--dry-run` 仅预览；重 key、成环或 brief 缺失整批拒绝。
- `delegate fill stats [--since 24h] [--repo <目录>] [--all] [--json]`：按 `fill.target` 报冲突率（`>10%`）、返工率（`>28.3%`）、未合入峰值（`>5`）、lane 排队占比（`>15%`）、每 10 交付 agy 周额度与只读占比；越线仅提醒不降档，放开节奏见 [容量](capacity.md)。
- `delegate start --work <Wxx> …`：将 run 绑定到工作项；`delegate reply` 自动继承父 run 的 `workId`。
- `delegate work close <Wxx|Qxx|Dxxx|run> --evidence "<SHA/测试/所有者结论>"` / `delegate apply --closes <Wxx> <run>`：带证据关闭（支持完整 run id、`R:` 引用与唯一前缀；关闭所有者事项自动解锁等它的 `owner:Qxx` 下游；`apply --merge` 留下冲突标记时不自动关闭，工作项进入 `attention` 标「合入中（有冲突）」并提示解冲突后 `work close` 或撤销后 `reply --sync=agent`）。
- `delegate work reopen <Wxx|Qxx|Dxxx> --reason "<重开原因>"`：将误关闭或误放弃的 `done` 工作项重新打开（记录 `reopenReason`/`reopenedAt`，清理关联 run 的 `workClosed*` 标记并按现场重算状态）。
- `delegate work drop <Wxx|Qxx|Dxxx> --reason "<放弃/否决理由>"`：留痕放弃/否决（不自动解锁下游，TUI 按 `x` 可查「已否」）。
- `delegate work defer <Wxx|run> --reason "<原因>" --until <4h|24h|YYYY-MM-DD|ISO>`：暂缓工作项或 run（自动升格暂缓项，必须给理由与到期时间）；非所有者项未挂 `owner:Qxx` 却在原始 `--reason` 命中所有者/拍板/批准/审批/点头等词时在 stderr 给非阻断护栏（优先指向同仓既有 `Qxx` 或 `work ask --blocks` 模板，`--json` stdout 保持纯净）；连续暂缓 3 次标「反复暂缓」。
- `delegate work claim <run|Wxx> --note "<在做什么>" [--until <2h|4h|ISO>]` / `delegate work unclaim <run|Wxx>`：标记主控正在亲自处理（支持完整 run id、`R:` 引用与唯一前缀；默认 2h 到期重新浮出提醒，不设硬上限）；`status`/`work`/TUI/Stop hook 统一显示「主控处理中：`<note>`（已 N 分钟）」，不计入待合入/未通过/需处理计数、Stop hook 不催；执行 `apply`、`reply`、`stop`、`clean` 或 `work close/drop/defer` 时自动清除，也可 `work unclaim` 手动清除。
- **自动收敛假「卡主控」**：两步派发中写手已启动并采用地图的探路 run 自动标「地图已采用」并关闭（不进 attention、不催主控），探路名基于完整写手名生成不再被首句 18 字截断；只读侦察报告里无问号的陈述性清单/未核实项不再误判为提问；`reply`（含 `reply --now`）开出续作后上一轮提问与关联物化工作项自动转 `done`（证据记续作 run id）；已回复的异常终态与已清理的物化单 run 项亦随事实自动收敛。
- `delegate hook check [--format claude|agy|json] [--cwd <目录>]`：零锁零 git Stop 钩子内核（第 1 层），单回合只拦最高优先级 1 件并把其余合进 `另有 N 件：delegate hook pending`；支持 Claude（`block`/静默）与 `agy`（`continue`/`{}`、跳过非 `NO_TOOL_CALL` 与同事进程）。
- `delegate hook pending [--json] [--cwd <目录>]`：只读第 2 层全量待办视图，按优先级每项一行列出对象、状态与下一步命令（不消耗工作项冷却）。
- `delegate hook stats [--weeks N] [--json]`：只读按周统计 `<state>/stop-hook.jsonl` 触发次数与处理去向（挂了 wait / apply 了 / defer 了 / close 了 / wait_on 了 / 被忽略了）。
- `delegate work import-md <文件> [--dry-run] [--include-stale] [--repo <目录>] [--json]`：解析 Markdown 待办并比对 `history.jsonl` 标出疑似已合入/重复项，每条附源文件行号指针。

## 4. 前置条件与只读边界

- `run_applied:<run>` / `work_applied:<Wxx>`（`--after-applied <run|Wxx>`）：给 run 时检查 `.applied`/`.applied-cleaned`、`history.jsonl` 与 `events.jsonl`（兼容直接 `apply` 与 `merge`）；给 `Wxx` 时合入即解锁（不等 `done`，含环检测，`drop` 不自动解锁）。`delegate queue add` 同样支持 `--after-applied`。
- `run_delivered:<run>`、`work_closed:<Wxx>`（含环检测）、`after_time:<ISO>`（外部等待只用 `--after-time` 到点转 `ready` 或 `work defer --until`，不提供自由文本 `--wait-manual` 或 `cmd:` 探针）。
- `owner:<Qxx>`：优先指向工作表中的所有者事项（`Q`/`D` 关闭后自动解锁下游，否决不自动解锁）；未迁入时回退只读扫描 `docs/owner/README.md`。
- **TUI 工作视图**：`delegate tui` 按 `w`/`5` 切到工作表（L0 计数并在有老化项时显示 `老化 N`、所有者事项置顶、依赖链缩进、老化项行尾标 `停 Nh`、缺 brief 的 `ready` 项行尾标 `缺说明`、缺字段的 Q 项行尾标 `缺建议`、Enter 看工作卡含 Q 项「在等它的工作」与 Markdown 卡片正文、`t`/`→` 跳关联 run、`o`/`x` 过滤、`<70` 列手机双行紧凑布局）。

## 5. 适时提示、Stop Hook 分级与迁移

- **尾部追加（零前缀变动）**：所有提示仅追加在命令 stdout 尾部并附宿主写出的原文位置指针：
  - `wait` / `wait --since` / `apply`：附所属工作项、受影响下游及 `verify` 留存原因；若合入/收尾后某项工程前置已全满足、唯一剩余未满足条件为开放 `owner:Qxx`（含 `verify_on`），尾部追加 1 行 `待所有者拍板 [Qxx] <问句>（建议：… · 阻塞 Wxx · 闭环：…）`。
  - `merge` / `clean`：`merge` 提示解锁下游；`clean` 印 1 行保留确认不阻断。
- **Stop Hook 渐进披露、所有者豁免与 TUI 一致口径**：`hooks/claude-code-stop.py` 委托 `delegate hook check`，零锁零 git，与 `hook pending`/`delegate-tui` 共用「待处理」口径。开放 `Qxx` 本身不触发 Stop 拦截；若非 `done` 工作项 `Wxx` 挂有未关闭的 `owner:Qxx`，其关联的**已读终态**未合入写任务 run 在 `Qxx` 关闭前豁免 Tier 2/5 `unmerged` 拦截且不计入 `controllerPending`（仍不豁免 Tier 1 `question` 与 Tier 3 `unread_delivery`），`work close Qxx` 后自动恢复提醒合入。优先级：提问 > 卡链阻塞（30m 跨仓穿透）> 未读交付 > 在跑无人等 > 未合入 > 工作项（6h 冷却）。每次拦截写 `<state>/stop-hook.jsonl` 供 `hook stats` 统计。
- **自动迁移**：升级或读写 `work.jsonl` 时自动幂等迁入已登记仓库未完成的 `notes.json`（入 `verify`）与未过期的历史 `deferred.tsv`（入 `deferred`），遇旧 `manual:` 前置一次性去掉、原文按「原手动前置：…」追加进 `followup`、无其他未满足前置即转 `ready` 并写回与记一条 `work_migrated` 事件；Stop hook 不再读取 `deferred.tsv`；`delegate note` 保留为薄壳读写 `work.jsonl`。
