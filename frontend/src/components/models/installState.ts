import { isCommandActive, type ClientModels } from '../../api'
import { percent } from '../clients/runtime'

export type InstallState = { kind: 'none' } | { kind: 'installing'; percent: number | undefined } | { kind: 'installed' }

/** Whether a model is on the client, coming, or neither: from the card's own poll, so the two agree. */
export function installState(detail: ClientModels, modelId: string): InstallState {
  const pull = detail.commands.find((c) => c.kind === 'pull' && c.model_id === modelId && isCommandActive(c.state))
  if (pull) return { kind: 'installing', percent: percent(pull.progress) }
  const model = detail.models.find((m) => m.id === modelId)
  if (!model || model.state === 'failed') return { kind: 'none' }
  if (model.state === 'downloading') return { kind: 'installing', percent: undefined }
  return { kind: 'installed' }
}
