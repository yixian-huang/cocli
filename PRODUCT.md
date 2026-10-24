# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Users

People who coordinate persistent local AI workers across software, research, writing, analysis, operations, and other domains. They work at a desktop, often for long stretches, and come back after a process or app restart expecting the same Agents, Channels, and history.

Primary jobs: start or continue durable work through conversation; talk to a trusted Agent directly; bring several Agents into one shared conversation; inspect and intervene when an Agent is blocked or failing; search, back up, and migrate local durable state.

## Product Purpose

cocli is a local-first product for persistent Agents and Channels. Users give a requirement to a Channel or to an Agent. Several Agents can work across local CLI Runtimes (Grok, Claude, Cursor, Codex, and others) without cocli replacing those CLIs' own loops.

Success: a new user can create a Channel or Agent and get useful work without picking a filesystem path, attaching a Workspace, or creating a Task. Agent identity and memory survive runtime restart and model changes. Daily work never requires seeing Session IDs, CLI process state, Skill lock hashes, or MCP profile documents.

## Positioning

The product is the durable room and the durable worker, not the CLI and not a task scheduler. An Agent is a persistent identity with its own store; Runtime, model, Session, and process sit underneath. A Channel is a collaboration room (conversation, membership, shared context), not a project, epic, purpose object, or task board. Workspace is an optional local resource handle, never a startup prerequisite or a marketed feature line.

Since 2026-10-24 the default surface is one assistant Agent's direct conversation. The assistant dispatches work asynchronously to local CLI Runtimes, and results return to that conversation. Channels remain, behind it.

## Operating Context

Local web client plus local HTTP/Bridge API and a persistent Agent runtime. One installation, one Store, two shells: Task (default; conversation is the work) and Customize (environment maintenance). Direct Agent conversation may use a system-managed private Channel underneath, but the UI presents it as talking to the Agent.

Real daily surface is `web/src/local/LocalApp.tsx` styled by `web/src/local/local.css`. The older multi-theme pack under `web/src/theme/` (sandstone, carbon, zoom, slack, discord) is not the mounted entry.

## Capabilities and Constraints

- Primary navigation: assistant conversation (default landing), Agents, Channels, global Search, Settings.
- Channel: conversation, members, optional shared Memory; Tasks and Workspace attachments are secondary disclosure.
- Agent: direct conversation, execution summary, memberships, private Memory, short capability summary; Skills, MCP, Runtime, and store internals are progressive disclosure.
- Task is a coordination primitive for Agents, not the user's model of a Channel.
- Skill/MCP governance is the store writer and a Customize diagnostic, not a product line or Task-shell primary nav.
- Framework: React 19, TypeScript, Vite; local CSS tokens live in `local.css`. Do not add a parallel design-system layer.
- Desktop-first from 1024px; usable single-column layout to 320px.
- Preserve durable messages, memberships, tasks, memory, skills, and runtime history. Do not invent a second conversation model.
- Undecided: plugin packaging and permission contracts before any Wiki or similar optional knowledge product.

## Brand Commitments

- Name: cocli.
- Voice: direct, calm, specific, domain-neutral. Prefer “conversation”, “members”, “shared context”, “working”, “waiting”, “paused”, “needs attention”. Reserve Session, Turn, process, token, stdout/stderr, plan hash, and nonce for diagnostics or Customize.
- Personality already confirmed: calm, capable, local-first, explicit about state without exposing unnecessary machinery.
- Trust signals: durable state, clear ownership, reversible controls, visible provenance, actionable failures.
- Avoid: coding-only language, autonomous-agent spectacle, opaque orchestration, terminal-first interaction, treating Runtime internals as the product.
- Visual world (2026-09-09): category canon — a three-pane local chat desk. Craft bar is Linear (spacing, hairlines, control precision), Slack (subject-list scan, presence, composer), and iMessage (quiet conversation, almost no tool chrome in the stream). Light is the designed default (daylight desk). One indigo accent (`#5e6ad2`). No orange, no rundown/drum-machine costume, no Slack-aubergine skin, no unused multi-theme pack as authority.

## Evidence on Hand

- Product and IA contract: `DESIGN.md` (last refreshed 2026-10-24). That file currently mixes product truth with a short incumbent visual-language section; product truth here wins for durable facts, visual replacement happens in a later design pass.
- Mounted UI: `web/src/local/LocalApp.tsx`, `web/src/local/local.css`.
- Unused theme pack: `web/src/theme/` (to be deleted or demoted after the new world lands).
- No fabricated customers, benchmarks, or testimonials. Future visual work must label synthetic demonstration data if it invents illustrative conversation content.

## Product Principles

- Subjects before tools: navigate by Channel and Agent.
- Conversation before coordination: talking and membership are the Channel default.
- Persistent identity over process: an Agent exists while its runtime is idle, stopped, restarted, or replaced.
- Progressive disclosure: outcome and work state first; execution internals only for diagnosis.
- Adapters stay thin: do not grow Git, worktree, CLI, or Skill/MCP console UX into the product brand.

## Accessibility & Inclusion

WCAG 2.2 AA for primary flows. Keyboard-reachable navigation, tabs, dialogs, and diagnostics with visible focus. Never communicate Agent state by color alone. Honor `prefers-reduced-motion`.
