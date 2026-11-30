import DeleteOutlinedIcon from '@mui/icons-material/DeleteOutlined'
import DownloadIcon from '@mui/icons-material/Download'
import Alert from '@mui/material/Alert'
import Box from '@mui/material/Box'
import Button from '@mui/material/Button'
import IconButton from '@mui/material/IconButton'
import LinearProgress from '@mui/material/LinearProgress'
import Link from '@mui/material/Link'
import Menu from '@mui/material/Menu'
import MenuItem from '@mui/material/MenuItem'
import Stack from '@mui/material/Stack'
import Tooltip from '@mui/material/Tooltip'
import Typography from '@mui/material/Typography'
import { useState } from 'react'
import {
  cancelModelCommand,
  configureModel,
  deleteModel,
  errorMessage,
  isCommandActive,
  type ClientModel,
  type ClientModels as Detail,
  type GpuLayers,
  type HardwareSpecs,
  type ModelCommand,
  type ModelMeta,
  type ModelSettings,
  type ModelSource,
  type Progress,
} from '../../api'
import type { ModelState, RunInfo } from '../../types/chat'
import { formatBytes, formatModelDetails } from '../../utils/format'
import ConfirmationModal from '../common/ConfirmationModal'
import InstallModelDialog from '../models/InstallModelDialog'
import TextPromptModal from '../common/TextPromptModal'
import { percent, variantLabel } from './runtime'

const STATE_LABEL: Record<ModelState, string> = {
  loaded: 'Loaded',
  loading: 'Loading…',
  available: 'Available',
  downloading: 'Downloading',
  failed: 'Failed',
}

/** "29/29 layers on NVIDIA GeForce RTX 3070", or "CPU only". */
function offloadText(run: RunInfo): string {
  if (run.gpu_layers && run.device) {
    return `${run.gpu_layers.offloaded}/${run.gpu_layers.total} layers on ${run.device}`
  }
  if (run.gpu_layers && run.gpu_layers.offloaded > 0) {
    return `${run.gpu_layers.offloaded}/${run.gpu_layers.total} layers on the GPU`
  }
  return 'CPU only'
}

/** Where it runs plus the engine that loaded it: "29/29 layers on … · CUDA 12". */
function runText(run: RunInfo): string {
  return run.variant === 'cpu' ? offloadText(run) : `${offloadText(run)} · ${variantLabel(run.variant)}`
}

function gpuLayersLabel(layers: GpuLayers): string {
  if (layers === 'auto') return 'GPU layers: auto'
  if (layers === 'off') return 'GPU layers: none'
  if (layers === 'all') return 'GPU layers: all'
  return `GPU layers: ${layers}`
}

/** What a failed or unsupported command was trying to do, for its alert. */
function failureText(c: ModelCommand): string {
  const what =
    c.kind === 'delete'
      ? `Deleting ${c.model_name}`
      : c.kind === 'configure'
        ? `Changing ${c.model_name}'s settings`
        : `Installing ${c.model_name}`
  if (c.state === 'unsupported') return `${what}: this client is too old for that; update it first.`
  return `${what}: ${c.error ?? 'failed'}`
}

/** A row: a model on the client, or one a pull is starting to fetch. */
interface Row {
  id: string
  name: string
  state: ModelState
  size: number | null
  error: string | null
  builtIn: boolean
  /** The running pull for it, if any. */
  pull: ModelCommand | null
  /** Missing from older clients. */
  settings: ModelSettings | null
  run: RunInfo | null
  meta: ModelMeta | null
  /** Where it came from, when the server knows. */
  source: ModelSource | null
}

function rows(detail: Detail): Row[] {
  const pulls = detail.commands.filter((c) => c.kind === 'pull' && isCommandActive(c.state))
  const pullFor = (id: string) => pulls.find((c) => c.model_id === id) ?? null
  const list: Row[] = detail.models.map((m: ClientModel) => ({
    id: m.id,
    name: m.display_name,
    state: m.state,
    size: m.backend === 'echo' ? null : m.size_bytes,
    error: m.error,
    builtIn: m.backend === 'echo',
    pull: pullFor(m.id),
    settings: m.settings ?? null,
    run: m.run ?? null,
    meta: m.meta,
    source: m.source ?? null,
  }))
  // Sent, but not in the client's inventory yet.
  for (const p of pulls) {
    if (!list.some((r) => r.id === p.model_id)) {
      list.push({
        id: p.model_id,
        name: p.model_name,
        state: 'downloading',
        size: p.progress?.total_bytes ?? null,
        error: null,
        builtIn: false,
        pull: p,
        settings: null,
        run: null,
        meta: null,
        source: null,
      })
    }
  }
  return list
}

function progressText(p: Progress | null): string {
  if (!p) return 'Starting…'
  const what = p.phase === 'runtime' ? 'llama.cpp first: ' : ''
  return `${what}${formatBytes(p.done_bytes)} of ${formatBytes(p.total_bytes)}`
}

interface Props {
  clientId: string
  clientName: string
  detail: Detail
  refresh: () => Promise<void>
  /** The card's hardware report, for the Install dialog's fit labels. */
  specs: HardwareSpecs | null
  testModelsEnabled: boolean
  trustedAuthors: string[]
}

/**
 * The expanded card's Models section: this client's models, what's
 * downloading, and *Install*, which browses Hugging Face. Which engine they
 * run on is the client's, in ClientEngine.
 */
export default function ClientModels({
  clientId,
  clientName,
  detail,
  refresh,
  specs,
  testModelsEnabled,
  trustedAuthors,
}: Props) {
  const [actionError, setActionError] = useState<string | null>(null)
  const [installOpen, setInstallOpen] = useState(false)
  const [toDelete, setToDelete] = useState<Row | null>(null)
  const [deleteOpen, setDeleteOpen] = useState(false)
  const [dismissed, setDismissed] = useState<string | null>(null)
  const [layersFor, setLayersFor] = useState<Row | null>(null)
  const [settingsMenu, setSettingsMenu] = useState<{ anchor: HTMLElement; row: Row } | null>(null)

  const canManage = detail.can_manage

  const act = async (action: () => Promise<unknown>) => {
    setActionError(null)
    try {
      await action()
    } catch (err) {
      setActionError(errorMessage(err))
    }
    await refresh()
  }

  const list = rows(detail)
  const configure = (row: Row, gpu_layers: GpuLayers) =>
    act(() => configureModel(clientId, row.id, { context_length: row.settings?.context_length ?? null, gpu_layers }))
  // The newest model command, if it failed: why an install didn't happen, e.g. "offline".
  // Engine switches report in ClientEngine.
  const lastFailure = detail.commands.find((c) => c.kind !== 'select_runtime' && !isCommandActive(c.state))
  const failedRowSaysWhy = (id: string) => list.some((r) => r.id === id && r.state === 'failed' && r.error)
  const showFailure =
    lastFailure &&
    (lastFailure.state === 'failed' || lastFailure.state === 'unsupported') &&
    lastFailure.command_id !== dismissed &&
    !failedRowSaysWhy(lastFailure.model_id)
      ? lastFailure
      : null

  return (
    <Stack spacing={1}>
      <Stack direction="row" sx={{ alignItems: 'center', justifyContent: 'space-between' }}>
        <Typography variant="subtitle2">Models</Typography>
        {canManage && (
          <Button
            size="small"
            startIcon={<DownloadIcon />}
            disabled={!detail.connected}
            onClick={() => setInstallOpen(true)}
            aria-haspopup="dialog"
          >
            Install
          </Button>
        )}
      </Stack>

      {!detail.connected && (
        <Typography variant="body2" color="text.secondary">
          Disconnected. Its models show when it connects.
        </Typography>
      )}
      {detail.connected && list.length === 0 && (
        <Stack direction="row" spacing={1} sx={{ alignItems: 'center', flexWrap: 'wrap' }}>
          <Typography variant="body2" color="text.secondary">
            No models on this client yet. Install one from Hugging Face
          </Typography>
          {canManage && (
            <Button size="small" startIcon={<DownloadIcon />} onClick={() => setInstallOpen(true)}>
              Install
            </Button>
          )}
        </Stack>
      )}

      {list.map((row) => (
        <Box key={row.id}>
          <Stack direction="row" spacing={1} sx={{ alignItems: 'center' }}>
            <Typography variant="body2" sx={{ flex: 1, minWidth: 0, overflowWrap: 'anywhere' }} title={row.id}>
              {row.name}
            </Typography>
            {row.size !== null && (
              <Typography variant="body2" color="text.secondary" sx={{ flexShrink: 0 }}>
                {formatBytes(row.size)}
              </Typography>
            )}
            <Typography
              variant="body2"
              color={row.state === 'failed' ? 'error' : row.state === 'loaded' ? 'success.main' : 'text.secondary'}
              sx={{ flexShrink: 0, minWidth: '5.5rem', textAlign: 'right' }}
            >
              {row.builtIn ? 'Built in' : STATE_LABEL[row.state]}
            </Typography>
            {canManage && !row.builtIn && (
              <Tooltip title={row.pull ? 'Stop the download first' : 'Delete from this client'}>
                <span>
                  <IconButton
                    size="small"
                    aria-label={`Delete ${row.name}`}
                    disabled={row.pull !== null || !detail.connected}
                    onClick={() => {
                      setToDelete(row)
                      setDeleteOpen(true)
                    }}
                  >
                    <DeleteOutlinedIcon fontSize="small" />
                  </IconButton>
                </span>
              </Tooltip>
            )}
          </Stack>
          {!row.builtIn && (row.meta || row.source) && (
            <Typography variant="caption" color="text.secondary" component="div" sx={{ overflowWrap: 'anywhere' }}>
              {row.meta ? formatModelDetails(row.meta, row.size) : null}
              {row.meta && row.source ? ' · ' : null}
              {row.source && (
                <Link
                  href={`https://huggingface.co/${row.source.repo}`}
                  target="_blank"
                  rel="noopener noreferrer"
                  color="inherit"
                >
                  {row.source.repo}
                </Link>
              )}
            </Typography>
          )}
          {row.state === 'downloading' && (
            <Stack direction="row" spacing={1} sx={{ alignItems: 'center', mt: 0.5 }}>
              <Box sx={{ flex: 1 }}>
                <LinearProgress
                  variant={percent(row.pull?.progress ?? null) === undefined ? 'indeterminate' : 'determinate'}
                  value={percent(row.pull?.progress ?? null)}
                  aria-label={`Downloading ${row.name}`}
                />
                <Typography variant="caption" color="text.secondary">
                  {row.pull ? progressText(row.pull.progress) : 'Downloading'}
                </Typography>
              </Box>
              {canManage && row.pull && (
                <Button
                  size="small"
                  color="inherit"
                  onClick={() => {
                    const pull = row.pull
                    if (pull) void act(() => cancelModelCommand(clientId, pull.command_id))
                  }}
                >
                  Cancel
                </Button>
              )}
            </Stack>
          )}
          {!row.builtIn && row.state !== 'downloading' && row.state !== 'failed' && (row.settings || row.run) && (
            <Stack direction="row" spacing={1} sx={{ alignItems: 'center', flexWrap: 'wrap' }}>
              {row.state === 'loaded' && row.run && (
                <Typography variant="caption" color="text.secondary">
                  {runText(row.run)}
                </Typography>
              )}
              {row.settings &&
                (canManage ? (
                  <Button
                    size="small"
                    color="inherit"
                    sx={{ py: 0, minWidth: 0, textTransform: 'none', fontSize: '0.75rem', color: 'text.secondary' }}
                    disabled={!detail.connected}
                    aria-haspopup="menu"
                    aria-label={`GPU offload for ${row.name}`}
                    onClick={(e) => setSettingsMenu({ anchor: e.currentTarget, row })}
                  >
                    {gpuLayersLabel(row.settings.gpu_layers)}
                  </Button>
                ) : (
                  <Typography variant="caption" color="text.secondary">
                    {gpuLayersLabel(row.settings.gpu_layers)}
                  </Typography>
                ))}
            </Stack>
          )}
          {row.state === 'failed' && row.error && (
            <Typography variant="caption" color="error" component="div" sx={{ whiteSpace: 'pre-wrap' }}>
              {row.error}
            </Typography>
          )}
        </Box>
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

      {detail.storage && (
        <Typography variant="caption" color="text.secondary">
          Models use {formatBytes(detail.storage.models_bytes)}, {formatBytes(detail.storage.free_bytes)} free
        </Typography>
      )}

      <Menu anchorEl={settingsMenu?.anchor ?? null} open={settingsMenu !== null} onClose={() => setSettingsMenu(null)}>
        {(
          [
            ['auto', 'Auto (fit in free VRAM)'],
            ['all', 'All layers on the GPU'],
            ['off', 'None (run on the CPU)'],
          ] as const
        ).map(([value, label]) => (
          <MenuItem
            key={value}
            selected={settingsMenu?.row.settings?.gpu_layers === value}
            onClick={() => {
              const row = settingsMenu?.row
              setSettingsMenu(null)
              if (row) void configure(row, value)
            }}
          >
            {label}
          </MenuItem>
        ))}
        <MenuItem
          selected={typeof settingsMenu?.row.settings?.gpu_layers === 'number'}
          onClick={() => {
            setLayersFor(settingsMenu?.row ?? null)
            setSettingsMenu(null)
          }}
        >
          A number of layers…
        </MenuItem>
      </Menu>
      <TextPromptModal
        open={layersFor !== null}
        title={`GPU layers for ${layersFor?.name ?? 'the model'}`}
        label="Layers on the GPU (0 to 10000)"
        initialValue={typeof layersFor?.settings?.gpu_layers === 'number' ? String(layersFor.settings.gpu_layers) : ''}
        maxLength={5}
        onConfirm={async (value) => {
          const n = Number(value.trim())
          if (!Number.isInteger(n) || n < 0 || n > 10000) throw new Error('Enter a whole number from 0 to 10000.')
          if (!layersFor) return
          await configureModel(clientId, layersFor.id, {
            context_length: layersFor.settings?.context_length ?? null,
            gpu_layers: n,
          })
          await refresh()
        }}
        onClose={() => setLayersFor(null)}
      />

      {installOpen && (
        <InstallModelDialog
          open={installOpen}
          onClose={() => setInstallOpen(false)}
          clientId={clientId}
          clientName={clientName}
          detail={detail}
          refresh={refresh}
          specs={specs}
          testModelsEnabled={testModelsEnabled}
          trustedAuthors={trustedAuthors}
        />
      )}

      <ConfirmationModal
        open={deleteOpen}
        title={`Delete ${toDelete?.name ?? 'model'}?`}
        message={`It's removed from ${clientName}'s disk (unloaded first if it's in use). Installing it again downloads it again.`}
        confirmLabel="Delete"
        confirmColor="error"
        onConfirm={async () => {
          if (!toDelete) return
          await deleteModel(clientId, toDelete.id)
          await refresh()
        }}
        onClose={() => setDeleteOpen(false)}
      />
    </Stack>
  )
}
