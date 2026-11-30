import Chip, { type ChipProps } from '@mui/material/Chip'
import Tooltip from '@mui/material/Tooltip'
import type { Fit, FitLevel } from '../../api'
import { fitExplanation, fitLabel } from '../../utils/format'

const COLOR: Record<FitLevel, ChipProps['color']> = {
  gpu: 'success',
  partial: 'info',
  cpu: 'warning',
  too_big: 'error',
  unknown: 'default',
}

interface Props {
  fit: Fit
  /** Whether the client has a GPU its engine can use ("CPU only" vs "Runs on CPU"). */
  machineHasGpu: boolean
}

/** Whether a file fits on the client: the label says it, the colour only repeats it. */
export default function FitChip({ fit, machineHasGpu }: Props) {
  return (
    <Tooltip title={fitExplanation(fit)}>
      <Chip
        size="small"
        label={fitLabel(fit, machineHasGpu)}
        color={COLOR[fit.level]}
        variant={fit.level === 'unknown' ? 'outlined' : 'filled'}
      />
    </Tooltip>
  )
}

interface EstimatedProps {
  level: FitLevel
  machineHasGpu: boolean
}

/** A repository's fit, estimated for a typical Q4_K_M file before its files are listed. */
export function EstimatedFitChip({ level, machineHasGpu }: EstimatedProps) {
  const label = fitLabel({ level, rough: false }, machineHasGpu)
  return (
    <Tooltip title="Estimated for a Q4_K_M file. Open the repository for exact sizes">
      <Chip
        size="small"
        label={level === 'unknown' ? label : `~Q4 ${label.charAt(0).toLowerCase()}${label.slice(1)}`}
        color={COLOR[level]}
        variant="outlined"
      />
    </Tooltip>
  )
}
