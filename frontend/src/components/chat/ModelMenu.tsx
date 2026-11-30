import {
  DndContext,
  KeyboardSensor,
  PointerSensor,
  closestCenter,
  useSensor,
  useSensors,
  type Announcements,
  type DragEndEvent,
} from '@dnd-kit/core'
import { SortableContext, arrayMove, sortableKeyboardCoordinates, useSortable, verticalListSortingStrategy } from '@dnd-kit/sortable'
import { CSS } from '@dnd-kit/utilities'
import ArrowBackIcon from '@mui/icons-material/ArrowBack'
import AutoAwesomeIcon from '@mui/icons-material/AutoAwesome'
import CheckIcon from '@mui/icons-material/Check'
import ChevronRightIcon from '@mui/icons-material/ChevronRight'
import DragIndicatorIcon from '@mui/icons-material/DragIndicator'
import Alert from '@mui/material/Alert'
import Box from '@mui/material/Box'
import Button from '@mui/material/Button'
import IconButton from '@mui/material/IconButton'
import List from '@mui/material/List'
import ListItem from '@mui/material/ListItem'
import ListItemButton from '@mui/material/ListItemButton'
import ListItemIcon from '@mui/material/ListItemIcon'
import ListItemText from '@mui/material/ListItemText'
import ListSubheader from '@mui/material/ListSubheader'
import Popover from '@mui/material/Popover'
import Switch from '@mui/material/Switch'
import Typography from '@mui/material/Typography'
import { useState, type ReactNode } from 'react'
import { useAuth } from '../../auth/context'
import type { ModelChoices, ModelOption, PickerClient, PoolModel, PriorityItem } from '../../types/chat'

/** Editing the Auto priority list from the picker. */
export interface PriorityControls {
  /** The new order and switches; saved straight away (debounced). */
  onChange: (items: PriorityItem[]) => void
  onReset: () => void
  /** The last save failed. */
  error: string | null
}

interface Props {
  anchor: HTMLElement | null
  onClose: () => void
  choices: ModelChoices
  selectedId: string | null
  onPick: (option: ModelOption) => void
  /** e.g. "Retry with". */
  heading?: string
  /** Opens upward, for pickers at the bottom of the page. */
  upward?: boolean
  /** Shows the Auto list, draggable. Left out (Retry with), only the Auto row is shown. */
  priority?: PriorityControls
}

/** What Auto would do with a reply sent now. */
function autoNote(priority: PriorityItem[]): string {
  const enabled = priority.filter((p) => p.enabled)
  const next = enabled.find((p) => p.free)
  if (next) return `Next: ${next.model_name}`
  if (enabled.some((p) => p.offered)) return 'All busy: waits for a free client'
  return 'None of these models are on your clients'
}

/** "2 clients · busy (1 queued)". */
function poolNote(m: PoolModel): string {
  const count = `${m.clients} client${m.clients === 1 ? '' : 's'}`
  if (m.free_clients === 0) return `${count} · busy${m.queued > 0 ? ` (${m.queued} queued)` : ''}`
  return `${count} · ${m.loaded_on > 0 ? 'loaded' : 'free'}`
}

/** "idle", "busy (2 queued)" or "offline". */
function clientStatus(c: PickerClient): string {
  if (!c.connected) return 'offline'
  if (!c.busy) return 'idle'
  return c.queued_for > 0 ? `busy (${c.queued_for} queued)` : 'busy'
}

function PriorityRow({ item, onToggle }: { item: PriorityItem; onToggle: (enabled: boolean) => void }) {
  const { attributes, listeners, setNodeRef, setActivatorNodeRef, transform, transition, isDragging } = useSortable({
    id: item.model,
  })
  const fit = item.best_fit === 'cpu' ? ' · CPU only' : item.best_fit === 'partial' ? ' · partly on GPU' : ''
  const state = !item.offered ? 'not on your clients' : `${item.free ? 'free now' : 'busy'}${fit}`
  return (
    <ListItem
      ref={setNodeRef}
      dense
      disableGutters
      sx={{
        pl: 1,
        pr: 1,
        // Vertical only: the list never moves sideways.
        transform: CSS.Translate.toString(transform && { ...transform, x: 0 }),
        transition,
        position: 'relative',
        zIndex: isDragging ? 1 : 'auto',
        bgcolor: isDragging ? 'action.selected' : undefined,
      }}
    >
      <IconButton
        ref={setActivatorNodeRef}
        {...attributes}
        {...listeners}
        aria-label={`Reorder ${item.model_name}`}
        // Big enough to touch, and the page doesn't scroll while dragging it.
        sx={{ cursor: 'grab', touchAction: 'none', width: 44, height: 44, flexShrink: 0 }}
      >
        <DragIndicatorIcon />
      </IconButton>
      <ListItemText
        primary={item.model_name}
        secondary={state}
        sx={{ opacity: item.offered && item.enabled ? 1 : 0.55, minWidth: 0, ml: 0.5 }}
        slotProps={{ primary: { noWrap: true }, secondary: { noWrap: true } }}
      />
      <Switch
        edge="end"
        checked={item.enabled}
        onChange={(e) => onToggle(e.target.checked)}
        slotProps={{ input: { 'aria-label': `Use ${item.model_name} for Auto` } }}
      />
    </ListItem>
  )
}

/** The Auto priority list: drag (or pick up with Space and move with the arrow keys) to reorder. */
function PriorityList({ items, controls }: { items: PriorityItem[]; controls: PriorityControls }) {
  const sensors = useSensors(
    useSensor(PointerSensor, { activationConstraint: { distance: 4 } }),
    useSensor(KeyboardSensor, { coordinateGetter: sortableKeyboardCoordinates }),
  )
  const name = (id: string | number) => items.find((i) => i.model === id)?.model_name ?? String(id)
  const position = (id: string | number) => items.findIndex((i) => i.model === id) + 1
  const announcements: Announcements = {
    onDragStart: ({ active }) => `Picked up ${name(active.id)}, position ${position(active.id)} of ${items.length}.`,
    onDragOver: ({ active, over }) => (over ? `${name(active.id)} is over position ${position(over.id)}.` : undefined),
    onDragEnd: ({ active, over }) =>
      over ? `${name(active.id)} dropped at position ${position(over.id)}.` : `${name(active.id)} dropped.`,
    onDragCancel: ({ active }) => `Reordering cancelled. ${name(active.id)} is back where it was.`,
  }
  const onDragEnd = ({ active, over }: DragEndEvent) => {
    if (!over || active.id === over.id) return
    const from = items.findIndex((i) => i.model === active.id)
    const to = items.findIndex((i) => i.model === over.id)
    if (from >= 0 && to >= 0) controls.onChange(arrayMove(items, from, to))
  }
  return (
    <DndContext
      sensors={sensors}
      collisionDetection={closestCenter}
      onDragEnd={onDragEnd}
      accessibility={{
        announcements,
        screenReaderInstructions: {
          draggable: 'To reorder, press Space or Enter to pick it up, the arrow keys to move it, and Space or Enter again to drop it. Escape cancels.',
        },
      }}
    >
      <SortableContext items={items.map((i) => i.model)} strategy={verticalListSortingStrategy}>
        <List dense disablePadding aria-label="Auto priority list, most capable first">
          {items.map((item) => (
            <PriorityRow
              key={item.model}
              item={item}
              onToggle={(enabled) =>
                controls.onChange(items.map((i) => (i.model === item.model ? { ...i, enabled } : i)))
              }
            />
          ))}
        </List>
      </SortableContext>
    </DndContext>
  )
}

function Choice({
  option,
  selected,
  primary,
  secondary,
  indent = false,
  icon,
  onPick,
}: {
  option: ModelOption
  selected: boolean
  primary: string
  secondary?: string
  indent?: boolean
  icon?: ReactNode
  onPick: (option: ModelOption) => void
}) {
  return (
    <ListItemButton selected={selected} onClick={() => onPick(option)} sx={{ pl: indent ? 4 : 2 }}>
      <ListItemIcon sx={{ minWidth: 32 }}>{selected ? <CheckIcon fontSize="small" /> : icon}</ListItemIcon>
      <ListItemText
        primary={primary}
        secondary={secondary}
        sx={{ minWidth: 0 }}
        slotProps={{ primary: { noWrap: true }, secondary: { noWrap: true } }}
      />
    </ListItemButton>
  )
}

const subheader = { lineHeight: 2.5, bgcolor: 'background.paper' }

type Section = 'auto' | 'models' | 'clients'

const sectionTitles: Record<Section, string> = { auto: 'Auto', models: 'Models', clients: 'Clients' }

/** Which submenu an option id lives in. */
function sectionOf(id: string | null): Section | null {
  if (!id) return null
  if (id === 'auto') return 'auto'
  if (id.startsWith('pool/')) return 'models'
  return 'clients'
}

/** A top-level row that opens one submenu. */
function SectionRow({
  title,
  summary,
  holdsSelection,
  icon,
  onOpen,
}: {
  title: string
  summary: string
  holdsSelection: boolean
  icon?: ReactNode
  onOpen: () => void
}) {
  return (
    <ListItemButton selected={holdsSelection} onClick={onOpen}>
      <ListItemIcon sx={{ minWidth: 32 }}>{holdsSelection ? <CheckIcon fontSize="small" /> : icon}</ListItemIcon>
      <ListItemText
        primary={title}
        secondary={summary}
        sx={{ minWidth: 0 }}
        slotProps={{ primary: { noWrap: true }, secondary: { noWrap: true } }}
      />
      <ChevronRightIcon fontSize="small" color="action" sx={{ ml: 1, flexShrink: 0 }} />
    </ListItemButton>
  )
}

/**
 * What a reply can be sent to. The top level has three submenus: Auto (with
 * the user's priority list), each model across their pool ("any client"), and
 * each client they can use. Busy entries are listed and selectable: sending
 * to them queues.
 */
export default function ModelMenu({
  anchor,
  onClose,
  choices,
  selectedId,
  onPick,
  heading,
  upward = false,
  priority,
}: Props) {
  const me = useAuth().user?.id
  const option = (id: string) => choices.options.find((o) => o.id === id)
  const pick = (o: ModelOption) => {
    onPick(o)
    onClose()
  }
  const auto = option('auto')

  // The open submenu; back to the top level each time the menu opens.
  const [section, setSection] = useState<Section | null>(null)
  const [openedFor, setOpenedFor] = useState(anchor)
  if (openedFor !== anchor) {
    setOpenedFor(anchor)
    if (anchor) setSection(null)
  }

  const selectedSection = sectionOf(selectedId)
  const selected = selectedId ? option(selectedId) : undefined
  const modelsSummary =
    selectedSection === 'models' && selected
      ? selected.label
      : `${choices.models.length} model${choices.models.length === 1 ? '' : 's'}`
  const clientsSummary =
    selectedSection === 'clients' && selected
      ? `${selected.detail} · ${selected.label}`
      : `${choices.clients.length} client${choices.clients.length === 1 ? '' : 's'}`

  return (
    <Popover
      anchorEl={anchor}
      open={anchor !== null}
      onClose={onClose}
      anchorOrigin={{ vertical: upward ? 'top' : 'bottom', horizontal: 'left' }}
      transformOrigin={{ vertical: upward ? 'bottom' : 'top', horizontal: 'left' }}
      slotProps={{
        paper: {
          // Scrolls inside itself, and never wider than a phone.
          sx: { width: 'min(380px, calc(100vw - 32px))', maxHeight: 'min(75vh, 640px)', overflowY: 'auto' },
        },
      }}
    >
      <List dense disablePadding>
        {heading && <ListSubheader sx={subheader}>{heading}</ListSubheader>}

        {section === null ? (
          <>
            <SectionRow
              title="Auto"
              summary={autoNote(choices.priority)}
              holdsSelection={selectedSection === 'auto'}
              icon={<AutoAwesomeIcon fontSize="small" color="action" />}
              onOpen={() => setSection('auto')}
            />
            <SectionRow
              title="Models"
              summary={modelsSummary}
              holdsSelection={selectedSection === 'models'}
              onOpen={() => setSection('models')}
            />
            <SectionRow
              title="Clients"
              summary={clientsSummary}
              holdsSelection={selectedSection === 'clients'}
              onOpen={() => setSection('clients')}
            />
          </>
        ) : (
          <ListSubheader sx={{ ...subheader, display: 'flex', alignItems: 'center', pl: 0.5 }}>
            <IconButton size="small" aria-label="Back" onClick={() => setSection(null)} sx={{ mr: 0.5 }}>
              <ArrowBackIcon fontSize="small" />
            </IconButton>
            {sectionTitles[section]}
          </ListSubheader>
        )}

        {section === 'auto' && (
          <>
            {auto && (
              <Choice
                option={auto}
                selected={selectedId === 'auto'}
                primary="Auto"
                secondary={autoNote(choices.priority)}
                icon={<AutoAwesomeIcon fontSize="small" color="action" />}
                onPick={pick}
              />
            )}
            {priority && choices.priority.length > 0 && (
              <Box sx={{ pb: 0.5 }}>
                <PriorityList items={choices.priority} controls={priority} />
                <Box sx={{ px: 2 }}>
                  <Button size="small" onClick={priority.onReset}>
                    Reset to defaults
                  </Button>
                </Box>
                {priority.error && (
                  <Alert severity="error" sx={{ mx: 1, my: 0.5 }}>
                    Couldn't save the Auto list: {priority.error}
                  </Alert>
                )}
              </Box>
            )}
          </>
        )}

        {section === 'models' && (
          <>
            {choices.models.length === 0 && (
              <ListItem>
                <Typography variant="body2" color="text.secondary">
                  None of your clients has a model ready.
                </Typography>
              </ListItem>
            )}
            {choices.models.map((m) => {
              const o = option(`pool/${m.model}`)
              return (
                o && (
                  <Choice
                    key={o.id}
                    option={o}
                    selected={selectedId === o.id}
                    primary={m.model_name}
                    secondary={poolNote(m)}
                    onPick={pick}
                  />
                )
              )
            })}
          </>
        )}

        {section === 'clients' && (
          <>
            {choices.clients.length === 0 && (
              <ListItem>
                <Typography variant="body2" color="text.secondary">
                  No clients yet: add one from Clients.
                </Typography>
              </ListItem>
            )}
            {choices.clients.map((c) => (
              <Box key={c.client_id} component="li" sx={{ listStyle: 'none', opacity: c.connected ? 1 : 0.55 }}>
                <List dense disablePadding aria-label={c.client_name}>
                  <ListItem sx={{ py: 0.25 }}>
                    <ListItemText
                      primary={c.client_name}
                      secondary={c.owner.user_id === me ? undefined : `${c.owner.username}'s`}
                      slotProps={{ primary: { noWrap: true, sx: { fontWeight: 500 } } }}
                      sx={{ minWidth: 0 }}
                    />
                    <Typography variant="caption" color="text.secondary" sx={{ ml: 1, flexShrink: 0 }}>
                      {clientStatus(c)}
                    </Typography>
                  </ListItem>
                  {c.models.map((m) => {
                    const o = option(`${c.client_id}/${m.model}`)
                    return (
                      o && (
                        <Choice
                          key={o.id}
                          option={o}
                          selected={selectedId === o.id}
                          primary={m.model_name}
                          secondary={m.state === 'loaded' ? 'loaded' : undefined}
                          indent
                          onPick={pick}
                        />
                      )
                    )
                  })}
                  {c.connected && c.models.length === 0 && (
                    <ListItem sx={{ pl: 4 }}>
                      <Typography variant="body2" color="text.secondary">
                        No models ready
                      </Typography>
                    </ListItem>
                  )}
                </List>
              </Box>
            ))}
          </>
        )}
      </List>
    </Popover>
  )
}
