import type { ClientModels, Progress } from '../../api'

const VARIANT_LABEL: Record<string, string> = {
  cpu: 'CPU',
  'cuda-12': 'CUDA 12',
  'cuda-13': 'CUDA 13',
  vulkan: 'Vulkan',
}

/** "cuda-12" -> "CUDA 12"; unknown variants as they are. */
export function variantLabel(variant: string): string {
  return VARIANT_LABEL[variant] ?? variant
}

export function percent(p: Progress | null): number | undefined {
  return p && p.total_bytes > 0 ? (100 * p.done_bytes) / p.total_bytes : undefined
}

/** Whether the client has reported a llama.cpp engine, so the Engine section has something to show. */
export function hasEngine(detail: ClientModels): boolean {
  return detail.runtimes.some((r) => r.backend === 'llama_cpp')
}
