import Alert from '@mui/material/Alert'
import Box from '@mui/material/Box'
import LinearProgress from '@mui/material/LinearProgress'
import MenuItem from '@mui/material/MenuItem'
import Stack from '@mui/material/Stack'
import TextField from '@mui/material/TextField'
import Typography from '@mui/material/Typography'
import { useState } from 'react'
import {
  errorMessage,
  isCommandActive,
  selectRuntime,
  type ClientModels as Detail,
  type ModelCommand,
  type RuntimeInfo,
} from '../../api'
import { formatBytes } from '../../utils/format'
import { hasEngine, percent, variantLabel } from './runtime'

const RUNTIME_LABEL = {
  ready: 'ready',
  downloading: 'downloading…',
  absent: 'downloaded with the first model',
  failed: "doesn't work here",
} as const

function failureText(c: ModelCommand): string {
  const what = `Switching the engine (${c.model_name})`
  if (c.state === 'unsupported') return `${what}: this client is too old for that; update it first.`
  return `${what}: ${c.error ?? 'failed'}`
}

interface Props {
  clientId: string
  detail: Detail
  refresh: () => Promise<void>
}

/**
 * The expanded card's Engine section: which llama.cpp build (CPU, CUDA 12,
 * CUDA 13, Vulkan, or automatic) the client loads every one of its models with.
 * The choice belongs to the client; switching it unloads whatever is loaded.
 */
export default function ClientEngine({ clientId, detail, refresh }: Props) {
  const [actionError, setActionError] = useState<string | null>(null)
  const [dismissed, setDismissed] = useState<string | null>(null)

  const llama = detail.runtimes.filter((r) => r.backend === 'llama_cpp')
  // Older clients report one runtime and no `selected`.
  const runtime: RuntimeInfo | undefined = llama.find((r) => r.selected) ?? (llama.length === 1 ? llama[0] : undefined)
  const multiVariant = llama.some((r) => r.selected !== undefined)
  const failedRuntimes = llama.filter((r) => r.state === 'failed')
  const engineCommands = detail.commands.filter((c) => c.kind === 'select_runtime')
  const running = engineCommands.find((c) => isCommandActive(c.state)) ?? null
  // Commands are newest first: only the latest switch's failure is news.
  const latest = engineCommands[0]
  const showFailure =
    latest &&
    !isCommandActive(latest.state) &&
    (latest.state === 'failed' || latest.state === 'unsupported') &&
    latest.command_id !== dismissed
      ? latest
      : null
  const selectorValue = runtime?.automatic !== false ? 'auto' : runtime.variant

  const choose = async (variant: string) => {
    setActionError(null)
    try {
      await selectRuntime(clientId, variant)
    } catch (err) {
      setActionError(errorMessage(err))
    }
    await refresh()
  }

  // Nothing to show until a connected client reports its engines (see `hasEngine`).
  if (!hasEngine(detail)) return null

  return (
    <Stack spacing={1}>
      <Stack direction="row" spacing={2} sx={{ alignItems: 'center', justifyContent: 'space-between' }}>
        <Typography variant="subtitle2">Engine</Typography>
        {detail.can_manage && multiVariant && (
          <TextField
            select
            size="small"
            variant="standard"
            value={selectorValue}
            disabled={!detail.connected || running !== null}
            onChange={(e) => void choose(e.target.value)}
            slotProps={{ htmlInput: { 'aria-label': 'Inference engine for this client' } }}
            sx={{ minWidth: '7rem', '& .MuiInputBase-input': { fontSize: '0.875rem' } }}
          >
            <MenuItem value="auto">Auto</MenuItem>
            {llama.map((r) => (
              <MenuItem key={r.variant} value={r.variant}>
                {variantLabel(r.variant)}
                {r.state === 'failed' ? ' (failed)' : ''}
              </MenuItem>
            ))}
          </TextField>
        )}
      </Stack>

      {runtime && (
        <Typography variant="caption" color="text.secondary" sx={{ overflowWrap: 'anywhere' }}>
          llama.cpp {runtime.version} ({variantLabel(runtime.variant)}
          {multiVariant && runtime.automatic ? ', automatic' : ''}): {RUNTIME_LABEL[runtime.state]}
          {runtime.devices && runtime.devices.length > 0 ? ` · ${runtime.devices.join(', ')}` : ''}
          {multiVariant ? '. Every model on this client loads with it.' : ''}
        </Typography>
      )}

      {running && (
        <Box>
          <LinearProgress
            variant={percent(running.progress) === undefined ? 'indeterminate' : 'determinate'}
            value={percent(running.progress)}
            aria-label={`Switching to ${running.model_name}`}
          />
          <Typography variant="caption" color="text.secondary">
            {running.model_name}:{' '}
            {running.progress
              ? `${formatBytes(running.progress.done_bytes)} of ${formatBytes(running.progress.total_bytes)}`
              : 'checking…'}
          </Typography>
        </Box>
      )}

      {failedRuntimes.map((r) => (
        <Typography
          key={r.variant}
          variant="caption"
          color="text.secondary"
          component="div"
          title={r.error ?? undefined}
          sx={{ overflowWrap: 'anywhere' }}
        >
          {variantLabel(r.variant)} didn&apos;t work here: {(r.error ?? 'unknown reason').split('\n')[0]}
        </Typography>
      ))}

      {(actionError ?? showFailure) && (
        <Alert
          severity="warning"
          onClose={() => {
            setActionError(null)
            if (showFailure) setDismissed(showFailure.command_id)
          }}
        >
          {actionError ?? (showFailure ? failureText(showFailure) : '')}
        </Alert>
      )}
    </Stack>
  )
}
