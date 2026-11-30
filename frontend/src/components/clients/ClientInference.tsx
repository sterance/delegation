import Divider from '@mui/material/Divider'
import Typography from '@mui/material/Typography'
import type { DashboardConfig, HardwareSpecs } from '../../api'
import { useClientModels } from '../../hooks/useClientModels'
import ClientEngine from './ClientEngine'
import ClientModels from './ClientModels'
import { hasEngine } from './runtime'

interface Props {
  clientId: string
  clientName: string
  config: DashboardConfig
  specs: HardwareSpecs | null
}

/**
 * The expanded card's Engine and Models sections, from one poll of the
 * client's inventory. The engine is the client's, above the models that use it.
 */
export default function ClientInference({ clientId, clientName, config, specs }: Props) {
  const { detail, loadError, refresh } = useClientModels(clientId, config)

  if (!detail) {
    return (
      <Typography variant="body2" color={loadError ? 'error' : 'text.secondary'}>
        {loadError ?? 'Loading models…'}
      </Typography>
    )
  }

  return (
    <>
      {hasEngine(detail) && (
        <>
          <ClientEngine clientId={clientId} detail={detail} refresh={refresh} />
          <Divider sx={{ my: 1.5 }} />
        </>
      )}
      <ClientModels
        clientId={clientId}
        clientName={clientName}
        detail={detail}
        refresh={refresh}
        specs={specs}
        testModelsEnabled={config.test_models_enabled}
        trustedAuthors={config.hf_trusted_authors}
      />
    </>
  )
}
