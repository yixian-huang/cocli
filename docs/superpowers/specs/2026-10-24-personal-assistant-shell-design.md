# 个人助理壳：对标 Dots / Grok Bot / Muse 的 cocli 改造路线（2026-10-24）

> **状态：草案，待拍板。** 文末「待拍板」三项没定之前，不改 `DESIGN.md`。
> 和 P0 试跑无关，P0 可以先做。

## 目标

用户只跟一个（或几个自定义的）个人助理保持一条持续对话。助理自己决定把指令派到
哪个工具、哪个会话，必要时转给更合适的助理；用户不再手动切换 Cursor / Claude /
Codex / Grok，也不再自己开会话。

## 对标：三家已收敛到同一形态

截至 2026-10-24，事实主要来自二手报道（见文末参考），细节以官方为准。

| 要素 | ChatGPT Dots（2026-09-29） | Grok Bot（2026-08-11 beta） | Meta Muse（2026-09-08） |
|---|---|---|---|
| 持久身份 | 有名字和 handle；继承 ChatGPT 记忆并自建记忆 | 有角色的「队友」；记住偏好，示范过的流程存成可重跑的 routine | 单个个人助理 |
| 自己的电脑 | 云端电脑 + 浏览器，可旁观或接管；本机访问默认关 | 云端电脑，24 小时运行，能操作没有 API 的网站 | 每人一台云 VM，状态跨会话保留；碰不到用户本机 |
| 不在场也干 | 定时（Scheduled 页）、事件触发、只读的主动调研 | 夜间跑、主动跟进卡住的线程 | 关掉 App 继续干，要批准才回来 |
| 一条对话跨端 | ChatGPT 桌面 / 网页 / 手机、Slack、Teams、短信 beta | 桌面 + iOS，同一线程 | iOS / Android / 网页 |
| 审批 | 每类动作四档：直接做 / 你明确要求过才做 / 先问 / 交给你；敏感动作永远归人 | 端到端做完，只在要判断时找人 | 要批准才回来 |
| 多助理 | 目前一个；团队协作是后续计划 | chief-of-staff 管一群专员 bot，bot 互发消息，群聊里交接、认领 | 无 |
| 编码 | 起 Codex cloud 任务 | 绑 Cursor 订阅；修 bug 交给调试 bot | 无 |

共同骨架：**持久身份 + 自己的电脑 + 常驻 + 跨端一条对话 + 分级审批**，Grok Bot 再多一层
**主助理管专员**。

## 我们的版本

- 「它的电脑」是用户自己的机器（MacBook 或 Mac mini），「手」是本机四个 CLI 的 Runtime。
- 优势：直接碰本地仓库和终端；用已付费的四家订阅，不绑单一模型；任务和知识在 omni
  （`open/todo`、hub、`AGENTS.md`、skills 四家已共享，见 omni `dev/session-continuity`）。
- 劣势：机器关了就停；目前没有手机入口。

## 为什么是 cocli，不是别的

- **现成编排器**（Vibe Kanban、Emdash、Claude Squad、Agent Orchestrator 等）：都是「任务
  看板 + worktree」形态，没有持久助理；各带一套任务库，接 omni 等于再写一层同步，还会出现
  两个真源。都不支持 Grok。
- **Claude Code Agent View + 自写 dispatch 脚本**：只能管 Claude 会话；没有持久助理身份，
  也没有助理之间的转交。
- **OpenClaw**：个人助理网关，手机 / IM 入口是现成的；路由按绑定规则，转交靠
  `sessions_send` / `sessions_spawn`，编码经 ACP 驱动 Claude Code / Codex 等。
  不覆盖 Grok / Cursor，自带一整套记忆和 skill 体系，接 omni 又要胶水。
  如果手机入口成为硬需求，再回头比较。
- **cocli**：模型几乎一一对应——Agent 是持久身份（说明 + 两层记忆 + 可换 Runtime），直聊
  底下是隐藏的私有 Channel，Channel 就是 Grok Bot 式的群聊，Bridge 已实现
  `agent.create --runtime`、`message.send --target`、`channel.join_agent`，
  8 个 Runtime 含四家。`reminder.schedule` 只在 `actions.manifest.json` 里声明，服务端没有实现；
  fork 只有 HTTP `/api/agents/:id/thread/fork`，不在 Bridge 路由里（2026-10-24 核对）。

## cocli 差距（附代码证据）

| 要素 | 现在 | 要补 |
|---|---|---|
| 持久助理 + 记忆 | 有 | 动作分级规则 |
| 一条持续对话 | 有：直聊；上下文压力跟踪 + fork + `MEMORY.md` 续接 | — |
| 多助理协作 | 有：Bridge 建 Agent / 发消息 / 拉进 Channel；但 Agent 发的消息和回复都不排投递，不会唤醒任何 Agent（`bridge_send_message` 走 `append_message`，`crates/cocli-api/src/lib.rs:3042`；`complete_delivery` 不扇出，`crates/cocli-store/src/lib.rs:3343`），只有用户消息会唤醒（`append_user_message_with_deliveries`）；`--target` 只认自己所在的 Channel | 唤醒与回流规则、防环、主助理模板 |
| 手：干开发活 | Runtime cwd 固定为 `<workspace_root>/<agent_id>`（`crates/cocli-agent/src/actor.rs:93`），仓库的 `AGENTS.md` / `CLAUDE.md` / 项目配置不会自动加载 | 项目目录绑定，且 driver 不污染仓库（见下） |
| 并发 | 一个 Agent 同一时间一个 turn，消息排队 | 派到「不同会话」= 派给不同 worker Agent；主助理只分派、不干重活 |
| 你不在也继续 | 「A turn ends… no background continuation」（`crates/cocli-agent/src/prompt.rs`）；`reminder.schedule` 未实现 | 常驻进程、定时视图、少量触发器 |
| 回来找你 | HTTP 只监听 loopback（README） | 「需要你」收件箱、系统通知、可选 IM 桥 |
| 审批 | Claude driver 以 `--dangerously-skip-permissions --permission-mode bypassPermissions` 运行（`crates/cocli-driver-claude/src/spawn.rs`） | 分级规则 + 高风险操作硬拦截 |
| Runtime 可靠性 | 只有 Grok 有官方 smoke，其余 best-effort（`docs/SUPPORT_MATRIX.md`） | P0 实跑 Claude / Codex |
| 真源 | cocli 自带 Memory / Task / 知识页 | 任务以 omni `open/todo` 为准，不用 cocli Task；知识进 omni |

**项目目录不能直接把 cwd 指过去**：driver 会往 cwd 写文件，指向仓库会覆盖同名文件——

- Codex、Grok 写 `AGENTS.md`（`crates/cocli-driver-codex/src/spawn.rs:40`、`crates/cocli-driver-grok/src/spawn.rs:89`）
- Claude 写 `.claude/settings.local.json`、`.mcp-config.json`（`crates/cocli-driver-claude/src/driver.rs:87`、`spawn.rs:127`）
- Cursor 写 `.cursor/`（`crates/cocli-driver-cursor/src/spawn.rs:110`）；Gemini 写 `GEMINI.md`

做法：拆开「Agent 私有目录」（记忆镜像、bridge 配置）和「工作目录」（仓库）；driver 改用
参数传系统提示和配置，不写进工作目录。本机 CLI 已有的参数（2026-10-24 核对）：

- Claude 2.1.310：`--append-system-prompt`、`--settings`、`--mcp-config`、`--add-dir`
- Grok 1.0.70：`--rules`、`--system-prompt-override`、`--cwd`、`--add-dir`
- Codex 0.145.0：`-C/--cd`、`-c key=value`、`--add-dir`
- Cursor：本机 `cursor-agent` 为 2025.10.13，先升级再核对

## DESIGN.md 要改的条目（待拍板后改）

- **定位**：「持久的房间和工人」之上加一层**助理壳**——默认界面是用户和主助理的一条对话；
  Channel 退到后台，作为主助理和工人的群聊。仍保持领域中立，助理角色由模板定义。
- **中央调度非目标：不变。** 调度智能写在主助理 Agent 的说明里，内核不做决定。
- **Workspace**：做项目目录绑定，仍是 thin adapter，不做 worktree 产品功能；同一仓库不并行派活。
  与现有「optional Runtime working directory」兼容。
- **turn 结束无后台延续**：放开，加调度与触发。
- **仅 loopback**：手机入口走出站的 IM 桥（不开端口），或不做。
- 导航：在 Channels / Agents 之外加「需要你」和「定时」。

## 路线

### P0 试跑（不改代码）

起 cocli；建主助理（Claude Runtime）和两个项目 worker（Codex、Grok）。主助理说明里写路由表
（哪类活给哪个工具、哪个项目给哪个 worker）；worker 说明里临时写「仓库在 X，开工先读它的
`AGENTS.md`」。

验收：
1. 对主助理说一件某项目的活，它转给对应 worker；
2. worker 的回复回到主助理；
3. 主助理向用户转述结果；
4. 重启 cocli 后身份、记忆、对话都在。

同时记录 Claude / Codex driver 实跑的问题。

### P1 手：能干开发活

- Agent 加可选项目目录；driver 逐个改为参数传系统提示和配置，不写工作目录；
  `agent.create` 加对应参数，主助理能为新项目建 worker。
- 每个 Agent 默认挂 kb（MCP 或 `kb` CLI skill）；说明里写明任务以 `open/todo` 为准。
- omni 侧补路由数据：hub → 仓库路径对照（如 `infra/repos` 表）；`open/todo` 加「执行」
  （人 / agent）与「工具」列，并分诊现有未决（2026-10-24 共 191 条，171 条「可以做」，
  不少只能人做：退订机器、真人收信、扫码注入 Cookie、真窗口点验、签字）。

验收：worker 的 cwd 是仓库，仓库 `git status` 无 driver 写入的文件；四个 Runtime 都读到了
仓库的 `AGENTS.md`。

### P2 审批与「需要你」

- 动作分级规则（照 Dots 四档）：直接做 / 你明确要求过才做 / 先问 / 交给你。
- 高风险操作硬拦截：push、ssh 生产机、删除、花钱。只写软规则不够——Runtime 跑在跳过权限
  模式；用各 CLI 的 hook（Claude / Codex / Grok / Cursor 都有）在工具调用前拦，放行要用户在
  对话里批准。
- 「需要你」列表 + macOS 系统通知。

**必须先于 P3**：没有审批就常驻，等于无人看管地以跳过权限模式跑。

### P3 常驻

- LaunchAgent 守护 cocli；定时视图（基于 `reminder.schedule`）。
- 触发器先接两三个：`open/todo` 新出现「要做」、kb 回路超期（`kb doctor --loops-only`）、CI 失败。

### P4 跨端（视拍板）

一个 IM 桥（如 Telegram）接主助理的直聊，出站连接，不开端口。

## 待拍板

1. **常驻机器**：MacBook 还是 Mac mini（常驻要一台不睡的机器；Mac mini 需有仓库和四家 CLI 登录）。
2. **手机入口要不要**：决定 P4 做不做、走哪种桥；若是硬需求，重新比较 OpenClaw。
3. **是否按上面改 `DESIGN.md` 的定位。**

## 不在本次

- 云端 VM / 多租户（README 的 out of scope 不变）。
- worktree 产品功能、任务看板（`open/todo` 在 kb web 已有看板视图）。
- 内核里的智能调度。

## 参考

- ChatGPT Dots：[BetaNews](https://betanews.com/article/openai-dots-agents-chatgpt/)、[DataCamp](https://www.datacamp.com/blog/openai-dots)、[MindStudio](https://www.mindstudio.ai/blog/chatgpt-dots-explained)
- Grok Bot：[xAI](https://x.ai/news/introducing-grok-bot)
- Meta Muse：[TechCrunch](https://techcrunch.com/2026/09/08/meta-debuts-its-muse-ai-agent-will-consumers-trust-it/)、[MarkTechPost](https://www.marktechpost.com/2026/09/08/meta-introduces-muse-a-personal-ai-agent-that-runs-on-its-own-dedicated-secure-cloud-computer/)
- 编排器横评：[Augment Code](https://www.augmentcode.com/tools/open-source-agent-orchestrators)
- OpenClaw 多 Agent：[火山引擎](https://developer.volcengine.com/articles/7622890850875670555)、[routing notes](https://notes.dsebastien.net/30+Areas/33+Permanent+notes/33.02+Content/OpenClaw+Multi-Agent+Routing)
