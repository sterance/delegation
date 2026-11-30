import ArrowBackIcon from '@mui/icons-material/ArrowBack'
import CloseIcon from '@mui/icons-material/Close'
import ExpandMoreIcon from '@mui/icons-material/ExpandMore'
import FavoriteBorderIcon from '@mui/icons-material/FavoriteBorder'
import FileDownloadOutlinedIcon from '@mui/icons-material/FileDownloadOutlined'
import OpenInNewIcon from '@mui/icons-material/OpenInNew'
import SearchIcon from '@mui/icons-material/Search'
import StarIcon from '@mui/icons-material/Star'
import Accordion from '@mui/material/Accordion'
import AccordionDetails from '@mui/material/AccordionDetails'
import AccordionSummary from '@mui/material/AccordionSummary'
import Alert from '@mui/material/Alert'
import Box from '@mui/material/Box'
import Button from '@mui/material/Button'
import Checkbox from '@mui/material/Checkbox'
import Chip from '@mui/material/Chip'
import Dialog from '@mui/material/Dialog'
import DialogContent from '@mui/material/DialogContent'
import DialogTitle from '@mui/material/DialogTitle'
import Divider from '@mui/material/Divider'
import FormControlLabel from '@mui/material/FormControlLabel'
import IconButton from '@mui/material/IconButton'
import InputAdornment from '@mui/material/InputAdornment'
import LinearProgress from '@mui/material/LinearProgress'
import Link from '@mui/material/Link'
import List from '@mui/material/List'
import ListItemButton from '@mui/material/ListItemButton'
import MenuItem from '@mui/material/MenuItem'
import Stack from '@mui/material/Stack'
import { useTheme } from '@mui/material/styles'
import TextField from '@mui/material/TextField'
import Tooltip from '@mui/material/Tooltip'
import Typography from '@mui/material/Typography'
import useMediaQuery from '@mui/material/useMediaQuery'
import { useEffect, useMemo, useRef, useState } from 'react'
import {
  ApiError,
  errorMessage,
  getHubRepoFiles,
  installModel,
  listTestModels,
  searchHub,
  type ClientModels,
  type Fit,
  type HardwareSpecs,
  type HubFile,
  type HubFitFilter,
  type HubRepo,
  type HubRepoFiles,
  type HubSizeBucket,
  type HubSort,
  type InstallRequest,
  type TestModel,
} from '../../api'
import {
  formatCompact,
  formatContext,
  formatGib,
  formatMemoryBytes,
  formatModelDetails,
  formatRelative,
  formatVramBytes,
  shortGpuModel,
} from '../../utils/format'
import { variantLabel } from '../clients/runtime'
import ConfirmationModal from '../common/ConfirmationModal'
import FitChip, { EstimatedFitChip } from './FitChip'
import { installState } from './installState'

const SORTS: [HubSort, string][] = [
  ['downloads', 'Most downloaded'],
  ['trending', 'Trending'],
  ['likes', 'Most liked'],
  ['updated', 'Recently updated'],
  ['created', 'Newest'],
]

const SIZES: [HubSizeBucket, string][] = [
  ['lt3', '<3B'],
  ['3-9', '3–9B'],
  ['9-20', '9–20B'],
  ['20-40', '20–40B'],
  ['gt40', '40B+'],
]

const FITS: [HubFitFilter, string][] = [
  ['any', 'Any'],
  ['gpu', 'Fits on GPU'],
  ['runs', 'Runs on this client'],
]

const STORAGE_KEY = 'delegation.installDialog.v1'

/** What the dialog remembers for the session. */
interface Saved {
  q: string
  sort: HubSort
  sizes: HubSizeBucket[]
  trustedOnly: boolean
  fit: HubFitFilter
}

const DEFAULTS: Saved = { q: '', sort: 'downloads', sizes: [], trustedOnly: true, fit: 'runs' }

function loadSaved(): Saved {
  try {
    const raw = sessionStorage.getItem(STORAGE_KEY)
    if (!raw) return DEFAULTS
    const parsed = JSON.parse(raw) as Partial<Saved>
    return {
      q: typeof parsed.q === 'string' ? parsed.q.slice(0, 100) : DEFAULTS.q,
      sort: SORTS.some(([s]) => s === parsed.sort) ? (parsed.sort as HubSort) : DEFAULTS.sort,
      sizes: Array.isArray(parsed.sizes) ? parsed.sizes.filter((s) => SIZES.some(([b]) => b === s)) : DEFAULTS.sizes,
      trustedOnly: typeof parsed.trustedOnly === 'boolean' ? parsed.trustedOnly : DEFAULTS.trustedOnly,
      fit: FITS.some(([f]) => f === parsed.fit) ? (parsed.fit as HubFitFilter) : DEFAULTS.fit,
    }
  } catch {
    return DEFAULTS
  }
}

function save(saved: Saved): void {
  try {
    sessionStorage.setItem(STORAGE_KEY, JSON.stringify(saved))
  } catch {
    // Private windows and blocked storage: it just isn't remembered.
  }
}

/** The GPUs fit is judged against, as the server counts them. */
function countedGpus(specs: HardwareSpecs | null, detail: ClientModels) {
  const selected = detail.runtimes.find((r) => r.backend === 'llama_cpp' && r.selected)
  if (selected && (selected.variant === 'cpu' || selected.state === 'failed')) return []
  const gpus = (specs?.gpus ?? []).filter((g) => !g.vram_shared && (g.vram_bytes ?? 0) > 0)
  if (selected?.variant.startsWith('cuda')) return gpus.filter((g) => (g.vendor ?? '').toLowerCase().includes('nvidia'))
  return gpus
}

/** "RTX 3070 · 8 GB VRAM · 32 GiB RAM · 412 GB free · engine CUDA 12". */
function machineSummary(specs: HardwareSpecs | null, detail: ClientModels): string {
  const gpus = countedGpus(specs, detail)
  const selected = detail.runtimes.find((r) => r.backend === 'llama_cpp' && r.selected)
  const parts: string[] = []
  for (const g of gpus) {
    parts.push(`${g.model ? shortGpuModel(g.model) : 'GPU'} · ${formatVramBytes(g.vram_bytes)} VRAM`)
  }
  if (specs?.memory?.total_bytes) parts.push(`${formatGib(specs.memory.total_bytes)} GiB RAM`)
  if (detail.storage && detail.storage.free_bytes > 0) parts.push(`${formatGib(detail.storage.free_bytes)} GiB free`)
  if (gpus.length === 0) {
    parts.push(`engine ${selected ? variantLabel(selected.variant) : 'CPU'}: models run on the CPU`)
  } else if (selected) {
    parts.push(`engine ${variantLabel(selected.variant)}`)
  }
  return parts.join(' · ')
}

function asError(err: unknown): ApiError | Error {
  return err instanceof Error ? err : new Error(String(err))
}

/** One search's results, under the key of the search they answer. */
interface SearchState {
  key: string
  results: HubRepo[]
  cursor: string | null
  shown: number
  scanned: number
  error: ApiError | Error | null
  /** When it answered. */
  at: number
}

/** One repository's files, likewise. */
interface FilesState {
  key: string
  files: HubRepoFiles | null
  error: ApiError | Error | null
  at: number
}

/** "too_big" asks first; everything else installs at once. */
interface Pending {
  name: string
  fit: Fit
  request: InstallRequest
}

interface Props {
  open: boolean
  onClose: () => void
  clientId: string
  clientName: string
  detail: ClientModels
  refresh: () => Promise<void>
  specs: HardwareSpecs | null
  testModelsEnabled: boolean
  trustedAuthors: string[]
}

/**
 * Installs models on one client from Hugging Face: search, sort and filter
 * GGUF repositories, pick a file. The two test models sit at the top while
 * the search is empty. Every file is labelled with how it fits this client.
 */
export default function InstallModelDialog({
  open,
  onClose,
  clientId,
  clientName,
  detail,
  refresh,
  specs,
  testModelsEnabled,
  trustedAuthors,
}: Props) {
  const theme = useTheme()
  const narrow = useMediaQuery(theme.breakpoints.down('md'))
  const touch = useMediaQuery('(hover: none)')
  const [saved, setSaved] = useState<Saved>(loadSaved)
  const [query, setQuery] = useState(saved.q)
  const [reload, setReload] = useState(0)
  const [search, setSearch] = useState<SearchState | null>(null)
  const [more, setMore] = useState<{ key: string; loading: boolean }>({ key: '', loading: false })
  const [selected, setSelected] = useState<string | null>(null)
  const [filesReload, setFilesReload] = useState(0)
  const [filesState, setFilesState] = useState<FilesState | null>(null)
  const [fileSort, setFileSort] = useState<'quality' | 'size'>('quality')
  const [onlyFits, setOnlyFits] = useState(false)
  const [testModels, setTestModels] = useState<TestModel[]>([])
  const [installError, setInstallError] = useState<string | null>(null)
  const [pending, setPending] = useState<Pending | null>(null)
  const [now, setNow] = useState(() => Date.now())
  const typing = useRef<ReturnType<typeof setTimeout> | null>(null)
  const filesHeading = useRef<HTMLDivElement | null>(null)

  const machineHasGpu = countedGpus(specs, detail).length > 0
  // Changing the search or a filter starts the list again, with nothing selected.
  const update = (patch: Partial<Saved>) => {
    setSaved((prev) => {
      const next = { ...prev, ...patch }
      save(next)
      return next
    })
    setSelected(null)
  }

  // Typing settles for 400 ms before it searches.
  const onQuery = (value: string) => {
    setQuery(value)
    if (typing.current) clearTimeout(typing.current)
    typing.current = setTimeout(() => {
      const q = value.trim()
      setSaved((prev) => {
        if (prev.q === q) return prev
        const next = { ...prev, q }
        save(next)
        return next
      })
      setSelected(null)
    }, 400)
  }
  useEffect(() => () => {
    if (typing.current) clearTimeout(typing.current)
  }, [])

  // The first page, whenever the search changes. A newer one aborts the older;
  // until it answers, the list is empty and loading.
  const params = { q: saved.q, sort: saved.sort, sizes: saved.sizes, trustedOnly: saved.trustedOnly, fit: saved.fit, clientId }
  const searchKey = JSON.stringify([params, reload])
  useEffect(() => {
    if (!open) return
    const abort = new AbortController()
    const key = searchKey
    const p = JSON.parse(key)[0] as typeof params
    searchHub(p, abort.signal).then(
      (page) =>
        setSearch({
          key,
          results: page.results,
          cursor: page.next_cursor,
          shown: page.shown,
          scanned: page.scanned,
          error: null,
          at: Date.now(),
        }),
      (err: unknown) => {
        if (abort.signal.aborted) return
        setNow(Date.now())
        setSearch({ key, results: [], cursor: null, shown: 0, scanned: 0, error: asError(err), at: Date.now() })
      },
    )
    return () => abort.abort()
  }, [open, searchKey])
  const current = search?.key === searchKey ? search : null
  const results = current?.results ?? []
  const cursor = current?.cursor ?? null
  const searchError = current?.error ?? null
  const loading = open && (current === null || (more.loading && more.key === searchKey))

  useEffect(() => {
    if (!open || !testModelsEnabled) return
    const abort = new AbortController()
    listTestModels(clientId, abort.signal).then(setTestModels, (err: unknown) => {
      if (!abort.signal.aborted) console.error(`Couldn't load the test models: ${errorMessage(err)}`)
    })
    return () => abort.abort()
  }, [open, testModelsEnabled, clientId])

  // A repository's files, when one is chosen.
  const filesKey = selected ? JSON.stringify([selected, clientId, filesReload]) : null
  useEffect(() => {
    if (!open || !filesKey) return
    const abort = new AbortController()
    const key = filesKey
    const [repo] = JSON.parse(key) as [string]
    getHubRepoFiles(repo, clientId, abort.signal).then(
      (loaded) => {
        setFilesState({ key, files: loaded, error: null, at: Date.now() })
        if (narrow) setTimeout(() => filesHeading.current?.focus(), 0)
      },
      (err: unknown) => {
        if (abort.signal.aborted) return
        setNow(Date.now())
        setFilesState({ key, files: null, error: asError(err), at: Date.now() })
      },
    )
    return () => abort.abort()
  }, [open, filesKey, clientId, narrow])
  const filesCurrent = filesKey && filesState?.key === filesKey ? filesState : null
  const files = filesCurrent?.files ?? null
  const filesError = filesCurrent?.error ?? null
  const filesLoading = filesKey !== null && filesCurrent === null

  // A 503's countdown before Retry is offered, from when it arrived.
  const failed = [current, filesCurrent].find((st) => st?.error instanceof ApiError && st.error.status === 503)
  const unavailable = failed?.error instanceof ApiError ? failed.error : undefined
  const retryAt = failed && unavailable ? failed.at + (unavailable.retryAfterSecs ?? 5) * 1000 : 0
  const countdown = Math.max(0, Math.ceil((retryAt - now) / 1000))
  useEffect(() => {
    if (!unavailable) return
    const t = setInterval(() => setNow(Date.now()), 1000)
    return () => clearInterval(t)
  }, [unavailable])

  const loadMore = async () => {
    if (!cursor || !current) return
    const key = searchKey
    setMore({ key, loading: true })
    try {
      const page = await searchHub({ ...params, cursor })
      setSearch((s) =>
        s && s.key === key
          ? {
              ...s,
              results: [...s.results, ...page.results],
              cursor: page.next_cursor,
              shown: s.shown + page.shown,
              scanned: s.scanned + page.scanned,
            }
          : s,
      )
    } catch (err) {
      setSearch((s) => (s && s.key === key ? { ...s, error: asError(err) } : s))
    }
    setMore({ key, loading: false })
  }

  const send = async (request: InstallRequest) => {
    setInstallError(null)
    try {
      await installModel(clientId, request)
    } catch (err) {
      setInstallError(errorMessage(err))
    }
    await refresh()
  }

  const install = (name: string, fit: Fit | null, request: InstallRequest) => {
    if (fit?.level === 'too_big') {
      setPending({ name, fit, request })
      return
    }
    void send(request)
  }

  const sortedFiles = useMemo(() => {
    const list = (files?.files ?? []).filter((f) => !onlyFits || f.fit?.level !== 'too_big')
    return [...list].sort((a, b) =>
      fileSort === 'size'
        ? b.size_bytes - a.size_bytes
        : (b.bits_per_weight ?? -1) - (a.bits_per_weight ?? -1) || b.size_bytes - a.size_bytes,
    )
  }, [files, fileSort, onlyFits])

  const errorText = (err: ApiError | Error) => {
    if (err instanceof ApiError) {
      if (err.status === 429) return 'Too many requests. Wait a moment.'
      if (err.status === 404) return "This repository isn't publicly downloadable."
    }
    return errorMessage(err)
  }

  const errorAlert = (err: ApiError | Error, retry: () => void) => (
    <Alert
      severity={err instanceof ApiError && err.status === 503 ? 'warning' : 'error'}
      action={
        err instanceof ApiError && err.status === 503 ? (
          <Button color="inherit" size="small" disabled={countdown > 0} onClick={retry}>
            {countdown > 0 ? `Retry in ${countdown} s` : 'Retry'}
          </Button>
        ) : undefined
      }
    >
      {errorText(err)}
    </Alert>
  )

  const action = (modelId: string, name: string, fit: Fit | null, blocked: string | null, request: InstallRequest) => {
    const state = installState(detail, modelId)
    if (state.kind === 'installed') {
      return (
        <Typography variant="body2" color="success.main" sx={{ flexShrink: 0, minWidth: '5.5rem', textAlign: 'right' }}>
          Installed
        </Typography>
      )
    }
    if (state.kind === 'installing') {
      return (
        <Typography variant="body2" color="text.secondary" sx={{ flexShrink: 0, minWidth: '5.5rem', textAlign: 'right' }}>
          Installing…{state.percent !== undefined ? ` ${Math.round(state.percent)} %` : ''}
        </Typography>
      )
    }
    const button = (
      <Button
        size="small"
        variant="outlined"
        disabled={blocked !== null || !detail.connected}
        onClick={() => install(name, fit, request)}
        aria-label={`Install ${name}`}
      >
        Install
      </Button>
    )
    return blocked ? (
      <Tooltip title={blocked}>
        <span>{button}</span>
      </Tooltip>
    ) : (
      button
    )
  }

  const showTests = testModelsEnabled && query.trim() === '' && testModels.length > 0
  const testSection = showTests && (
    <Box sx={{ px: 1, pt: 1 }}>
      <Typography variant="subtitle2">Test models</Typography>
      <Typography variant="caption" color="text.secondary" component="p" sx={{ mb: 0.5 }}>
        Fixed models for checking this client works. Set INFERENCE_TEST_MODELS=false to hide.
      </Typography>
      {testModels.map((t) => (
        <Stack key={t.model_id} direction="row" spacing={1} sx={{ alignItems: 'center', py: 0.5, flexWrap: 'wrap' }}>
          <Box sx={{ flex: 1, minWidth: '10rem' }}>
            <Typography variant="body2">{t.display_name}</Typography>
            <Typography variant="caption" color="text.secondary">
              {formatModelDetails(t, t.size_bytes)}
            </Typography>
          </Box>
          {t.fit && <FitChip fit={t.fit} machineHasGpu={machineHasGpu} />}
          {action(t.model_id, t.display_name, t.fit, t.blocked, { test_model: t.model_id })}
          {touch && t.blocked && (
            <Typography variant="caption" color="text.secondary" sx={{ width: '100%' }}>
              {t.blocked}
            </Typography>
          )}
        </Stack>
      ))}
      <Divider sx={{ mt: 1 }} />
    </Box>
  )

  const resultList = (
    <Box sx={{ display: narrow && selected ? 'none' : 'flex', flexDirection: 'column', minHeight: 0, flex: 1 }}>
      <Box sx={{ overflowY: 'auto', flex: 1 }}>
        {testSection}
        {searchError && <Box sx={{ p: 1 }}>{errorAlert(searchError, () => setReload((n) => n + 1))}</Box>}
        {!loading && !searchError && results.length === 0 && (
          <Box sx={{ p: 2 }}>
            <Typography variant="body2" color="text.secondary">
              No GGUF models match. Try turning off &lsquo;Well-known publishers only&rsquo; or the size filter.
            </Typography>
            <Button
              size="small"
              sx={{ mt: 1 }}
              onClick={() => update({ sizes: [], trustedOnly: false, fit: 'any' })}
            >
              Clear filters
            </Button>
          </Box>
        )}
        <List dense disablePadding>
          {results.map((r) => (
            <ListItemButton
              key={r.repo}
              selected={selected === r.repo}
              onClick={() => setSelected(r.repo)}
              sx={{ display: 'block', py: 1 }}
            >
              <Typography variant="body2" sx={{ fontWeight: 500, overflowWrap: 'anywhere' }}>
                {r.repo.split('/')[1] ?? r.repo}
              </Typography>
              <Typography variant="caption" color="text.secondary" component="div">
                {[r.author, r.parameters, r.architecture].filter(Boolean).join(' · ')}
              </Typography>
              <Stack direction="row" spacing={0.75} sx={{ alignItems: 'center', flexWrap: 'wrap', rowGap: 0.5, mt: 0.25 }}>
                <Typography variant="caption" color="text.secondary" sx={{ display: 'inline-flex', alignItems: 'center' }}>
                  <FileDownloadOutlinedIcon sx={{ fontSize: 14 }} aria-label="downloads" />
                  {formatCompact(r.downloads)}
                </Typography>
                <Typography variant="caption" color="text.secondary" sx={{ display: 'inline-flex', alignItems: 'center' }}>
                  <FavoriteBorderIcon sx={{ fontSize: 13, mr: 0.25 }} aria-label="likes" />
                  {formatCompact(r.likes)}
                </Typography>
                {r.last_modified && (
                  <Typography variant="caption" color="text.secondary">
                    updated {formatRelative(r.last_modified)}
                  </Typography>
                )}
                {r.license && <Chip size="small" variant="outlined" label={r.license} sx={{ height: 18 }} />}
                {r.installed_here.length > 0 && (
                  <Chip size="small" color="success" variant="outlined" label="On here" sx={{ height: 18 }} />
                )}
                {r.estimated_fit && <EstimatedFitChip level={r.estimated_fit.level} machineHasGpu={machineHasGpu} />}
              </Stack>
            </ListItemButton>
          ))}
        </List>
        {(results.length > 0 || cursor) && (
          <Stack direction="row" spacing={1} sx={{ alignItems: 'center', p: 1 }}>
            <Typography variant="caption" color="text.secondary" sx={{ flex: 1 }}>
              Showing {current?.shown ?? 0} of {current?.scanned ?? 0} scanned
            </Typography>
            {cursor && (
              <Button size="small" disabled={loading} onClick={() => void loadMore()}>
                Load more
              </Button>
            )}
          </Stack>
        )}
      </Box>
    </Box>
  )

  const fileRow = (f: HubFile) => (
    <Box key={f.file} sx={{ py: 0.75 }}>
      <Stack direction="row" spacing={1} sx={{ alignItems: 'center', flexWrap: 'wrap', rowGap: 0.5 }}>
        <Box sx={{ flex: 1, minWidth: '9rem' }}>
          <Stack direction="row" spacing={0.5} sx={{ alignItems: 'center' }}>
            {f.recommended && (
              <Tooltip title="Recommended for this client">
                <StarIcon fontSize="small" color="warning" aria-label="Recommended for this client" />
              </Tooltip>
            )}
            <Typography variant="body2" sx={{ fontWeight: 500, overflowWrap: 'anywhere' }} title={f.file}>
              {f.quantization ?? f.file}
            </Typography>
          </Stack>
          <Typography variant="caption" color="text.secondary" component="div">
            {[f.bits_per_weight != null ? `${f.bits_per_weight.toFixed(1)} b/w` : null, formatMemoryBytes(f.size_bytes)]
              .filter(Boolean)
              .join(' · ')}
            {f.on_other_clients > 0 &&
              ` · Also on ${f.on_other_clients} of your client${f.on_other_clients === 1 ? '' : 's'}`}
          </Typography>
        </Box>
        {f.fit && <FitChip fit={f.fit} machineHasGpu={machineHasGpu} />}
        {action(f.model_id, f.display_name, f.fit, f.blocked, {
          repo: files?.repo ?? '',
          file: f.file,
          revision: files?.revision,
        })}
      </Stack>
      {touch && f.blocked && (
        <Typography variant="caption" color="text.secondary">
          {f.blocked}
        </Typography>
      )}
    </Box>
  )

  const filesPane = (
    <Box
      sx={{
        display: narrow && !selected ? 'none' : 'flex',
        flexDirection: 'column',
        minHeight: 0,
        flex: narrow ? 1 : 1.4,
        borderLeft: narrow ? 0 : 1,
        borderColor: 'divider',
      }}
    >
      <Box sx={{ overflowY: 'auto', flex: 1, p: 1.5 }}>
        {narrow && selected && (
          <Button size="small" startIcon={<ArrowBackIcon />} onClick={() => setSelected(null)} sx={{ mb: 1 }}>
            Back
          </Button>
        )}
        {!selected && (
          <Typography variant="body2" color="text.secondary">
            Choose a repository to see its files.
          </Typography>
        )}
        {filesLoading && <LinearProgress aria-label="Loading files" />}
        {filesError && errorAlert(filesError, () => setFilesReload((n) => n + 1))}
        {files && (
          <>
            <Stack direction="row" spacing={1} sx={{ alignItems: 'baseline', flexWrap: 'wrap' }}>
              <Box ref={filesHeading} tabIndex={-1} sx={{ outline: 'none', minWidth: 0 }}>
                <Typography variant="subtitle1" component="h3" sx={{ overflowWrap: 'anywhere' }}>
                  {files.repo}
                </Typography>
              </Box>
              <Link
                href={`https://huggingface.co/${files.repo}`}
                target="_blank"
                rel="noopener noreferrer"
                variant="body2"
                sx={{ display: 'inline-flex', alignItems: 'center', gap: 0.25 }}
              >
                View on Hugging Face <OpenInNewIcon sx={{ fontSize: 14 }} />
              </Link>
            </Stack>
            <Typography variant="caption" color="text.secondary" component="div">
              {[
                files.parameters,
                files.architecture,
                files.native_context
                  ? `${formatContext(files.context)} of ${formatContext(files.native_context)} context`
                  : `${formatContext(files.context)} context`,
                files.license,
                files.arch_known ? null : 'KV cache estimated roughly',
              ]
                .filter(Boolean)
                .join(' · ')}
            </Typography>
            <Stack direction="row" spacing={1} sx={{ alignItems: 'center', my: 1, flexWrap: 'wrap' }}>
              <TextField
                select
                size="small"
                label="Sort"
                value={fileSort}
                onChange={(e) => setFileSort(e.target.value as 'quality' | 'size')}
                sx={{ minWidth: 130 }}
              >
                <MenuItem value="quality">Quality</MenuItem>
                <MenuItem value="size">Size</MenuItem>
              </TextField>
              <FormControlLabel
                control={<Checkbox size="small" checked={onlyFits} onChange={(e) => setOnlyFits(e.target.checked)} />}
                label="Only files that fit"
              />
            </Stack>
            {installError && (
              <Alert severity="warning" onClose={() => setInstallError(null)} sx={{ mb: 1 }}>
                {installError}
              </Alert>
            )}
            {sortedFiles.map(fileRow)}
            {sortedFiles.length === 0 && (
              <Typography variant="body2" color="text.secondary">
                No files here fit this client.
              </Typography>
            )}
            {files.skipped.length > 0 && (
              <Accordion disableGutters elevation={0} sx={{ mt: 1, '&:before': { display: 'none' } }}>
                <AccordionSummary expandIcon={<ExpandMoreIcon />} sx={{ px: 0 }}>
                  <Typography variant="body2" color="text.secondary">
                    {files.skipped.length} file{files.skipped.length === 1 ? " can't" : "s can't"} be installed
                  </Typography>
                </AccordionSummary>
                <AccordionDetails sx={{ px: 0 }}>
                  {files.skipped.map((s) => (
                    <Typography key={s.file} variant="caption" component="div" sx={{ overflowWrap: 'anywhere' }}>
                      {s.file}: {s.reason}
                    </Typography>
                  ))}
                </AccordionDetails>
              </Accordion>
            )}
          </>
        )}
      </Box>
    </Box>
  )

  return (
    <Dialog
      open={open}
      onClose={onClose}
      fullWidth
      maxWidth="lg"
      fullScreen={narrow}
      slotProps={{ paper: { sx: { height: narrow ? undefined : 'min(85vh, 820px)' } } }}
      aria-labelledby="install-model-title"
    >
      <DialogTitle id="install-model-title" sx={{ pr: 6 }}>
        Install a model on {clientName}
        <Typography variant="caption" color="text.secondary" component="div">
          {machineSummary(specs, detail)} (Hugging Face)
        </Typography>
        <IconButton aria-label="Close" onClick={onClose} sx={{ position: 'absolute', right: 8, top: 8 }}>
          <CloseIcon />
        </IconButton>
      </DialogTitle>
      <Box sx={{ px: 3, pb: 1 }}>
        <Stack direction={{ xs: 'column', sm: 'row' }} spacing={1}>
          <TextField
            size="small"
            placeholder="Search Hugging Face…"
            value={query}
            onChange={(e) => onQuery(e.target.value.slice(0, 100))}
            sx={{ flex: 1 }}
            slotProps={{
              input: {
                startAdornment: (
                  <InputAdornment position="start">
                    <SearchIcon fontSize="small" />
                  </InputAdornment>
                ),
              },
              htmlInput: { 'aria-label': 'Search Hugging Face' },
            }}
          />
          <TextField
            select
            size="small"
            label="Sort"
            value={saved.sort}
            onChange={(e) => update({ sort: e.target.value as HubSort })}
            sx={{ minWidth: 180 }}
          >
            {SORTS.map(([value, label]) => (
              <MenuItem key={value} value={value}>
                {label}
              </MenuItem>
            ))}
          </TextField>
        </Stack>
        <Stack direction="row" spacing={1} sx={{ alignItems: 'center', mt: 1, flexWrap: 'wrap', rowGap: 1 }}>
          <TextField
            select
            size="small"
            label="Fit"
            value={saved.fit}
            onChange={(e) => update({ fit: e.target.value as HubFitFilter })}
            sx={{ minWidth: 170 }}
          >
            {FITS.map(([value, label]) => (
              <MenuItem key={value} value={value}>
                {label}
              </MenuItem>
            ))}
          </TextField>
          <Stack direction="row" spacing={0.5} sx={{ flexWrap: 'wrap', rowGap: 0.5 }} role="group" aria-label="Size">
            {SIZES.map(([value, label]) => {
              const on = saved.sizes.includes(value)
              return (
                <Chip
                  key={value}
                  label={label}
                  size="small"
                  color={on ? 'primary' : 'default'}
                  variant={on ? 'filled' : 'outlined'}
                  aria-pressed={on}
                  onClick={() =>
                    update({ sizes: on ? saved.sizes.filter((s) => s !== value) : [...saved.sizes, value] })
                  }
                />
              )
            })}
          </Stack>
          <Tooltip
            title={`${trustedAuthors.length > 0 ? `${trustedAuthors.join(', ')}. ` : ''}Anyone can upload to Hugging Face; these publishers are known for good GGUF files.`}
          >
            <FormControlLabel
              control={
                <Checkbox
                  size="small"
                  checked={saved.trustedOnly}
                  onChange={(e) => update({ trustedOnly: e.target.checked })}
                />
              }
              label="Well-known publishers only"
            />
          </Tooltip>
        </Stack>
      </Box>
      {loading && <LinearProgress aria-label="Searching" />}
      <Divider />
      <DialogContent sx={{ p: 0, display: 'flex', minHeight: 0, flex: 1 }}>
        {resultList}
        {filesPane}
      </DialogContent>
      <ConfirmationModal
        open={pending !== null}
        title="Install anyway?"
        message={
          pending
            ? `${pending.name} probably won't fit on ${clientName} (needs ~${formatMemoryBytes(pending.fit.need_bytes)}, has ~${formatMemoryBytes(
                pending.fit.gpu_budget_bytes + (pending.fit.ram_budget_bytes ?? 0),
              )}). Install anyway?`
            : ''
        }
        confirmLabel="Install"
        onConfirm={async () => {
          if (pending) await send(pending.request)
        }}
        onClose={() => setPending(null)}
      />
    </Dialog>
  )
}
