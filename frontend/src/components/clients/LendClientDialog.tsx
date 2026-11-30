import Alert from '@mui/material/Alert'
import Button from '@mui/material/Button'
import Checkbox from '@mui/material/Checkbox'
import CircularProgress from '@mui/material/CircularProgress'
import Dialog from '@mui/material/Dialog'
import DialogActions from '@mui/material/DialogActions'
import DialogContent from '@mui/material/DialogContent'
import DialogContentText from '@mui/material/DialogContentText'
import DialogTitle from '@mui/material/DialogTitle'
import FormControlLabel from '@mui/material/FormControlLabel'
import TextField from '@mui/material/TextField'
import { useId, useState, type FormEvent } from 'react'
import { errorMessage, lendClient } from '../../api'

interface Props {
  open: boolean
  clientId: string
  clientName: string
  onClose: () => void
  /** After a loan is made, before the dialog closes: refresh the client list. */
  onLent: () => Promise<void>
}

/** Lends a client to another user, named exactly (there's no user directory). */
export default function LendClientDialog({ open, clientId, clientName, onClose, onLent }: Props) {
  const titleId = useId()
  const [username, setUsername] = useState('')
  const [pool, setPool] = useState(true)
  const [pending, setPending] = useState(false)
  const [error, setError] = useState<string | null>(null)

  // Every open starts clean, reset during render so the previous one never flashes.
  const [wasOpen, setWasOpen] = useState(open)
  if (open !== wasOpen) {
    setWasOpen(open)
    if (open) {
      setUsername('')
      setPool(true)
      setPending(false)
      setError(null)
    }
  }

  const submit = async (e: FormEvent) => {
    e.preventDefault()
    if (!username.trim() || pending) return
    setPending(true)
    setError(null)
    try {
      await lendClient(clientId, username.trim(), pool)
      await onLent()
      onClose()
    } catch (err) {
      // Unknown user, already lent to them, and so on: the server says which.
      setError(errorMessage(err))
    } finally {
      setPending(false)
    }
  }

  return (
    <Dialog open={open} onClose={() => !pending && onClose()} maxWidth="xs" fullWidth aria-labelledby={titleId}>
      <form onSubmit={submit}>
        <DialogTitle id={titleId}>Lend {clientName}</DialogTitle>
        <DialogContent>
          <DialogContentText variant="body2">
            They'll be able to chat with it and see its hardware, live usage and models. They can't rename it, delete
            it or change its models.
          </DialogContentText>
          <TextField
            value={username}
            onChange={(e) => setUsername(e.target.value)}
            label="Username"
            fullWidth
            // oxlint-disable-next-line jsx-a11y/no-autofocus
            autoFocus
            margin="dense"
            disabled={pending}
            autoComplete="off"
            slotProps={{ htmlInput: { autoCapitalize: 'none', spellCheck: false } }}
            sx={{ mt: 2 }}
          />
          <FormControlLabel
            control={<Checkbox checked={pool} onChange={(e) => setPool(e.target.checked)} disabled={pending} />}
            label="Also take their Auto and 'any client' replies"
            sx={{ mt: 1 }}
          />
          {error && (
            <Alert severity="error" sx={{ mt: 2 }}>
              {error}
            </Alert>
          )}
        </DialogContent>
        <DialogActions>
          <Button onClick={onClose} disabled={pending}>
            Cancel
          </Button>
          <Button
            type="submit"
            variant="contained"
            disabled={pending || !username.trim()}
            startIcon={pending ? <CircularProgress size={16} color="inherit" /> : undefined}
          >
            Lend
          </Button>
        </DialogActions>
      </form>
    </Dialog>
  )
}
