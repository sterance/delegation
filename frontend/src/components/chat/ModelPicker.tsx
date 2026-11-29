import KeyboardArrowDownIcon from '@mui/icons-material/KeyboardArrowDown'
import Box from '@mui/material/Box'
import Button from '@mui/material/Button'
import { useState } from 'react'
import { optionText, type ModelChoices } from '../../types/chat'
import ModelMenu, { type PriorityControls } from './ModelMenu'

interface Props {
  choices: ModelChoices
  selectedId: string | null
  onSelect: (id: string) => void
  /** Called each time the menu opens, to refresh the list. */
  onOpen?: () => void
  /** Editing the Auto priority list. */
  priority: PriorityControls
}

export default function ModelPicker({ choices, selectedId, onSelect, onOpen, priority }: Props) {
  const [anchor, setAnchor] = useState<HTMLElement | null>(null)
  const selected = choices.options.find((m) => m.id === selectedId)

  return (
    <>
      <Button
        size="small"
        color="inherit"
        endIcon={<KeyboardArrowDownIcon />}
        onClick={(e) => {
          setAnchor(e.currentTarget)
          onOpen?.()
        }}
        aria-haspopup="dialog"
        aria-expanded={anchor ? 'true' : undefined}
        sx={{ textTransform: 'none', color: 'text.secondary', minWidth: 0 }}
      >
        <Box component="span" sx={{ overflow: 'hidden', textOverflow: 'ellipsis', whiteSpace: 'nowrap' }}>
          {selected ? optionText(selected) : 'Model'}
        </Box>
      </Button>
      <ModelMenu
        anchor={anchor}
        onClose={() => setAnchor(null)}
        choices={choices}
        selectedId={selectedId}
        onPick={(m) => onSelect(m.id)}
        priority={priority}
        upward
      />
    </>
  )
}
