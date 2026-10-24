# 单助理会话与派活（2026-10-24）

> **状态：已定（2026-10-24 用户同意）。** 替换 `2026-10-24-personal-assistant-shell-design.md`
> 的「P0 试跑」。助理壳其余部分（常驻、审批分级、跨端）暂缓，仍按那份 spec 的「待拍板」处理。

## 目标

用户只和一个助理 Agent 在直聊里对话。助理能把活**异步**派给本机的 Codex / Grok / Claude /
Cursor，在指定目录（通常是仓库）里干；结果回到同一条直聊，助理再向用户转述。

Channel 在界面上后置，数据模型不变：直聊底下仍是系统管理的私有 Channel。

## 不做

- 多 Agent 在共享 Channel 里协作的唤醒规则（点名唤醒、回流、防环）：后置，等单助理跑顺再定。
- 常驻进程、定时、触发器、审批分级、手机入口（原 spec P2–P4）。
- 用 omni `open/todo` 或 cocli Task 承载派活。
- 内核替助理决定派给谁：路由写在助理的说明里，内核只负责送达和回流。

## 现状（2026-10-24 核对）

| 问题 | 证据 |
|---|---|
| 每一轮实际最多 2 分钟（Runtime `turn_timeout` 120 秒，投递层另有 3 分钟）；超时就停掉 Runtime 并重投，最多 10 次，长活会从头再跑、副作用重复 | `LocalRuntimeConfig::new`（`crates/cocli-server/src/runtime.rs`，生产启动直接用它，`bin/cocli/src/main.rs:104`）；`DeliveryConfig::default()` 的 `attempt_timeout`（`crates/cocli-api/src/lib.rs:1235`）、`process`（`lib.rs:1373`） |
| Agent 发的消息和回复都不排投递，不会唤醒任何 Agent | `bridge_send_message` 走 `append_message`（`lib.rs:3042`）；`complete_delivery` 不扇出（`crates/cocli-store/src/lib.rs:3343`） |
| Runtime cwd 固定为 Agent 私有目录，Agent 没有工作目录字段 | `crates/cocli-agent/src/actor.rs:93`；`Agent` 结构（`crates/cocli-store/src/lib.rs:470`） |
| driver 往 cwd 写文件，指向仓库会覆盖同名文件 | Codex 写 `AGENTS.md`（`crates/cocli-driver-codex/src/spawn.rs:40`）；Claude 写 `.claude/settings.local.json`、`.mcp-config.json`（`crates/cocli-driver-claude/src/driver.rs:87`、`spawn.rs:127`）；Grok 写 `AGENTS.md`（`crates/cocli-driver-grok/src/spawn.rs:89`）；Cursor 写 `.cursor/`；记忆镜像也物化在私有目录（`crates/cocli-server/src/runtime.rs:757`） |
| 投递给 Runtime 时发送者写死为 user，助理分不清是用户说的还是别处来的 | `run_reply`（`crates/cocli-server/src/runtime.rs:354`） |
| `reminder.*` 只在 manifest 里声明，服务端没有路由 | `crates/cocli-bridge-config/actions.manifest.json`；Bridge 路由表（`lib.rs:1509`） |

## 设计

### 1. 一轮不再被 3 分钟掐断（已完成：`027f175`、`e475008`）

实现：空闲超时默认 15 分钟、总上限默认 2 小时，启动参数 `--turn-idle-timeout-secs` /
`--turn-max-secs`（总上限最多 6 小时，即投递层的外层兜底）。Runtime 通过
`RuntimeService::reply_tracked` 报告「已收下」，投递行记 `accepted_at`（schema 21）；收下后
失败或 cocli 重启都标为 exhausted。新接口 `POST /api/deliveries/:id/retry`、
`GET /api/channels/:id/deliveries`、`GET /api/agents/:id/deliveries`，失败时推
`delivery_deferred` 事件；直聊和 Channel 里显示「需要关注」和重试按钮。


- 固定墙钟超时改为**空闲超时**（Runtime 连续 N 分钟没有任何事件）加**总上限**，两者可配。
- 只有消息交给 Runtime **之前**的失败才自动重试（会话没起来、spawn 失败）。交给 Runtime
  **之后**的超时或崩溃一律不自动重跑：投递标为失败，直聊里显示「需要你」和重试按钮。
  现有 `DeliveryAttemptError::Indeterminate` 已经是「拒绝自动重试」的语义，可以沿用。
- `run_reply` 拆成两段：送达（Runtime 收下消息）和完成（这一轮结束），让投递层能区分上面两种失败。

### 2. 私有目录和工作目录分开

- Agent 加可选 `work_dir`（绝对路径）。不填就和现在一样，用 `<workspace_root>/<agent_id>`。
- 私有目录继续放记忆镜像、bridge 配置、Skill/MCP 物化结果；工作目录只给 Runtime 当 cwd。
- driver 改为用参数传系统提示和配置，不往工作目录写任何文件。本机 CLI 可用的参数（见原 spec，
  2026-10-24 核对）：
  - Claude：`--append-system-prompt`、`--settings`、`--mcp-config`、`--add-dir`
  - Grok：`--rules` / `--system-prompt-override`、`--cwd`、`--add-dir`
  - Codex：`-C/--cd`、`-c key=value`、`--add-dir`；app-server 模式下系统提示走哪个参数，实现时核对
- 首批做 Claude、Codex、Grok（派活验收要用的三家）。Cursor 先升级本机 `cursor-agent` 再做；
  其余 Runtime 暂不支持 `work_dir`，设置时直接报错，不静默退回。
- Skill 从私有目录加载（例如 `--add-dir`）是否对各家生效，实现时逐家核对。

### 3. 派活：`work.dispatch`

Bridge 新增动作（manifest + HTTP 路由），助理调用后立即返回派活 id，这一轮照常结束：

```
cocli work dispatch --runtime codex --dir /path/to/repo --brief "..." [--source "<todo 标题>"]
cocli work list [--status running|done|failed|all]
cocli work cancel --id <dispatch_id>
```

- **worker**：系统管理的隐藏 Agent，按（助理, runtime, dir）复用，会话随之延续，这就是「派到
  不同会话」。不出现在 Agents 列表，做法同直聊的隐藏 Channel（`ensure_direct_channel_for_agent`，
  `crates/cocli-store/src/lib.rs:1779`）。worker 不能调用 `work.dispatch`，派活深度固定为 1，
  因此不需要防环。
- **派活记录**（新表）：id、助理、worker、runtime、dir、brief、source、状态
  （queued / running / done / failed / cancelled）、结果消息 id、时间戳。
- **运行**：brief 作为一条消息投进 worker 的隐藏会话，走现有投递队列。同一 worker 同时只跑
  一件，后来的排队；同一目录同一时间只允许一个 worker 在跑，其余排队。
- **回流**：worker 这一轮结束后，结果写成助理直聊里的一条消息（作者为 worker，带派活 id），
  同时给助理排一条投递把它叫醒。投递时带上来源，取代 `run_reply` 里写死的 user。
- **失败**：worker 失败或超时，记录标 failed，结果消息写明原因，同样唤醒助理。

### 4. 直聊里的派活卡片

- 派活后直聊里出现一张卡片：工具、目录、说明、状态；完成后显示结果摘要，可展开看 worker
  的过程（复用现有 history inspector），运行中可取消。
- **哪个是助理**：安装级设置里指定一个 Agent 为助理（新增 `assistant_agent_id`）。没指定时，
  落地页引导选一个现有 Agent 或新建一个；不新造「助理」这种 Agent 类型，任何 Agent 都能当。
- 默认落地页改为助理直聊；Channel 留在导航里，位置后移。IA 以 `DESIGN.md` 为准。

### 5. 和 omni `open/todo` 的关系

不复用。todo 是跨项目的未决清单，派活是一次执行，粒度和寿命都不同；cocli 是本地优先、领域
中立的产品，内核不依赖 omni。两头对接：派活可带 `--source`；完成后由助理按自己的说明或
skill 回写 todo（`wrap-up.mjs` 标完成或写新未决），内核不碰 kb。

### 顺带

`reminder.*` 先从 manifest 撤掉，等做常驻时再实现，避免 Agent 调到不存在的动作。manifest
里其余声明的动作逐个核对是否有服务端实现。

## 顺序与验收

1. **每轮上限**：fake runtime 跑一轮超过 3 分钟不被杀；交给 Runtime 之后的失败不自动重跑，
   直聊里出现重试入口。
2. **目录分离**：Claude、Codex、Grok 以仓库为 cwd 起会话，仓库 `git status` 没有新增或改动的
   文件，三家都读到了仓库自己的 `AGENTS.md`。
3. **派活**：`--fake-runtime` 集成测试（`crates/cocli-api/tests/local_loop.rs`）覆盖派活 →
   worker 完成 → 助理被唤醒 → 直聊里有结果；失败、取消、同目录排队；重启后记录和 worker 会话都在。
4. **真跑**：Claude 当助理，把真实仓库的活派给 Codex 和 Grok，记录 driver 实跑问题
   （`docs/SUPPORT_MATRIX.md` 目前只有 Grok 有官方 smoke）。

## 实现时再定

- worker 是否允许用户在界面里直接查看或对话（默认不可见，只通过卡片展开）。
