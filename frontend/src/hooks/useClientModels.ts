import { useCallback, useEffect, useState } from 'react'
import { errorMessage, getClientModels, type ClientModels, type DashboardConfig } from '../api'

/**
 * Polls `GET /api/clients/:id/models` while mounted: the client's models,
 * its llama.cpp engines and the commands changing them. Mount it only
 * while the card is expanded, so it polls only then.
 */
export function useClientModels(clientId: string, config: DashboardConfig) {
  const [detail, setDetail] = useState<ClientModels | null>(null)
  const [loadError, setLoadError] = useState<string | null>(null)

  const refresh = useCallback(async () => {
    try {
      setDetail(await getClientModels(clientId))
      setLoadError(null)
    } catch (err) {
      setLoadError(errorMessage(err))
    }
  }, [clientId])

  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | undefined
    let stopped = false
    const tick = async () => {
      if (!(config.pause_when_hidden && document.hidden)) await refresh()
      if (!stopped) timer = setTimeout(tick, config.poll_interval_ms)
    }
    void tick()
    return () => {
      stopped = true
      clearTimeout(timer)
    }
  }, [refresh, config.poll_interval_ms, config.pause_when_hidden])

  return { detail, loadError, refresh }
}
