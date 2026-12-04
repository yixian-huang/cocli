import {
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
  type FormEvent,
  type KeyboardEvent,
} from 'react'
import {
  CheckCircle2,
  Circle,
  CircleDot,
  Download,
  BookOpen,
  History as HistoryIcon,
  Languages,
  ListTodo,
  MessageSquare,
  Moon,
  Network,
  PackageOpen,
  Plus,
  Search,
  Sun,
  Users,
  Wrench,
  X,
} from 'lucide-react'
import {
  localApi,
  type Agent,
  type AgentStatus,
  type Channel,
  type LiveConnectionState,
  type LiveEvent,
  type Message,
  type RuntimeInfo,
  type GlobalSearchResult,
  type BuiltInWorkspaceProviderKey,
  type Workspace,
  type WorkingState,
  type AgentOperation,
  type PendingDelivery,
  type DeliveryState,
  type ProductMode,
  type RuntimeTurn,
  type WorkDispatch,
  type WorkDispatchStatus,
} from './api'
import { LocalSelect } from './LocalSelect'
import { LocalHistoryWorkspace } from './LocalHistoryWorkspace'
import { LocalDoctorPanel } from './LocalDoctorPanel'
import { LocalKnowledgeWorkspace } from './LocalKnowledgeWorkspace'
import { LocalSkillsWorkspace } from './LocalSkillsWorkspace'
import { LocalMcpWorkspace } from './LocalMcpWorkspace'
import { LocalTasksWorkspace } from './LocalTasksWorkspace'
import {
  LANGUAGE_OPTIONS,
  resolveInitialLanguage,
  translate,
  type LocalCopyKey,
  type LocalLanguage,
} from './localization'

type LocalTheme = 'light' | 'dark'
type WorkspaceView =
  | 'chat'
  | 'members'
  | 'tasks'
  | 'knowledge'
  | 'agent'
  | 'agent-memory'
  | 'history'
  | 'skills'
  | 'mcp'
  | 'settings'

type RailCreate = 'auto' | 'channel' | 'agent' | 'none'

type HashRoute =
  | { kind: 'work'; id: string }
  | { kind: 'agent'; id: string }
  | null

function parseHashRoute(hash: string): HashRoute {
  const normalized = hash.replace(/^#/, '')
  const workMatch = /^\/work\/([^/?#]+)$/.exec(normalized)
  if (workMatch) return { kind: 'work', id: decodeURIComponent(workMatch[1]) }
  const agentMatch = /^\/agent\/([^/?#]+)$/.exec(normalized)
  if (agentMatch) return { kind: 'agent', id: decodeURIComponent(agentMatch[1]) }
  return null
}

function isHttpUrl(value: string): boolean {
  return /^https?:\/\/\S+$/i.test(value.trim())
}

function upsertWorkDispatch(current: WorkDispatch[], next: WorkDispatch): WorkDispatch[] {
  const index = current.findIndex((item) => item.id === next.id)
  if (index >= 0) {
    return current.map((item) => (item.id === next.id ? next : item))
  }
  return [next, ...current]
}

function isAgentWorkspaceView(view: WorkspaceView): boolean {
  return view === 'agent'
    || view === 'agent-memory'
    || view === 'history'
    || view === 'skills'
    || view === 'mcp'
}

function isConversationLayout(view: WorkspaceView): boolean {
  return view === 'chat' || view === 'members' || view === 'agent'
}

interface LiveTurn {
  agentId: string
  messageId: string | null
  text: string
  thinking: string
  activity: string[]
  phase: 'running' | 'error' | 'limited'
  canCancel: boolean
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : 'Unexpected local service error'
}

/** True when the Agent will accept channel/direct deliveries and drive a Runtime. */
function agentReceivesMessages(agent: Agent): boolean {
  return agent.status === 'running' && agent.lifecycle_status === 'active'
}

/** Delivery row carried by a `delivery_deferred` live event. */
function deferredDelivery(event: LiveEvent): PendingDelivery | null {
  const delivery = event.payload.delivery as PendingDelivery | undefined
  return delivery && typeof delivery.id === 'string' ? delivery : null
}

function upsertDelivery(current: PendingDelivery[], next: PendingDelivery): PendingDelivery[] {
  return current.some((delivery) => delivery.id === next.id)
    ? current.map((delivery) => (delivery.id === next.id ? next : delivery))
    : [...current, next]
}

function applyLiveEvent(
  event: LiveEvent,
  previous: LiveTurn | undefined,
  liveToolLabel: string,
): LiveTurn {
  const next: LiveTurn = previous ?? {
    agentId: event.agentId as string,
    messageId: event.messageId,
    text: '',
    thinking: '',
    activity: [],
    phase: 'running',
    canCancel: false,
  }
  const turn: LiveTurn = {
    ...next,
    messageId: event.messageId ?? next.messageId,
  }
  const text = typeof event.payload.text === 'string' ? event.payload.text : ''
  if (event.kind === 'turn_started') {
    turn.text = ''
    turn.thinking = ''
    turn.activity = []
    turn.phase = 'running'
  } else if (event.kind === 'thinking_delta') {
    turn.thinking = `${turn.thinking}${text}`.slice(-240)
  } else if (event.kind === 'text_delta') {
    turn.text += text
  } else if (event.kind === 'tool_started') {
    const name = typeof event.payload.name === 'string' ? event.payload.name : liveToolLabel
    turn.activity = [...turn.activity, name].slice(-4)
  } else if (event.kind === 'turn_error') {
    turn.phase = 'error'
  } else if (event.kind === 'rate_limited') {
    turn.phase = 'limited'
  } else if (event.kind === 'turn_finished') {
    const status = typeof event.payload.status === 'string' ? event.payload.status : ''
    if (status === 'Failed' || status === 'Cancelled') turn.phase = 'error'
  }
  return turn
}

function resolveInitialTheme(): LocalTheme {
  try {
    const stored = localStorage.getItem('cocli-local-theme')
    if (stored === 'light' || stored === 'dark') return stored
  } catch {
    // Storage can be unavailable in privacy-restricted environments.
  }
  return 'light'
}

export function LocalApp() {
  const [language, setLanguage] = useState<LocalLanguage>(resolveInitialLanguage)
  const [theme, setTheme] = useState<LocalTheme>(resolveInitialTheme)
  const [productMode, setProductMode] = useState<ProductMode>('task')
  const [workspaceView, setWorkspaceView] = useState<WorkspaceView>('chat')
  const [runtimes, setRuntimes] = useState<RuntimeInfo[]>([])
  const [channels, setChannels] = useState<Channel[]>([])
  const [agents, setAgents] = useState<Agent[]>([])
  const [messages, setMessages] = useState<Message[]>([])
  const [channelAgents, setChannelAgents] = useState<Agent[]>([])
  const [channelWorkspaces, setChannelWorkspaces] = useState<Workspace[]>([])
  const [activeAgentId, setActiveAgentId] = useState<string | null>(null)
  const [agentMessages, setAgentMessages] = useState<Message[]>([])
  const [agentChannels, setAgentChannels] = useState<Channel[]>([])
  const [agentWorkspaces, setAgentWorkspaces] = useState<Workspace[]>([])
  const [agentWorkingState, setAgentWorkingState] = useState<WorkingState | null>(null)
  const [agentOperations, setAgentOperations] = useState<AgentOperation[]>([])
  const [assistantAgentId, setAssistantAgentId] = useState<string | null>(null)
  const [agentWorkDispatches, setAgentWorkDispatches] = useState<WorkDispatch[]>([])
  const [focusedWorkId, setFocusedWorkId] = useState<string | null>(null)
  const [expandedWorkerDispatchId, setExpandedWorkerDispatchId] = useState<string | null>(null)
  const [workerTurnsByDispatch, setWorkerTurnsByDispatch] = useState<Record<string, RuntimeTurn[]>>({})
  const [workerTurnsLoadingId, setWorkerTurnsLoadingId] = useState<string | null>(null)
  const [agentDraft, setAgentDraft] = useState('')
  const [workspaceKind, setWorkspaceKind] = useState<BuiltInWorkspaceProviderKey>('directory')
  const [workspaceLocator, setWorkspaceLocator] = useState('')
  const [channelWorkspaceKind, setChannelWorkspaceKind] = useState<BuiltInWorkspaceProviderKey>('directory')
  const [channelWorkspaceLocator, setChannelWorkspaceLocator] = useState('')
  const [agentDescription, setAgentDescription] = useState('')
  const [agentInstructions, setAgentInstructions] = useState('')
  const [inviteAgentId, setInviteAgentId] = useState('')
  const [liveTurns, setLiveTurns] = useState<Record<string, LiveTurn>>({})
  const [agentLiveTurns, setAgentLiveTurns] = useState<Record<string, LiveTurn>>({})
  const [channelPendingDeliveries, setChannelPendingDeliveries] = useState<PendingDelivery[]>([])
  const [agentPendingDeliveries, setAgentPendingDeliveries] = useState<PendingDelivery[]>([])
  const [liveConnection, setLiveConnection] = useState<LiveConnectionState>('connecting')
  const [searchOpen, setSearchOpen] = useState(false)
  const [searchQuery, setSearchQuery] = useState('')
  const [searchResults, setSearchResults] = useState<GlobalSearchResult[]>([])
  const [searchPending, setSearchPending] = useState(false)
  const [searchHasRun, setSearchHasRun] = useState(false)
  const [activeChannelId, setActiveChannelId] = useState<string | null>(null)
  const [pendingMessageId, setPendingMessageId] = useState<string | null>(null)
  const [channelName, setChannelName] = useState('')
  const [channelDescription, setChannelDescription] = useState('')
  const [agentName, setAgentName] = useState('')
  const [runtimeName, setRuntimeName] = useState('')
  const [model, setModel] = useState('')
  const [draft, setDraft] = useState('')
  const [railCreate, setRailCreate] = useState<RailCreate>('auto')
  const [loading, setLoading] = useState(true)
  const [messagesLoading, setMessagesLoading] = useState(false)
  const [pending, setPending] = useState<string | null>(null)
  const [error, setError] = useState<string | null>(null)
  const messageEndRef = useRef<HTMLDivElement>(null)
  const agentMessageEndRef = useRef<HTMLDivElement>(null)
  const channelComposerRef = useRef<HTMLFormElement>(null)
  const agentComposerRef = useRef<HTMLFormElement>(null)
  const liveTurnCleanupRef = useRef<Record<string, number>>({})
  const agentLiveTurnCleanupRef = useRef<Record<string, number>>({})
  const lastWorkViewRef = useRef<WorkspaceView>('chat')
  const t = useCallback(
    (key: LocalCopyKey, values?: Record<string, string | number>) =>
      translate(language, key, values),
    [language],
  )

  const activeChannel = useMemo(
    () => channels.find((channel) => channel.id === activeChannelId) ?? null,
    [activeChannelId, channels],
  )
  const activeAgent = useMemo(
    () => agents.find((agent) => agent.id === activeAgentId) ?? null,
    [activeAgentId, agents],
  )
  const availableChannelAgents = useMemo(
    () => agents.filter((agent) => !channelAgents.some((member) => member.id === agent.id)),
    [agents, channelAgents],
  )
  const receivingChannelAgents = useMemo(
    () => channelAgents.filter(agentReceivesMessages),
    [channelAgents],
  )
  const installedRuntimes = useMemo(
    () => runtimes.filter((runtime) => runtime.installed),
    [runtimes],
  )
  const selectedRuntime = useMemo(
    () => runtimes.find((runtime) => runtime.name === runtimeName) ?? null,
    [runtimeName, runtimes],
  )
  const agentNames = useMemo(
    () => new Map(agents.map((agent) => [agent.id, agent.name])),
    [agents],
  )
  const runtimeOptions = useMemo(
    () => installedRuntimes.map((runtime) => ({
      value: runtime.name,
      label: runtime.name,
      meta: runtime.version ?? undefined,
    })),
    [installedRuntimes],
  )
  const modelOptions = useMemo(
    () => selectedRuntime?.models.map((runtimeModel) => ({
      value: runtimeModel,
      label: runtimeModel,
    })) ?? [],
    [selectedRuntime],
  )

  useEffect(() => {
    const root = document.documentElement
    root.dataset.localTheme = theme
    root.style.colorScheme = theme
    try {
      localStorage.setItem('cocli-local-theme', theme)
    } catch {
      // Keep the in-memory preference when persistence is unavailable.
    }
  }, [theme])

  useEffect(() => {
    document.documentElement.lang = language
    try {
      localStorage.setItem('cocli-local-language', language)
    } catch {
      // Keep the in-memory preference when persistence is unavailable.
    }
  }, [language])

  useEffect(() => {
    let cancelled = false
    async function bootstrap() {
      try {
        const [nextRuntimes, nextChannels, nextAgents, product, assistantSetting] = await Promise.all([
          localApi.listRuntimes(),
          localApi.listChannels(),
          localApi.listAgents(),
          localApi.getProduct().catch(() => ({ product_mode: 'task' as const })),
          localApi.getAssistantSetting().catch(() => ({ assistant_agent_id: null, agent: null })),
        ])
        if (cancelled) return
        setRuntimes(nextRuntimes)
        setChannels(nextChannels)
        setAgents(nextAgents)
        setProductMode(product.product_mode)
        setAssistantAgentId(assistantSetting.assistant_agent_id)
        setActiveChannelId((current) => current ?? nextChannels[0]?.id ?? null)

        const initialRoute = parseHashRoute(window.location.hash)
        if (initialRoute?.kind === 'agent') {
          setActiveAgentId(initialRoute.id)
          setWorkspaceView('agent')
        } else if (initialRoute?.kind === 'work') {
          setFocusedWorkId(initialRoute.id)
          try {
            const dispatch = await localApi.getWorkDispatch(initialRoute.id)
            if (!cancelled) {
              setActiveAgentId(dispatch.assistant_agent_id)
              setAgentWorkDispatches((current) => upsertWorkDispatch(current, dispatch))
              setWorkspaceView('agent')
            }
          } catch {
            if (!cancelled) {
              setActiveAgentId((current) => current ?? assistantSetting.assistant_agent_id ?? nextAgents[0]?.id ?? null)
            }
          }
        } else if (
          assistantSetting.assistant_agent_id
          && nextAgents.some((agent) => agent.id === assistantSetting.assistant_agent_id)
        ) {
          setActiveAgentId(assistantSetting.assistant_agent_id)
          setWorkspaceView('agent')
        } else {
          setActiveAgentId((current) => current ?? nextAgents[0]?.id ?? null)
        }
        const firstRuntime = nextRuntimes.find((runtime) => runtime.installed)
        setRuntimeName((current) => current || firstRuntime?.name || '')
        setModel((current) => current || firstRuntime?.models[0] || '')
      } catch (nextError) {
        if (!cancelled) setError(errorMessage(nextError))
      } finally {
        if (!cancelled) setLoading(false)
      }
    }
    void bootstrap()
    return () => {
      cancelled = true
    }
  }, [])

  useEffect(() => {
    const onHashChange = () => {
      const route = parseHashRoute(window.location.hash)
      if (!route) return
      if (route.kind === 'agent') {
        setFocusedWorkId(null)
        setActiveAgentId(route.id)
        setWorkspaceView('agent')
      } else if (route.kind === 'work') {
        setFocusedWorkId(route.id)
        void localApi.getWorkDispatch(route.id).then((dispatch) => {
          setActiveAgentId(dispatch.assistant_agent_id)
          setAgentWorkDispatches((current) => upsertWorkDispatch(current, dispatch))
          setWorkspaceView('agent')
        }).catch(() => undefined)
      }
    }
    window.addEventListener('hashchange', onHashChange)
    return () => window.removeEventListener('hashchange', onHashChange)
  }, [])

  useEffect(() => {
    if (productMode === 'task' && (workspaceView === 'skills' || workspaceView === 'mcp')) {
      setWorkspaceView('agent')
    }
  }, [productMode, workspaceView])

  useEffect(() => {
    if (workspaceView !== 'settings') lastWorkViewRef.current = workspaceView
  }, [workspaceView])

  useEffect(() => {
    if (!activeChannelId) {
      setChannelAgents([])
      setChannelWorkspaces([])
      return
    }
    let cancelled = false
    void Promise.all([
      localApi.listChannelMembers(activeChannelId),
      localApi.listChannelWorkspaces(activeChannelId),
    ])
      .then(([members, workspaces]) => {
        if (!cancelled) {
          setChannelAgents(members)
          setChannelWorkspaces(workspaces)
        }
      })
      .catch((nextError) => {
        if (!cancelled) setError(errorMessage(nextError))
      })
    return () => {
      cancelled = true
    }
  }, [activeChannelId, agents])

  useEffect(() => {
    if (!activeAgentId) {
      setAgentMessages([])
      setAgentChannels([])
      setAgentWorkspaces([])
      setAgentWorkingState(null)
      setAgentOperations([])
      setAgentWorkDispatches([])
      return
    }
    let cancelled = false
    let refreshing = false
    const refreshAgent = async () => {
      if (refreshing) return
      refreshing = true
      try {
        const [
          nextMessages,
          nextChannels,
          nextWorkspaces,
          nextWorkingState,
          nextOperations,
          nextDispatches,
        ] = await Promise.all([
          localApi.listAgentMessages(activeAgentId),
          localApi.listAgentChannels(activeAgentId),
          localApi.listAgentWorkspaces(activeAgentId),
          localApi.getAgentWorkingState(activeAgentId),
          localApi.listAgentOperations(activeAgentId),
          localApi.listWorkDispatches({ assistantAgentId: activeAgentId }).catch(() => []),
        ])
        if (cancelled) return
        setAgentMessages(nextMessages)
        setAgentChannels(nextChannels.filter((channel) => !channel.is_system))
        setAgentWorkspaces(nextWorkspaces)
        setAgentWorkingState(nextWorkingState)
        setAgentOperations(nextOperations)
        setAgentWorkDispatches(nextDispatches)
      } catch (nextError) {
        if (!cancelled) setError(errorMessage(nextError))
      } finally {
        refreshing = false
      }
    }
    void refreshAgent()
    const interval = window.setInterval(() => void refreshAgent(), 2_000)
    return () => {
      cancelled = true
      window.clearInterval(interval)
    }
  }, [activeAgentId])

  useEffect(() => {
    if (!activeChannelId) {
      setMessages([])
      setChannelPendingDeliveries([])
      return
    }
    let cancelled = false
    let refreshing = false
    const refreshMessages = async (showLoading: boolean) => {
      if (refreshing) return
      refreshing = true
      if (showLoading) setMessagesLoading(true)
      try {
        const nextMessages = await localApi.listMessages(activeChannelId)
        if (!cancelled) setMessages(nextMessages)
      } catch (nextError: unknown) {
        if (!cancelled) setError(errorMessage(nextError))
      } finally {
        refreshing = false
        if (!cancelled && showLoading) setMessagesLoading(false)
      }
    }
    void refreshMessages(true)
    setLiveTurns({})
    setChannelPendingDeliveries([])
    void localApi.listChannelDeliveries(activeChannelId).then((rows) => {
      if (!cancelled) setChannelPendingDeliveries(rows)
    }).catch(() => {
      // Delivery state is supporting context; the conversation stays usable.
    })
    const unsubscribe = localApi.subscribeToEvents(
      (event: LiveEvent) => {
        if (event.channelId !== activeChannelId) return
        if (event.kind === 'delivery_completed') {
          const deliveryId = typeof event.payload.deliveryId === 'string'
            ? event.payload.deliveryId
            : null
          setChannelPendingDeliveries((current) => current.filter((delivery) => {
            if (deliveryId && delivery.id === deliveryId) return false
            if (event.agentId && delivery.agent_id === event.agentId) return false
            return true
          }))
          if (event.agentId) {
            const timer = liveTurnCleanupRef.current[event.agentId]
            if (timer) window.clearTimeout(timer)
            delete liveTurnCleanupRef.current[event.agentId]
            setLiveTurns((current) => {
              const next = { ...current }
              delete next[event.agentId as string]
              return next
            })
          }
          void refreshMessages(false)
          return
        }
        if (event.kind === 'delivery_deferred') {
          const delivery = deferredDelivery(event)
          if (delivery) setChannelPendingDeliveries((current) => upsertDelivery(current, delivery))
          return
        }
        if (event.kind === 'turn_started' && event.agentId) {
          setChannelPendingDeliveries((current) => current.map((delivery) => (
            delivery.agent_id === event.agentId && delivery.state !== 'exhausted'
              ? { ...delivery, state: 'in_flight' as DeliveryState }
              : delivery
          )))
        }
        if (!event.agentId) return
        if (event.kind === 'turn_finished') {
          const agentId = event.agentId
          const messageId = event.messageId
          const existingTimer = liveTurnCleanupRef.current[agentId]
          if (existingTimer) window.clearTimeout(existingTimer)
          liveTurnCleanupRef.current[agentId] = window.setTimeout(() => {
            delete liveTurnCleanupRef.current[agentId]
            setLiveTurns((current) => {
              if (current[agentId]?.messageId !== messageId) return current
              const next = { ...current }
              delete next[agentId]
              return next
            })
          }, 4_000)
        }
        if (event.kind === 'turn_started') {
          const timer = liveTurnCleanupRef.current[event.agentId]
          if (timer) window.clearTimeout(timer)
          delete liveTurnCleanupRef.current[event.agentId]
          void localApi.getRuntimeStatus(event.agentId).then((runtimeStatus) => {
            setLiveTurns((current) => {
              const turn = current[event.agentId as string]
              if (!turn) return current
              return {
                ...current,
                [event.agentId as string]: {
                  ...turn,
                  canCancel: runtimeStatus.supports_turn_cancel,
                },
              }
            })
          }).catch(() => {
            // Live controls are optional; execution visibility remains available.
          })
        }
        setLiveTurns((current) => ({
          ...current,
          [event.agentId as string]: applyLiveEvent(
            event,
            current[event.agentId as string],
            t('liveTool'),
          ),
        }))
      },
      setLiveConnection,
    )
    const interval = window.setInterval(() => {
      void refreshMessages(false)
    }, 2_000)
    return () => {
      cancelled = true
      unsubscribe()
      Object.values(liveTurnCleanupRef.current).forEach((timer) => window.clearTimeout(timer))
      liveTurnCleanupRef.current = {}
      window.clearInterval(interval)
    }
  }, [activeChannelId, t])

  useEffect(() => {
    if (workspaceView !== 'agent' || !activeAgentId) {
      setAgentLiveTurns({})
      setAgentPendingDeliveries([])
      return
    }
    let cancelled = false
    setAgentLiveTurns({})
    const agentId = activeAgentId
    void localApi.listAgentDeliveries(agentId).then((rows) => {
      if (!cancelled) setAgentPendingDeliveries(rows)
    }).catch(() => {
      // Delivery state is supporting context; the conversation stays usable.
    })
    const refreshAgentMessages = async () => {
      try {
        const nextMessages = await localApi.listAgentMessages(agentId)
        if (!cancelled) setAgentMessages(nextMessages)
      } catch {
        // Polling remains the fallback if live refresh fails.
      }
    }
    const unsubscribe = localApi.subscribeToEvents((event: LiveEvent) => {
      if (event.agentId !== agentId) return
      if (event.kind === 'work_dispatch_updated') {
        const dispatch = event.payload.dispatch as WorkDispatch | undefined
        if (dispatch && typeof dispatch.id === 'string') {
          setAgentWorkDispatches((current) => upsertWorkDispatch(current, dispatch))
          void refreshAgentMessages()
        }
        return
      }
      if (event.kind === 'delivery_completed') {
        const deliveryId = typeof event.payload.deliveryId === 'string'
          ? event.payload.deliveryId
          : null
        setAgentPendingDeliveries((current) => current.filter((delivery) => (
          deliveryId ? delivery.id !== deliveryId : delivery.agent_id !== agentId
        )))
        const timer = agentLiveTurnCleanupRef.current[agentId]
        if (timer) window.clearTimeout(timer)
        delete agentLiveTurnCleanupRef.current[agentId]
        setAgentLiveTurns((current) => {
          const next = { ...current }
          delete next[agentId]
          return next
        })
        void refreshAgentMessages()
        return
      }
      if (event.kind === 'delivery_deferred') {
        const delivery = deferredDelivery(event)
        if (delivery) setAgentPendingDeliveries((current) => upsertDelivery(current, delivery))
        return
      }
      if (event.kind === 'turn_started') {
        setAgentPendingDeliveries((current) => current.map((delivery) => (
          delivery.state === 'exhausted'
            ? delivery
            : { ...delivery, state: 'in_flight' as DeliveryState }
        )))
      }
      if (event.kind === 'turn_finished') {
        const existingTimer = agentLiveTurnCleanupRef.current[agentId]
        if (existingTimer) window.clearTimeout(existingTimer)
        agentLiveTurnCleanupRef.current[agentId] = window.setTimeout(() => {
          delete agentLiveTurnCleanupRef.current[agentId]
          setAgentLiveTurns((current) => {
            if (current[agentId]?.messageId !== event.messageId) return current
            const next = { ...current }
            delete next[agentId]
            return next
          })
          void refreshAgentMessages()
        }, 4_000)
      }
      if (event.kind === 'turn_started') {
        const timer = agentLiveTurnCleanupRef.current[agentId]
        if (timer) window.clearTimeout(timer)
        delete agentLiveTurnCleanupRef.current[agentId]
        void localApi.getRuntimeStatus(agentId).then((runtimeStatus) => {
          setAgentLiveTurns((current) => {
            const turn = current[agentId]
            if (!turn) return current
            return {
              ...current,
              [agentId]: { ...turn, canCancel: runtimeStatus.supports_turn_cancel },
            }
          })
        }).catch(() => undefined)
      }
      setAgentLiveTurns((current) => ({
        ...current,
        [agentId]: applyLiveEvent(event, current[agentId], t('liveTool')),
      }))
    })
    return () => {
      cancelled = true
      unsubscribe()
      Object.values(agentLiveTurnCleanupRef.current).forEach((timer) => window.clearTimeout(timer))
      agentLiveTurnCleanupRef.current = {}
    }
  }, [workspaceView, activeAgentId, t])

  useEffect(() => {
    messageEndRef.current?.scrollIntoView({ behavior: 'smooth', block: 'end' })
  }, [messages])

  useEffect(() => {
    agentMessageEndRef.current?.scrollIntoView({ behavior: 'smooth', block: 'end' })
  }, [agentMessages, agentLiveTurns])

  useEffect(() => {
    if (railCreate === 'channel') {
      document.getElementById('channel-name')?.focus()
    } else if (railCreate === 'agent') {
      document.getElementById('standalone-agent-name')?.focus()
    }
  }, [railCreate])

  useEffect(() => {
    if (workspaceView !== 'chat' || !pendingMessageId) return
    const target = document.getElementById(`local-message-${pendingMessageId}`)
    if (!target) return
    target.scrollIntoView({ behavior: 'smooth', block: 'center' })
    const timer = window.setTimeout(() => setPendingMessageId(null), 1_600)
    return () => window.clearTimeout(timer)
  }, [messages, pendingMessageId, workspaceView])

  useEffect(() => {
    if (workspaceView !== 'agent' || !focusedWorkId) return
    const target = document.getElementById(`work-dispatch-${focusedWorkId}`)
    if (!target) return
    target.scrollIntoView({ behavior: 'smooth', block: 'center' })
  }, [agentWorkDispatches, focusedWorkId, workspaceView])

  function formatTime(value: string): string {
    return new Intl.DateTimeFormat(language, {
      hour: '2-digit',
      minute: '2-digit',
    }).format(new Date(value))
  }

  async function createChannel(event: FormEvent) {
    event.preventDefault()
    const name = channelName.trim()
    if (!name) return
    setPending('channel')
    setError(null)
    try {
      const channel = await localApi.createChannel({
        name,
        description: channelDescription.trim() || undefined,
      })
      setChannels((current) => [...current, channel])
      setActiveChannelId(channel.id)
      setChannelName('')
      setChannelDescription('')
      setRailCreate('auto')
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  function selectRuntime(name: string) {
    setRuntimeName(name)
    const runtime = runtimes.find((candidate) => candidate.name === name)
    setModel(runtime?.models[0] ?? '')
  }

  function openChannelChat(channelId: string) {
    setActiveChannelId(channelId)
    setWorkspaceView('chat')
  }

  function openAgentChat(agentId: string) {
    setActiveAgentId(agentId)
    setWorkspaceView('agent')
  }

  function openChats() {
    const last = lastWorkViewRef.current
    setWorkspaceView(last === 'settings' ? 'chat' : last)
  }

  async function createAgent(event: FormEvent, joinChannel: boolean) {
    event.preventDefault()
    if (!agentName.trim() || !runtimeName) return
    setPending('agent')
    setError(null)
    const channelIdToJoin = joinChannel ? activeChannelId : null
    try {
      const agent = await localApi.createAgent({
        ...(channelIdToJoin ? { channel_id: channelIdToJoin } : {}),
        name: agentName.trim(),
        description: agentDescription.trim() || undefined,
        instructions: agentInstructions.trim() || undefined,
        runtime: runtimeName,
        model: model || null,
      })
      setAgents((current) => [...current, agent])
      if (channelIdToJoin) {
        setChannelAgents((current) => (
          current.some((member) => member.id === agent.id) ? current : [...current, agent]
        ))
      }
      setActiveAgentId(agent.id)
      setAgentName('')
      setAgentDescription('')
      setAgentInstructions('')
      setRailCreate('auto')
      if (!channelIdToJoin) setWorkspaceView('agent')
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  async function joinAgentToActiveChannel() {
    if (!activeChannelId || !inviteAgentId) return
    setPending('join-agent')
    setError(null)
    try {
      await localApi.addChannelMember(activeChannelId, {
        agent_id: inviteAgentId,
        delivery_policy: 'subscribed',
      })
      const members = await localApi.listChannelMembers(activeChannelId)
      setChannelAgents(members)
      setInviteAgentId('')
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  function mergeAgentUpdate(updated: Agent) {
    setAgents((current) => current.map((agent) => agent.id === updated.id ? updated : agent))
    setChannelAgents((current) => current.map((agent) => (
      agent.id === updated.id ? updated : agent
    )))
  }

  async function updateProductMode(mode: ProductMode) {
    if (mode === productMode) return
    setPending('product-mode')
    setError(null)
    try {
      const next = await localApi.setProductMode(mode)
      setProductMode(next.product_mode)
      if (next.product_mode === 'task' && (workspaceView === 'skills' || workspaceView === 'mcp')) {
        setWorkspaceView('agent')
      }
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  async function setAgentStatus(agentId: string, status: AgentStatus) {
    setPending(agentId)
    setError(null)
    try {
      const updated = await localApi.setAgentStatus(agentId, status)
      mergeAgentUpdate(updated)
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  async function resumeChannelReceivers() {
    const paused = channelAgents.filter((agent) => !agentReceivesMessages(agent))
    if (paused.length === 0) return
    setPending('resume-members')
    setError(null)
    try {
      for (const agent of paused) {
        const updated = await localApi.setAgentStatus(agent.id, 'running')
        mergeAgentUpdate(updated)
      }
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  async function sendMessage(event: FormEvent) {
    event.preventDefault()
    const content = draft.trim()
    if (!activeChannelId || !content) return
    setPending('message')
    setError(null)
    try {
      const response = await localApi.postMessage(activeChannelId, content)
      setMessages((current) =>
        [...current, response.message, ...response.replies].sort((left, right) => left.seq - right.seq),
      )
      const pendingRows = (response.pending_deliveries ?? []).filter((delivery) => (
        delivery.state === 'pending' || delivery.state === 'in_flight' || delivery.state === 'exhausted'
      ))
      setChannelPendingDeliveries(pendingRows)
      setDraft('')
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  function onComposerKeyDown(
    event: KeyboardEvent<HTMLTextAreaElement>,
    formRef: { current: HTMLFormElement | null },
  ) {
    if (event.key === 'Enter' && (event.metaKey || event.ctrlKey)) {
      event.preventDefault()
      formRef.current?.requestSubmit()
    }
  }

  async function sendAgentMessage(event: FormEvent) {
    event.preventDefault()
    const content = agentDraft.trim()
    if (!activeAgentId || !content) return
    if (activeAgent && !agentReceivesMessages(activeAgent)) {
      setError(t('agentMustBeReceiving'))
      return
    }
    setPending('agent-message')
    setError(null)
    try {
      const response = await localApi.postAgentMessage(activeAgentId, content)
      setAgentMessages((current) =>
        [...current, response.message, ...response.replies]
          .sort((left, right) => left.seq - right.seq),
      )
      const pendingRows = (response.pending_deliveries ?? []).map((delivery) => ({
        ...delivery,
        agent_id: delivery.agent_id ?? activeAgentId,
      }))
      setAgentPendingDeliveries(pendingRows)
      setAgentDraft('')
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  async function retryPendingDelivery(delivery: PendingDelivery) {
    setPending(`retry-${delivery.id}`)
    setError(null)
    try {
      const retried = await localApi.retryDelivery(delivery.id)
      const next = { ...retried, agent_id: retried.agent_id ?? delivery.agent_id }
      setChannelPendingDeliveries((current) => current.map((row) => (row.id === next.id ? next : row)))
      setAgentPendingDeliveries((current) => current.map((row) => (row.id === next.id ? next : row)))
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  function deliveryStateLabel(state: DeliveryState): string {
    if (state === 'in_flight') return t('deliveryInFlight')
    if (state === 'exhausted') return t('deliveryExhausted')
    return t('deliveryPending')
  }

  function renderPendingDeliveries(
    deliveries: PendingDelivery[],
    names: Map<string, string>,
  ) {
    if (deliveries.length === 0) return null
    return (
      <div className="pending-deliveries" aria-live="polite">
        {deliveries.map((delivery) => {
          const agentName = delivery.agent_id
            ? names.get(delivery.agent_id) ?? t('agent')
            : t('agent')
          return (
            <article
              key={delivery.id}
              className={`pending-delivery-card state-${delivery.state}`}
            >
              <header>
                <span className={`delivery-state-dot ${delivery.state}`} aria-hidden="true" />
                <strong>{agentName}</strong>
                <span className="delivery-state-label">{deliveryStateLabel(delivery.state)}</span>
              </header>
              <p>
                {delivery.state === 'exhausted'
                  ? t('deliveryExhaustedDetail', { attempts: delivery.attempts })
                  : delivery.state === 'in_flight'
                    ? t('deliveryInFlightDetail')
                    : t('deliveryPendingDetail', { attempts: delivery.attempts })}
              </p>
              {delivery.last_error && (
                <small className="delivery-error">{delivery.last_error}</small>
              )}
              {delivery.state === 'exhausted' && (
                <button
                  type="button"
                  className="delivery-retry"
                  disabled={pending === `retry-${delivery.id}`}
                  onClick={() => void retryPendingDelivery(delivery)}
                >
                  {t('deliveryRetry')}
                </button>
              )}
            </article>
          )
        })}
      </div>
    )
  }

  async function attachAgentWorkspace(event: FormEvent) {
    event.preventDefault()
    const locator = workspaceLocator.trim()
    if (!activeAgentId || !locator) return
    setPending('agent-workspace')
    setError(null)
    try {
      const workspace = await localApi.attachAgentWorkspace(activeAgentId, {
        kind: workspaceKind,
        locator,
      })
      setAgentWorkspaces((current) => [...current, workspace])
      setWorkspaceLocator('')
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  async function attachChannelWorkspace(event: FormEvent) {
    event.preventDefault()
    const locator = channelWorkspaceLocator.trim()
    if (!activeChannelId || !locator) return
    setPending('channel-workspace')
    setError(null)
    try {
      const workspace = await localApi.attachChannelWorkspace(activeChannelId, {
        kind: channelWorkspaceKind,
        locator,
      })
      setChannelWorkspaces((current) => [...current, workspace])
      setChannelWorkspaceLocator('')
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  async function updateAssistantSetting(agentId: string | null) {
    setPending('assistant-setting')
    setError(null)
    try {
      const next = await localApi.setAssistantSetting(agentId)
      setAssistantAgentId(next.assistant_agent_id)
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  async function cancelWorkDispatch(dispatchId: string) {
    setPending(`work-cancel-${dispatchId}`)
    setError(null)
    try {
      const updated = await localApi.cancelWorkDispatch(dispatchId)
      setAgentWorkDispatches((current) => upsertWorkDispatch(current, updated))
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  async function toggleInspectWorker(dispatch: WorkDispatch) {
    if (expandedWorkerDispatchId === dispatch.id) {
      setExpandedWorkerDispatchId(null)
      return
    }
    setExpandedWorkerDispatchId(dispatch.id)
    setWorkerTurnsLoadingId(dispatch.id)
    try {
      const turns = await localApi.listRuntimeTurns(dispatch.worker_agent_id)
      setWorkerTurnsByDispatch((current) => ({ ...current, [dispatch.id]: turns }))
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setWorkerTurnsLoadingId((current) => (current === dispatch.id ? null : current))
    }
  }

  function workStatusLabel(status: WorkDispatchStatus): string {
    switch (status) {
      case 'queued':
        return t('workStatusQueued')
      case 'running':
        return t('workStatusRunning')
      case 'done':
        return t('workStatusDone')
      case 'failed':
        return t('workStatusFailed')
      case 'cancelled':
        return t('workStatusCancelled')
    }
  }

  async function cancelLiveTurn(agentId: string) {
    setPending(`cancel-${agentId}`)
    setError(null)
    try {
      await localApi.cancelTurn(agentId)
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setPending(null)
    }
  }

  async function runGlobalSearch(event: FormEvent) {
    event.preventDefault()
    const query = searchQuery.trim()
    if (!query) return
    setSearchPending(true)
    setError(null)
    try {
      const response = await localApi.globalSearch(query)
      setSearchResults(response.results)
      setSearchHasRun(true)
    } catch (nextError) {
      setError(errorMessage(nextError))
    } finally {
      setSearchPending(false)
    }
  }

  function openSearchResult(result: GlobalSearchResult) {
    if (result.channelId) setActiveChannelId(result.channelId)
    if (result.kind === 'message') {
      if (result.agentId) {
        setActiveAgentId(result.agentId)
        setWorkspaceView('agent')
      } else {
        if (result.messageId) setPendingMessageId(result.messageId)
        setWorkspaceView('chat')
      }
    } else if (result.kind === 'task') {
      setWorkspaceView('tasks')
    } else if (result.kind === 'agent') {
      setActiveAgentId(result.id)
      setWorkspaceView('agent')
    } else if (result.kind === 'channel') {
      setWorkspaceView('chat')
    } else {
      setWorkspaceView('knowledge')
    }
    setSearchOpen(false)
  }

  if (loading) {
    return <main className="local-loading">{t('loading')}</main>
  }

  const agentCountLabel = t(
    channelAgents.length === 1 ? 'agentCount' : 'agentCountPlural',
    { count: channelAgents.length },
  )
  const onboardingSteps = [
    { done: channels.length > 0, label: t('onboardingChannel') },
    { done: agents.length > 0, label: t('onboardingAgent') },
    { done: messages.some((message) => message.role === 'user'), label: t('onboardingMessage') },
  ]
  const showOnboarding = channels.length === 0 || agents.length === 0
  const showRuntimeHint = installedRuntimes.length === 0
  const customizeChrome = productMode === 'customize'
  const shellView: WorkspaceView =
    !customizeChrome && (workspaceView === 'skills' || workspaceView === 'mcp')
      ? 'agent'
      : workspaceView
  const channelCreateOpen = railCreate === 'channel'
    || (railCreate === 'auto' && channels.length === 0)
  const agentCreateOpen = shellView !== 'members'
    && (railCreate === 'agent' || (railCreate === 'auto' && channels.length > 0 && agents.length === 0))
  const primarySection: 'channels' | 'agents' | 'settings' =
    shellView === 'settings'
      ? 'settings'
      : isAgentWorkspaceView(shellView)
        ? 'agents'
        : 'channels'
  const agentChatStatus = activeAgent
    ? (agentLiveTurns[activeAgent.id]
      ? t('agentWorking')
      : agentReceivesMessages(activeAgent)
        ? t('agentReceiving')
        : t('agentPaused'))
    : ''

  return (
    <main className="local-shell">
      <header className="local-topbar">
        <div className="brand-lockup">
          <span className="brand-mark" aria-hidden="true">c</span>
          <strong>{t('brand')}</strong>
        </div>

        <nav className="local-primary-nav" aria-label={t('workspaceNavigation')}>
          <button
            type="button"
            className={primarySection !== 'settings' ? 'active' : ''}
            aria-current={primarySection !== 'settings' ? 'page' : undefined}
            onClick={() => openChats()}
          >
            <MessageSquare size={14} aria-hidden="true" />
            {t('chats')}
          </button>
          <button
            type="button"
            className={primarySection === 'settings' ? 'active' : ''}
            aria-current={primarySection === 'settings' ? 'page' : undefined}
            onClick={() => setWorkspaceView('settings')}
          >
            <Wrench size={14} aria-hidden="true" />
            {t('settings')}
          </button>
        </nav>

        <div className="topbar-actions">
          <button
            type="button"
            className="global-search-trigger"
            aria-label={t('globalSearch')}
            onClick={() => setSearchOpen(true)}
          >
            <Search size={15} aria-hidden="true" />
            <span>{t('search')}</span>
          </button>
          <a
            className="backup-trigger"
            href="/api/backups/state"
            download
            aria-label={t('downloadBackup')}
            title={t('downloadBackup')}
          >
            <Download size={15} aria-hidden="true" />
          </a>
          <div className="service-status">
            <span className={`status-dot ${liveConnection}`} aria-hidden="true" />
            {liveConnection === 'connected'
              ? t('liveConnected')
              : liveConnection === 'unavailable' ? t('serviceOnline') : t('liveReconnecting')}
          </div>
          <div className="preference-divider" aria-hidden="true" />
          <div className="language-control">
            <Languages size={15} strokeWidth={1.8} aria-hidden="true" />
            <LocalSelect
              id="local-language"
              ariaLabel={t('language')}
              value={language}
              options={LANGUAGE_OPTIONS}
              onChange={(value) => setLanguage(value as LocalLanguage)}
              placeholder={t('language')}
              compact
            />
          </div>
          <button
            type="button"
            className="theme-toggle"
            aria-label={`${t('appearance')}: ${theme === 'dark' ? t('darkMode') : t('lightMode')}`}
            onClick={() => setTheme((current) => current === 'dark' ? 'light' : 'dark')}
          >
            {theme === 'dark'
              ? <Moon size={15} strokeWidth={1.8} aria-hidden="true" />
              : <Sun size={15} strokeWidth={1.8} aria-hidden="true" />}
            <span>{theme === 'dark' ? t('darkMode') : t('lightMode')}</span>
          </button>
        </div>
      </header>

      {primarySection === 'channels' && (
        <nav className="local-secondary-nav" aria-label={t('channelWorkspace')}>
          <button
            type="button"
            className={workspaceView === 'chat' ? 'active' : ''}
            onClick={() => setWorkspaceView('chat')}
          >
            <MessageSquare size={14} aria-hidden="true" />
            {t('chatWorkspace')}
          </button>
          <button
            type="button"
            className={workspaceView === 'members' ? 'active' : ''}
            onClick={() => setWorkspaceView('members')}
          >
            <Users size={14} aria-hidden="true" />
            {t('membersWorkspace')}
          </button>
          <button
            type="button"
            className={workspaceView === 'knowledge' ? 'active' : ''}
            onClick={() => setWorkspaceView('knowledge')}
          >
            <BookOpen size={14} aria-hidden="true" />
            {t('knowledgeMemory')}
          </button>
          <details
            className={`nav-secondary-disclosure${workspaceView === 'tasks' ? ' active' : ''}`}
            open={workspaceView === 'tasks'}
          >
            <summary
              role="button"
              aria-expanded={workspaceView === 'tasks'}
              title={t('tasksWorkspaceHint')}
              onClick={(event) => {
                event.preventDefault()
                setWorkspaceView((current) => (current === 'tasks' ? 'chat' : 'tasks'))
              }}
            >
              <ListTodo size={14} aria-hidden="true" />
              {t('tasksWorkspace')}
            </summary>
          </details>
        </nav>
      )}

      {primarySection === 'agents' && (
        <nav className="local-secondary-nav" aria-label={t('agentWorkspace')}>
          <button
            type="button"
            className={workspaceView === 'agent' ? 'active' : ''}
            onClick={() => setWorkspaceView('agent')}
          >
            <MessageSquare size={14} aria-hidden="true" />
            {t('chatWorkspace')}
          </button>
          <button
            type="button"
            className={workspaceView === 'agent-memory' ? 'active' : ''}
            onClick={() => setWorkspaceView('agent-memory')}
          >
            <BookOpen size={14} aria-hidden="true" />
            {t('knowledgeMemory')}
          </button>
          <button
            type="button"
            className={workspaceView === 'history' ? 'active' : ''}
            onClick={() => setWorkspaceView('history')}
          >
            <HistoryIcon size={14} aria-hidden="true" />
            {t('historyWorkspace')}
          </button>
          {customizeChrome && (
            <>
              <button
                type="button"
                className={workspaceView === 'skills' ? 'active' : ''}
                onClick={() => setWorkspaceView('skills')}
              >
                <PackageOpen size={14} aria-hidden="true" />
                {t('skillsWorkspace')}
              </button>
              <button
                type="button"
                className={workspaceView === 'mcp' ? 'active' : ''}
                onClick={() => setWorkspaceView('mcp')}
              >
                <Network size={14} aria-hidden="true" />
                {t('mcpWorkspace')}
              </button>
            </>
          )}
        </nav>
      )}

      {searchOpen && (
        <div className="search-overlay" role="presentation">
          <section className="global-search" role="dialog" aria-modal="true" aria-labelledby="global-search-title">
            <header>
              <div>
                <span className="eyebrow">{t('globalSearchEyebrow')}</span>
                <h2 id="global-search-title">{t('globalSearch')}</h2>
              </div>
              <button type="button" aria-label={t('close')} onClick={() => setSearchOpen(false)}>
                <X size={16} aria-hidden="true" />
              </button>
            </header>
            <form onSubmit={runGlobalSearch}>
              <Search size={16} aria-hidden="true" />
              <input
                autoFocus
                aria-label={t('globalSearch')}
                value={searchQuery}
                onChange={(event) => {
                  setSearchQuery(event.target.value)
                  setSearchResults([])
                  setSearchHasRun(false)
                }}
                placeholder={t('globalSearchPlaceholder')}
              />
              <button type="submit" disabled={!searchQuery.trim() || searchPending}>
                {searchPending ? t('searching') : t('search')}
              </button>
            </form>
            <div className="global-search-results" aria-live="polite">
              {searchResults.map((result) => (
                <button type="button" key={`${result.kind}-${result.id}`} onClick={() => openSearchResult(result)}>
                  <span>{result.kind}</span>
                  <strong>{result.title}</strong>
                  <small>{result.snippet}</small>
                </button>
              ))}
              {!searchPending && searchHasRun && searchResults.length === 0 && (
                <p>{t('globalSearchEmpty')}</p>
              )}
            </div>
          </section>
        </div>
      )}

      {error && (
        <div className="error-banner" role="alert">
          <span>{error}</span>
          <button type="button" onClick={() => setError(null)}>{t('dismiss')}</button>
        </div>
      )}

      {isConversationLayout(shellView) ? (
      <div className="local-grid">
        <aside className="channel-rail" aria-label={t('subjectsNav')}>
          <section>
            <div className="section-heading">
              <h2>{t('chats')}</h2>
              <span>{agents.length + channels.length}</span>
            </div>
            <nav className="subject-list" aria-label={t('subjectsNav')}>
              <div className="subject-group-row">
                <button
                  type="button"
                  className={`subject-group${primarySection === 'agents' ? ' active' : ''}`}
                  onClick={() => {
                    if (agents[0]) openAgentChat(agents[0].id)
                    else setWorkspaceView('agent')
                  }}
                >
                  {t('agents')}
                </button>
                {shellView !== 'members' && (
                  <button
                    type="button"
                    className="rail-create-toggle"
                    aria-label={t('createStandaloneAgent')}
                    aria-expanded={agentCreateOpen}
                    aria-controls="rail-agent-create"
                    onClick={() => setRailCreate(agentCreateOpen ? 'none' : 'agent')}
                  >
                    {agentCreateOpen ? <X size={14} aria-hidden="true" /> : <Plus size={14} aria-hidden="true" />}
                  </button>
                )}
              </div>
              {agents.map((agent) => {
                const receiving = agentReceivesMessages(agent)
                const live = Boolean(agentLiveTurns[agent.id] || liveTurns[agent.id])
                return (
                  <button
                    key={agent.id}
                    type="button"
                    className={primarySection === 'agents' && agent.id === activeAgentId ? 'active' : ''}
                    aria-label={`@${agent.name}`}
                    onClick={() => openAgentChat(agent.id)}
                  >
                    <span
                      className={`agent-state-dot ${live ? 'working' : receiving ? 'receiving' : 'paused'}`}
                      aria-hidden="true"
                    />
                    <span>
                      <strong>@{agent.name}</strong>
                      <small>
                        {live ? t('agentWorking') : receiving ? t('agentReceiving') : t('agentPaused')}
                      </small>
                    </span>
                  </button>
                )
              })}
              <div className="subject-group-row">
                <button
                  type="button"
                  className={`subject-group${primarySection === 'channels' ? ' active' : ''}`}
                  onClick={() => {
                    if (channels[0]) openChannelChat(channels[0].id)
                    else setWorkspaceView('chat')
                  }}
                >
                  {t('channels')}
                </button>
                <button
                  type="button"
                  className="rail-create-toggle"
                  aria-label={t('newChannel')}
                  aria-expanded={channelCreateOpen}
                  aria-controls="rail-channel-create"
                  onClick={() => setRailCreate(channelCreateOpen ? 'none' : 'channel')}
                >
                  {channelCreateOpen ? <X size={14} aria-hidden="true" /> : <Plus size={14} aria-hidden="true" />}
                </button>
              </div>
              {channels.map((channel) => (
                <button
                  key={channel.id}
                  type="button"
                  className={primarySection === 'channels' && channel.id === activeChannelId ? 'active' : ''}
                  aria-label={`#${channel.name}`}
                  onClick={() => openChannelChat(channel.id)}
                >
                  <span className="subject-sigil" aria-hidden="true">#</span>
                  <span>{channel.name}</span>
                </button>
              ))}
              {agents.length === 0 && channels.length === 0 && (
                <p className="quiet-copy">{t('noChannels')}</p>
              )}
            </nav>
            {channelCreateOpen && (
            <form id="rail-channel-create" className="inline-create" onSubmit={createChannel}>
              <label htmlFor="channel-name">{t('newChannel')}</label>
              <input
                id="channel-name"
                value={channelName}
                onChange={(event) => setChannelName(event.target.value)}
                placeholder={t('channelPlaceholder')}
                autoComplete="off"
              />
              <label htmlFor="channel-description">{t('description')}</label>
              <input
                id="channel-description"
                value={channelDescription}
                onChange={(event) => setChannelDescription(event.target.value)}
                placeholder={t('channelDescriptionPlaceholder')}
              />
              <button type="submit" disabled={!channelName.trim() || pending === 'channel'}>
                {t('add')}
              </button>
            </form>
            )}
            {agentCreateOpen && (
            <form id="rail-agent-create" className="agent-create" onSubmit={(event) => void createAgent(event, false)}>
              <h3>{t('createStandaloneAgent')}</h3>
              <label htmlFor="standalone-agent-name">{t('name')}</label>
              <input
                id="standalone-agent-name"
                value={agentName}
                onChange={(event) => setAgentName(event.target.value)}
                placeholder={t('agentPlaceholder')}
                autoComplete="off"
              />
              <label htmlFor="standalone-agent-description">{t('description')}</label>
              <input
                id="standalone-agent-description"
                value={agentDescription}
                onChange={(event) => setAgentDescription(event.target.value)}
                placeholder={t('agentDescriptionPlaceholder')}
              />
              <label htmlFor="standalone-agent-instructions">{t('instructions')}</label>
              <textarea
                id="standalone-agent-instructions"
                value={agentInstructions}
                onChange={(event) => setAgentInstructions(event.target.value)}
                placeholder={t('agentInstructionsPlaceholder')}
                rows={3}
              />
              <label htmlFor="standalone-runtime">{t('runtimeLabel')}</label>
              <LocalSelect
                id="standalone-runtime"
                ariaLabel={t('runtimeLabel')}
                value={runtimeName}
                options={runtimeOptions}
                onChange={selectRuntime}
                placeholder={t('selectOption')}
              />
              <button type="submit" disabled={!agentName.trim() || !runtimeName || pending === 'agent'}>
                {pending === 'agent' ? t('adding') : t('addAgent')}
              </button>
            </form>
            )}
          </section>

          <details className="runtime-section advanced-resource-handles">
            <summary>
              <span>{t('runtimesAdvanced')}</span>
              <span className="quiet-copy">{installedRuntimes.length}/{runtimes.length}</span>
            </summary>
            <p className="quiet-copy">{t('runtimesAdvancedHint')}</p>
            <div className="runtime-list">
              {runtimes.map((runtime) => (
                <div className="runtime-row" key={runtime.name}>
                  <span className={runtime.installed ? 'runtime-ready' : 'runtime-missing'} aria-hidden="true" />
                  <div>
                    <strong>{runtime.name}</strong>
                    <small>
                      {runtime.installed
                        ? runtime.version ?? runtime.binary ?? t('installed')
                        : runtime.unavailable_reason ?? t('unavailable')}
                    </small>
                  </div>
                </div>
              ))}
              {runtimes.length === 0 && <p className="quiet-copy">{t('noRuntimes')}</p>}
            </div>
          </details>
        </aside>

        {shellView === 'chat' ? (
        <section className="conversation" aria-label={t('conversation')}>
          <header className="conversation-header">
            <div>
              <span className="eyebrow">{t('localChannel')}</span>
              <h1>{activeChannel ? `# ${activeChannel.name}` : t('chooseChannel')}</h1>
              {activeChannel?.description && <p>{activeChannel.description}</p>}
            </div>
            {activeChannel && (
              <button
                type="button"
                className="channel-members-trigger"
                onClick={() => setWorkspaceView('members')}
              >
                {agentCountLabel}
              </button>
            )}
          </header>

          <div className="message-stream" aria-live="polite">
            {showOnboarding && (
              <section className="onboarding-card" aria-labelledby="onboarding-title">
                <div>
                  <span className="eyebrow">{t('onboardingEyebrow')}</span>
                  <h2 id="onboarding-title">{t('onboardingTitle')}</h2>
                  <p>{t('onboardingDescription')}</p>
                </div>
                <ol>
                  {onboardingSteps.map((step) => (
                    <li className={step.done ? 'done' : ''} key={step.label}>
                      {step.done
                        ? <CheckCircle2 size={16} aria-hidden="true" />
                        : <Circle size={16} aria-hidden="true" />}
                      <span>{step.label}</span>
                    </li>
                  ))}
                </ol>
                {showRuntimeHint && (
                  <p className="onboarding-runtime-hint">{t('onboardingRuntimeHint')}</p>
                )}
              </section>
            )}
            {!activeChannel && (
              <div className="empty-state">
                <h2>{t('createChannel')}</h2>
                <p>{t('createChannelDescription')}</p>
                <div className="empty-state-actions">
                  <button type="button" onClick={() => setRailCreate('channel')}>
                    {t('newChannel')}
                  </button>
                </div>
              </div>
            )}
            {activeChannel && messagesLoading && <p className="stream-note">{t('loadingMessages')}</p>}
            {activeChannel && !messagesLoading && messages.length === 0 && (
              <div className="empty-state">
                <h2>{t('startConversation')}</h2>
                <p>{t('startConversationDescription')}</p>
                {channelAgents.length === 0 && (
                  <div className="empty-state-actions">
                    <button type="button" onClick={() => setWorkspaceView('members')}>
                      {t('inviteAgentCta')}
                    </button>
                  </div>
                )}
              </div>
            )}
            {messages.map((message) => (
              <article
                id={`local-message-${message.id}`}
                className={`message ${message.role} ${pendingMessageId === message.id ? 'history-target' : ''}`}
                key={message.id}
              >
                <div className="message-meta">
                  <strong>
                    {message.role === 'user'
                      ? t('you')
                      : message.agent_id ? agentNames.get(message.agent_id) ?? t('agent') : t('agent')}
                  </strong>
                  <span>#{message.seq}</span>
                  <time dateTime={message.created_at}>{formatTime(message.created_at)}</time>
                </div>
                <p>{message.content}</p>
              </article>
            ))}
            {renderPendingDeliveries(channelPendingDeliveries, agentNames)}
            {Object.values(liveTurns).map((turn) => (
              <article className={`live-turn ${turn.phase}`} key={turn.agentId}>
                <header>
                  <div>
                    <CircleDot size={14} aria-hidden="true" />
                    <strong>{agentNames.get(turn.agentId) ?? t('agent')}</strong>
                  </div>
                  <div className="live-turn-actions">
                    <span>{turn.phase === 'limited' ? t('liveLimited') : turn.phase === 'error' ? t('liveError') : t('liveRunning')}</span>
                    {turn.canCancel && (
                      <button
                        type="button"
                        disabled={pending === `cancel-${turn.agentId}`}
                        onClick={() => void cancelLiveTurn(turn.agentId)}
                      >
                        {pending === `cancel-${turn.agentId}` ? t('liveCancelling') : t('liveCancel')}
                      </button>
                    )}
                  </div>
                </header>
                {turn.thinking && !turn.text && <p className="live-thinking">{turn.thinking}</p>}
                {turn.text && <p className="live-output">{turn.text}</p>}
                {turn.activity.length > 0 && (
                  <ul>
                    {turn.activity.map((activity, index) => (
                      <li key={`${activity}-${index}`}>
                        <Wrench size={12} aria-hidden="true" />
                        {activity}
                      </li>
                    ))}
                  </ul>
                )}
              </article>
            ))}
            <div ref={messageEndRef} />
          </div>

          <form className="composer" ref={channelComposerRef} onSubmit={sendMessage}>
            <label htmlFor="channel-message">
              {activeChannel ? t('messageFor', { channel: activeChannel.name }) : t('selectChannelFirst')}
            </label>
            <textarea
              id="channel-message"
              value={draft}
              onChange={(event) => setDraft(event.target.value)}
              onKeyDown={(event) => onComposerKeyDown(event, channelComposerRef)}
              placeholder={t('messagePlaceholder')}
              disabled={!activeChannel}
              rows={3}
            />
            <div>
              <span>
                {receivingChannelAgents.length > 0
                  ? t('receivingAgentsHint', { count: receivingChannelAgents.length })
                  : channelAgents.length > 0
                    ? t('noReceivingAgentHint')
                    : t('noRunningAgentHint')}
              </span>
              <div className="composer-actions">
                {channelAgents.length > 0 && receivingChannelAgents.length === 0 && (
                  <button
                    type="button"
                    className="composer-secondary"
                    disabled={pending === 'resume-members'}
                    onClick={() => void resumeChannelReceivers()}
                  >
                    {pending === 'resume-members' ? t('resumingMembers') : t('resumeMembers')}
                  </button>
                )}
                <button
                  type="submit"
                  disabled={!activeChannel || !draft.trim() || pending === 'message'}
                >
                  {pending === 'message' ? t('sending') : t('sendMessage')}
                </button>
              </div>
            </div>
            <p className="composer-shortcut quiet-copy">{t('composerShortcut')}</p>
          </form>
        </section>
        ) : shellView === 'members' ? (
        <aside className="agent-panel" aria-label={t('channelAgents')}>
          <div className="section-heading">
            <h2>{t('agents')}</h2>
            <span>
              {receivingChannelAgents.length}/{channelAgents.length}
            </span>
          </div>

          <div className="agent-list">
            {channelAgents.map((agent) => {
              const receiving = agentReceivesMessages(agent)
              const live = Boolean(liveTurns[agent.id])
              return (
              <article className={`agent-row${receiving ? ' receiving' : ' paused'}`} key={agent.id}>
                <div className="agent-title">
                  <span
                    className={`agent-state-dot ${receiving ? (live ? 'working' : 'receiving') : 'paused'}`}
                    aria-hidden="true"
                  />
                  <strong>{agent.name}</strong>
                </div>
                <dl>
                  <div><dt>{t('runtime')}</dt><dd>{agent.runtime}</dd></div>
                  <div><dt>{t('model')}</dt><dd>{agent.model ?? t('defaultModel')}</dd></div>
                  <div>
                    <dt>{t('delivery')}</dt>
                    <dd>{live ? t('agentWorking') : receiving ? t('agentReceiving') : t('agentPaused')}</dd>
                  </div>
                </dl>
                <button
                  type="button"
                  onClick={() => openAgentChat(agent.id)}
                >
                  {t('agentDirect')}
                </button>
                <button
                  type="button"
                  disabled={pending === agent.id}
                  onClick={() => void setAgentStatus(
                    agent.id,
                    receiving ? 'stopped' : 'running',
                  )}
                >
                  {receiving ? t('pauseAgent') : t('resumeAgent')}
                </button>
              </article>
              )
            })}
            {activeChannel && channelAgents.length === 0 && (
              <p className="quiet-copy">{t('noAgents')}</p>
            )}
          </div>

          {activeChannel && availableChannelAgents.length > 0 && (
            <div className="channel-member-add">
              <LocalSelect
                id="existing-agent"
                ariaLabel={t('agentSelect')}
                value={inviteAgentId}
                options={availableChannelAgents.map((agent) => ({
                  value: agent.id,
                  label: agent.name,
                  meta: agent.runtime,
                }))}
                onChange={setInviteAgentId}
                placeholder={t('selectOption')}
              />
              <button
                type="button"
                disabled={!inviteAgentId || pending === 'join-agent'}
                onClick={() => void joinAgentToActiveChannel()}
              >
                {t('add')}
              </button>
            </div>
          )}

          <form className="agent-create" onSubmit={(event) => void createAgent(event, true)}>
            <h3>{t('addAgent')}</h3>
            <label htmlFor="agent-name">{t('name')}</label>
            <input
              id="agent-name"
              value={agentName}
              onChange={(event) => setAgentName(event.target.value)}
              placeholder={t('agentPlaceholder')}
              autoComplete="off"
              disabled={installedRuntimes.length === 0}
            />
            <label htmlFor="agent-description">{t('description')}</label>
            <input
              id="agent-description"
              value={agentDescription}
              onChange={(event) => setAgentDescription(event.target.value)}
              placeholder={t('agentDescriptionPlaceholder')}
              disabled={installedRuntimes.length === 0}
            />
            <label htmlFor="agent-instructions">{t('instructions')}</label>
            <textarea
              id="agent-instructions"
              value={agentInstructions}
              onChange={(event) => setAgentInstructions(event.target.value)}
              placeholder={t('agentInstructionsPlaceholder')}
              rows={3}
              disabled={installedRuntimes.length === 0}
            />
            <label htmlFor="runtime-name">{t('runtimeLabel')}</label>
            <LocalSelect
              id="runtime-name"
              ariaLabel={t('runtimeLabel')}
              value={runtimeName}
              options={runtimeOptions}
              onChange={selectRuntime}
              disabled={installedRuntimes.length === 0}
              placeholder={installedRuntimes.length === 0 ? t('noRuntimeInstalled') : t('selectOption')}
            />
            <label htmlFor="model-name">{t('modelLabel')}</label>
            {modelOptions.length > 0 ? (
              <LocalSelect
                id="model-name"
                ariaLabel={t('modelLabel')}
                value={model}
                options={modelOptions}
                onChange={setModel}
                disabled={installedRuntimes.length === 0}
                placeholder={t('selectOption')}
              />
            ) : (
              <input
                id="model-name"
                value={model}
                onChange={(event) => setModel(event.target.value)}
                placeholder={t('runtimeDefault')}
                disabled={installedRuntimes.length === 0}
              />
            )}
            <button
              type="submit"
              disabled={
                !agentName.trim()
                || !runtimeName
                || pending === 'agent'
              }
            >
              {pending === 'agent' ? t('adding') : t('addRunningAgent')}
            </button>
          </form>

          {activeChannel && (
            <details className="channel-workspace-attachments advanced-resource-handles">
              <summary>
                <span>{t('resourceHandlesAdvanced')}</span>
                <span className="quiet-copy">{channelWorkspaces.length}</span>
              </summary>
              <p className="quiet-copy">{t('resourceHandlesHint')}</p>
              {channelWorkspaces.length > 0 && (
                <ul>
                  {channelWorkspaces.map((workspace) => (
                    <li key={workspace.id}>
                      <strong>{workspace.display_name}</strong>
                      <span>{workspace.provider_key}{workspace.portable_locator ? ` · ${workspace.portable_locator}` : ''}</span>
                    </li>
                  ))}
                </ul>
              )}
              <form onSubmit={attachChannelWorkspace}>
                <LocalSelect
                  id="channel-workspace-kind"
                  ariaLabel={t('workspaceKind')}
                  value={channelWorkspaceKind}
                  options={[
                    { value: 'directory', label: t('workspaceDirectory') },
                    { value: 'git', label: t('workspaceGit') },
                    { value: 'external', label: t('workspaceExternal') },
                    { value: 'managed', label: t('workspaceManaged') },
                  ]}
                  onChange={(value) => setChannelWorkspaceKind(value as BuiltInWorkspaceProviderKey)}
                  placeholder={t('selectOption')}
                />
                <input
                  aria-label={t('channelWorkspaceLocator')}
                  value={channelWorkspaceLocator}
                  onChange={(event) => setChannelWorkspaceLocator(event.target.value)}
                  placeholder={t('workspaceLocatorPlaceholder')}
                />
                <button
                  type="submit"
                  disabled={!channelWorkspaceLocator.trim() || pending === 'channel-workspace'}
                >
                  {pending === 'channel-workspace' ? t('adding') : t('attachWorkspace')}
                </button>
              </form>
            </details>
          )}
        </aside>
        ) : (
        <section className="conversation" aria-label={t('agentDirect')}>
          <header className="conversation-header agent-chat-header">
            <div className="agent-chat-header-row">
              <div>
                <span className="eyebrow">{t('agentDirect')}</span>
                <h1>{activeAgent ? `@${activeAgent.name}` : t('agentSelect')}</h1>
                {activeAgent?.description && <p>{activeAgent.description}</p>}
              </div>
              {activeAgent && (
                <div className="agent-chat-header-actions">
                  <span className="channel-members-trigger">{agentChatStatus}</span>
                  <button
                    type="button"
                    className={`agent-lifecycle-control${assistantAgentId === activeAgent.id ? ' active' : ''}`}
                    disabled={pending === 'assistant-setting'}
                    onClick={() => void updateAssistantSetting(
                      assistantAgentId === activeAgent.id ? null : activeAgent.id,
                    )}
                  >
                    {assistantAgentId === activeAgent.id
                      ? t('defaultAssistantActive')
                      : t('defaultAssistantSet')}
                  </button>
                  <button
                    type="button"
                    className="agent-lifecycle-control"
                    disabled={pending === activeAgent.id}
                    onClick={() => void setAgentStatus(
                      activeAgent.id,
                      agentReceivesMessages(activeAgent) ? 'stopped' : 'running',
                    )}
                  >
                    {agentReceivesMessages(activeAgent) ? t('pauseAgent') : t('resumeAgent')}
                  </button>
                </div>
              )}
            </div>
            {activeAgent && (
              <details className="agent-chat-about">
                <summary>{t('agentOverview')}</summary>
                {!customizeChrome && (
                  <article>
                    <h2>{t('capabilities')}</h2>
                    <p>{t('capabilitiesEmpty')}</p>
                    <button
                      type="button"
                      className="capabilities-ask"
                      onClick={() => setAgentDraft(t('capabilitiesAskDraft'))}
                    >
                      {t('capabilitiesAsk')}
                    </button>
                  </article>
                )}
                <article>
                  <h2>{t('currentWork')}</h2>
                  {agentWorkingState ? (
                    <>
                      <strong>{agentWorkingState.summary}</strong>
                      {agentWorkingState.channel_name && <p>#{agentWorkingState.channel_name}</p>}
                      {agentWorkingState.next_step_hint && (
                        <p><b>{t('nextStep')}:</b> {agentWorkingState.next_step_hint}</p>
                      )}
                    </>
                  ) : <p>{t('agentIdle')}</p>}
                </article>
                <article>
                  <h2>{t('memberChannels')}</h2>
                  {agentChannels.length > 0
                    ? (
                      <ul>
                        {agentChannels.map((channel) => (
                          <li key={channel.id}>
                            <button
                              type="button"
                              className="channel-jump"
                              onClick={() => openChannelChat(channel.id)}
                            >
                              #{channel.name}
                            </button>
                          </li>
                        ))}
                      </ul>
                    )
                    : <p>{t('noChannels')}</p>}
                </article>
                <article className="advanced-resource-handles-card">
                  <details className="advanced-resource-handles" open={agentWorkspaces.length > 0}>
                    <summary>{t('resourceHandlesAdvanced')}</summary>
                    <p className="quiet-copy">{t('resourceHandlesHint')}</p>
                    {agentWorkspaces.length > 0
                      ? <ul>{agentWorkspaces.map((workspace) => (
                        <li key={workspace.id}>{workspace.display_name} · {workspace.provider_key}{workspace.portable_locator ? ` · ${workspace.portable_locator}` : ''}</li>
                      ))}</ul>
                      : <p>{t('noWorkspaces')}</p>}
                    <form className="workspace-attach-form" onSubmit={attachAgentWorkspace}>
                      <LocalSelect
                        id="agent-workspace-kind"
                        ariaLabel={t('workspaceKind')}
                        value={workspaceKind}
                        options={[
                          { value: 'directory', label: t('workspaceDirectory') },
                          { value: 'git', label: t('workspaceGit') },
                          { value: 'external', label: t('workspaceExternal') },
                          { value: 'managed', label: t('workspaceManaged') },
                        ]}
                        onChange={(value) => setWorkspaceKind(value as BuiltInWorkspaceProviderKey)}
                        placeholder={t('selectOption')}
                      />
                      <input
                        aria-label={t('workspaceLocator')}
                        value={workspaceLocator}
                        onChange={(event) => setWorkspaceLocator(event.target.value)}
                        placeholder={t('workspaceLocatorPlaceholder')}
                      />
                      <button
                        type="submit"
                        disabled={!workspaceLocator.trim() || pending === 'agent-workspace'}
                      >
                        {pending === 'agent-workspace' ? t('adding') : t('attachWorkspace')}
                      </button>
                    </form>
                  </details>
                </article>
                <article>
                  <h2>{t('operationHistory')}</h2>
                  {agentOperations.length > 0
                    ? <ul>{agentOperations.slice(0, 5).map((operation) => (
                      <li key={operation.id}>{operation.action} · {formatTime(operation.created_at)}</li>
                    ))}</ul>
                    : <p>{t('noOperations')}</p>}
                </article>
              </details>
            )}
          </header>

          <div className="message-stream" aria-live="polite">
            {!activeAgent && (
              <div className="empty-state">
                <h2>{t('agentSelect')}</h2>
              </div>
            )}
            {activeAgent && agentMessages.length === 0 && agentWorkDispatches.length === 0 && Object.keys(agentLiveTurns).length === 0 && (
              <div className="empty-state">
                <h2>{t('agentNoMessages')}</h2>
              </div>
            )}
            {activeAgent && agentWorkDispatches.length > 0 && (
              <section className="work-dispatches-strip" aria-label={t('workDispatchesTitle')}>
                <header className="work-dispatches-strip-header">
                  <h2>{t('workDispatchesTitle')}</h2>
                  <span>{agentWorkDispatches.length}</span>
                </header>
                <div className="work-dispatch-list">
                  {agentWorkDispatches.map((dispatch) => {
                    const isActive = dispatch.status === 'queued' || dispatch.status === 'running'
                    const isExpanded = expandedWorkerDispatchId === dispatch.id
                    const turns = workerTurnsByDispatch[dispatch.id]
                    return (
                      <article
                        key={dispatch.id}
                        id={`work-dispatch-${dispatch.id}`}
                        className={`work-dispatch-card status-${dispatch.status}${focusedWorkId === dispatch.id ? ' focused' : ''}`}
                      >
                        <header className="work-dispatch-header">
                          <div className="work-dispatch-badges">
                            <span className="work-dispatch-runtime">{dispatch.runtime}</span>
                            <span className={`work-dispatch-status status-${dispatch.status}`}>
                              {workStatusLabel(dispatch.status)}
                            </span>
                            <a
                              className="work-dispatch-link"
                              href={`#/work/${dispatch.id}`}
                            >
                              #{dispatch.id.slice(0, 8)}
                            </a>
                          </div>
                          <div className="work-dispatch-actions">
                            {isActive && (
                              <button
                                type="button"
                                className="work-dispatch-cancel"
                                disabled={pending === `work-cancel-${dispatch.id}`}
                                onClick={() => void cancelWorkDispatch(dispatch.id)}
                              >
                                {pending === `work-cancel-${dispatch.id}` ? t('workCancelling') : t('workCancel')}
                              </button>
                            )}
                            <button
                              type="button"
                              className="work-dispatch-inspect"
                              onClick={() => void toggleInspectWorker(dispatch)}
                            >
                              {isExpanded ? t('workHideWorker') : t('workInspectWorker')}
                            </button>
                          </div>
                        </header>
                        <div className="work-dispatch-dir">{dispatch.dir}</div>
                        <p className="work-dispatch-brief">{dispatch.brief}</p>
                        {dispatch.source && (
                          <div className="work-dispatch-source">
                            <span>{t('workSource')}: </span>
                            {isHttpUrl(dispatch.source) ? (
                              <a href={dispatch.source} target="_blank" rel="noreferrer">
                                {dispatch.source}
                              </a>
                            ) : (
                              <span>{dispatch.source}</span>
                            )}
                          </div>
                        )}
                        {dispatch.result_summary && (
                          <p className="work-dispatch-summary">{dispatch.result_summary}</p>
                        )}
                        {dispatch.error_detail && dispatch.error_detail !== dispatch.result_summary && (
                          <p className="work-dispatch-error">{dispatch.error_detail}</p>
                        )}
                        {isExpanded && (
                          <div className="work-dispatch-worker-turns">
                            {workerTurnsLoadingId === dispatch.id ? (
                              <p className="quiet-copy">{t('workWorkerTurnsLoading')}</p>
                            ) : !turns || turns.length === 0 ? (
                              <p className="quiet-copy">{t('workWorkerTurnsEmpty')}</p>
                            ) : (
                              <ul className="work-worker-turn-list">
                                {turns.map((turn) => (
                                  <li key={turn.id} className="work-worker-turn-item">
                                    <div className="work-worker-turn-meta">
                                      <strong>{t('historyTurnNumber', { number: turn.turnNumber })}</strong>
                                      <span>{turn.inputTokens} in / {turn.outputTokens} out</span>
                                    </div>
                                    {turn.entries.length > 0 && (
                                      <ul className="work-worker-entry-list">
                                        {turn.entries.map((entry, idx) => (
                                          <li key={`${turn.id}-${idx}`}>
                                            <span className="work-entry-kind">{entry.kind}</span>
                                            <span>{entry.text ?? (typeof entry.input?.name === 'string' ? entry.input.name : '')}</span>
                                          </li>
                                        ))}
                                      </ul>
                                    )}
                                  </li>
                                ))}
                              </ul>
                            )}
                          </div>
                        )}
                      </article>
                    )
                  })}
                </div>
              </section>
            )}
            {agentMessages.map((message) => (
              <article className={`message ${message.role}`} key={message.id}>
                <div className="message-meta">
                  <strong>
                    {message.role === 'user'
                      ? t('you')
                      : (message.agent_id && activeAgent && message.agent_id !== activeAgent.id
                        ? t('workWorkerLabel')
                        : activeAgent?.name)}
                  </strong>
                  <span>#{message.seq}</span>
                  <time dateTime={message.created_at}>{formatTime(message.created_at)}</time>
                </div>
                <p>{message.content}</p>
              </article>
            ))}
            {activeAgent && renderPendingDeliveries(
              agentPendingDeliveries,
              new Map([[activeAgent.id, activeAgent.name]]),
            )}
            {Object.values(agentLiveTurns).map((turn) => (
              <article className={`live-turn ${turn.phase}`} key={`agent-live-${turn.agentId}`}>
                <header>
                  <div>
                    <CircleDot size={14} aria-hidden="true" />
                    <strong>{activeAgent?.name}</strong>
                  </div>
                  <div className="live-turn-actions">
                    <span>
                      {turn.phase === 'limited'
                        ? t('liveLimited')
                        : turn.phase === 'error' ? t('liveError') : t('liveRunning')}
                    </span>
                    {turn.canCancel && (
                      <button
                        type="button"
                        disabled={pending === `cancel-${turn.agentId}`}
                        onClick={() => void cancelLiveTurn(turn.agentId)}
                      >
                        {pending === `cancel-${turn.agentId}` ? t('liveCancelling') : t('liveCancel')}
                      </button>
                    )}
                  </div>
                </header>
                {turn.thinking && !turn.text && <p className="live-thinking">{turn.thinking}</p>}
                {turn.text && <p className="live-output">{turn.text}</p>}
                {turn.activity.length > 0 && (
                  <ul>
                    {turn.activity.map((activity, index) => (
                      <li key={`${activity}-${index}`}>
                        <Wrench size={12} aria-hidden="true" />
                        {activity}
                      </li>
                    ))}
                  </ul>
                )}
              </article>
            ))}
            <div ref={agentMessageEndRef} />
          </div>

          <form
            className="composer"
            ref={agentComposerRef}
            onSubmit={sendAgentMessage}
          >
            <label htmlFor="agent-message">
              {activeAgent ? t('messageForAgent', { agent: activeAgent.name }) : t('agentSelect')}
            </label>
            <textarea
              id="agent-message"
              value={agentDraft}
              onChange={(event) => setAgentDraft(event.target.value)}
              onKeyDown={(event) => onComposerKeyDown(event, agentComposerRef)}
              placeholder={t('agentDirectPlaceholder')}
              disabled={!activeAgent}
              rows={3}
            />
            <div>
              <span>
                {activeAgent && !agentReceivesMessages(activeAgent)
                  ? t('agentMustBeReceiving')
                  : t('composerShortcut')}
              </span>
              <div className="composer-actions">
                {activeAgent && !agentReceivesMessages(activeAgent) && (
                  <button
                    type="button"
                    className="composer-secondary"
                    disabled={pending === activeAgent.id}
                    onClick={() => void setAgentStatus(activeAgent.id, 'running')}
                  >
                    {t('resumeAgent')}
                  </button>
                )}
                <button
                  type="submit"
                  disabled={
                    !activeAgent
                    || !agentDraft.trim()
                    || pending === 'agent-message'
                    || !agentReceivesMessages(activeAgent)
                  }
                >
                  {pending === 'agent-message' ? t('sending') : t('sendMessage')}
                </button>
              </div>
            </div>
          </form>
        </section>
        )}
      </div>
      ) : shellView === 'agent-memory' ? (
        <LocalKnowledgeWorkspace agents={agents} t={t} />
      ) : shellView === 'tasks' ? (
        <LocalTasksWorkspace
          channels={channels}
          agents={agents}
          activeChannelId={activeChannelId}
          onChannelChange={setActiveChannelId}
          t={t}
        />
      ) : shellView === 'knowledge' ? (
        <LocalKnowledgeWorkspace agents={agents} t={t} />
      ) : shellView === 'history' ? (
        <LocalHistoryWorkspace
          agents={agents}
          onOpenMessage={(channelId, messageId) => {
            setActiveChannelId(channelId)
            setPendingMessageId(messageId)
            setWorkspaceView('chat')
          }}
          t={t}
        />
      ) : customizeChrome && shellView === 'mcp' ? (
        <LocalMcpWorkspace t={t} />
      ) : (
        shellView === 'settings' ? (
          <section className="local-settings-workspace" aria-label={t('settings')}>
            <header className="workspace-section-header">
              <span className="workspace-eyebrow">{t('settings')}</span>
              <h1>{t('settingsTitle')}</h1>
              <p>{t('settingsDescription')}</p>
            </header>

            <article className="settings-panel" aria-labelledby="product-shell-title">
              <header>
                <h2 id="product-shell-title">{t('productShellTitle')}</h2>
                <p>{t('productShellDescription')}</p>
              </header>
              <div
                className="product-mode-toggle"
                role="group"
                aria-label={t('productShellTitle')}
              >
                <button
                  type="button"
                  aria-pressed={productMode === 'task'}
                  disabled={pending === 'product-mode'}
                  onClick={() => void updateProductMode('task')}
                >
                  {t('productShellTask')}
                </button>
                <button
                  type="button"
                  aria-pressed={productMode === 'customize'}
                  disabled={pending === 'product-mode'}
                  onClick={() => void updateProductMode('customize')}
                >
                  {t('productShellCustomize')}
                </button>
              </div>
              <div className="settings-callouts">
                <p>{t('productShellTaskHint')}</p>
                <p>{t('productShellCustomizeHint')}</p>
              </div>
            </article>

            <article className="settings-panel" aria-labelledby="default-assistant-title">
              <header>
                <h2 id="default-assistant-title">{t('defaultAssistantTitle')}</h2>
                <p>{t('defaultAssistantDescription')}</p>
              </header>
              <div className="settings-assistant-row">
                <LocalSelect
                  id="default-assistant-select"
                  ariaLabel={t('defaultAssistantTitle')}
                  value={assistantAgentId ?? ''}
                  options={agents.map((agent) => ({
                    value: agent.id,
                    label: `@${agent.name}`,
                    meta: agent.runtime,
                  }))}
                  onChange={(value) => void updateAssistantSetting(value || null)}
                  placeholder={t('defaultAssistantNone')}
                  disabled={pending === 'assistant-setting' || agents.length === 0}
                />
                {assistantAgentId && (
                  <button
                    type="button"
                    disabled={pending === 'assistant-setting'}
                    onClick={() => void updateAssistantSetting(null)}
                  >
                    {t('defaultAssistantClear')}
                  </button>
                )}
              </div>
            </article>

            <article className="settings-panel" aria-labelledby="durable-state-title">
              <header>
                <h2 id="durable-state-title">{t('durableStateTitle')}</h2>
                <p>{t('durableStateDescription')}</p>
              </header>
              <div className="settings-panel-actions">
                <a
                  className="settings-primary-action"
                  href="/api/backups/state"
                  download
                >
                  <Download size={15} aria-hidden="true" />
                  {t('downloadBackup')}
                </a>
              </div>
              <div className="settings-callouts">
                <p>{t('durableStateIncludes')}</p>
                <p>{t('durableStateExcludes')}</p>
              </div>
              <div className="settings-cli-block">
                <h3>{t('portableBackupTitle')}</h3>
                <p>{t('portableBackupDescription')}</p>
                <pre className="settings-code"><code>{t('portableBackupCommands')}</code></pre>
                <p className="quiet-copy">{t('portableRestoreNote')}</p>
              </div>
            </article>

            <LocalDoctorPanel t={t} />

            <article className="settings-panel" aria-labelledby="runtime-settings-title">
              <header>
                <h2 id="runtime-settings-title">{t('runtimeSettings')}</h2>
                <p>{t('runtimeSettingsDescription')}</p>
              </header>
              <div className="runtime-settings-grid">
                {runtimes.map((runtime) => (
                  <article key={runtime.name} className="runtime-settings-card">
                    <strong>{runtime.name}</strong>
                    <span>{runtime.installed ? t('installed') : t('unavailable')}</span>
                    <p>{runtime.version ?? runtime.unavailable_reason ?? runtime.binary ?? '—'}</p>
                  </article>
                ))}
                {runtimes.length === 0 && <p className="quiet-copy">{t('noRuntimes')}</p>}
              </div>
            </article>
          </section>
        ) : customizeChrome ? (
        <LocalSkillsWorkspace agents={agents} t={t} />
        ) : (
        <section className="agent-subject-detail" aria-label={t('agentOverview')}>
          <div className="empty-state">
            <h1>{t('agentSelect')}</h1>
          </div>
        </section>
        )
      )}
    </main>
  )
}
