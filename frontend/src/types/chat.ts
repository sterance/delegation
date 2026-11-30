// Chat data, mirroring server/src/conversations.rs, replies.rs, chat.rs and jobs/.

/**
 * A message's state; the same as `MessageStatus` on the server, and the
 * state of the reply's job. User messages are always `completed`. A reply
 * goes `queued` (waiting for a client) -> `assigned` (sent to a client) ->
 * `running` (first piece arrived) -> one of `completed`, `failed`,
 * `cancelled` (Stop) or `orphaned` (its client went away mid-reply and it
 * had no attempts left; the partial text is kept). A reply whose attempt is
 * lost goes back to `queued` and runs again.
 */
export type MessageStatus = 'queued' | 'assigned' | 'running' | 'completed' | 'failed' | 'cancelled' | 'orphaned'

export type Role = 'system' | 'user' | 'assistant'

/** Where a reply is before its text: the client is loading the model, or the model is working. */
export type Stage = 'loading_model' | 'generating'

export interface ChatMessage {
  id: string
  conversation_id: string
  /** Null for a first message. Siblings (same parent) are alternative branches. */
  parent_id: string | null
  role: Role
  content: string
  status: MessageStatus
  error: string | null
  attempts: number
  /** Null once the client that answered has been deleted. */
  client_id: string | null
  /** The client's name when it answered, kept after it's deleted. */
  client_label: string | null
  model: string | null
  created_at: string
  completed_at: string | null
  /** Live only, from the reply stream: never stored. */
  stage?: Stage | null
  /** Live only: where a queued reply stands. */
  queue?: QueueInfo | null
  /** Live only: the reply went back to the queue and is being tried again. */
  requeue?: RequeueNotice | null
  /** Extra facts about a reply: its usage (tokens, speed, what ran it) and history trimming. */
  meta?: MessageMeta | null
  /** What the reply's job was aimed at; null for user messages and replies from before the job queue. */
  target_kind?: TargetKind | null
}

/** Where a loaded model runs; mirrors `RunInfo` in protocol/src/models.rs. */
export interface RunInfo {
  /** "cpu", "cuda-12", "cuda-13" or "vulkan". */
  variant: string
  /** Null for a build without GPU support. */
  gpu_layers: { offloaded: number; total: number } | null
  /** The GPU(s) used; null for CPU only. */
  device: string | null
}

export interface Usage {
  prompt_tokens: number
  completion_tokens: number
  tokens_per_second: number | null
  prompt_tokens_per_second: number | null
  run: RunInfo | null
}

export interface MessageMeta {
  usage?: Usage
  history_turns_dropped?: number
}

export interface ConversationSummary {
  id: string
  title: string
  /** The message whose branch is shown. */
  active_leaf_id: string | null
  created_at: string
  /** The sidebar sorts on it. */
  updated_at: string
}

export interface Conversation extends ConversationSummary {
  /** Every message, oldest first; the dashboard works out branches itself. */
  messages: ChatMessage[]
}

/** `GET /api/conversations`. */
export interface ConversationPage {
  conversations: ConversationSummary[]
  /** Pass as `before` for the next page; null on the last one. */
  next_before: string | null
}

/**
 * Who should answer: one client; any client in the user's pool that offers
 * the model (the next free one); or Auto, the best model in the user's
 * priority list that a client in their pool can run right now.
 */
export type Target =
  | { kind: 'client'; client_id: string; model: string }
  | { kind: 'pool'; model: string }
  | { kind: 'auto' }

export type TargetKind = Target['kind']

/** Whether two targets name the same thing. */
export function sameTarget(a: Target, b: Target): boolean {
  switch (a.kind) {
    case 'auto':
      return b.kind === 'auto'
    case 'pool':
      return b.kind === 'pool' && a.model === b.model
    case 'client':
      return b.kind === 'client' && a.client_id === b.client_id && a.model === b.model
  }
}

/** Where a queued reply stands; mirrors `QueueInfo` in server/src/jobs/mod.rs. */
export interface QueueInfo {
  /** 1-based, among the queued jobs it could share a client with (approximate). */
  position: number
  /** Clients that could run it are connected but busy, or none is connected. */
  waiting_for: 'a_free_client' | 'a_client'
  /** The client a directed reply is waiting for; null for a pooled one. */
  client_label: string | null
}

/** Why an attempt ended without ending the reply. */
export type RequeueReason = 'lost' | 'timed_out' | 'refused' | 'interrupted'

/** The `requeued` event: the reply went back to the queue. */
export interface RequeueNotice {
  /** The attempt that comes next, from 1. */
  attempt: number
  max_attempts: number
  reason: RequeueReason
  previous_client_label: string | null
}

/** `POST /api/conversations/:id/messages`. Leave out `content` to regenerate the reply to `parent_id`. */
export interface SendRequest {
  content?: string
  parent_id: string | null
  target: Target
}

/** Who is answering a reply (or what it's waiting for), as `snapshot` and `status` events carry it. */
interface Answerer {
  client_id: string | null
  client_label: string | null
  model: string | null
  /** Set while the reply is queued, once the scheduler has looked at it. */
  queue?: QueueInfo | null
  /** Attempts made so far, the current one included. */
  attempt?: number
  max_attempts?: number | null
}

/** The server-sent events of a reply stream. */
export type ReplyEvent =
  | {
      type: 'created'
      /** Set when the send created the conversation. */
      conversation?: ConversationSummary | null
      /** Null when regenerating or retrying. */
      user_message?: ChatMessage | null
      reply: ChatMessage
    }
  | ({
      type: 'snapshot'
      message_id: string
      status: MessageStatus
      content: string
      error: string | null
      stage: Stage | null
    } & Answerer)
  | ({ type: 'status'; status: MessageStatus } & Answerer)
  | ({ type: 'requeued' } & RequeueNotice)
  | { type: 'progress'; stage: Stage }
  | { type: 'chunk'; delta: string }
  | { type: 'end'; status: MessageStatus; error: string | null; meta?: MessageMeta | null }

export type Backend = 'llama_cpp' | 'echo'

/** A model's state on its client; mirrors `ModelState` in protocol/src/models.rs. */
export type ModelState = 'downloading' | 'available' | 'loading' | 'loaded' | 'failed'

/** One model in the user's Auto priority list (`GET /api/me/model-priority`). */
/** How well a model fits on a client: on the GPU, partly, CPU only, probably too big, or not known. */
export type FitLevel = 'gpu' | 'partial' | 'cpu' | 'too_big' | 'unknown'

export interface PriorityItem {
  model: string
  model_name: string
  /** Off: Auto never uses it. */
  enabled: boolean
  /** At least one connected client in the user's pool offers it. */
  offered: boolean
  /** One of those clients could take it right now. */
  free: boolean
  /** The best fit among connected clients in the pool that have it. Missing from older servers. */
  best_fit?: FitLevel | null
}

/** "Any client" for one model: an entry of `models` in `GET /api/chat/models`. */
export interface PoolModel {
  /** The model's id, as a pool target names it. */
  model: string
  model_name: string
  /** Connected clients in the user's pool that offer it, busy or not. */
  clients: number
  /** How many of them could take it right now. */
  free_clients: number
  /** How many of them have it loaded already. */
  loaded_on: number
  /** Queued jobs that name it. */
  queued: number
}

/** One model on a client, as the picker lists it. */
export interface ClientModel {
  model: string
  model_name: string
  backend: Backend
  state: ModelState
}

/** A client the user can Use: an entry of `clients` in `GET /api/chat/models`. */
export interface PickerClient {
  client_id: string
  /** Its friendly name (or hostname). */
  client_name: string
  owner: { user_id: string; username: string }
  connected: boolean
  /** No slot is free: a reply sent to it waits in the queue. */
  busy: boolean
  /** Queued replies pinned to it. */
  queued_for: number
  /** Its usable models; none while it's offline. */
  models: ClientModel[]
}

/** `GET /api/chat/models`: the picker's three sections. */
export interface ChatModels {
  auto: { priority: PriorityItem[] }
  models: PoolModel[]
  clients: PickerClient[]
}

/** What a pooled choice is called next to its model: "Qwen2.5 7B · any client". */
export const POOL_LABEL = 'any client'

/** One selectable entry in a model picker. */
export interface ModelOption {
  /** `auto`, `pool/${model}` or `${clientId}/${model}`: unique across clients offering the same model. */
  id: string
  target: Target
  /** "Auto", or the model's display name. */
  label: string
  /** Which client hosts it, "any client", or empty for Auto. */
  detail: string
}

/** Everything a picker shows, from `GET /api/chat/models`. */
export interface ModelChoices {
  /** Every selectable entry, Auto first. */
  options: ModelOption[]
  priority: PriorityItem[]
  models: PoolModel[]
  clients: PickerClient[]
}

/** The picker's button text: "Auto", "Qwen2.5 7B · any client" or "Qwen2.5 7B · lappy". */
export function optionText(option: ModelOption): string {
  return option.detail ? `${option.label} · ${option.detail}` : option.label
}

/** A model's display name, from anything the picker knows about it; its id otherwise. */
export function modelName(choices: ModelChoices, model: string): string {
  return (
    choices.priority.find((p) => p.model === model)?.model_name ??
    choices.models.find((p) => p.model === model)?.model_name ??
    choices.clients.flatMap((c) => c.models).find((m) => m.model === model)?.model_name ??
    model
  )
}
