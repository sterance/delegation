// Thin wrappers over the server's dashboard-facing endpoints. Paths are
// always relative: in production this app is served same-origin by the
// Rust server, and in dev Vite proxies them (see vite.config.ts).
//
// Every call sends the session cookie. Any 401 (outside the login calls
// themselves) tells the app the session has gone, and it shows the login
// page; see setUnauthorizedHandler.

import type {
  Backend,
  ChatMessage,
  FitLevel,
  ChatModels,
  PriorityItem,
  TargetKind,
  Conversation,
  ConversationPage,
  MessageStatus,
  ModelState,
  ReplyEvent,
  RunInfo,
  SendRequest,
  Target,
} from './types/chat'

export type { FitLevel } from './types/chat'

export type AccessKind = 'admin' | 'owner' | 'borrower'

/** A client lent to one user. */
export interface Loan {
  grant_id: string
  borrower: { user_id: string; username: string }
  /** It also takes the borrower's pooled ("any client") and Auto replies. */
  pool: boolean
  created_at: string
}

export interface Client {
  client_id: string
  hostname: string
  /** What to display: the name set from the dashboard, or the hostname if none is. */
  friendly_name: string
  enrolled_at: string
  /** The server's in-memory value, so it's current even between its database flushes. */
  last_seen_at: string | null
  /** Live: true only while the client has an authenticated WebSocket open. */
  connected: boolean
  /** Whoever minted the pairing code it enrolled with. */
  owner: { user_id: string; username: string }
  access: AccessKind
  /** Decide what to offer from these, never from the user's role. */
  can_use: boolean
  can_manage: boolean
  /** Only its owner can lend it (not the admin). */
  can_lend: boolean
  /** Who it's lent to. Only filled when `can_manage` (the owner and the admin), so borrowers never see each other. */
  loans: Loan[]
  /** The signed-in user's own loan of it, when `access` is 'borrower'. */
  loan: { grant_id: string; pool: boolean } | null
  /** Jobs (chat replies) it's working on now, whoever started them; the card's blue dot blinks while above 0. */
  active_jobs: number
  /** Queued jobs waiting for this client in particular. They don't make the dot blink. */
  queued_for: number
  // From the client's `info` message: null until the client has connected once.
  os: string | null
  client_version: string | null
  specs: HardwareSpecs | null
  info_updated_at: string | null
  /** Samples newer than the request's `since`, oldest first. Always empty when disconnected. */
  samples: Sample[]
  /** What models it has; the card's expanded view fetches the details. */
  models: ModelsSummary
}

// ---- models on clients: mirrors protocol/src/models.rs and server/src/models ----

/** Counts by state (the built-in echo model left out), and pulls running. */
export interface ModelsSummary {
  available: number
  loading: number
  loaded: number
  downloading: number
  failed: number
  active_pulls: { command_id: string; model_id: string; model_name: string; progress: Progress | null }[]
}

export interface Progress {
  done_bytes: number
  total_bytes: number
  /** A pull downloads the llama.cpp runtime first if the client doesn't have it yet. */
  phase: 'runtime' | 'model'
}

export interface ModelMeta {
  family: string | null
  parameters: string | null
  quantization: string | null
}

export interface LocalModel {
  id: string
  display_name: string
  backend: Backend
  state: ModelState
  size_bytes: number
  context_length: number | null
  meta: ModelMeta
  /** Why it's `failed`. */
  error: string | null
  /** Missing from older clients. */
  settings?: ModelSettings
  /** Where it runs, while loaded. Missing from older clients. */
  run?: RunInfo | null
}

/** How many layers go to the GPU: llama.cpp's automatic fit, none, all, or a number. */
export type GpuLayers = 'auto' | 'off' | 'all' | number

export interface ModelSettings {
  gpu_layers: GpuLayers
  /** Null: the model's own. */
  context_length: number | null
}

export interface RuntimeInfo {
  backend: Backend
  version: string
  /** "cpu", "cuda-12", "cuda-13" or "vulkan". */
  variant: string
  state: 'absent' | 'downloading' | 'ready' | 'failed'
  // Missing from older clients (one CPU runtime, always the one used).
  /** The one models load with. */
  selected?: boolean
  /** Chosen from the hardware rather than by the dashboard. */
  automatic?: boolean
  devices?: string[]
  /** Why it failed. */
  error?: string | null
}

export type CommandState = 'sent' | 'accepted' | 'in_progress' | 'done' | 'failed' | 'cancelled' | 'unsupported'

export interface ModelCommand {
  command_id: string
  client_id: string
  kind: 'pull' | 'delete' | 'select_runtime' | 'configure'
  model_id: string
  model_name: string
  state: CommandState
  progress: Progress | null
  error: string | null
  requested_by: string
  started_at: string
  finished_at: string | null
}

/** Where an installed model came from, when the server knows. */
export interface ModelSource {
  /** "owner/name" on Hugging Face. */
  repo: string
  file: string | null
  /** The commit it was pinned to; null for test models (installed from `main`). */
  revision: string | null
}

/** A model on the card: the client's report, plus where it came from. */
export interface ClientModel extends LocalModel {
  /** Missing from older servers; null when the origin isn't known. */
  source?: ModelSource | null
}

/** `GET /api/clients/:id/models`. */
export interface ClientModels {
  client_id: string
  connected: boolean
  can_manage: boolean
  /** Empty until the client has reported, and while it's disconnected. */
  models: ClientModel[]
  storage: { models_bytes: number; free_bytes: number } | null
  runtimes: RuntimeInfo[]
  /** Recent and running commands, newest first; finished ones go after an hour. */
  commands: ModelCommand[]
}

// ---- Hugging Face: mirrors server/src/hub/api.rs and server/src/models/fit.rs ----

/** Whether a model fits on a client (see `fitLabel` in utils/format.ts). */
export interface Fit {
  level: FitLevel
  need_bytes: number
  weights_bytes: number
  kv_bytes: number
  overhead_bytes: number
  /** Per slot. */
  context: number
  slots: number
  gpu_total_bytes: number
  gpu_margin_bytes: number
  gpu_budget_bytes: number
  ram_budget_bytes: number | null
  /** Partial: roughly how much goes on the GPU, 0 to 1. */
  gpu_share: number | null
  /** The KV cache was estimated without the model's shape. */
  rough: boolean
  disk_short_by_bytes: number | null
}

export type HubSort = 'downloads' | 'trending' | 'likes' | 'updated' | 'created'
export type HubSizeBucket = 'lt3' | '3-9' | '9-20' | '20-40' | 'gt40'
export type HubFitFilter = 'any' | 'gpu' | 'runs'

export interface HubSearchParams {
  q: string
  sort: HubSort
  sizes: HubSizeBucket[]
  trustedOnly: boolean
  fit: HubFitFilter
  clientId: string
  cursor?: string | null
}

export interface HubRepo {
  repo: string
  author: string
  parameter_count: number | null
  parameters: string | null
  architecture: string | null
  context_length: number | null
  downloads: number
  likes: number
  last_modified: string | null
  created_at: string | null
  license: string | null
  trusted: boolean
  /** Ids from this repo the client has. */
  installed_here: string[]
  /** For a Q4_K_M file; null when the client isn't connected or the size isn't known. */
  estimated_fit: { level: FitLevel; assumes: string; need_bytes: number; rough: boolean } | null
}

export interface HubSearchPage {
  results: HubRepo[]
  next_cursor: string | null
  /** Repos looked at upstream, and how many passed the filters. */
  scanned: number
  shown: number
}

export interface HubFile {
  model_id: string
  file: string
  display_name: string
  size_bytes: number
  quantization: string | null
  bits_per_weight: number | null
  /** Other clients you can pool that already have it. */
  on_other_clients: number
  recommended: boolean
  fit: Fit | null
  /** Why it can't be installed here (not enough disk), if it can't. */
  blocked: string | null
}

export interface HubRepoFiles {
  repo: string
  /** The commit the files were listed at; an install sends it back. */
  revision: string
  parameters: string | null
  architecture: string | null
  native_context: number | null
  /** What a file would be installed with. */
  context: number
  license: string | null
  /** The GGUF header was read: KV cache sizes are exact. */
  arch_known: boolean
  files: HubFile[]
  skipped: { file: string; reason: string }[]
}

/** One of the server's two fixed test models. */
export interface TestModel {
  model_id: string
  display_name: string
  repo: string
  parameters: string | null
  quantization: string | null
  size_bytes: number
  fit: Fit | null
  blocked: string | null
}

export type InstallRequest = { repo: string; file: string; revision?: string } | { test_model: string }

export function isCommandActive(state: CommandState): boolean {
  return state === 'sent' || state === 'accepted' || state === 'in_progress'
}

/** `GET /api/clients?since=<seq>`. */
export interface ClientsResponse {
  /** Random per server start. A change means the server restarted and `seq` numbering began again. */
  epoch: string
  /** The next poll's `since`. */
  latest_seq: number
  clients: Client[]
}

// Mirror of `Sample` in server/src/live.rs (built from the tick `Metrics`
// in protocol/src/telemetry.rs). Raw units.
export interface Sample {
  /** Server-wide sequence number, shared by all clients. */
  seq: number
  /** When the server received it, e.g. "2026-11-06T12:01:08.412Z". */
  received_at: string
  cpu_percent: number
  ram_total_bytes: number
  ram_available_bytes: number
  swap_total_bytes: number | null
  swap_used_bytes: number | null
  /** NVIDIA GPUs only; empty when there are none. */
  gpus: GpuSample[]
  /** °C. Null when the client has no readable CPU sensor (usual on Windows). */
  cpu_temp_celsius: number | null
}

export interface GpuSample {
  name: string
  utilisation_percent: number
  vram_used_bytes: number
  vram_total_bytes: number
  /** Null when the driver doesn't report power for this GPU. */
  power_watts: number | null
  /** °C. Null when the driver doesn't report this GPU's temperature. */
  temp_celsius: number | null
}

// Mirror of `DashboardConfig` in server/src/config.rs: the DASHBOARD_* values
// from config.env (prefix dropped, lowercased) plus a few others the
// dashboard needs.
export interface DashboardConfig {
  poll_interval_ms: number
  pause_when_hidden: boolean
  pairing_poll_interval_ms: number
  graph_width_px: number
  graph_height_px: number
  graph_grid_px: number
  graph_line_color: string
  graph_grid_color: string
  graph_bg_color: string
  collapsed_max_gpus: number
  /** One full bright-dim-bright cycle of the blue dot, which blinks while the client is working on a job. */
  blink_period_ms: number
  /** Samples kept per client, which is also each graph's width in samples. */
  metrics_history_samples: number
  tick_interval_ms: number
  pairing_code_ttl_secs: number
  /** INFERENCE_TEST_MODELS: the Install dialog offers the two test models. */
  test_models_enabled: boolean
  /** HF_TRUSTED_AUTHORS: the "Well-known publishers" filter's accounts. */
  hf_trusted_authors: string[]
}

/** Used if `/api/dashboard-config` can't be loaded. Matches the server's compiled defaults. */
export const DEFAULT_DASHBOARD_CONFIG: DashboardConfig = {
  poll_interval_ms: 1000,
  pause_when_hidden: true,
  pairing_poll_interval_ms: 1500,
  graph_width_px: 120,
  graph_height_px: 40,
  graph_grid_px: 10,
  graph_line_color: '#00ff00',
  graph_grid_color: '#008040',
  graph_bg_color: '#000000',
  collapsed_max_gpus: 1,
  blink_period_ms: 1000,
  metrics_history_samples: 60,
  tick_interval_ms: 1000,
  pairing_code_ttl_secs: 600,
  test_models_enabled: true,
  hf_trusted_authors: [],
}

// Hand-written mirror of `HardwareSpecs` in protocol/src/hardware.rs; keep
// the two in sync. Everything is raw units (bytes, MHz, MT/s) and any field
// may be missing when the client couldn't read it.
export interface HardwareSpecs {
  cpu: Cpu | null
  memory: Memory | null
  gpus: Gpu[]
  disks: Disk[]
}

export interface Cpu {
  model: string | null
  max_mhz: number | null
  physical_cores: number | null
  logical_cores: number | null
  /** x86_64 only; missing from older clients. */
  avx512?: Avx512 | null
}

/**
 * Whether programs can use AVX-512. `disabled_by_os`: the CPU has it but
 * the OS hasn't enabled it; the client then keeps llama.cpp on its
 * non-AVX-512 CPU code.
 */
export type Avx512 = 'enabled' | 'disabled_by_os' | 'unsupported'


export interface Memory {
  total_bytes: number | null
  /** e.g. "DDR5". Often missing on Linux clients not running as root. */
  standard: string | null
  speed_mts: number | null
  module_count: number | null
}

export interface Gpu {
  model: string | null
  vendor: string | null
  vram_bytes: number | null
  /** Integrated GPU using system RAM. */
  vram_shared: boolean
  max_core_mhz: number | null
}

export type DiskMedia = 'hdd' | 'ssd' | 'unknown'
export type DiskInterface = 'nvme' | 'sata' | 'sas' | 'usb' | 'virtual' | 'other'

export interface Disk {
  model: string | null
  media: DiskMedia
  interface: DiskInterface
  total_bytes: number | null
  available_bytes: number | null
}

export interface ClaimedBy {
  client_id: string
  hostname: string
}

export interface PairingCodeStatus {
  used: boolean
  claimed_by: ClaimedBy | null
}

// ---- auth: mirrors server/src/auth ----

export type Role = 'admin' | 'user'

export interface User {
  id: string
  username: string
  role: Role
}

/** `GET /api/auth/status`. */
export interface AuthStatus {
  /** No admin yet: everyone goes to /setup. */
  setup_required: boolean
  signup_enabled: boolean
  password_min_len: number
  password_max_len: number
  /** SESSION_ABSOLUTE_TIMEOUT_DAYS, for "Remember me for N days". */
  remember_days: number
}

export interface UserSummary {
  id: string
  username: string
  role: Role
  created_at: string
  disabled_at: string | null
  client_count: number
  conversation_count: number
  last_active_at: string | null
}

export interface UsersResponse {
  signup_enabled: boolean
  /** Newest first. */
  users: UserSummary[]
}

export interface ResetLink {
  /** Shown once: the server only keeps its hash. */
  url: string
  expires_at: string
}

export class ApiError extends Error {
  readonly status: number
  /** From a 503's body: when the server will try its upstream again. */
  readonly retryAfterSecs: number | null

  constructor(status: number, message: string, retryAfterSecs: number | null = null) {
    super(message)
    this.name = 'ApiError'
    this.status = status
    this.retryAfterSecs = retryAfterSecs
  }
}

let unauthorized: (() => void) | null = null

/** Called on any 401 except from the sign-in calls, which use 401 for wrong passwords. */
export function setUnauthorizedHandler(handler: (() => void) | null): void {
  unauthorized = handler
}

/** The server's `{ error }` message, or a generic one. */
async function failure(res: Response, method: string, path: string): Promise<ApiError> {
  const body = (await res.json().catch(() => null)) as { error?: string; retry_after_secs?: number } | null
  if (res.status === 401 && !path.startsWith('/api/auth/')) unauthorized?.()
  return new ApiError(
    res.status,
    body?.error ?? `${method} ${path} failed: ${res.status} ${res.statusText}`,
    typeof body?.retry_after_secs === 'number' ? body.retry_after_secs : null,
  )
}

type Method = 'GET' | 'POST' | 'PUT' | 'PATCH' | 'DELETE'

/** `signal` aborts the request (a newer search replacing an older one, say). */
async function request<T>(method: Method, path: string, body?: unknown, signal?: AbortSignal): Promise<T> {
  const res = await fetch(path, {
    signal,
    method,
    headers: {
      Accept: 'application/json',
      ...(body !== undefined && { 'Content-Type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
    credentials: 'same-origin',
    // These are all live state; never serve them from cache.
    cache: 'no-store',
  })
  if (!res.ok) throw await failure(res, method, path)
  if (res.status === 204) return undefined as T
  return (await res.json()) as T
}

// ---- auth ----

export function getAuthStatus(): Promise<AuthStatus> {
  return request<AuthStatus>('GET', '/api/auth/status')
}

/** Null when signed out. */
export async function getMe(): Promise<User | null> {
  try {
    return await request<User>('GET', '/api/me')
  } catch (err) {
    if (err instanceof ApiError && err.status === 401) return null
    throw err
  }
}

export function login(username: string, password: string, remember: boolean): Promise<User> {
  return request<User>('POST', '/api/auth/login', { username, password, remember })
}

export function signup(username: string, password: string, remember: boolean): Promise<User> {
  return request<User>('POST', '/api/auth/signup', { username, password, remember })
}

export function setup(token: string, username: string, password: string, remember: boolean): Promise<User> {
  return request<User>('POST', '/api/auth/setup', { token, username, password, remember })
}

export function logout(): Promise<void> {
  return request<void>('POST', '/api/auth/logout', {})
}

/** Signs out every other session. */
export function changePassword(currentPassword: string, newPassword: string): Promise<void> {
  return request<void>('POST', '/api/me/password', { current_password: currentPassword, new_password: newPassword })
}

export function getResetInfo(token: string): Promise<{ username: string; expires_at: string }> {
  return request('GET', `/api/password-reset/${encodeURIComponent(token)}`)
}

export function resetPassword(token: string, password: string): Promise<void> {
  return request<void>('POST', `/api/password-reset/${encodeURIComponent(token)}`, { password })
}

// ---- the admin ----

export function listUsers(): Promise<UsersResponse> {
  return request<UsersResponse>('GET', '/api/admin/users')
}

export function createResetLink(userId: string): Promise<ResetLink> {
  return request<ResetLink>('POST', `/api/admin/users/${encodeURIComponent(userId)}/reset-link`, {})
}

export function setUserDisabled(userId: string, disabled: boolean): Promise<void> {
  return request<void>('PATCH', `/api/admin/users/${encodeURIComponent(userId)}`, { disabled })
}

export function deleteUser(userId: string): Promise<void> {
  return request<void>('DELETE', `/api/admin/users/${encodeURIComponent(userId)}`)
}

// ---- clients ----

/** `since` 0 returns each connected client's full sample history. */
export function listClients(since: number): Promise<ClientsResponse> {
  return request<ClientsResponse>('GET', `/api/clients?since=${since}`)
}

/** Fields missing from the response (an older server) fall back to the defaults. */
export async function getDashboardConfig(): Promise<DashboardConfig> {
  const config = await request<Partial<DashboardConfig>>('GET', '/api/dashboard-config')
  return { ...DEFAULT_DASHBOARD_CONFIG, ...config }
}

/** Must match MAX_FRIENDLY_NAME_CHARS in server/src/clients.rs. */
export const MAX_FRIENDLY_NAME_LENGTH = 64

/** A blank name resets it to the client's hostname. */
export function renameClient(clientId: string, friendlyName: string): Promise<void> {
  return request<void>('PATCH', `/api/clients/${encodeURIComponent(clientId)}`, { friendly_name: friendlyName })
}

/** If the client is connected, the server drops it and the client forgets its identity. */
export function deleteClient(clientId: string): Promise<void> {
  return request<void>('DELETE', `/api/clients/${encodeURIComponent(clientId)}`)
}

/** Lends a client to the user named exactly `username`. The server's error says why it can't (no such user, already lent…). */
export function lendClient(clientId: string, username: string, pool: boolean): Promise<Loan> {
  return request<Loan>('POST', `/api/clients/${encodeURIComponent(clientId)}/loans`, { username, pool })
}

/** Whether the loan also takes the borrower's pooled and Auto replies, from their next placement. */
export function setLoanPool(clientId: string, grantId: string, pool: boolean): Promise<void> {
  return request<void>('PATCH', `/api/clients/${encodeURIComponent(clientId)}/loans/${encodeURIComponent(grantId)}`, {
    pool,
  })
}

/**
 * Revokes a loan (the owner or the admin) or gives it back (the borrower).
 * Replies it's already writing for the borrower finish; ones waiting for it fail.
 */
export function endLoan(clientId: string, grantId: string): Promise<void> {
  return request<void>('DELETE', `/api/clients/${encodeURIComponent(clientId)}/loans/${encodeURIComponent(grantId)}`)
}

/** Mints a new one-time pairing code, valid for `pairing_code_ttl_secs`. The client it enrolls is yours. */
export async function createPairingCode(): Promise<string> {
  const { code } = await request<{ code: string }>('POST', '/api/pairing-codes', {})
  return code
}

/** Throws an ApiError with status 404 if the server doesn't know the code. */
export function getPairingCodeStatus(code: string): Promise<PairingCodeStatus> {
  return request<PairingCodeStatus>('GET', `/api/pairing-codes/${encodeURIComponent(code)}/status`)
}

// ---- models on clients ----

export function getClientModels(clientId: string): Promise<ClientModels> {
  return request<ClientModels>('GET', `/api/clients/${encodeURIComponent(clientId)}/models`)
}

/**
 * Sends a pull of a Hugging Face file (at the revision the dialog listed) or
 * a test model. The server looks up the URL, SHA-256 and size itself.
 * Rejects with a 409 if the client is offline or already has it.
 */
export function installModel(clientId: string, what: InstallRequest): Promise<ModelCommand> {
  return request<ModelCommand>('POST', `/api/clients/${encodeURIComponent(clientId)}/models`, what)
}

/** The two test models, or [] when the server has them off. */
export function listTestModels(clientId: string, signal?: AbortSignal): Promise<TestModel[]> {
  return request<TestModel[]>('GET', `/api/test-models?client=${encodeURIComponent(clientId)}`, undefined, signal)
}

/** One page of GGUF repositories on Hugging Face, filtered for a client. */
export function searchHub(params: HubSearchParams, signal?: AbortSignal): Promise<HubSearchPage> {
  const query = new URLSearchParams({
    q: params.q,
    sort: params.sort,
    publishers: params.trustedOnly ? 'trusted' : 'all',
    fit: params.fit,
    client: params.clientId,
  })
  if (params.sizes.length > 0) query.set('size', params.sizes.join(','))
  if (params.cursor) query.set('cursor', params.cursor)
  return request<HubSearchPage>('GET', `/api/hub/models?${query.toString()}`, undefined, signal)
}

/** A repository's files, described for a client. */
export function getHubRepoFiles(repo: string, clientId: string, signal?: AbortSignal): Promise<HubRepoFiles> {
  const [owner, name] = repo.split('/')
  return request<HubRepoFiles>(
    'GET',
    `/api/hub/models/${encodeURIComponent(owner ?? '')}/${encodeURIComponent(name ?? '')}/files?client=${encodeURIComponent(clientId)}`,
    undefined,
    signal,
  )
}

export function deleteModel(clientId: string, modelId: string): Promise<ModelCommand> {
  return request<ModelCommand>(
    'DELETE',
    `/api/clients/${encodeURIComponent(clientId)}/models/${encodeURIComponent(modelId)}`,
  )
}

/** Chooses the llama.cpp variant models load with; "auto" lets the client choose from its hardware. */
export function selectRuntime(clientId: string, variant: string): Promise<ModelCommand> {
  return request<ModelCommand>('POST', `/api/clients/${encodeURIComponent(clientId)}/runtime`, { variant })
}

/** A model's settings; the client applies them the next time it loads the model. */
export function configureModel(clientId: string, modelId: string, settings: ModelSettings): Promise<ModelCommand> {
  return request<ModelCommand>(
    'PUT',
    `/api/clients/${encodeURIComponent(clientId)}/models/${encodeURIComponent(modelId)}/settings`,
    settings,
  )
}

/** Stops a download; the client keeps what it has, so installing again resumes. */
export function cancelModelCommand(clientId: string, commandId: string): Promise<ModelCommand> {
  return request<ModelCommand>(
    'POST',
    `/api/clients/${encodeURIComponent(clientId)}/model-commands/${encodeURIComponent(commandId)}/cancel`,
    {},
  )
}

// ---- chat ----

/** The model picker's three sections: Auto (with the priority list), models across your pool, and clients. */
export function listChatModels(): Promise<ChatModels> {
  return request<ChatModels>('GET', '/api/chat/models')
}

/** Your Auto priority list, most capable first. */
export function getModelPriority(): Promise<PriorityItem[]> {
  return request<PriorityItem[]>('GET', '/api/me/model-priority')
}

/** Saves the order and the on/off switches; answers with the list as saved. */
export function saveModelPriority(list: { model: string; enabled: boolean }[]): Promise<PriorityItem[]> {
  return request<PriorityItem[]>('PUT', '/api/me/model-priority', list)
}

/** Back to the default order, everything on. */
export function resetModelPriority(): Promise<PriorityItem[]> {
  return request<PriorityItem[]>('DELETE', '/api/me/model-priority')
}

export function listConversations(before?: string | null): Promise<ConversationPage> {
  const query = before ? `?before=${encodeURIComponent(before)}` : ''
  return request<ConversationPage>('GET', `/api/conversations${query}`)
}

export function getConversation(id: string): Promise<Conversation> {
  return request<Conversation>('GET', `/api/conversations/${encodeURIComponent(id)}`)
}

export function updateConversation(id: string, patch: { title?: string; active_leaf_id?: string }): Promise<void> {
  return request<void>('PATCH', `/api/conversations/${encodeURIComponent(id)}`, patch)
}

export function deleteConversation(id: string): Promise<void> {
  return request<void>('DELETE', `/api/conversations/${encodeURIComponent(id)}`)
}

/** Stop: the reply keeps its text so far. */
export function cancelMessage(id: string): Promise<ChatMessage> {
  return request<ChatMessage>('POST', `/api/messages/${encodeURIComponent(id)}/cancel`, {})
}

/**
 * Streams server-sent events from a reply, calling `onEvent` for each, and
 * resolves after `end`. Rejects with the server's error if it refused before
 * streaming, or if the stream breaks off. Aborting `signal` only stops
 * listening: the reply keeps generating on the server.
 */
async function streamReply(
  method: 'GET' | 'POST',
  path: string,
  body: unknown,
  onEvent: (event: ReplyEvent) => void,
  signal?: AbortSignal,
): Promise<void> {
  const res = await fetch(path, {
    method,
    headers: {
      Accept: 'text/event-stream',
      ...(body !== undefined && { 'Content-Type': 'application/json' }),
    },
    body: body === undefined ? undefined : JSON.stringify(body),
    credentials: 'same-origin',
    signal,
    cache: 'no-store',
  })
  if (!res.ok) throw await failure(res, method, path)
  if (!res.body) throw new Error('The reply had no body')

  // Blocks separated by a blank line, each with an `event:` and a `data:`
  // line. Lines starting with `:` are keep-alives. EventSource can't POST
  // (or be told not to reconnect), so this parses them by hand.
  const reader = res.body.pipeThrough(new TextDecoderStream()).getReader()
  let buffer = ''
  try {
    for (;;) {
      const { value, done } = await reader.read()
      if (done) throw new Error('The connection to the reply broke off')
      buffer += value.replace(/\r/g, '')
      let end: number
      while ((end = buffer.indexOf('\n\n')) !== -1) {
        const block = buffer.slice(0, end)
        buffer = buffer.slice(end + 2)
        let name = 'message'
        let data = ''
        for (const line of block.split('\n')) {
          if (line.startsWith('event:')) name = line.slice(6).trim()
          else if (line.startsWith('data:')) data += line.slice(5).trimStart()
        }
        if (!data) continue
        const event = { type: name, ...(JSON.parse(data) as object) } as ReplyEvent
        onEvent(event)
        if (event.type === 'end') return
      }
    }
  } finally {
    reader.cancel().catch(() => {})
  }
}

/** Sends a message (or, without `content`, regenerates the reply to `parent_id`) and streams the reply. */
export function sendMessage(
  conversationId: string,
  req: SendRequest,
  onEvent: (event: ReplyEvent) => void,
  signal?: AbortSignal,
): Promise<void> {
  return streamReply('POST', `/api/conversations/${encodeURIComponent(conversationId)}/messages`, req, onEvent, signal)
}

/** Reconnects to a reply: a snapshot, then what follows. */
export function streamMessage(id: string, onEvent: (event: ReplyEvent) => void, signal?: AbortSignal): Promise<void> {
  return streamReply('GET', `/api/messages/${encodeURIComponent(id)}/stream`, undefined, onEvent, signal)
}

/** Retries a failed or interrupted reply in place; `target` defaults to what it was sent to (a pooled reply retries pooled). */
export function retryMessage(
  id: string,
  target: Target | null,
  onEvent: (event: ReplyEvent) => void,
  signal?: AbortSignal,
): Promise<void> {
  return streamReply('POST', `/api/messages/${encodeURIComponent(id)}/retry`, target ? { target } : {}, onEvent, signal)
}

// ---- jobs: mirrors server/src/jobs/store.rs ----

export type AttemptOutcome = 'completed' | 'failed' | 'cancelled' | 'lost' | 'timed_out' | 'refused' | 'interrupted'

/** One attempt at a job. */
export interface JobAttempt {
  id: string
  number: number
  /** Null once that client has been deleted; the label keeps its name. */
  client_id: string | null
  client_label: string
  model: string
  assigned_at: string
  first_output_at: string | null
  ended_at: string | null
  /** Null while it's running. */
  outcome: AttemptOutcome | null
  error: string | null
}

/** A job as `GET /api/jobs` returns it: metadata only, never message text. */
export interface Job {
  id: string
  kind: 'chat_reply'
  status: MessageStatus
  owner: { user_id: string; username: string }
  target: { kind: TargetKind; client_id: string | null; client_label: string | null }
  /** Null for an Auto job: each attempt says which model it ran on. */
  model: string | null
  /** Attempts that reached a client, refusals not counted. */
  attempts: number
  max_attempts: number
  error: string | null
  created_at: string
  queued_at: string
  finished_at: string | null
  message_id: string | null
  conversation_id: string | null
  /** How long it waited the last time it was queued (so far, if it's still waiting). */
  queue_wait_ms: number | null
  /** How long its newest attempt ran (so far, if it's still running). */
  run_ms: number | null
  /** Every attempt, oldest first. */
  history: JobAttempt[]
}

/**
 * The user's jobs: `active` (queued, assigned or running; oldest in the
 * queue first) or `recent` (finished; newest first). `all` is for the
 * admin: everyone's.
 */
export async function listJobs(status: 'active' | 'recent', limit: number, all = false): Promise<Job[]> {
  const query = `?status=${status}&limit=${limit}${all ? '&all=1' : ''}`
  return (await request<{ jobs: Job[] }>('GET', `/api/jobs${query}`)).jobs
}

export function isActive(status: MessageStatus): boolean {
  return status === 'queued' || status === 'assigned' || status === 'running'
}

export function errorMessage(err: unknown): string {
  return err instanceof Error ? err.message : String(err)
}
