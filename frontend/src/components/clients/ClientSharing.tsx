import Alert from '@mui/material/Alert'
import Box from '@mui/material/Box'
import Button from '@mui/material/Button'
import Divider from '@mui/material/Divider'
import FormControlLabel from '@mui/material/FormControlLabel'
import Stack from '@mui/material/Stack'
import Switch from '@mui/material/Switch'
import Typography from '@mui/material/Typography'
import { useState } from 'react'
import { endLoan, errorMessage, setLoanPool, type Client, type Loan } from '../../api'
import ConfirmationModal from '../common/ConfirmationModal'
import LendClientDialog from './LendClientDialog'

interface Props {
  client: Client
  /** Refetches the client list. */
  refresh: () => Promise<void>
}

/** What a confirmation dialog is for. Kept after it closes so its text survives the close animation. */
type Ending = { kind: 'revoke'; loan: Loan } | { kind: 'give-back'; grantId: string }

/**
 * The expanded card's Sharing section: the owner lends the client and
 * manages its loans, the admin can revoke them, and a borrower can give it
 * back. Renders nothing when there's nothing to show (the admin's view of a
 * client that isn't lent).
 */
export default function ClientSharing({ client, refresh }: Props) {
  const [lendOpen, setLendOpen] = useState(false)
  const [ending, setEnding] = useState<Ending | null>(null)
  const [confirmOpen, setConfirmOpen] = useState(false)
  const [poolPending, setPoolPending] = useState<string | null>(null)
  const [poolError, setPoolError] = useState<string | null>(null)

  const borrowed = client.access === 'borrower' && client.loan !== null
  const showLoans = client.can_manage && (client.can_lend || client.loans.length > 0)
  if (!borrowed && !showLoans) return null

  const name = client.friendly_name
  const owner = client.owner.username

  const changePool = async (loan: Loan, pool: boolean) => {
    setPoolPending(loan.grant_id)
    setPoolError(null)
    try {
      await setLoanPool(client.client_id, loan.grant_id, pool)
      await refresh()
    } catch (err) {
      setPoolError(errorMessage(err))
    } finally {
      setPoolPending(null)
    }
  }

  const confirmEnd = async () => {
    if (!ending) return
    const grantId = ending.kind === 'revoke' ? ending.loan.grant_id : ending.grantId
    await endLoan(client.client_id, grantId)
    if (ending.kind === 'give-back') {
      // The card goes away with the refresh: let the dialog close first.
      void refresh()
    } else {
      await refresh()
    }
  }

  const askToEnd = (what: Ending) => {
    setEnding(what)
    setConfirmOpen(true)
  }

  return (
    <>
      <Divider sx={{ my: 1.5 }} />
      <Stack spacing={1}>
        <Stack direction="row" sx={{ alignItems: 'center', justifyContent: 'space-between' }}>
          <Typography variant="subtitle2">Sharing</Typography>
          {client.can_lend && (
            <Button size="small" onClick={() => setLendOpen(true)} aria-haspopup="dialog">
              Lend…
            </Button>
          )}
        </Stack>

        {borrowed ? (
          <Stack spacing={1} sx={{ alignItems: 'flex-start' }}>
            <Typography variant="body2" color="text.secondary">
              Lent to you by {owner}. Replies you send to it run on their computer.
            </Typography>
            <Button
              size="small"
              color="warning"
              variant="outlined"
              onClick={() => client.loan && askToEnd({ kind: 'give-back', grantId: client.loan.grant_id })}
            >
              Give back
            </Button>
          </Stack>
        ) : client.loans.length === 0 ? (
          <Typography variant="body2" color="text.secondary">
            Not lent to anyone.
          </Typography>
        ) : (
          <Stack spacing={1} component="ul" sx={{ listStyle: 'none', m: 0, p: 0 }} aria-label="Loans">
            {client.loans.map((loan) => (
              <Box
                component="li"
                key={loan.grant_id}
                sx={{ display: 'flex', flexWrap: 'wrap', alignItems: 'center', columnGap: 2, rowGap: 0.5 }}
              >
                <Typography variant="body2" sx={{ flex: '1 1 8rem', minWidth: 0, overflowWrap: 'anywhere' }}>
                  {loan.borrower.username}
                </Typography>
                {client.can_lend ? (
                  <FormControlLabel
                    control={
                      <Switch
                        size="small"
                        checked={loan.pool}
                        disabled={poolPending !== null}
                        onChange={(e) => void changePool(loan, e.target.checked)}
                      />
                    }
                    label={
                      <Typography variant="caption" color="text.secondary">
                        Also takes their Auto and 'any client' replies
                      </Typography>
                    }
                    sx={{ mr: 0 }}
                  />
                ) : (
                  <Typography variant="caption" color="text.secondary">
                    {loan.pool ? "Also takes their Auto and 'any client' replies" : 'Only replies sent to it'}
                  </Typography>
                )}
                <Button size="small" color="error" onClick={() => askToEnd({ kind: 'revoke', loan })}>
                  Stop lending
                </Button>
              </Box>
            ))}
          </Stack>
        )}
        {poolError && <Alert severity="error">{poolError}</Alert>}
      </Stack>

      {client.can_lend && (
        <LendClientDialog
          open={lendOpen}
          clientId={client.client_id}
          clientName={name}
          onClose={() => setLendOpen(false)}
          onLent={refresh}
        />
      )}

      <ConfirmationModal
        open={confirmOpen}
        title={
          ending?.kind === 'revoke'
            ? `Stop lending ${name} to ${ending.loan.borrower.username}?`
            : `Give back ${name}?`
        }
        message={
          ending?.kind === 'revoke'
            ? "Replies it's already writing for them will finish. Their replies waiting for this client will fail."
            : `You won't be able to use it until ${owner} lends it again.`
        }
        confirmLabel={ending?.kind === 'give-back' ? 'Give back' : 'Stop lending'}
        confirmColor={ending?.kind === 'give-back' ? 'warning' : 'error'}
        onConfirm={confirmEnd}
        onClose={() => setConfirmOpen(false)}
      />
    </>
  )
}
