import ArrowDropDownIcon from '@mui/icons-material/ArrowDropDown'
import EditOutlinedIcon from '@mui/icons-material/EditOutlined'
import RefreshIcon from '@mui/icons-material/Refresh'
import Alert from '@mui/material/Alert'
import Box from '@mui/material/Box'
import Button from '@mui/material/Button'
import ButtonGroup from '@mui/material/ButtonGroup'
import CircularProgress from '@mui/material/CircularProgress'
import IconButton from '@mui/material/IconButton'
import Stack from '@mui/material/Stack'
import TextField from '@mui/material/TextField'
import Tooltip from '@mui/material/Tooltip'
import Typography from '@mui/material/Typography'
import { useLayoutEffect, useRef, useState, type KeyboardEvent } from 'react'
import { isActive } from '../../api'
import { modelName, type ChatMessage, type ModelChoices, type ModelOption, type RequeueNotice, type Target } from '../../types/chat'
import type { BranchStep } from '../../utils/tree'
import BranchSwitcher from './BranchSwitcher'
import ModelMenu from './ModelMenu'

/** Within this many px of the bottom counts as "at the bottom" for auto-scroll. */
const STICK_THRESHOLD_PX = 48

/** Shared with the composer so both line up in one centred column. */
export const CHAT_COLUMN_MAX_WIDTH = 768

export interface MessageActions {
  choices: ModelChoices
  /** The composer's choice: what Regenerate and Edit use unless another is picked. */
  model: ModelOption
  /** A reply is being generated: nothing else can start one. */
  busy: boolean
  onRetry: (reply: ChatMessage, target: Target | null) => void
  onRegenerate: (reply: ChatMessage, target: Target) => void
  onEdit: (message: ChatMessage, text: string, target: Target) => void
  onSwitch: (sibling: ChatMessage) => void
  /** Refreshes the model list before a menu opens. */
  onOpenModels: () => void
}

/**
 * The option this reply was sent with, if it's still available: Auto, the
 * model across the pool, or the client and model that answered.
 */
function optionFor(choices: ModelChoices, m: ChatMessage): ModelOption | null {
  const { options } = choices
  if (m.target_kind === 'auto') return options.find((o) => o.target.kind === 'auto') ?? null
  if (m.target_kind === 'pool') return options.find((o) => o.target.kind === 'pool' && o.target.model === m.model) ?? null
  return (
    options.find((o) => o.target.kind === 'client' && o.target.client_id === m.client_id && o.target.model === m.model) ??
    null
  )
}

function UserMessage({ step, actions }: { step: BranchStep; actions: MessageActions }) {
  const { message } = step
  const [draft, setDraft] = useState<string | null>(null)
  const canSave = draft !== null && draft.trim().length > 0 && !actions.busy

  const save = () => {
    if (!canSave) return
    actions.onEdit(message, draft.trim(), actions.model.target)
    setDraft(null)
  }
  const onKeyDown = (e: KeyboardEvent) => {
    if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
      e.preventDefault()
      save()
    } else if (e.key === 'Escape') {
      setDraft(null)
    }
  }

  if (draft !== null) {
    return (
      <Stack spacing={1} sx={{ alignItems: 'flex-end' }}>
        <TextField
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={onKeyDown}
          multiline
          fullWidth
          maxRows={15}
          // Only shown after the user clicked Edit.
          // oxlint-disable-next-line jsx-a11y/no-autofocus
          autoFocus
          slotProps={{ htmlInput: { 'aria-label': 'Edit message' } }}
        />
        <Stack direction="row" spacing={1}>
          <Button onClick={() => setDraft(null)}>Cancel</Button>
          <Tooltip title={actions.busy ? 'Wait for the reply in progress' : ''}>
            <span>
              <Button variant="contained" onClick={save} disabled={!canSave}>
                Send
              </Button>
            </span>
          </Tooltip>
        </Stack>
      </Stack>
    )
  }

  return (
    <Stack sx={{ alignItems: 'flex-end', '&:hover .message-actions': { opacity: 1 } }}>
      <Box
        sx={{
          maxWidth: '80%',
          whiteSpace: 'pre-wrap',
          overflowWrap: 'anywhere',
          bgcolor: 'action.selected',
          borderRadius: 3,
          px: 2,
          py: 1,
        }}
      >
        <Typography component="div">{message.content}</Typography>
      </Box>
      <Stack
        direction="row"
        className="message-actions"
        sx={{ alignItems: 'center', mt: 0.25, opacity: { xs: 1, md: step.siblings.length > 1 ? 1 : 0 } }}
      >
        <BranchSwitcher position={step.position} siblings={step.siblings} onSwitch={actions.onSwitch} />
        <Tooltip title="Edit">
          <IconButton size="small" aria-label="Edit message" onClick={() => setDraft(message.content)}>
            <EditOutlinedIcon fontSize="small" />
          </IconButton>
        </Tooltip>
      </Stack>
    </Stack>
  )
}

function StatusNote({ message }: { message: ChatMessage }) {
  switch (message.status) {
    case 'failed':
      return (
        <Typography variant="body2" color="error">
          {message.error ?? 'The reply failed.'}
        </Typography>
      )
    case 'orphaned':
      return (
        <Typography variant="body2" color="warning.main">
          {/* "Interrupted by a server restart", or "Interrupted. The client disconnected…" */}
          {message.error?.startsWith('Interrupted')
            ? `${message.error}.`
            : `Interrupted.${message.error ? ` ${message.error}` : ''}`}
        </Typography>
      )
    case 'cancelled':
      return (
        <Typography variant="body2" color="text.secondary">
          Stopped.
        </Typography>
      )
    default:
      return null
  }
}

/** What a queued reply is waiting for, from the scheduler's view of the queue. */
function queueText(message: ChatMessage): string {
  const queue = message.queue
  // Not looked at yet: with a free client it's assigned in a moment.
  if (!queue) return 'Starting…'
  const label = queue.client_label
  if (queue.waiting_for === 'a_client') {
    return label ? `Waiting for ${label} to reconnect…` : 'Waiting for a client to connect…'
  }
  const ahead = queue.position > 1 ? ` (${queue.position - 1} ahead)` : ''
  return label ? `Waiting for ${label} to be free${ahead}…` : `Waiting for a free client${ahead}…`
}

/** What a reply without text yet is doing. */
function waitingText(message: ChatMessage): string {
  if (message.status === 'queued') return queueText(message)
  if (message.stage === 'loading_model') return 'Loading model…'
  return `Waiting for ${message.client_label ?? 'the client'}…`
}

/** "{client} disconnected. Retrying on another client (attempt 2 of 3)…" */
function requeueText(notice: RequeueNotice, message: ChatMessage): string {
  const who = notice.previous_client_label ?? 'The client'
  const what = {
    lost: `${who} disconnected.`,
    timed_out: `${who} went quiet.`,
    refused: `${who} was busy.`,
    interrupted: 'The server restarted.',
  }[notice.reason]
  // A directed reply waits for the same client; a pooled one goes elsewhere.
  const where = !message.queue ? '' : message.queue.client_label ? ' when it\'s free' : ' on another client'
  return `${what} Retrying${where} (attempt ${notice.attempt} of ${notice.max_attempts})…`
}

/** "51.2 tokens/s", and the details for a tooltip, where the client reported them. */
function speedText(message: ChatMessage): { short: string; detail: string } | null {
  const usage = message.meta?.usage
  if (!usage || usage.tokens_per_second === null || usage.tokens_per_second === undefined) return null
  const run = usage.run
  const where = !run
    ? null
    : run.device && run.gpu_layers
      ? `${run.gpu_layers.offloaded}/${run.gpu_layers.total} layers on ${run.device} (${run.variant})`
      : `CPU only (${run.variant})`
  const prompt =
    usage.prompt_tokens_per_second !== null && usage.prompt_tokens_per_second !== undefined
      ? `, prompt ${usage.prompt_tokens_per_second.toFixed(0)} tokens/s`
      : ''
  return {
    short: `${usage.tokens_per_second.toFixed(1)} tokens/s`,
    detail: `${usage.completion_tokens} tokens generated, ${usage.prompt_tokens} in the prompt${prompt}${where ? `. ${where}` : ''}`,
  }
}

function AssistantMessage({ step, actions }: { step: BranchStep; actions: MessageActions }) {
  const { message } = step
  const [menu, setMenu] = useState<{ anchor: HTMLElement; kind: 'retry' | 'regenerate' } | null>(null)
  const active = isActive(message.status)
  const retryable = message.status === 'failed' || message.status === 'orphaned'
  // The display name while the picker knows the model; the stored id otherwise.
  const name = message.model ? modelName(actions.choices, message.model) : null
  // "Auto → Qwen2.5 7B · gaming-pc": a reply that ran under Auto says so.
  const model = message.target_kind === 'auto' ? (name ? `Auto → ${name}` : 'Auto') : name
  const answeredBy = [model, message.client_label].filter(Boolean).join(' · ')
  const speed = speedText(message)
  const openMenu = (anchor: HTMLElement, kind: 'retry' | 'regenerate') => {
    actions.onOpenModels()
    setMenu({ anchor, kind })
  }

  return (
    <Stack sx={{ alignItems: 'flex-start', '&:hover .message-actions': { opacity: 1 } }}>
      <Box sx={{ maxWidth: '100%', whiteSpace: 'pre-wrap', overflowWrap: 'anywhere' }}>
        {active && message.requeue && (
          <Typography variant="body2" color="warning.main" sx={{ mb: 0.5 }}>
            {requeueText(message.requeue, message)}
          </Typography>
        )}
        {message.content && <Typography component="div">{message.content}</Typography>}
        {active && !message.content && (
          <Stack direction="row" spacing={1} sx={{ alignItems: 'center' }}>
            <CircularProgress size={16} aria-label="Waiting for the reply" />
            <Typography variant="body2" color="text.secondary">
              {waitingText(message)}
            </Typography>
          </Stack>
        )}
        <StatusNote message={message} />
      </Box>

      {retryable && (
        <ButtonGroup size="small" variant="outlined" sx={{ mt: 1 }} disabled={actions.busy}>
          <Button startIcon={<RefreshIcon />} onClick={() => actions.onRetry(message, null)}>
            Retry
          </Button>
          <Button
            aria-label="Retry with another model"
            aria-haspopup="menu"
            onClick={(e) => openMenu(e.currentTarget, 'retry')}
          >
            <ArrowDropDownIcon fontSize="small" />
          </Button>
        </ButtonGroup>
      )}

      <Stack
        direction="row"
        className="message-actions"
        sx={{
          alignItems: 'center',
          mt: 0.25,
          minHeight: 30,
          opacity: { xs: 1, md: active || step.siblings.length > 1 ? 1 : 0.6 },
        }}
      >
        <BranchSwitcher position={step.position} siblings={step.siblings} onSwitch={actions.onSwitch} />
        {!active && message.parent_id && (
          <Tooltip title={actions.busy ? 'Wait for the reply in progress' : 'Regenerate'}>
            <span>
              <IconButton
                size="small"
                aria-label="Regenerate"
                aria-haspopup="menu"
                disabled={actions.busy}
                onClick={(e) => openMenu(e.currentTarget, 'regenerate')}
              >
                <RefreshIcon fontSize="small" />
              </IconButton>
            </span>
          </Tooltip>
        )}
        {answeredBy && (
          <Typography variant="caption" color="text.secondary" sx={{ ml: 0.5 }}>
            {answeredBy}
            {message.attempts > 1 ? ` · ${active ? 'attempt' : 'answered on attempt'} ${message.attempts}` : ''}
          </Typography>
        )}
        {speed && (
          <Tooltip title={speed.detail}>
            <Typography variant="caption" color="text.secondary" sx={{ ml: 0.5 }}>
              {answeredBy ? '· ' : ''}
              {speed.short}
            </Typography>
          </Tooltip>
        )}
      </Stack>

      <ModelMenu
        anchor={menu?.anchor ?? null}
        onClose={() => setMenu(null)}
        choices={actions.choices}
        heading={menu?.kind === 'retry' ? 'Retry with' : 'Regenerate with'}
        selectedId={menu?.kind === 'retry' ? (optionFor(actions.choices, message)?.id ?? null) : actions.model.id}
        onPick={(m) => {
          if (menu?.kind === 'retry') actions.onRetry(message, m.target)
          else actions.onRegenerate(message, m.target)
        }}
      />
    </Stack>
  )
}

interface Props extends MessageActions {
  steps: BranchStep[]
  loading?: boolean
  loadError?: string | null
}

/**
 * The branch on screen. Follows new content to the bottom only while the
 * user is already there, so scrolling up to read isn't yanked away by a
 * streaming reply. Remount it (via `key`) per conversation to start each
 * one scrolled to the bottom.
 */
export default function MessageList({ steps, loading = false, loadError = null, ...actions }: Props) {
  const scrollRef = useRef<HTMLDivElement>(null)
  const atBottom = useRef(true)

  const last = steps[steps.length - 1]?.message
  useLayoutEffect(() => {
    const el = scrollRef.current
    // Your own new message always brings you back down to it.
    if (el && (atBottom.current || last?.role === 'user' || last?.id.startsWith('tmp-'))) {
      el.scrollTop = el.scrollHeight
    }
  }, [steps, last?.role, last?.id, last?.content])

  const handleScroll = () => {
    const el = scrollRef.current
    if (el) atBottom.current = el.scrollHeight - el.scrollTop - el.clientHeight < STICK_THRESHOLD_PX
  }

  let body
  if (loadError) {
    body = (
      <Box sx={{ maxWidth: CHAT_COLUMN_MAX_WIDTH, mx: 'auto', p: 2 }}>
        <Alert severity="error">Couldn't load this chat: {loadError}</Alert>
      </Box>
    )
  } else if (loading) {
    body = (
      <Box sx={{ height: '100%', display: 'flex', alignItems: 'center', justifyContent: 'center' }}>
        <CircularProgress aria-label="Loading chat" />
      </Box>
    )
  } else if (steps.length === 0) {
    body = (
      <Box sx={{ height: '100%', display: 'flex', alignItems: 'center', justifyContent: 'center', px: 2 }}>
        <Typography variant="h5" color="text.secondary">
          What can I help with?
        </Typography>
      </Box>
    )
  } else {
    body = (
      <Stack spacing={2.5} sx={{ maxWidth: CHAT_COLUMN_MAX_WIDTH, mx: 'auto', px: 2, py: 3 }}>
        {steps.map((step) =>
          step.message.role === 'user' ? (
            <UserMessage key={step.message.id} step={step} actions={actions} />
          ) : (
            <AssistantMessage key={step.message.id} step={step} actions={actions} />
          ),
        )}
      </Stack>
    )
  }

  return (
    <Box ref={scrollRef} onScroll={handleScroll} sx={{ flex: 1, minHeight: 0, overflowY: 'auto' }}>
      {body}
    </Box>
  )
}
