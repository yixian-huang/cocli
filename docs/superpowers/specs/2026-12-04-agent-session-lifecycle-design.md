# 抽象 Agent 与底层 CLI 会话自动调度与维护（2026-12-04）

> **状态：已定（2026-12-04 用户同意）。**
> 覆盖范围：`cocli` OSS 共享层（`cocli-driver-core` + 8 个 `cocli-driver-*`）、`cocli` 本地宿主层（`cocli-store` / `cocli-server` / `cocli-api` / `cocli-bridge`），并保持对下游 `cocli-cloud`（Control Plane + `daemon-rs`）的零破坏兼容与上游复用。

## 目标

1. **用户零手工维护**：无论是长期对话的主助理 / 普通抽象 `Agent`，还是 `work.dispatch` 的隐藏 worker，都不需要用户在界面上手动点「清空 / 重开会话」。
2. **解耦三层生命周期**：把「持久抽象 `Agent`」「可恢复底层会话绑定（`SessionBinding`）」「易失 OS 子进程（`LiveRuntimeSlot`）」拆开，由统一的状态机按策略自动决定 **保持活跃 / 休眠释内存 / 轮换新会话**。
3. **OSS ↔ `cocli-cloud` 共享同一套内核**：纯决策状态机、配置指纹、错误分类与交接提示词渲染下沉进 `cocli-driver-core::session`，零 I/O、零 DB，不破坏 `cocli-cloud` 现有编译与协议。

## 不做（Strict Non-Goals）

- 不引入基于额外 LLM 的语义相似度分类或后台摘要守护进程（严守 `DESIGN.md` 非目标）。
- 不侵入或手工修改 `~/.claude` / `~/.codex` / `~/.grok` 内部文件，只通过官方 CLI `--resume` / 新建会话交互。
- 不打破现有「同目录串行 / 单 worker 串行」及「已进入 Runtime（`accepted_at`）后失败不自动重跑」契约。
- 不在普通对话主界面暴露 Session ID、PID 或手动清会话按钮。
- Phase 1 不强行合并双仓分叉的 `cocli-agent`，也不新增第 12 个共享 crate。

---

## 一、核心三层模型

```text
1. 持久抽象主体: Agent (`agents`)
   • 固定身份、instructions、记忆(L1/L2)、WorkingState、Skill/MCP
   • 普通 Agent: 长期产品实体   |   隐藏 Worker: (assistant, runtime, work_dir)
          │  1 : N (按 scope_key 路由；同一时刻最多 1 个活跃进程)
          ▼
2. 会话绑定槽位: SessionBinding (`agent_session_bindings` / Cloud Postgres)
   • Key: (agent_id, scope_key)
   • 状态: Active | Parked (保留 cli_session_id，可 --resume) | Retired (下次必须开新)
   • 元信息: cli_session_id, config_digest, last_scope_tag, turn_count,
             last_context_pct, consecutive_failures, tainted, last_active_at
          │  0..1 (仅活跃时挂载；闲置可休眠释放)
          ▼
3. 易失进程句柄: LiveRuntimeSlot (LocalRuntimeService / Cloud daemon-rs 内存)
   • Child PID + Actor；短闲置可 Hibernate（停进程省内存，Binding 留 Parked）
```

### 关键语义区分

- **Hibernate（进程休眠）**：只关闭 OS 子进程释放内存，`SessionBinding` 保留 `cli_session_id` 并记为 `Parked`（`SessionEndKind::IdleHibernate`）。下次消息到来时同机同配置直接 `--resume`。
- **Rotate（会话轮换）**：将当前 `SessionBinding` 标为 `Retired` 并停掉旧空闲进程；下次消息到来时传 `resume_session: None` 起全新底层 CLI 会话，并按策略执行确定性 `Context Handoff`。
- **绝不打断活跃 Turn**：上下文或轮次达到阈值时，仅标记待轮换，等当前 Turn 正常交付完毕后再在下次投递前执行轮换。

---

## 二、统一内核 + 两套策略

主助理 / 普通对话 Agent 与 `work.dispatch` 隐藏 worker 共享同一套 `evaluate_session_lifecycle` 状态机，仅通过 `SessionPolicy` 区分默认策略：

| 策略维度 | 对话型 (`Conversation`: 主助理 / 普通 Agent) | 任务槽位型 (`WorkSlot`: 隐藏 Worker) |
|---|---|---|
| **`scope_key`** | 固定 `"chat"` | 有 `source` 时 `"work:<source>"`；无 `source` 时 `"work:default"` |
| **进程休眠 TTL** | 20 分钟（停进程转 `Parked`） | 3–5 分钟（停进程转 `Parked`） |
| **会话逻辑 TTL** | 48 小时无交互才退役 | 无 `source` 20 分钟；有 `source` 2 小时 |
| **轮换触发** | 上下文 ≥90%（或压缩后仍 ≥75%）、连续失败 ≥2 次、超时强杀、配置漂移、无 token 上报兜底 50 轮、主动 `self.fork(context_reset)` | `source` 变更立刻切槽、上下文 ≥70%、单会话 5–8 轮、**上一轮 `failed` / `cancelled` / 超时立即退役**、配置漂移、派活显式 `session = "fresh"` |
| **冷启动 Handoff** | **无感续接**：`WorkingState` + 活跃 `work_dispatches` + 最近 8–10 条 SQLite `messages` 尾窗 + `MEMORY.md` 索引（总预算封顶 ~8KB，零额外 LLM） | **洁净隔离**：默认零跨任务历史（只看 `brief` + 仓库 `AGENTS.md`）；仅同 `source` 被动轮换时附带最近 1–2 次结果摘要 |

---

## 三、OSS 共享层与 `cocli-cloud` 零破坏演进

1. **下沉进 `cocli-driver-core::session`（纯内存、零 I/O、Rust 1.78 兼容）**：
   - `SessionScopeKind`、`SessionPolicy`（提供 `conversation_default()` 与 `work_slot_default()`）
   - `RuntimeConfigDigest`（按 runtime/model/working_dir/permission_mode/mcp/prompt 计算确定性指纹）
   - `SessionHealthSnapshot`、`SessionLifecycleEvent`、`SessionLifecycleDecision`、`RotationReason`、`SessionEndKind`、`evaluate_session_lifecycle(...)`
   - `SessionHandoff`、`HandoffTurn`、`render_handoff_prompt(&SessionHandoff, PlatformActionTransport)`
2. **`Driver` trait 零破坏新增默认方法**（**严禁**修改 `DriverEvent::TurnEnd` 字段或 `SpawnConfig` 签名，避免破坏 `cocli-cloud` 穷举解构）：
   - `context_occupancy_tokens(input, cache_creation, cache_read) -> u64`（默认返回 `input`；`cocli-driver-claude` 覆盖为三者相加，修复 Prompt Caching 漏算）
   - `classify_session_error(&str) -> Option<SessionErrorClass>`
   - `supports_in_place_reset(&self) -> bool`（区分克隆分支 `fork_thread` 与清空重开）
   - `supports_cross_turn_resume(&self) -> bool`
3. **`cocli-cloud` 三进程映射**：
   - Control Plane Postgres 持 `SessionBinding` 真源（后续补 `host_machine_id` 与 `config_digest`），组装轻量 `SessionHandoff`（复用现有 `ListRecentContextForChannels`）；
   - `daemon-rs` 持 `LiveRuntimeSlot` + `IdleReaper`，调用共享 `evaluate_session_lifecycle` 与 `render_handoff_prompt`；
   - 同机休眠上报 `end_reason = "idle_hibernate"` 保留绑定；跨机迁移（`host_matches = false`）直接裁决 `RotateFresh { HostMigrated }` + Handoff，免去无效 `--resume`。

---

## 四、分阶段落地计划

### Phase 1（当前执行）：共享纯内核 + Local 宿主闭环

- **Phase 1A（OSS 共享层）**：
  - `crates/cocli-driver-core`：新增 `Driver` 默认方法与 `session` 纯模块及完整单测。
  - `crates/cocli-driver-claude`：覆盖 `context_occupancy_tokens` 与 `classify_session_error` 及单测。
  - 门禁验证：`cargo test`、`cargo clippy -- -D warnings`、`scripts/check-runtime-release.sh`、`scripts/check-runtime-cloud-compat.sh`。
- **Phase 1B（Local 宿主层）**：
  - `crates/cocli-store`：新增迁移 `0024_agent_session_bindings.sql`、CRUD、启动分级对账（运行中崩溃标 `Retired`，干净空闲标 `Parked`）。
  - `crates/cocli-server/src/runtime.rs`：接入 `driver.context_occupancy_tokens`、`evaluate_session_lifecycle`、`--resume` 与首轮失败单次透明降级、修正 `ContextReset` 走新会话、冷启动确定性 `SessionHandoff` 注入。
  - `crates/cocli-api/src/work_http.rs` & `bin/cocli-bridge`：`work.dispatch` 支持 `session: auto|fresh|reuse` 并按 `source` 切槽；补齐 `self.status` / `self.fork` bridge 路由。
  - 集成测试覆盖：同 `source` 续用、换 `source` 轮换、`--fresh` 强制新会话、失败后自动退役、`--resume` 失败透明降级、主助理轮换 Handoff 注入。

### Phase 2（后续演进）：闲置休眠回收 + 全 Driver 补齐 + Cloud 对齐

- 其余 7 个 `cocli-driver-*` 补齐 `classify_session_error`。
- `LocalRuntimeService` 接入后台 `IdleReaper`（`HibernateIfIdle` 停进程转 `Parked`）。
- `cocli-cloud` 独立升级上游 SHA，接入 `context_occupancy_tokens`、`host_machine_id` / `idle_hibernate` 与统一的 `SessionHandoff` 渲染。
