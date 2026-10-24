---
name: cocli
description: Local-first persistent Agents and Channels as a three-pane chat desk
colors:
  indigo: "#5e6ad2"
  indigo-hover: "#4f5bc4"
  indigo-ink: "#ffffff"
  indigo-soft: "#eef0fb"
  paper: "#f6f7f9"
  rail: "#eef0f4"
  panel: "#ffffff"
  ink: "#111318"
  muted: "#5c6370"
  hairline: "#e2e5eb"
  night-canvas: "#0e0f12"
  night-panel: "#13141a"
  night-ink: "#f4f5f7"
  night-accent: "#8b93e8"
typography:
  body:
    fontFamily: "ui-sans-serif, system-ui, Segoe UI, Helvetica Neue, sans-serif"
    fontSize: "14px"
    fontWeight: 400
    lineHeight: 1.5
    letterSpacing: "normal"
  title:
    fontFamily: "ui-sans-serif, system-ui, Segoe UI, Helvetica Neue, sans-serif"
    fontSize: "16px"
    fontWeight: 600
    lineHeight: 1.3
    letterSpacing: "-0.02em"
  label:
    fontFamily: "ui-sans-serif, system-ui, Segoe UI, Helvetica Neue, sans-serif"
    fontSize: "12px"
    fontWeight: 500
    lineHeight: 1.3
    letterSpacing: "normal"
rounded:
  sm: "6px"
  md: "8px"
  full: "999px"
spacing:
  sm: "8px"
  md: "16px"
  lg: "24px"
components:
  button-primary:
    backgroundColor: "{colors.indigo}"
    textColor: "{colors.indigo-ink}"
    rounded: "{rounded.sm}"
    padding: "8px 14px"
    height: "36px"
  button-primary-hover:
    backgroundColor: "{colors.indigo-hover}"
  list-row-active:
    backgroundColor: "{colors.indigo-soft}"
    textColor: "{colors.ink}"
    rounded: "{rounded.sm}"
---

# Design

## Source of truth

- Status: Active
- Last refreshed: 2026-10-24 (assistant conversation as default surface, asynchronous dispatch; see `docs/superpowers/specs/2026-10-24-single-assistant-dispatch-design.md`)
- Primary product surfaces: local web client, local HTTP/Bridge API, persistent Agent runtime
- Evidence reviewed: `web/src/local/LocalApp.tsx`, `web/src/local/api.ts`, `web/src/local/local.css`, `crates/cocli-store/src/lib.rs`, `crates/cocli-api/src/lib.rs`, `crates/cocli-agent/src/prompt.rs`, `crates/cocli-server/src/runtime.rs`, `crates/cocli-bridge-config/actions.manifest.json`, Skill/MCP governance docs, Grok Bot 0.18 host/store/room contracts (study only)

This document is the canonical product and interaction contract for cocli. When code, copy, or older roadmap documents disagree with it, this document wins until it is deliberately refreshed.

## Brand

- Personality: calm, capable, local-first, explicit about state without exposing unnecessary machinery.
- Trust signals: durable state, clear ownership, reversible controls, visible provenance, actionable failures.
- Avoid: coding-only language, autonomous-agent spectacle, opaque orchestration, terminal-first interaction, and treating Runtime internals as the product.

## Product goals

- Goals:
  - Make persistent Agents and Channels the two natural starting points for any domain of work.
  - Let users give a requirement either to a Channel or directly to an Agent.
  - Make one assistant Agent's direct conversation the default surface. The assistant dispatches work asynchronously to local CLI Runtimes, optionally in a chosen working directory, and results return to that same conversation.
  - Orchestrate several persistent Agents across local CLI Runtimes (Grok, Claude, Cursor, Codex, and others) without replacing those CLIs' own loops.
  - Let authorized Agents create durable Agents, Channels, and memberships, talk to each other through Channels, and optionally use Tasks as coordination primitives.
  - Preserve identity, memory, organization, conversation, and per-Agent environment independently of CLI processes and runtime sessions.
  - Keep Workspace an optional, non-product resource handle for local resolution and migration—not a feature line the product markets or deepens.
  - Make execution observable and controllable when needed without forcing users to understand Session, Turn, PID, or CLI concepts.
- Non-goals:
  - Owning an Agent's reasoning, diff review, checkpoint policy, rollback policy, validation gate, or budget enforcement.
  - Acting as a central intelligent task scheduler; Agents claim and organize work using durable coordination primitives when they need them. Dispatch decides nothing on its own: which Runtime and directory get a piece of work is written in the assistant's instructions; the kernel only delivers the brief and returns the result.
  - Requiring a project, repository, directory, or worktree before useful work can begin.
  - **Treating Git repositories, worktrees, or other Workspace providers as product surfaces** the product maintains, prioritizes, or teaches as primary workflows. Git and similar providers may exist only as thin adapters for local path resolution, Runtime cwd, and portable rebinding—not as navigation, onboarding, or milestone depth.
  - **Defining a Channel by Tasks or by a formal purpose/goal.** A Channel is a durable collaboration room (conversation + membership + shared context), not a project shell, task board container, or purpose object.
  - Becoming a Skill or MCP package manager, marketplace, Gateway, or Registry. Governance exists so Agents can keep a working environment across Runtimes; it is not a product line.
  - Reimplementing a CLI's agent loop, tool runtime, or a single shared cloud computer for every Agent. Each Agent keeps its own Runtime adapter. Shared work happens in Channels, not by merging processes onto one VM.
  - Shipping Wiki as a core product surface. A future Wiki should be a plugin over stable extension contracts.
- Success signals:
  - A new user can create a Channel or Agent and receive useful work without selecting a filesystem path, attaching a Workspace, or creating a Task.
  - Agent identity and memory survive runtime restart or model changes.
  - One Agent can participate in multiple Channels and one Channel can contain multiple Agents, including Agents on different Runtimes.
  - A user can complete normal work without seeing a Session identifier, CLI process state, Skill lock hash, or MCP profile document.
  - Channel empty states invite conversation or inviting Agents—not filling a purpose field or opening a task board first.
  - A user can ask the assistant for work in a local repository, keep talking while it runs, and see the result return to the same conversation, with no Runtime-written files left in the repository.

## Subject semantics

### Agent

A persistent worker identity. Runtime, model, Session, and CLI process are execution details beneath it. Users talk to an Agent directly; Agents may join many Channels.

Each Agent has a **store**: private files and desired environment for that identity (instructions, Memory, Skills, MCP attachments). The store survives Runtime replacement. Changing an Agent from Grok to Claude keeps the identity, memberships, and conversation; the store may need to be rematerialized for the new Runtime.

### Channel

A durable **collaboration context**: messages, participating Agents, and optional shared Memory.

- Primary jobs: talk together, keep history, manage membership, share context.
- **Not** a project, epic, or purpose container. Optional description fields are labels for humans, not product-required “purpose” or goal objects that structure the Channel.
- **Not** defined by Tasks. Tasks may appear as a secondary coordination tool when Agents (or users) need claim/dependency machinery; they do not define the Channel or own the primary surface.
- The public surface for multi-Agent communication. Agents do not orchestrate each other through ad-hoc stdout, shared shells, or a second message bus.

### Task

A **coordination primitive** (claim, dependency, lifecycle) for Agents organizing work—not the user’s primary model of a Channel.

- Implementation may still scope Tasks under a Channel for durability and Bridge APIs.
- Product IA must not make Task boards or purpose/goal fields the Channel’s center of gravity.
- Empty or new Channels must work with zero Tasks.

### Workspace

An optional **resource handle**: how this installation resolves something local (path, URI, opaque locator) for Runtime or migration.

- Domain-neutral in principle; **not** a first-class product line.
- Git / directory / managed / external providers are **adapters**, not product features to deepen. The product does not maintain Git workflows, worktree UX, or provider-specific milestones.
- Useful for: portable backup rebinding, installation-local binding, optional Runtime working directory—not for onboarding or primary navigation.
- An Agent (including a dispatch worker) may have an optional working directory used as its Runtime cwd. Runtime adapters must not write files into it; the Agent's private files stay in its own directory.
- Never a startup prerequisite.

### Runtime

A thin adapter over a local CLI (Grok, Claude, Cursor, Codex, and others). Runtime is how an Agent acts, not what the Agent is.

- Multi-CLI support is a capability, not a navigation object.
- cocli does not reimplement that CLI's agent loop, tools, or session model.
- Users may choose a Runtime when creating or editing an Agent. Daily work names the Agent, not the binary.

### Memory, Skills, MCP, Connector

- Memory and Skills are tools used by Agents (and shared Memory under a Channel when attached).
- Skills and MCP servers live in an Agent's store (and optionally machine/workspace desired state beneath it). They are environment, not subjects.
- A **Connector** is the Task-shell name for an MCP server or plugin the user authorizes (for example GitHub). The Customize shell may show the underlying server definition.
- Skill/MCP governance (inventory, profiles, plan, apply, rollback) is the writer and diagnostic layer for stores. It remains subordinate to Agent/Channel subjects and must not appear as primary navigation in the default shell.
- Runtime history and raw execution details are diagnostic surfaces.

## Personas and jobs

- Primary personas: individuals coordinating persistent local AI workers across software, research, writing, analysis, operations, and custom domains.
- User jobs:
  - Start or continue a durable body of work through conversation.
  - Delegate directly to a trusted Agent.
  - Bring several Agents together around a shared conversation.
  - Inspect current work and intervene when an Agent is blocked or failing.
  - Search, back up, restore, and migrate durable local state (subjects and conversation—not Git product workflows).
- Key contexts of use: focused desktop work, long-running local workflows, intermittent monitoring, and recovery after process or application restarts.

## Information architecture

- Primary navigation: the assistant conversation (default landing), Agents, Channels, global Search, Settings. Channels stay available but sit behind the assistant conversation.
- Core routes/screens:
  - **Assistant conversation (default):** the direct conversation with the Agent designated as the assistant in installation settings. Any Agent can be the assistant; there is no separate assistant Agent type. Dispatch cards show Runtime, directory, brief, state, and result, and expand into the worker's history. With no assistant designated, the landing view offers choosing an existing Agent or creating one.
  - **Channel (secondary):** conversation stream, participating Agents, optional shared Memory, activity summary. Task lists and Workspace attachments—if exposed—are secondary disclosure, not default center tabs that imply “project mode.”
  - **Agent (primary):** direct conversation, current execution summary, Channel memberships, private Memory, a short capability summary. Skills, MCP, Runtime, and store internals are progressive disclosure.
  - **Settings:** product shell (Task vs Customize), Runtime availability, extension diagnostics, and a global durable-state backup action; restore remains an offline CLI recovery operation in alpha.
- Content hierarchy:
  - Channel and Agent are first-class subjects.
  - Conversation and membership define the Channel experience.
  - Tasks are optional coordination under a subject, not the subject’s definition.
  - Memory, Skills, Connectors, and diagnostics are scoped beneath an Agent or Channel when relevant.
  - Workspace is not primary navigation and must not appear as a required setup step.
  - Search is a global action, not a domain object.
  - Runtime, Session, Turn, tool calls, CLI output, plan hashes, and governance journals appear only in diagnostics or the Customize shell.

Direct Agent conversation may use a system-managed private Channel underneath, but the UI and public interaction contract present it as a conversation with the Agent. This keeps one durable message substrate without leaking implementation detail.

### Product shells

One installation, one Store, two shells. Switching a shell changes chrome and default writers, not subjects or data.

- **Task (default for new installations):** the user arranges conversation. Channels and Agents are the work surface. Extension and Runtime chrome stays out of the primary nav. An Agent may update its own store (install a Skill into that Agent, request a Connector) through governed apply. Machine- and Workspace-level writes stay blocked unless the user confirms. Empty Skill state on an Agent invites asking that Agent, not opening a governance table.
- **Customize:** the user maintains environment. Profiles, catalog, plan/apply, doctor, scopes, and lockfiles are available. This is how a person pins which CLI an Agent uses and repairs drift.

Installations that already have Skill or MCP governance rows may keep Customize until the user switches. The shell is installation-wide, not per-Agent. An Agent may still be marked so it cannot self-write its store.

Task-shell “task” means the user’s work in conversation. It is not the Task board and does not redefine Channel.

### Agent store

Desired Skills and MCP attachments resolve `machine < workspace < agent`. Effective state for an Agent is that inheritance flattened. Product surfaces show the Agent’s list; writes in the Task shell target the Agent layer.

Stores the product names:

- **Self** — this Agent’s private store (read/write for that Agent under policy).
- **User / machine** — installation defaults; Task shell does not silently write here.
- **Channel / shared Memory** — shared context for members of a Channel, not a Skill root.
- **Peer** — another Agent’s store mounted read-only unless the user explicitly grants write.

Agents use ordinary store paths and Bridge tools. They do not gain a second filesystem API. Governed apply remains the only writer into Runtime Skill roots and MCP configuration.

### Multi-Agent communication

Bridge is the public contract for Agents talking to cocli and to each other. Channels are the rooms. There is no parallel bus.

Core operations already in the Bridge manifest, and the product meaning:

- Hear and speak: `message.check`, `message.digest`, `message.send`, `message.history`, `message.search`.
- Form a crew: `agent.create`, `agent.list`, `channel.create`, `channel.list`, `channel.join_agent`.
- Optional coordination: `task.*` for claim and dependency, never as Channel chrome.

Product interactions built on that contract:

1. Invite an Agent into a Channel (human or Agent-initiated, audited, idempotent).
2. Several Agents on different Runtimes share one Channel timeline.
3. Direct 1:1 with an Agent (hidden private Channel underneath).
4. A coordinating Agent may create Agents and Channels and pull the human in when blocked. It is not a global scheduler.
5. Peer store mount is opt-in and defaults to read-only.
6. Dispatch: the assistant hands a brief to a system-managed hidden worker (one per assistant, Runtime, and directory). The worker's result returns as a message in the assistant conversation and wakes the assistant. Workers cannot dispatch further. Dispatch records are cocli state—not Tasks and not an external backlog.

Agents must not orchestrate by writing into each other’s Runtime directories or by scraping CLI logs. Membership and messages are the coordination surface.

## Design principles

- Subjects before tools: navigate by Channel and Agent; reveal Tasks, Memory, Skills, Workspace, and diagnostics only as needed.
- Rooms and workers before equipment: people arrange who talks to whom; Agents keep their own stores; CLIs and extensions stay under the Agent.
- Conversation before coordination: Channel defaults to talking and membership; Task machinery is progressive disclosure.
- Persistent identity over process: an Agent exists when its runtime is idle, stopped, restarted, or replaced.
- Progressive disclosure: show outcome and work state first; expose execution internals only for diagnosis and control.
- Domain neutrality: core copy and flows must remain valid outside software development.
- Explicit scope: private Agent context, shared Channel context, and any attached resource handles must never blur together.
- Adapters stay thin: do not grow Git, worktree, provider-specific, or CLI-specific product UX under the cocli brand. Do not grow a Skill/MCP console into primary navigation in the Task shell.
- Tradeoffs: reuse the Channel message model for direct Agent conversations; accept a system-managed private Channel to avoid parallel conversation semantics. Accept Task rows scoped under Channels in storage without making Tasks the product definition of a Channel. Accept existing Skill and MCP tables as the store writer without merging them into one schema.

## Visual language

Category canon (user chose Play it straight). Sit beside Linear, Slack, and iMessage at their craft level — not as skins.

- Color: restrained. Cool daylight paper (`#f6f7f9`) and white panels; one indigo accent (`#5e6ad2`) for primary actions, current selection, and receiving state. Dark is the same desk at night. Orange, terracotta, neon, and Slack aubergine are retired.
- Typography: system UI sans for chrome and conversation. Monospace only for sequence numbers and diagnostics. No display serif, no tracked uppercase as a system.
- Spacing/layout: 4px scale, Linear tightness. Three-pane operate layout: subject rail, conversation, composer pinned to the live edge.
- Shape/radius/elevation: 6–8px controls; elevation only on popovers and dialogs, with offset + blur. No decorative grid, glass, or colored side-bars on rows.
- Motion: 150–220ms ease-out for state only.
- Imagery/iconography: Lucide icons supplement labels. Brand mark is a quiet square, not a costume.

## Components

- Existing components to reuse: local select controls, Channel message stream, optional task workspace (secondary), memory workspace, skills/MCP workspaces as Customize diagnostics, history inspector, global search dialog.
- New/changed components:
  - Subject switcher for Channels and Agents.
  - Agent detail shell with direct conversation, memberships, and a short capability summary.
  - Channel participant/membership management, including inviting Agents from other Runtimes.
  - Agent state summary separating lifecycle from execution state.
  - Settings surface for product shell, Runtime configuration, extension diagnostics, plus a global durable-state backup action; restore remains an offline CLI recovery operation in alpha.
  - Avoid promoting Workspace/Git browsers, Task boards, or Skill/MCP governance as default Channel or Agent chrome.
- Variants and states: active, paused, archived lifecycle; idle, queued, working, waiting, blocked, failed, and offline execution states.
- Token/component ownership: local shell tokens stay in `web/src/local/local.css`; do not add a parallel design-system layer.

## Accessibility

- Target standard: WCAG 2.2 AA for primary flows.
- Keyboard/focus behavior: all navigation, tabs, dialogs, controls, and diagnostic disclosure must be keyboard reachable with visible focus.
- Contrast/readability: use semantic text and state tokens; never communicate Agent state by color alone.
- Screen-reader semantics: first-class navigation landmarks, labeled state text, dialog titles, and live regions only for actionable execution changes.
- Reduced motion and sensory considerations: honor `prefers-reduced-motion`; avoid continuous animation for working state.

## Responsive behavior

- Supported breakpoints/devices: desktop-first from 1024px; usable single-column layout down to 320px.
- Layout adaptations: collapse subject rail and secondary inspector into drawers on narrow screens; keep the active conversation or detail view primary.
- Touch/hover differences: every hover action needs a persistent or focus-visible equivalent; minimum touch targets are 40px where space permits.

## Interaction states

- Loading: keep the current subject visible and show scoped progress; avoid replacing the entire application shell.
- Empty: offer the next meaningful action: choose or create the assistant, create a Channel, create an Agent, invite an Agent, or send a first message. Do not require a purpose field, Task, Workspace attachment, or Skill/MCP setup.
- Error: name the affected subject, preserve durable state, and offer retry or diagnostics.
- Success: update the relevant subject in place; avoid transient success screens.
- Disabled: explain missing capability or lifecycle state in adjacent copy or tooltip.
- Offline/slow network: local state remains readable; live execution indicates disconnected/reconnecting and backfills durable events after reconnect.

## Content voice

- Tone: direct, calm, specific, and domain-neutral.
- Terminology:
  - Use Agent, Channel, Task, Memory, Skill, Connector, Workspace, and Runtime consistently when the concept appears.
  - Prefer “conversation”, “members”, and “shared context” when describing a Channel.
  - Say “working”, “waiting”, “paused”, or “needs attention” in normal UI.
  - In the Task shell, say “capabilities” or “connectors” before “MCP server” or “profile”.
  - Reserve Session, Turn, process, token, stdout, stderr, plan hash, and nonce for diagnostics or Customize.
- Microcopy rules:
  - Describe the user's consequence, not the internal API action.
  - Never call a Channel a project, epic, or purpose container.
  - Never assume a Task changes code or that work requires a repository.
  - Do not market Git, worktrees, or Workspace providers as the product.
  - Do not market Skill or MCP governance as the product.

## Implementation constraints

- Framework/styling system: React 19, TypeScript, Vite, existing local CSS tokens and components.
- Design-token constraints: extend semantic variables; do not hard-code theme-specific colors in components.
- Performance constraints: fetch independent subject data in parallel, avoid duplicate global listeners, derive view state during render, and keep heavy diagnostics off the default path.
- Compatibility constraints: migrate existing single-Channel Agents into memberships; preserve durable messages, tasks, memory, skills, and runtime history. Existing Task-under-Channel and Workspace provider schemas may remain for durability and Bridge; product surfaces must stop treating them as Channel/product definition. Skill and MCP governance tables stay domain-specific; do not merge them. Existing Skills/MCP workspaces become Customize diagnostics, not Task-shell primary nav.
- Test/screenshot expectations: component tests for both subject entry points, membership changes, direct Agent conversation, Channel empty states without Tasks, hidden diagnostics, and empty/error states; Rust integration tests for the same HTTP contracts.

## Open questions

- [x] ~~Define the first stable Workspace provider contract after managed, directory, Git, and external metadata prove the common fields.~~ **Closed (2026-07-20):** no product-level provider contract roadmap. Providers stay thin adapters; do not invest in Git/Workspace product depth. Portable binding fields remain an implementation concern for backup/rebind only.
- [ ] Define plugin packaging and permission contracts before reintroducing Wiki or other optional knowledge products.
- [x] ~~Decide whether Agent execution profiles are editable snapshots or separately reusable named resources after the identity/membership migration lands.~~ **Closed (2026-09-05):** Skill and MCP profiles remain separately reusable named desired-state documents, bound at machine/workspace/Agent. The Agent page shows the flattened effective store, not a third profile type. Task-shell writes go to the Agent binding. Named “capability sets” may reuse those profiles later; they are not required to ship the Task shell.
- [x] ~~How far to demote Task UI in the local client (hidden by default vs secondary tab) without breaking Agent Bridge coordination flows.~~ **Closed (2026-08-30):** hidden as a Channel peer tab; available as optional coordination disclosure; Bridge Task APIs unchanged.
