# AIA-skills

> **Atomic Agent Skills**  
> 面向高推理能力 AI Coding Agent 的原子化通用技能库：每个技能提供一项可执行能力和清晰的触发条件，而不是一套约束规则。

> [!IMPORTANT]
> **`delegate`（及 `delegate-tui`）已独立拆仓为开源仓库 [`rway`](https://github.com/zji996/rway)**：
> - GitHub 公开仓：<https://github.com/zji996/rway>
> - Forgejo 主仓：<https://git.aiatechco.com:31443/zji996/rway>
> - 拆仓前本仓库历史基线锚点 tag：`delegate-v6.67.0-pre-rway`
>
> 本仓库现专注于维护 6 项通用技能。旧宿主机 `git pull --ff-only` 后重新运行 `./scripts/install.sh` 会自动清理指向本仓已移除 `skills/delegate` 的旧软链，且不会影响外部安装的 `rway` 技能软链或 `~/.local/bin/{rway,delegate}`。

---

## 🌟 设计哲学：给能力，而不是给镣铐

1. **能力优先**：确定性的事（采集现场、过滤输出、审计文档、记录耗时）交给脚本，模型把精力留给判断。
2. **拒绝常识说教**：强模型不需要被告知怎么组织目录或为什么要跑测试；技能里只保留脚本无法保证、需要判断的点，并说明原因。
3. **可路由**：`description` 写清"做什么、什么时候用"，让 Agent 在需要时加载，其余时间不占上下文。
4. **高内聚、原子化**：每个技能解决一个独立问题，可自由组合。

---

## 📦 技能一览

| 技能名称 | 目录 | 能力与适用场景 |
| --- | --- | --- |
| **`repo-governance`** | `skills/repo-governance/` | **上下文治理与审计**：定义 `AGENTS.md`、`docs/current.md`、决策记录的信息分层；`audit-context.py` 按仓库配置估算 token 预算与上下文健康度，支持 `--report`、`--only`，并检查下一步堆积、`.local/` 未忽略、文档断链、`PROVISIONAL(Cnn)` 标记缺少待收敛清单条目等漂移问题；约定经验先改脚本、手册设预算并以替换代替追加；`adr-archive.py` 把并入主 ADR 的修订移进 `history/`、改状态并重算全仓相对链接。 |
| **`agent-handoff`** | `skills/agent-handoff/` | **会话交接**：`handoff-snapshot.sh` 自动采集分支、HEAD、未提交文件、最近提交；本机装有 `delegate`/`rway` 时优先采集 `board --resume` 一屏推进链摘要（否则降级扫描 `.local/run/delegate/` 与旧 `.local/run/pi/` 并提示未合并 worktree），本地 `colab-status.json` 有活跃 GPU 时显著标出防漏关机，生成交接账本草稿。 |
| **`openai-image-gen`** | `skills/openai-image-gen/` | **图像生成落盘**：`image` 一次调用直接出成图（默认 GPT Image 2.6 sunburst · medium，flare 更快同价），网关回的格式不符时用 ffmpeg 转换；明显不对时 `edit` 改写明的细节或改提示词重出，上一版留在 `previous`；相同请求与没写改动的编辑不发请求；可用 `-r` 传角色设定图等参考图（最多 8 张），同一路径的重出与编辑自动沿用，文件变动会警告；每个输出文件限定出图 3、编辑 1 次，超出需用户同意；只返回一行 JSON；报错带错误码，内容规则拒绝要如实告知；附示意图提示词结构与审查要点。 |
| **`scroll-gesture`** | `skills/scroll-gesture/` | **滚动手势**：`input-probe.html` 在目标环境（Windows 鼠标、远程桌面、触屏）实测滚轮与触摸事件的频率、间隔、增量与鼠标格占比，一键复制 JSON；附过界翻页等自定义手势的判断点：只停原位/接缝/邻页、两段确认防误触、按力度（带衰减的阈值）而非距离确认、弹回等待长于远控间隔、动画可打断、鼠标格缓动。 |
| **`agent-interface-design`** | `skills/agent-interface-design/` | **模型界面设计原则**：设计或评审工具说明、工具结果与错误文字、Skill、系统段、读取方式时用：渐进式披露（分层且末行给下一层）、结果带下一步、给事实不规定顺序、前缀冻结只在尾部追加、失败分类与错误文字、顺着模型习惯、改文字先测（基线→复盘→同 seed 对照，基线已过不加规则）、压缩即索引（摘要旁由宿主写原文位置），附评审清单。 |
| **`iteration-speed`** | `skills/iteration-speed/` | **仓库迭代速度**：新机器/仓库初始化、构建测试门禁变慢、多 worktree/Agent 并行、验收分层与模块拆分前、估算规模与压力（小样本量单位成本再外推）、设代码量预算（清理后基线加增量）、对照性能（生产构建交替 A/B、比主线程 CPU 时间）或按工作量（数据库读行/页访问、指令数）结算门禁回归时使用；`iteration-speed detect` 只读探测生态与缓存配置，`time`/`history` 记录反馈时间，`gate` 监测门禁预算与耗时回退、汇总最慢 Cargo 测试，`step`/`steps` 逐步记录门禁耗时并在输入未变时复用通过结果（本机有 `rway` 或 `delegate` 时自动优先委托原生实现，否则回退内置 Python），`rust-setup` 预览或备份后写入用户级 sccache/mold 配置；附 Rust、Node、Python、Go、Docker 的缓存边界与实践。 |

---

## 🚀 安装与使用

### 一键安装（新机器）

```bash
# 主仓库
curl -fsSL https://git.aiatechco.com:31443/zji996/AIA-skills/raw/branch/main/scripts/bootstrap.sh | bash

# GitHub 镜像
curl -fsSL https://raw.githubusercontent.com/zji996/AIA-skills/main/scripts/bootstrap.sh | bash
```

脚本把仓库克隆到 `~/.local/share/aia-skills`（主仓库克隆失败时自动改用 GitHub），然后以符号链接方式安装全部 6 项技能。重复运行同一条命令即可更新。常用参数：

```bash
curl -fsSL <上面任一链接> | bash -s -- --ref v3.0.0              # 安装指定版本
curl -fsSL <上面任一链接> | bash -s -- --copy                    # 拷贝安装
curl -fsSL <上面任一链接> | bash -s -- agent-handoff             # 只安装指定技能
curl -fsSL <上面任一链接> | bash -s -- --github --dir ~/aia-skills # 指定来源与位置
```

依赖 `git` 与 bash 4+（macOS 需先 `brew install bash`）。

### 从克隆的仓库安装

```bash
git clone https://git.aiatechco.com:31443/zji996/AIA-skills.git
# 或 GitHub：git clone https://github.com/zji996/AIA-skills.git
cd AIA-skills

./scripts/install.sh                                  # 安装全部 6 项技能（符号链接）
./scripts/install.sh repo-governance agent-handoff    # 只安装指定技能
./scripts/install.sh --copy                           # 拷贝安装，适合没有本仓库工作区的机器
./scripts/install.sh --status                         # 查看已安装条目，标出过期的拷贝
./scripts/install.sh --uninstall [<skill>...]         # 只删除本仓库安装的条目
./scripts/install.sh repo-governance --force          # 替换指向其他来源的同名符号链接
./scripts/install-git-hooks.sh                        # 本仓库启用 pre-push 门禁
```

**安装模式**：开发机用默认的符号链接，只存一份源码，保存即生效，`git pull` 就是更新。服务器、容器或其他机器用 `--copy`，每份拷贝带 `.aia-skills-install` 标记，记录来源、版本和提交号，`--status` 据此判断是否过期；更新时重新运行 `--copy` 即可。两种模式可以互相切换。

**安装目录**：

| 目录 | 读取它的 Agent |
| --- | --- |
| `~/.agents/skills/` | Pi、Codex、Cursor、Kilo |
| `~/.claude/skills/` | Claude Code |
| `~/.gemini/config/skills/` | Antigravity CLI（agy） |
| `~/.rpi/agent/skills/` | rpi（Pi fork） |

普通技能装到这四个目录。在 frontmatter `metadata.exclude-agents` 中声明了排除对象的技能会跳过对应共享目录，改装到其余 Agent 各自的目录：`~/.codex/skills/`、`~/.cursor/skills/`、`~/.kilo/skills/`。

安装脚本只处理本仓库安装的条目（指向本仓 `skills/` 的软链或带本仓来源标记的拷贝）：不会覆盖别人的目录，也不会触碰外部安装的 `rway` 技能软链或 `~/.local/bin/` 下的可执行文件；会移除多余位置上的旧条目，也会自动清理源技能已删除的旧条目（例如已迁往独立仓的 `delegate`）。

### 外部工具兼容约定

本仓技能彼此独立，均可在无外部依赖下使用；同时对独立仓库 [`rway`](https://github.com/zji996/rway)（及旧名 `delegate`）保持只读/平滑兼容：
- `agent-handoff` 的 `handoff-snapshot.sh` 若检测到委派命令可用会优先采集推进链摘要，否则降级扫描 `.local/run/delegate/`（及旧 `.local/run/pi/`）中的 `meta.json`、`exit_code`、`.delivered` 与 `.applied`。
- `iteration-speed` 的 `step`/`steps`/`gate` 薄垫片在 PATH 存在 `rway` 或 `delegate` 时优先委托原生实现，未安装时自动回退内置 Python 脚本。

### 版本与发布

- 每个技能的 `metadata.version` 按语义化版本维护：只改文档写法升修订号，新增能力升次版本号，命令、参数或文件格式不兼容时升主版本号。
- **版本号延迟分配**：开发与委派阶段不改 `SKILL.md` 的 `metadata.version`，只把改动条目追加到 [CHANGELOG.md](CHANGELOG.md) 顶部的 `## Unreleased` 段（`- \`<技能>\`：...`），避免并发任务互撞版本号；版本号由主控在发版时统一分配并落成版本段。
- 拷贝安装的机器更新到某个版本：`git checkout vX.Y.Z && ./scripts/install.sh --copy`。

### 验证

```bash
./scripts/verify.sh   # check.sh + 并行单元测试（scripts/run-tests.py）；输入未变的步骤复用上次通过
```

`check.sh` 检查 frontmatter、`description` 是否含中英文触发场景、README 索引、`evals/` 触发示例、断链、脚本语法与测试静态门禁。`install-git-hooks.sh` 只设置本仓库的 `core.hooksPath`，pre-push 会调用 `verify.sh`。依赖 Python 3.11+ 和 PyYAML；图像生成脚本另需 `curl`、`jq` 和有效的 OpenAI API key，调用会产生 API 费用。

---

## 📄 授权与许可

本项目采用 [MIT License](LICENSE) 开源。
