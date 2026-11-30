// Display formatting for the hardware specs clients report. The server
// passes raw units through untouched; everything human-readable is here.

import type { Avx512, Cpu, Disk, Fit, Gpu, HardwareSpecs, Memory, ModelMeta } from '../api'

export const MISSING = '—'

/** Usage graph captions with no value to show (disconnected, or no samples yet). */
export const NO_VALUE = '–'

const GIB = 1024 ** 3

/** Binary GB with one decimal, for usage captions: 12025908428 -> "11.2". */
export function formatGib(bytes: number): string {
  return (bytes / GIB).toFixed(1)
}

/** A model's details, missing parts left out: "7.6B · Q4_K_M · 4.4 GiB". */
export function formatModelDetails(meta: Pick<ModelMeta, 'parameters' | 'quantization'>, sizeBytes: number | null): string {
  return [meta.parameters, meta.quantization, sizeBytes != null && sizeBytes > 0 ? `${formatGib(sizeBytes)} GiB` : null]
    .filter((part): part is string => Boolean(part))
    .join(' · ')
}

/** A parameter count, as the server writes it: "7.6B", "0.5B", "135M", "32B". */
export function formatParams(n: number): string {
  const b = n / 1e9
  if (b >= 10) return `${Math.floor(b)}B`
  const tenths = Math.round(b * 10)
  if (tenths >= 5) return tenths >= 100 ? '10B' : `${(tenths / 10).toFixed(1)}B`
  return `${Math.round(n / 1e6)}M`
}

/** 123456 -> "123K", 2500000 -> "2.5M", 950 -> "950". */
export function formatCompact(n: number): string {
  if (n >= 1e6) return `${trimNumber(n / 1e6, n >= 1e7 ? 0 : 1)}M`
  if (n >= 1e3) return `${trimNumber(n / 1e3, n >= 1e4 ? 0 : 1)}K`
  return String(n)
}

/** An ISO timestamp, relative to now: "just now", "5 min ago", "3 days ago", "2 mo ago", "1 yr ago". */
export function formatRelative(iso: string | null | undefined, now: number = Date.now()): string {
  if (!iso) return MISSING
  const then = Date.parse(iso)
  if (Number.isNaN(then)) return MISSING
  const minutes = Math.max(0, (now - then) / 60_000)
  if (minutes < 1) return 'just now'
  if (minutes < 60) return `${Math.floor(minutes)} min ago`
  const hours = minutes / 60
  if (hours < 24) return `${Math.floor(hours)} h ago`
  const days = hours / 24
  if (days < 30) return `${Math.floor(days)} day${Math.floor(days) === 1 ? '' : 's'} ago`
  if (days < 365) return `${Math.floor(days / 30)} mo ago`
  return `${Math.floor(days / 365)} yr ago`
}

/** Binary units for memory: "4.4 GiB", "448 MiB". */
export function formatMemoryBytes(bytes: number): string {
  return bytes >= GIB ? `${formatGib(bytes)} GiB` : `${Math.round(bytes / 1024 ** 2)} MiB`
}

/** A context in tokens: 8192 -> "8K", 1000 -> "1000". */
export function formatContext(tokens: number): string {
  return tokens >= 1024 && tokens % 1024 === 0 ? `${tokens / 1024}K` : String(tokens)
}

/** A fit's label: the meaning is always in the words, never in the colour alone. */
export function fitLabel(fit: Pick<Fit, 'level' | 'rough'> & { gpu_share?: number | null }, machineHasGpu: boolean): string {
  const rough = fit.rough ? '~' : ''
  switch (fit.level) {
    case 'gpu':
      return `${rough}Fits on GPU`
    case 'partial':
      return fit.gpu_share != null
        ? `${rough}Partly on GPU (~${Math.round(fit.gpu_share * 100)} %)`
        : `${rough}Partly on GPU`
    case 'cpu':
      return `${rough}${machineHasGpu ? 'CPU only' : 'Runs on CPU'}`
    case 'too_big':
      return `${rough}Too big`
    case 'unknown':
      return 'Fit unknown'
  }
}

/** What a fit is made of, for its tooltip. */
export function fitExplanation(fit: Fit): string {
  if (fit.level === 'unknown') return "This client hasn't reported its memory yet."
  const slots = `${fit.slots} slot${fit.slots === 1 ? '' : 's'}`
  const kv = `${formatMemoryBytes(fit.kv_bytes)} KV cache${fit.rough ? ' (estimated roughly)' : ''} (${formatContext(fit.context)} context × ${slots})`
  const need = `Needs about ${formatMemoryBytes(fit.need_bytes)}: ${formatMemoryBytes(fit.weights_bytes)} weights + ${kv} + ${formatMemoryBytes(fit.overhead_bytes)} working memory.`
  const gpu =
    fit.gpu_total_bytes > 0
      ? `GPU budget ${formatMemoryBytes(fit.gpu_budget_bytes)} (${formatVramBytes(fit.gpu_total_bytes).replace(' GB', ' GiB')} − ${formatMemoryBytes(fit.gpu_margin_bytes)} margin)`
      : 'No GPU used'
  const ram = fit.ram_budget_bytes != null ? `, RAM budget ${formatMemoryBytes(fit.ram_budget_bytes)}` : ''
  return `${need} ${gpu}${ram}.`
}

/** 600 -> "10 minutes", 90 -> "90 seconds", 3600 -> "1 hour". */
export function formatDuration(totalSeconds: number): string {
  const plural = (n: number, unit: string) => `${n} ${unit}${n === 1 ? '' : 's'}`
  if (totalSeconds >= 3600 && totalSeconds % 3600 === 0) return plural(totalSeconds / 3600, 'hour')
  if (totalSeconds >= 60 && totalSeconds % 60 === 0) return plural(totalSeconds / 60, 'minute')
  return plural(totalSeconds, 'second')
}

/** A measured time: 850 -> "850 ms", 12300 -> "12.3 s", 185000 -> "3 min 5 s". Null is "–". */
export function formatElapsed(ms: number | null | undefined): string {
  if (ms === null || ms === undefined) return '–'
  if (ms < 1000) return `${Math.round(ms)} ms`
  const seconds = ms / 1000
  if (seconds < 60) return `${seconds.toFixed(1)} s`
  const minutes = Math.floor(seconds / 60)
  if (minutes < 60) return `${minutes} min ${Math.round(seconds - minutes * 60)} s`
  return `${Math.floor(minutes / 60)} h ${minutes % 60} min`
}

function trimNumber(value: number, decimals: number): string {
  return value.toFixed(decimals).replace(/\.?0+$/, '')
}

/** Decimal units, as drive makers use: 512110190592 -> "512 GB". */
export function formatBytes(bytes: number | null | undefined): string {
  if (bytes == null) return MISSING
  const units = ['B', 'KB', 'MB', 'GB', 'TB', 'PB']
  let value = bytes
  let unit = 0
  while (value >= 1000 && unit < units.length - 1) {
    value /= 1000
    unit++
  }
  return `${trimNumber(value, value < 100 ? 1 : 0)} ${units[unit]}`
}

// Installed-RAM totals machines actually come in.
const STANDARD_RAM_GB = [1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536, 2048]

/**
 * System RAM in binary GB. The OS reports less than what's installed
 * (firmware and iGPU reservations), so snap up to the nearest standard
 * size when it's close: 15.4 GiB visible on a 16 GB machine reads "16 GB".
 */
export function formatRamBytes(bytes: number | null | undefined): string {
  if (bytes == null) return MISSING
  const gib = bytes / GIB
  if (gib < 1) return `${Math.round(bytes / 1024 ** 2)} MB`
  const standard = STANDARD_RAM_GB.find((size) => size >= gib - 0.05)
  return `${standard != null && gib >= standard * 0.88 ? standard : Math.round(gib)} GB`
}

/** VRAM in binary GB; drivers report it exactly. */
export function formatVramBytes(bytes: number | null | undefined): string {
  if (bytes == null) return MISSING
  return bytes < GIB ? `${Math.round(bytes / 1024 ** 2)} MB` : `${trimNumber(bytes / GIB, 1)} GB`
}

/** 5700 -> "5.7 GHz", 2520 -> "2.52 GHz", 800 -> "800 MHz". */
export function formatMhz(mhz: number | null | undefined): string {
  if (mhz == null) return MISSING
  return mhz >= 1000 ? `${trimNumber(mhz / 1000, 2)} GHz` : `${mhz} MHz`
}

/** "AMD Ryzen 9 7950X 16-Core Processor" -> "AMD Ryzen 9 7950X". */
export function cleanCpuModel(model: string): string {
  return model
    .replace(/\((R|TM|tm)\)/g, '')
    .replace(/\s+@\s+[\d.]+\s*GHz/i, '')
    .replace(/\b\d+-Core Processor\b/i, '')
    .replace(/\b(CPU|Processor)\b/g, '')
    .replace(/\s+/g, ' ')
    .trim()
}

/** "13th Gen Intel Core i5-13500H" -> "Core i5-13500H". */
function shortCpuModel(model: string): string {
  return cleanCpuModel(model)
    .replace(/^\d+(st|nd|rd|th) Gen /i, '')
    .replace(/^(AMD|Intel) /, '')
}

/** "NVIDIA GeForce RTX 4090" -> "RTX 4090". */
export function shortGpuModel(model: string): string {
  return model.replace(/^(NVIDIA|AMD|Intel(\(R\))?)\s+/, '').replace(/^(GeForce|Radeon)\s+(?=\w)/, '').trim()
}

function joinParts(parts: (string | null | undefined | false)[]): string {
  const present = parts.filter((p): p is string => !!p && p !== MISSING)
  return present.length > 0 ? present.join(' · ') : MISSING
}

/** "Ryzen 9 7950X · 5.7 GHz · 16C/32T" */
export function formatCpu(cpu: Cpu | null): string {
  if (!cpu) return MISSING
  const cores =
    cpu.physical_cores != null && cpu.logical_cores != null
      ? `${cpu.physical_cores}C/${cpu.logical_cores}T`
      : cpu.logical_cores != null
        ? `${cpu.logical_cores} threads`
        : null
  return joinParts([cpu.model && cleanCpuModel(cpu.model), cpu.max_mhz != null && formatMhz(cpu.max_mhz), cores])
}

/** The AVX-512 row: its text, and an explanation for the hover. */
export function formatAvx512(avx512: Avx512): { value: string; title: string } {
  switch (avx512) {
    case 'enabled':
      return { value: 'Enabled', title: 'The CPU has AVX-512 and the OS has enabled it.' }
    case 'disabled_by_os':
      return {
        value: 'Disabled by the OS',
        title:
          "The CPU has AVX-512 but the OS hasn't enabled it, so llama.cpp runs its slower non-AVX-512 CPU code. " +
          'On Windows, check `bcdedit /enum {current}` for xsavedisable or xsavepolicy.',
      }
    case 'unsupported':
      return { value: 'Not supported', title: "The CPU doesn't have AVX-512." }
  }
}

/** "64 GB DDR5-6000 (2 modules)" */
export function formatMemory(memory: Memory | null): string {
  if (!memory) return MISSING
  const kind = memory.standard
    ? memory.speed_mts
      ? `${memory.standard}-${memory.speed_mts}`
      : memory.standard
    : null
  const modules = memory.module_count != null ? `(${memory.module_count} module${memory.module_count === 1 ? '' : 's'})` : null
  const parts = [memory.total_bytes != null ? formatRamBytes(memory.total_bytes) : null, kind, modules].filter(Boolean)
  return parts.length > 0 ? parts.join(' ') : MISSING
}

/** "RTX 4090 · 24 GB · 2.52 GHz", or "Iris Xe Graphics · shared memory". */
export function formatGpu(gpu: Gpu): string {
  const memory = gpu.vram_shared ? 'shared memory' : gpu.vram_bytes != null ? formatVramBytes(gpu.vram_bytes) : null
  return joinParts([
    gpu.model && shortGpuModel(gpu.model),
    memory,
    gpu.max_core_mhz != null && formatMhz(gpu.max_core_mhz),
  ])
}

const INTERFACE_LABELS: Record<Disk['interface'], string | null> = {
  nvme: 'NVMe',
  sata: 'SATA',
  sas: 'SAS',
  usb: 'USB',
  virtual: 'Virtual',
  other: null,
}

const MEDIA_LABELS: Record<Disk['media'], string | null> = { ssd: 'SSD', hdd: 'HDD', unknown: null }

/** "Samsung 990 Pro · NVMe SSD · 1.2 TB free of 2 TB" */
export function formatDisk(disk: Disk): string {
  const kind = [INTERFACE_LABELS[disk.interface], MEDIA_LABELS[disk.media]].filter(Boolean).join(' ')
  const size =
    disk.total_bytes == null
      ? null
      : disk.available_bytes != null
        ? `${formatBytes(disk.available_bytes)} free of ${formatBytes(disk.total_bytes)}`
        : formatBytes(disk.total_bytes)
  return joinParts([disk.model, kind, size])
}

/**
 * One line for the card header: the main GPU (or the CPU, on machines
 * with only integrated graphics) and RAM, e.g. "RTX 4090 · 64 GB DDR5".
 */
export function specsSummary(specs: HardwareSpecs | null): string | null {
  if (!specs) return null
  const gpu = specs.gpus.find((g) => !g.vram_shared && g.model)
  const lead = gpu?.model ? shortGpuModel(gpu.model) : specs.cpu?.model ? shortCpuModel(specs.cpu.model) : null
  const memory = specs.memory
  const ram =
    memory?.total_bytes != null
      ? [formatRamBytes(memory.total_bytes), memory.standard].filter(Boolean).join(' ')
      : null
  const summary = [lead, ram].filter(Boolean).join(' · ')
  return summary || null
}
