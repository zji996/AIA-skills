# 用途、模型与思维长度

- `models` 别名可为 `"provider/id"` 或 `{"model":"provider/id","thinking":"medium","cost":"main"}`（`thinking`、`cost` 均可省略，`cost` 取值 `low|main|high`）；字符串写法不变，tier 引用别名也带默认思考档。
- `models` 别名表、`tiers` 用途表均按键合并，仓库覆盖用户同名键。模型全集**只来自 models**；Pi 列表可能有没凭据的内置模型，绝不作为可选来源。`--model` 精确别名或已登记完整名优先，否则仅在别名与其完整名中做不区分大小写的子串匹配；按完整模型去重，唯一才用，歧义列候选，未登记提示 `delegate tiers --alias name=provider/id`。Pi 列表只校验登记模型存在与读取 context/images/thinking。
- `tiers.scout`（只读侦察/摘要/文案）、`tiers.review`（只读严密审查/根因/第二意见）、`tiers.write`（改代码带验收）都必须可解析，否则 start/run/reply 退出 2 并给配置引导。不兼容旧档名：把 cheap/strong/default 改为三用途档，将模型放进 models，`:high` 等后缀拆到 thinking。`--model` 可与 `--tier` 同用：用途决定模式，model 固定模型；scout/review 自动只读。未给二者时写入推断 write、只读推断 review，stderr 明确提醒，meta `tierInferred: true`，status 标「推断」。普通 reply 沿用原模型与思维长度；带 `--tier`/`--model` 可换模型，`--thinking` 可独立改长度。
- 档位可为别名/已登记完整名，或规则列表：`"write": [{"model":"sol","days":"mon-fri","hours":"09:00-12:00,14:00-18:00","thinking":"high"},"ds"]`。按调用时本机星期/时间取首条命中；`days` 是 mon…sun 的列表/区间，`hours` 是逗号分隔 HH:MM-HH:MM（结束不含，可跨午夜）。`maxActive` 为正整数：启动锁内按解析后的完整模型统计本机活动任务，达到上限默认排队等原模型；仅条目显式 `"overflow":"next"` 时跳到下一候选，`--overflow next|queue` 覆盖本次选择，未知值在加载时报错。排队及等待上游的任务不计数。条件需全部命中，末项是无条件模型字符串；中间条目至少带一个条件或 thinking。启动与显式换档续做重新取值，普通续做不重选；瞬时失败自动换本档列表里当前模型之后第一个不同模型（每 run 最多一次），没有则不换；模型与思维长度候选记入 meta `tierCandidates`。同一完整模型在多个档声明上限时取最小值，`--model`、环境指定模型与普通 reply 也计数并受限，不因别名、用途或时段绕过该模型的上限。
- 思维长度独立字段：`DELEGATE_THINKING` > CLI `--thinking` > `--class`（`build`/`review` → `medium`，`hard`/`design` → `high`，启动回显 `thinking <档>〔类别 <类>〕`；未传 `--class` 保持原规则）> 规则条目 `thinking` > 别名默认 `thinking` > 顶层 `thinking` > 不传（Pi 默认），级别为 off/minimal/low/medium/high/xhigh。`DELEGATE_SCOUT_MODEL` / `DELEGATE_REVIEW_MODEL` / `DELEGATE_WRITE_MODEL` 覆盖对应整个档位，仍必须是已登记模型；模型名里的 thinking 后缀报错，CLI 用 `--thinking`，配置用 thinking 字段。用户配置 `classModels`（如 `{"design":"carbon"}`）按类别指定默认模型：`--model` 永远优先；未传 `--model` 且显式传 `--class design` 或说明中去重后的仓库路径超过一半命中 `.delegate.json` `designPaths`（仅按路径、不按关键词；推断并切模型时在启动回显第一行列出命中比与 `--class build` 重派提示，`status` 标「推断」）时走 `classModels.design`，未配置则退回对应 tier 默认并在回执提示一行。强模型按任务性质选思考档，不是一律 high：规格写死的实现（前端、逐项改批量、修测试、只读查代码）用 `medium`，内核/账本、并发时序、沙箱安全、迁移、找根因、设计稿用 `high`；便宜模型保持配置默认；拿不准先 `medium`，返工一次就升 `high`。
- `delegate tiers` 列各档规则（别名 → 完整名、thinking）、已登记别名的价位（`cost`，未设显示 `—`）与 context/images/thinking 能力，末行统计 Pi 未登记模型数，并按价位与适配卡在末尾附只读配置提示（传 `--json` 输出结构化 JSON 含 `hints` 数组）。设置用 `--alias name=provider/id`（可重复）、`--scout/--review/--write <别名或已登记完整名>`、`--thinking <级别>`，校验后原子写入用户配置；`probe` 仅探测登记模型，按完整名去重。
- `--image` 从不影响选模型：最终模型在 Pi 列表里 images=no 时退出 2，提示在 Pi models.json 给该模型 input 加 image，或用 `--model` 换能看图的模型；Pi 列表为空时跳过此守卫。

用户级与仓库级配置示例见 [configuration.md](configuration.md)。

## 模型适配卡（fit）与价位

- 四类固定：`build` 按规格实现（后端/测试/批量化及定稿后的产品实现）；`hard` 疑难改动（内核账本/并发时序/沙箱安全/迁移）；`review` 只读审查（代码/方案/风险审查）；`design` 设计稿任务（默认 `high` 思考，未传 `--model` 时走用户配置 `classModels.design`，任务说明中去重后超过一半仓库路径命中 `.delegate.json` `designPaths` 自动推断）。写任务默认先只读探路出地图（`--no-scout` 或 `.delegate.json` `"scoutFirst": false` 例外），再新会话派写手；地图与说明不符时先停下问主控。主控在说明里给齐要改的文件、符号与已知事实。
- 两步探路默认走 `tiers.scout` 档，让探路用自然语言写交接笔记（不要求 L0/L1 或固定锚点语法），Host 对照探路自身快照树宽松提取路径与 blob sha、留档 `scout-map.md` 后直接附给新会话写手；不存在的路径与探路后基线已变动的文件仅在地图末附一行事实提示而不弃图（仅空/失败/策略拦截或提及 ≥5 个仓内样式路径且现存 0 个且说明点名现存文件时弃图记 `scout_map_dropped` 并写明原因），开头向主控提问矛盾时进 `scoutQuestion` 等 `reply` 后再起写手；可用 `--no-scout` 或 `.delegate.json` `"scoutFirst": false` 关闭。
- 首次遇到同类任务可把同份规格各派一路对比 → `delegate fit set <类别> <别名> first|ok|avoid "一句话" [--sample <规格文件>]` 记结论（每格仅留最新一句，上限 80 字符；设 `first` 时同类别原 `first` 自动降为 `ok`）。记录存放在用户配置目录的 `fit.json`（旧 `scout` 记录读取时忽略，下次写回时丢弃）。
- `delegate fit` 以表格展示四类质量与每个别名的价位（`alias〔cost〕`，未设显示 `—`）及未评项；`delegate fit --json` 输出完整 note、sample 与 `cost` 映射。配置新增别名会列为未评，用各类别记录的 sample 重跑即可。
- 评估候选审查模型用 `delegate fit bench review <别名> [--since 30d] [-n 10] [--estimate] [--yes] [--json]`：从本机 `history` 挑选最多 n 条有确定结论的写入任务（漏检与检出尽量各半，优先近期、不同仓库），按 `--in <run>` 同口径从归档重建只读快照与 diff 重审，统计命中率、漏检数、误报数与总用量，并把结论写入 `fit.json`（沿用 80 字符上限与 `sample` 字段）；`--estimate` 仅按原审查用量估算 token 与时长且不起模型调用，正式派发需显式加 `--yes`，不可重建的 run 跳过并计数不中断。
- `start`/`reply` 启动回显在模型旁显示已配价位（如 `main〔main〕`），仅提示，不自动换模型、不拦截。

## 换模型

路由机制只认用途档（`scout` / `review` / `write`）与别名价位（`cost`: `low` / `main` / `high`），不认具体模型名。切换为自己的模型组合时，按四个角色分工配置：

- **写入（`tiers.write`）**：放手头最强的中价模型（`cost: "main"`），承担日常按规格实现、改代码与补测试。
- **审查（`tiers.review`）**：放便宜一档的模型（`cost: "low"`）即可，负责常规只读 diff 审查；是否漏检靠后续 `Fixes-Run` 统计持续盯盘，出现漏检趋势再调整。
- **探路（`tiers.scout`）**：放中价模型（`cost: "main"`）配中等思考（`thinking: "medium"`），只读不写、快速摸清文件与符号地图。
- **参谋（高价模型，`cost: "high"`）**：单独登记为别名，不必挂到常规三档，只在大设计、疑难根因或高风险方案评审时通过 `--model <别名>` 点名调用。

### 登记与配置

先用 `delegate tiers` 一次登记别名并分配三档（`--alias` 可重复，下面占位符换成自己的 `provider/id`）：

```sh
delegate tiers \
  --alias cheap=provider/low-model \
  --alias main=provider/main-model \
  --alias advisor=provider/high-model \
  --scout main --review cheap --write main
```

随后打开 `delegate tiers` 输出中 `config:` 指向的用户配置文件，为各别名补上 `cost`（`low|main|high`）和默认 `thinking`（例如 `{"model": "provider/main-model", "thinking": "medium", "cost": "main"}`）。再次运行 `delegate tiers`（或 `delegate tiers --json`），系统会在末尾按价位与适配卡给出只读提示（例如审查档或探路档比写入档贵、写入档尚未做 `build` 适配卡对比）。

### 用适配卡与基准验证

- **写入档验证**：新模型长期挂到 `write` 档前，先拿一份真实规格同题对比，用 `delegate fit set build <别名> first|ok|avoid "一句话" --sample <规格文件>` 记入适配卡，通过 `delegate fit` 复查结果。
- **审查档验证**：日常盯 `Fixes-Run` 返修统计；后续可用 `delegate fit bench review` 对固定样本集跑审查基准，按数据确认便宜档的召回与误报后再定型。

## agy 同事

别名映射到 `agy/<agy 模型 id>`（如 `{"neon":{"model":"agy/gemini-4-neon","thinking":"high"}}`，id 见 `agy models`）的任务由 Antigravity CLI 执行，其余仍是 Pi。和 Pi 一样全权限（`--dangerously-skip-permissions`，只读任务照旧在快照工作树里）；提示经 stdin 以 stream-json 传入，固定附言放在首条消息开头；`--thinking` 映射为 `--effort`，off/minimal 取 low（每次调用都思考）。reply 用 `--conversation` 续接同一会话；换到另一个同事（Pi↔agy）时开新会话。agy 的命令是它自己的子进程，进程范围、按 pid 结束和 bash 守卫不变；`probe` 也走 agy。
