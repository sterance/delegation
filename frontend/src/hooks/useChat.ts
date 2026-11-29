import { useCallback, useEffect, useLayoutEffect, useMemo, useReducer, useRef, useState } from 'react'
import {
  ApiError,
  cancelMessage,
  deleteConversation,
  errorMessage,
  getConversation,
  isActive,
  listChatModels,
  listConversations,
  resetModelPriority,
  retryMessage,
  saveModelPriority,
  sendMessage,
  streamMessage,
  updateConversation,
} from '../api'
import { useAuth } from '../auth/context'
import type { PriorityControls } from '../components/chat/ModelMenu'
import {
  POOL_LABEL,
  sameTarget,
  type ChatMessage,
  type ChatModels,
  type Conversation,
  type ConversationSummary,
  type ModelChoices,
  type ModelOption,
  type PriorityItem,
  type ReplyEvent,
  type Target,
} from '../types/chat'
import { branch, childIndex, latestLeaf, type BranchStep } from '../utils/tree'

// All chat state lives here, behind a small set of actions, so the
// components stay presentational. Conversations live on the server: this
// keeps the sidebar list and the open conversation, updates both at once
// when sending, and reconciles with the server's ids and statuses as the
// reply streams in. Replies keep generating on the server whatever happens
// here; leaving the page or switching chats only stops listening.

interface Open {
  id: string
  /** A new chat whose first send hasn't been confirmed yet: nothing to fetch. */
  local: boolean
  loading: boolean
  loadError: string | null
  title: string
  activeLeafId: string | null
  messages: ReadonlyMap<string, ChatMessage>
}

interface State {
  /** Newest first. */
  conversations: ConversationSummary[]
  nextBefore: string | null
  listError: string | null
  /** Null is a fresh "new chat": nothing is created until the first send. */
  open: Open | null
  /**
   * The user's pick, remembered per user. If it's gone from the model list
   * (or there's none yet), Auto is used instead.
   */
  modelId: string | null
}

type Action =
  | { type: 'listLoaded'; conversations: ConversationSummary[]; nextBefore: string | null; append: boolean }
  | { type: 'listFailed'; error: string }
  | { type: 'newChat' }
  | { type: 'openChat'; id: string }
  | { type: 'loaded'; conversation: Conversation }
  | { type: 'loadFailed'; id: string; error: string }
  /** A brand-new chat's first send. */
  | { type: 'startLocal'; id: string; title: string; messages: ChatMessage[]; leafId: string }
  /** Adds or replaces messages by id, optionally moving the leaf. */
  | { type: 'upsert'; conversationId: string; messages: ChatMessage[]; leafId?: string | null }
  | { type: 'remove'; conversationId: string; ids: string[] }
  | { type: 'setLeaf'; conversationId: string; leafId: string | null }
  | { type: 'event'; conversationId: string; messageId: string; event: ReplyEvent }
  | { type: 'touched'; summary: ConversationSummary }
  | { type: 'renamed'; id: string; title: string }
  | { type: 'deleted'; id: string }
  | { type: 'selectModel'; id: string }

const TITLE_MAX = 60
const TEMP = 'tmp-'
const RECONNECT_DELAY_MS = 1500

/** A v4 UUID; crypto.randomUUID only exists in secure contexts (HTTPS/localhost). */
function uuid(): string {
  if (typeof crypto.randomUUID === 'function') return crypto.randomUUID()
  const b = crypto.getRandomValues(new Uint8Array(16))
  b[6] = (b[6] & 0x0f) | 0x40
  b[8] = (b[8] & 0x3f) | 0x80
  const h = Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('')
  return `${h.slice(0, 8)}-${h.slice(8, 12)}-${h.slice(12, 16)}-${h.slice(16, 20)}-${h.slice(20)}`
}

/** Same rule as the server's `title_from`, for the instant sidebar entry. */
function titleFrom(text: string): string {
  const line = text.trim().split('\n')[0].trim()
  if (!line) return 'New chat'
  return [...line].length > TITLE_MAX ? `${[...line].slice(0, TITLE_MAX).join('')}…` : line
}

function temp(conversationId: string, role: 'user' | 'assistant', parentId: string | null, content: string, target?: ModelOption): ChatMessage {
  const now = new Date().toISOString()
  return {
    id: `${TEMP}${uuid()}`,
    conversation_id: conversationId,
    parent_id: parentId,
    role,
    content,
    status: role === 'user' ? 'completed' : 'queued',
    error: null,
    attempts: 0,
    // A pooled reply has no client until one is chosen for it, and an
    // Auto one no model either.
    client_id: target?.target.kind === 'client' ? target.target.client_id : null,
    client_label: target?.target.kind === 'client' ? target.detail : null,
    model: target && target.target.kind !== 'auto' ? target.target.model : null,
    created_at: now,
    completed_at: role === 'user' ? now : null,
    target_kind: role === 'assistant' ? (target?.target.kind ?? null) : null,
  }
}

function withOpen(state: State, conversationId: string, update: (open: Open) => Open): State {
  if (state.open?.id !== conversationId) return state
  return { ...state, open: update(state.open) }
}

function applyEvent(m: ChatMessage, event: ReplyEvent): ChatMessage {
  switch (event.type) {
    case 'snapshot':
      return {
        ...m,
        content: event.content,
        status: event.status,
        error: event.error,
        ...answerer(m, event),
        stage: event.stage ?? null,
      }
    case 'progress':
      return { ...m, stage: event.stage }
    case 'status':
      return { ...m, status: event.status, ...answerer(m, event) }
    case 'requeued':
      // The attempt was lost: what it wrote is discarded, and the reply
      // starts again once it's placed.
      return {
        ...m,
        content: '',
        stage: null,
        client_id: null,
        client_label: null,
        requeue: {
          attempt: event.attempt,
          max_attempts: event.max_attempts,
          reason: event.reason,
          previous_client_label: event.previous_client_label,
        },
      }
    case 'chunk':
      return { ...m, content: m.content + event.delta }
    case 'end':
      return {
        ...m,
        status: event.status,
        error: event.error,
        stage: null,
        queue: null,
        requeue: null,
        completed_at: new Date().toISOString(),
        meta: event.meta ?? m.meta,
      }
    case 'created':
      return m
  }
}

/**
 * Who's answering, from a `snapshot` or `status` event. While the reply is
 * queued nobody is, so the client is cleared; the model it was sent for
 * stays on show.
 */
function answerer(
  m: ChatMessage,
  event: Extract<ReplyEvent, { type: 'snapshot' | 'status' }>,
): Pick<ChatMessage, 'client_id' | 'client_label' | 'model' | 'queue' | 'attempts'> {
  const queued = event.status === 'queued'
  return {
    client_id: queued ? null : (event.client_id ?? m.client_id),
    client_label: queued ? null : (event.client_label ?? m.client_label),
    model: event.model ?? m.model,
    queue: queued ? (event.queue ?? null) : null,
    attempts: event.attempt ?? m.attempts,
  }
}

function reducer(state: State, action: Action): State {
  switch (action.type) {
    case 'listLoaded': {
      const conversations = action.append ? [...state.conversations, ...action.conversations] : action.conversations
      // A chat whose first send is still in flight isn't on the server's list yet.
      const local = state.open?.local ? state.conversations.find((c) => c.id === state.open?.id) : undefined
      const merged = local && !conversations.some((c) => c.id === local.id) ? [local, ...conversations] : conversations
      return { ...state, conversations: merged, nextBefore: action.nextBefore, listError: null }
    }
    case 'listFailed':
      return { ...state, listError: action.error }
    case 'newChat':
      return { ...state, open: null }
    case 'openChat': {
      const summary = state.conversations.find((c) => c.id === action.id)
      return {
        ...state,
        open: {
          id: action.id,
          local: false,
          loading: true,
          loadError: null,
          title: summary?.title ?? '',
          activeLeafId: summary?.active_leaf_id ?? null,
          messages: new Map(),
        },
      }
    }
    case 'loaded': {
      const c = action.conversation
      return withOpen(state, c.id, (open) => ({
        ...open,
        local: false,
        loading: false,
        title: c.title,
        activeLeafId: c.active_leaf_id,
        messages: new Map(c.messages.map((m) => [m.id, m])),
      }))
    }
    case 'loadFailed':
      return withOpen(state, action.id, (open) => ({ ...open, loading: false, loadError: action.error }))
    case 'startLocal': {
      const now = new Date().toISOString()
      const summary: ConversationSummary = {
        id: action.id,
        title: action.title,
        active_leaf_id: action.leafId,
        created_at: now,
        updated_at: now,
      }
      return {
        ...state,
        conversations: [summary, ...state.conversations.filter((c) => c.id !== action.id)],
        open: {
          id: action.id,
          local: true,
          loading: false,
          loadError: null,
          title: action.title,
          activeLeafId: action.leafId,
          messages: new Map(action.messages.map((m) => [m.id, m])),
        },
      }
    }
    case 'upsert':
      return withOpen(state, action.conversationId, (open) => {
        const messages = new Map(open.messages)
        for (const m of action.messages) messages.set(m.id, m)
        return { ...open, messages, activeLeafId: action.leafId === undefined ? open.activeLeafId : action.leafId }
      })
    case 'remove':
      return withOpen(state, action.conversationId, (open) => {
        const messages = new Map(open.messages)
        for (const id of action.ids) messages.delete(id)
        return { ...open, messages }
      })
    case 'setLeaf':
      return withOpen(state, action.conversationId, (open) => ({ ...open, activeLeafId: action.leafId }))
    case 'event':
      return withOpen(state, action.conversationId, (open) => {
        const m = open.messages.get(action.messageId)
        if (!m) return open
        const messages = new Map(open.messages)
        messages.set(m.id, applyEvent(m, action.event))
        return { ...open, messages }
      })
    case 'touched': {
      const rest = state.conversations.filter((c) => c.id !== action.summary.id)
      return {
        ...state,
        conversations: [action.summary, ...rest],
        open:
          state.open?.id === action.summary.id
            ? { ...state.open, local: false, title: action.summary.title }
            : state.open,
      }
    }
    case 'renamed':
      return {
        ...state,
        conversations: state.conversations.map((c) => (c.id === action.id ? { ...c, title: action.title } : c)),
        open: state.open?.id === action.id ? { ...state.open, title: action.title } : state.open,
      }
    case 'deleted':
      return {
        ...state,
        conversations: state.conversations.filter((c) => c.id !== action.id),
        open: state.open?.id === action.id ? null : state.open,
      }
    case 'selectModel':
      return { ...state, modelId: action.id }
  }
}

/** The Auto entry: always there, and the default choice. */
const AUTO_OPTION: ModelOption = { id: 'auto', target: { kind: 'auto' }, label: 'Auto', detail: '' }

const NO_CHOICES: ModelChoices = { options: [AUTO_OPTION], priority: [], models: [], clients: [] }

/** How long the Auto list waits after the last change before it's saved. */
const PRIORITY_SAVE_DELAY_MS = 600

/** Every selectable entry: Auto, then each pool model, then each model client by client. */
function toChoices(list: ChatModels): ModelChoices {
  return {
    options: [
      AUTO_OPTION,
      ...list.models.map(
        (m): ModelOption => ({
          id: `pool/${m.model}`,
          target: { kind: 'pool', model: m.model },
          label: m.model_name,
          detail: POOL_LABEL,
        }),
      ),
      ...list.clients.flatMap((c) =>
        c.models.map(
          (m): ModelOption => ({
            id: `${c.client_id}/${m.model}`,
            target: { kind: 'client', client_id: c.client_id, model: m.model },
            label: m.model_name,
            detail: c.client_name,
          }),
        ),
      ),
    ],
    priority: list.auto.priority,
    models: list.models,
    clients: list.clients,
  }
}

/** The user's unsaved order and switches, with what the server says is offered and free now. */
function keepEdits(edited: PriorityItem[], fresh: PriorityItem[]): PriorityItem[] {
  return edited.map((item) => {
    const now = fresh.find((f) => f.model === item.model)
    return now ? { ...item, offered: now.offered, free: now.free } : item
  })
}

/**
 * What the user can chat with, refetched on demand, and their Auto list,
 * which saves itself (debounced) whenever it's edited.
 */
function useModels(): [ModelChoices, () => void, PriorityControls] {
  const [choices, setChoices] = useState<ModelChoices>(NO_CHOICES)
  const [priorityError, setPriorityError] = useState<string | null>(null)
  // The edit waiting to be saved, and saves still in flight: while either
  // exists, a refresh mustn't put the old order back.
  const unsaved = useRef<PriorityItem[] | null>(null)
  const timer = useRef<ReturnType<typeof setTimeout> | null>(null)
  const inFlight = useRef(0)

  const refresh = useCallback(() => {
    listChatModels().then(
      (list) => {
        const fresh = toChoices(list)
        setChoices((current) =>
          unsaved.current || inFlight.current > 0
            ? { ...fresh, priority: keepEdits(current.priority, fresh.priority) }
            : fresh,
        )
      },
      // Keep the last list: the picker still works if one refresh fails.
      (err: unknown) => console.error(`Couldn't load chat models: ${errorMessage(err)}`),
    )
  }, [])
  useEffect(refresh, [refresh])

  const save = useCallback(() => {
    timer.current = null
    const items = unsaved.current
    unsaved.current = null
    if (!items) return
    inFlight.current += 1
    saveModelPriority(items.map(({ model, enabled }) => ({ model, enabled })))
      .then(
        (saved) => {
          // Only the latest save may replace what's on screen.
          if (!unsaved.current && inFlight.current === 1) setChoices((c) => ({ ...c, priority: saved }))
        },
        (err: unknown) => setPriorityError(errorMessage(err)),
      )
      .finally(() => {
        inFlight.current -= 1
      })
  }, [])

  // Leaving the page doesn't lose an edit made just before.
  useEffect(
    () => () => {
      if (timer.current) {
        clearTimeout(timer.current)
        save()
      }
    },
    [save],
  )

  const onChange = useCallback(
    (items: PriorityItem[]) => {
      setChoices((c) => ({ ...c, priority: items }))
      setPriorityError(null)
      unsaved.current = items
      if (timer.current) clearTimeout(timer.current)
      timer.current = setTimeout(save, PRIORITY_SAVE_DELAY_MS)
    },
    [save],
  )

  const onReset = useCallback(() => {
    if (timer.current) clearTimeout(timer.current)
    timer.current = null
    unsaved.current = null
    setPriorityError(null)
    inFlight.current += 1
    resetModelPriority()
      .then(
        (list) => setChoices((c) => ({ ...c, priority: list })),
        (err: unknown) => setPriorityError(errorMessage(err)),
      )
      .finally(() => {
        inFlight.current -= 1
      })
  }, [])

  const priority = useMemo(() => ({ onChange, onReset, error: priorityError }), [onChange, onReset, priorityError])
  return [choices, refresh, priority]
}

export interface UseChat {
  /** Newest first. */
  conversations: ConversationSummary[]
  hasMore: boolean
  loadMore: () => void
  listError: string | null
  activeId: string | null
  title: string
  loading: boolean
  loadError: string | null
  /** The branch on screen, root first, with each message's siblings. */
  steps: BranchStep[]
  choices: ModelChoices
  /** What a send would use: the user's pick, or Auto. */
  model: ModelOption
  selectModel: (id: string) => void
  /** Refetches the model list, e.g. when a picker opens. */
  refreshModels: () => void
  /** Editing the Auto priority list. */
  priority: PriorityControls
  /** A reply in this conversation is being generated: the composer shows Stop. */
  generating: boolean
  /** Stop is possible (the reply exists on the server yet). */
  canStop: boolean
  stop: () => void
  /** Resolves false if the server refused it, so the composer can keep the text. */
  send: (text: string) => Promise<boolean>
  retry: (reply: ChatMessage, target: Target | null) => void
  regenerate: (reply: ChatMessage, target: Target) => void
  edit: (message: ChatMessage, text: string, target: Target) => void
  /** Shows a sibling's branch, down to its newest message. */
  switchTo: (sibling: ChatMessage) => void
  newChat: () => void
  selectChat: (id: string) => void
  renameChat: (id: string, title: string) => Promise<void>
  deleteChat: (id: string) => Promise<void>
  /** The last send/retry/stop that failed, until dismissed. */
  error: string | null
  dismissError: () => void
}

/** Where the picker's last choice is kept, per user. */
function modelKey(userId: string): string {
  return `delegation.chat-model.${userId}`
}

function readStoredModel(userId: string | undefined): string | null {
  if (!userId) return null
  try {
    return localStorage.getItem(modelKey(userId))
  } catch {
    // Storage can be unavailable (private mode): the choice lasts the page.
    return null
  }
}

export function useChat(): UseChat {
  const userId = useAuth().user?.id
  const [state, dispatch] = useReducer(reducer, {
    conversations: [],
    nextBefore: null,
    listError: null,
    open: null,
    modelId: readStoredModel(userId),
  })
  const [choices, refreshModels, priority] = useModels()
  const [error, setError] = useState<string | null>(null)
  // Bumped to make the reconnect effect look again after a stream ends.
  const [reconnects, setReconnects] = useState(0)

  // The streams this page is listening to, by reply id. Aborting one only
  // stops listening; the server keeps generating.
  const streams = useRef(new Map<string, AbortController>())
  const stopListening = useCallback(() => {
    for (const c of streams.current.values()) c.abort()
    streams.current.clear()
  }, [])
  useEffect(() => stopListening, [stopListening])

  // For callbacks that need the latest state without being recreated on
  // every streamed chunk.
  const stateRef = useRef(state)
  useLayoutEffect(() => {
    stateRef.current = state
  })

  // ---- the sidebar list ----

  const loadPage = useCallback((before: string | null) => {
    listConversations(before).then(
      (page) =>
        dispatch({ type: 'listLoaded', conversations: page.conversations, nextBefore: page.next_before, append: before !== null }),
      (err: unknown) => dispatch({ type: 'listFailed', error: errorMessage(err) }),
    )
  }, [])
  useEffect(() => loadPage(null), [loadPage])
  const loadMore = useCallback(() => {
    if (stateRef.current.nextBefore) loadPage(stateRef.current.nextBefore)
  }, [loadPage])

  // ---- the open conversation ----

  const openId = state.open?.id ?? null
  const openLocal = state.open?.local ?? false
  const openLoading = state.open?.loading ?? false
  useEffect(() => {
    if (!openId || openLocal || !openLoading) return
    let cancelled = false
    getConversation(openId).then(
      (conversation) => {
        if (!cancelled) dispatch({ type: 'loaded', conversation })
      },
      (err: unknown) => {
        if (cancelled) return
        if (err instanceof ApiError && err.status === 404) {
          // Deleted elsewhere, or a first send that never reached the server.
          dispatch({ type: 'deleted', id: openId })
        } else {
          dispatch({ type: 'loadFailed', id: openId, error: errorMessage(err) })
        }
      },
    )
    return () => {
      cancelled = true
    }
  }, [openId, openLocal, openLoading])

  // Reconnect to any reply in progress that nothing is listening to: on
  // opening a conversation, after a reload, or after a stream broke off.
  useEffect(() => {
    const open = state.open
    if (!open || open.loading) return
    for (const m of open.messages.values()) {
      if (m.role !== 'assistant' || !isActive(m.status) || m.id.startsWith(TEMP) || streams.current.has(m.id)) continue
      const controller = new AbortController()
      streams.current.set(m.id, controller)
      const conversationId = open.id
      streamMessage(m.id, (event) => dispatch({ type: 'event', conversationId, messageId: m.id, event }), controller.signal)
        .catch((err: unknown) => {
          if (!controller.signal.aborted) console.warn(`Reply stream for ${m.id} broke off: ${errorMessage(err)}`)
        })
        .finally(() => {
          if (streams.current.get(m.id) === controller) streams.current.delete(m.id)
          if (!controller.signal.aborted) setTimeout(() => setReconnects((n) => n + 1), RECONNECT_DELAY_MS)
        })
    }
  }, [state.open, reconnects])

  const { byId, steps } = useMemo(() => {
    const messages: ReadonlyMap<string, ChatMessage> = state.open?.messages ?? new Map()
    return { byId: messages, steps: branch(messages, childIndex(messages.values()), state.open?.activeLeafId ?? null) }
  }, [state.open?.messages, state.open?.activeLeafId])

  const activeReply = useMemo(() => {
    for (const m of byId.values()) if (m.role === 'assistant' && isActive(m.status)) return m
    return null
  }, [byId])

  const model = choices.options.find((m) => m.id === state.modelId) ?? AUTO_OPTION

  /**
   * Runs one request that creates a reply and streams it. `temps` are the
   * stand-ins shown until the server's `created` event replaces them; if
   * it refuses before that, `undo` puts things back.
   */
  const runReply = useCallback(
    async (
      conversationId: string,
      temps: string[],
      undo: () => void,
      start: (onEvent: (e: ReplyEvent) => void, signal: AbortSignal) => Promise<void>,
    ): Promise<boolean> => {
      const controller = new AbortController()
      let replyId: string | null = null
      const onEvent = (event: ReplyEvent) => {
        if (event.type === 'created') {
          replyId = event.reply.id
          streams.current.set(replyId, controller)
          dispatch({ type: 'remove', conversationId, ids: temps })
          const created = [event.user_message, event.reply].filter((m): m is ChatMessage => !!m)
          dispatch({ type: 'upsert', conversationId, messages: created, leafId: event.reply.id })
          const existing = stateRef.current.conversations.find((c) => c.id === conversationId)
          const summary = event.conversation ?? (existing && { ...existing, updated_at: event.reply.created_at })
          if (summary) dispatch({ type: 'touched', summary: { ...summary, active_leaf_id: event.reply.id } })
        } else if (replyId) {
          dispatch({ type: 'event', conversationId, messageId: replyId, event })
        }
      }
      try {
        await start(onEvent, controller.signal)
        return true
      } catch (err) {
        if (controller.signal.aborted) return true
        if (replyId === null) {
          // Refused before anything was created.
          undo()
          setError(errorMessage(err))
          return false
        }
        // The stream broke off, but the reply carries on: the reconnect
        // effect picks it up.
        console.warn(`Reply stream broke off: ${errorMessage(err)}`)
        return true
      } finally {
        if (replyId && streams.current.get(replyId) === controller) {
          streams.current.delete(replyId)
          if (!controller.signal.aborted) setReconnects((n) => n + 1)
        }
      }
    },
    [],
  )

  const send = useCallback(
    async (text: string): Promise<boolean> => {
      setError(null)
      const open = stateRef.current.open
      const conversationId = open?.id ?? uuid()
      const parent = steps.length > 0 ? steps[steps.length - 1].message : null
      const user = temp(conversationId, 'user', parent?.id ?? null, text)
      const reply = temp(conversationId, 'assistant', user.id, '', model)
      const previousLeaf = open?.activeLeafId ?? null
      if (!open) {
        dispatch({ type: 'startLocal', id: conversationId, title: titleFrom(text), messages: [user, reply], leafId: reply.id })
      } else {
        dispatch({ type: 'upsert', conversationId, messages: [user, reply], leafId: reply.id })
      }
      const undo = () => {
        if (!open) {
          dispatch({ type: 'deleted', id: conversationId })
        } else {
          dispatch({ type: 'remove', conversationId, ids: [user.id, reply.id] })
          dispatch({ type: 'setLeaf', conversationId, leafId: previousLeaf })
        }
      }
      return runReply(conversationId, [user.id, reply.id], undo, (onEvent, signal) =>
        sendMessage(conversationId, { content: text, parent_id: parent?.id ?? null, target: model.target }, onEvent, signal),
      )
    },
    [model, steps, runReply],
  )

  const regenerate = useCallback(
    (replyMessage: ChatMessage, target: Target) => {
      const open = stateRef.current.open
      if (!open || !replyMessage.parent_id) return
      setError(null)
      const option = choices.options.find((m) => sameTarget(m.target, target))
      const reply = temp(open.id, 'assistant', replyMessage.parent_id, '', option)
      const previousLeaf = open.activeLeafId
      dispatch({ type: 'upsert', conversationId: open.id, messages: [reply], leafId: reply.id })
      const undo = () => {
        dispatch({ type: 'remove', conversationId: open.id, ids: [reply.id] })
        dispatch({ type: 'setLeaf', conversationId: open.id, leafId: previousLeaf })
      }
      const parentId = replyMessage.parent_id
      void runReply(open.id, [reply.id], undo, (onEvent, signal) =>
        sendMessage(open.id, { parent_id: parentId, target }, onEvent, signal),
      )
    },
    [choices, runReply],
  )

  const edit = useCallback(
    (message: ChatMessage, text: string, target: Target) => {
      const open = stateRef.current.open
      if (!open) return
      setError(null)
      const option = choices.options.find((m) => sameTarget(m.target, target))
      const user = temp(open.id, 'user', message.parent_id, text)
      const reply = temp(open.id, 'assistant', user.id, '', option)
      const previousLeaf = open.activeLeafId
      dispatch({ type: 'upsert', conversationId: open.id, messages: [user, reply], leafId: reply.id })
      const undo = () => {
        dispatch({ type: 'remove', conversationId: open.id, ids: [user.id, reply.id] })
        dispatch({ type: 'setLeaf', conversationId: open.id, leafId: previousLeaf })
      }
      void runReply(open.id, [user.id, reply.id], undo, (onEvent, signal) =>
        sendMessage(open.id, { content: text, parent_id: message.parent_id, target }, onEvent, signal),
      )
    },
    [choices, runReply],
  )

  const retry = useCallback(
    (replyMessage: ChatMessage, target: Target | null) => {
      const open = stateRef.current.open
      if (!open) return
      setError(null)
      const fresh: ChatMessage = {
        ...replyMessage,
        content: '',
        error: null,
        status: 'queued',
        // Nobody has it until the queue places it.
        client_id: null,
        client_label: null,
        ...(target && { model: target.kind === 'auto' ? null : target.model, target_kind: target.kind }),
      }
      dispatch({ type: 'upsert', conversationId: open.id, messages: [fresh] })
      const undo = () => dispatch({ type: 'upsert', conversationId: open.id, messages: [replyMessage] })
      void runReply(open.id, [], undo, (onEvent, signal) => retryMessage(replyMessage.id, target, onEvent, signal))
    },
    [runReply],
  )

  const stop = useCallback(() => {
    const open = stateRef.current.open
    if (!open || !activeReply || activeReply.id.startsWith(TEMP)) return
    cancelMessage(activeReply.id).then(
      (message) => dispatch({ type: 'upsert', conversationId: open.id, messages: [message] }),
      (err: unknown) => setError(`Couldn't stop the reply: ${errorMessage(err)}`),
    )
  }, [activeReply])

  const switchTo = useCallback(
    (sibling: ChatMessage) => {
      const open = stateRef.current.open
      if (!open) return
      const leaf = latestLeaf(childIndex(open.messages.values()), sibling)
      dispatch({ type: 'setLeaf', conversationId: open.id, leafId: leaf.id })
      if (!open.local && !leaf.id.startsWith(TEMP)) {
        updateConversation(open.id, { active_leaf_id: leaf.id }).catch((err: unknown) =>
          console.warn(`Couldn't save the branch: ${errorMessage(err)}`),
        )
      }
    },
    [],
  )

  const newChat = useCallback(() => {
    stopListening()
    setError(null)
    dispatch({ type: 'newChat' })
  }, [stopListening])

  const selectChat = useCallback(
    (id: string) => {
      if (stateRef.current.open?.id === id) return
      stopListening()
      setError(null)
      dispatch({ type: 'openChat', id })
    },
    [stopListening],
  )

  const renameChat = useCallback(async (id: string, title: string) => {
    await updateConversation(id, { title })
    dispatch({ type: 'renamed', id, title: title.trim() })
  }, [])

  const deleteChat = useCallback(
    async (id: string) => {
      await deleteConversation(id)
      if (stateRef.current.open?.id === id) stopListening()
      dispatch({ type: 'deleted', id })
    },
    [stopListening],
  )

  const selectModel = useCallback(
    (id: string) => {
      dispatch({ type: 'selectModel', id })
      try {
        if (userId) localStorage.setItem(modelKey(userId), id)
      } catch {
        // Not remembered across reloads, then.
      }
    },
    [userId],
  )
  const dismissError = useCallback(() => setError(null), [])

  return {
    conversations: state.conversations,
    hasMore: state.nextBefore !== null,
    loadMore,
    listError: state.listError,
    activeId: openId,
    title: state.open?.title || (state.open ? '' : 'New chat'),
    loading: openLoading,
    loadError: state.open?.loadError ?? null,
    steps,
    choices,
    model,
    selectModel,
    refreshModels,
    priority,
    generating: activeReply !== null,
    canStop: activeReply !== null && !activeReply.id.startsWith(TEMP),
    stop,
    send,
    retry,
    regenerate,
    edit,
    switchTo,
    newChat,
    selectChat,
    renameChat,
    deleteChat,
    error,
    dismissError,
  }
}
