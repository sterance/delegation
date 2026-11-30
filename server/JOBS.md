# The job queue

Every chat reply is a **job**: a unit of work for a client, kept in the
`jobs` table so a restart doesn't lose it. One scheduler places every job on
a client, whether it was sent to one client, to "any client" with a model,
or to Auto, and a job whose client disconnects, goes quiet or is lost to a server restart goes
back to the queue and runs again.

Chat replies are the first and so far the only job kind. The code is in
[`src/jobs/`](src/jobs/) (types and `can_move` in `mod.rs`, SQL and restart
recovery in `store.rs`, the queue in `scheduler.rs`, placement in `pick.rs`,
the HTTP API in `api.rs`) and [`src/replies.rs`](src/replies.rs), the
executor for chat replies. The tables are described in
[`DATABASE.md`](DATABASE.md).

```
HTTP send / retry ──► submit(job) ──► jobs table (queued) + hub
                                          │
              ┌───────────── scheduler ◄──┘  woken by: submit, attempt ended,
              │  picks an eligible client     client connected / inventory changed,
              │  for each queued job (FIFO)   timer (deadlines, backoff)
              ▼
       ReplyRunner::assign(job, client) ──► chat_request ──► client
              ▲                                                │
              └──── attempt ended (done / error / lost) ◄──────┘
                         │
                         ├─ completed / failed / cancelled ─► final
                         └─ lost, timed out, refused, interrupted
                              ├─ attempts left ─► back to queued (same job)
                              └─ none left     ─► orphaned (final)
```

The database is the source of truth. The scheduler keeps an in-memory index
of the queued jobs (and of which client each running one is on) and rebuilds
it from the database at startup.

## States

A job is in one of seven states. For a chat reply, `messages.status` always
holds the same value: every write changes the job and its message in one
transaction.

| State | Meaning |
|---|---|
| `queued` | Waiting for a client. |
| `assigned` | Sent to a client; nothing back yet (it may be loading the model). |
| `running` | The first piece of output has arrived. |
| `completed` | Final. The client finished. |
| `failed` | Final. The model or runtime reported an error, the reply grew too long, it waited in the queue past its deadline, or it was refused too many times. A person can Retry. |
| `cancelled` | Final. Stop, or its conversation or owner was deleted. |
| `orphaned` | Final. Its last attempt was lost (the client went away, went quiet, or the server restarted). The partial text is kept and a person can Retry. |

`can_move` in `src/jobs/mod.rs` is the single place that decides which
changes are legal; everything else is refused and logged.

| From | To |
|---|---|
| `queued` | `assigned`, `failed`, `cancelled`, `orphaned` |
| `assigned` | `running`, `completed`, `failed`, `cancelled`, `orphaned`, **`queued`** |
| `running` | `completed`, `failed`, `cancelled`, `orphaned`, **`queued`** |
| `failed`, `orphaned` | `queued` (manual Retry) |

The two moves in bold are the **re-queue**: the attempt ended without ending
the job.

## Targets and pools

A job is aimed at a target, chosen when it's sent:

- **`{ "kind": "client", "client_id", "model" }`**: directed. The job is a
  queue entry pinned to that client. It only ever runs there, and waits for
  it if it's busy or disconnected.
- **`{ "kind": "pool", "model" }`**: pooled, "any client". The job runs on
  the next free client in its owner's pool that offers the model. A Hub
  file's model id is derived from its repo and file name
  (`models::ids::model_id_for`), so the same model has the same id on every
  client, which is what makes this meaningful.
- **`{ "kind": "auto" }`**: Auto. The job runs on the most capable model in
  its owner's **priority list** that a free client in their pool offers
  (see "Auto" below). The browser sends no list: it's read from the
  database at submit.

All three go through the same queue and the same scheduler.

**Who is in a user's pool** is decided in `src/access.rs`
(`ClientAction::Pool`), like every other decision about clients:

- An ordinary user's pool is the clients they own, plus clients lent to
  them with the loan's `pool` switch on. A loan with it off gives `Use`
  only: the borrower can send replies straight to the client, but their
  pooled and Auto jobs never land there.
- The admin has access to everything, so the admin's pool is **every client
  in the deployment**: the admin's pooled and Auto jobs may run on anyone's
  client.

**Access decides where, never whether.** Access only decides which clients
a job may run on. It never lets a job jump the queue: the admin's jobs wait
in the same first-in, first-out queue as everyone else's, never interrupt or
pre-empt a running attempt, and take a client only when it has a free slot.
Nothing in the scheduler looks at the role.

Before anything is created, a send is checked (`check_target` in
`src/chat.rs`): a directed target must name a connected client the user may
use that offers the model (it may be busy); a pooled target needs at least
one connected client in the user's pool offering the model (409 "None of
your clients offer … right now" otherwise); an Auto target needs at least
one **enabled** model in the user's list offered by a connected client in
their pool (409 "None of the models in your Auto list are on your clients
right now." otherwise). So a job is never queued with nowhere to go. Busy
clients are fine: the job waits in the queue. And the queue must hold fewer
than `JOB_QUEUE_MAX` jobs (429 with `Retry-After`). The per-user and
per-conversation reply limits count queued replies as they always did.

## Auto

### The priority list

Each user has an Auto priority list (`user_model_priority`,
`src/models/priority.rs`): **what's installed in their pool**, most capable
first, each switched on or off. That's every model with a `client_models`
row on a client they can Pool, offline clients included, so the order
survives a client going offline; plus `echo` while `INFERENCE_ECHO_MODEL` is
on. A model the user has never ordered (one just installed) is slotted in at
its default position, switched on. Each model is named after its most
recently installed row.

Rows for models that are no longer on any of the user's clients are **kept
but hidden** (a `PUT` keeps them too, at their old positions): if the model
comes back, so does its place and its switch.

The two test models are installed models like any other. Turning
`INFERENCE_TEST_MODELS` off only stops new installs: copies already on
clients stay listed, usable and in Auto lists. That's unlike echo, which
`INFERENCE_ECHO_MODEL=false` hides everywhere: echo isn't a file anyone
chose to download, while hiding a 4.4 GiB model would strand it on the
client with no way to delete it from the dashboard.

The defaults come from one function, `models::priority::default_priority`,
using real numbers:

1. parameter count, largest first: the GGUF header's, else the Hub's, else
   parsed from the inventory's `ModelMeta.parameters` ("7B", "0.5B");
2. then bits per weight, most first: the file size × 8 / parameters, else
   parsed from the quantization name ("Q8_0" before "Q4_K_M");
3. then model id.

Models without a parameter count come after those with one, and `echo` is
always last. Where clients' rows for one model disagree, the one with header
facts wins, then the newest. With both test models installed that's the 7B
first, then the 0.5B, then `echo`.

`GET /api/me/model-priority` returns the list, in order, as
`[{ model, model_name, enabled, offered, free, best_fit }]`: `offered` when at
least one connected client in the user's pool offers the model, `free` when
one of those could take it right now, and `best_fit` the best fit level
(`gpu`, `partial`, `cpu`, `unknown`, `too_big`) among connected pool clients
that have it (null for `echo` and when none is connected). `PUT` takes `[{ model, enabled }]` in order
and replaces the user's rows in one transaction (an unknown or repeated id
is a 400; models left out keep their default position). `DELETE`
goes back to the defaults. Both answer with the list as `GET` does.

### Submitting

At submit (and at Retry), the enabled part of the list is snapshotted into
the job's `candidates_json`. Editing the list later doesn't change jobs
already queued. A Retry's default target is the job's original one, so an
Auto reply retries as Auto, with a fresh snapshot.

### Placement: fit, then capability, the best available now

On each pass, an Auto job makes up to **three passes** over its candidates
(`pick_auto` in `src/jobs/pick.rs`, over `pick`). In pass *t* (0, 1, 2) it
walks the candidates in order, considers only clients whose **fit tier**
(below) for that model is at most *t*, and takes the **first model that has
such a client free right now**, choosing the client with the same rules and
`pick` order as a pool job for that model.

- **Fit comes first.** A smaller model that fits a GPU beats a bigger one
  that would only run on a laptop's CPU, and a busy GPU sends the next job
  to the smaller model on another GPU rather than the bigger one on a CPU.
  The CPU (tier 2) is used only when nothing in tiers 0 and 1 is free.

- **Capability comes before warmth.** A free client with the 7B model cold
  beats a free client with the 0.5B model loaded. Within one model, warm
  still beats cold.
- **The best available now, not "wait for the best".** If nothing in the
  list is free, the job waits. It's placed as soon as any candidate frees
  up, even a lower one.
- Each attempt records the model it ran on (`job_attempts.model`, and the
  reply's `model`). A re-queued Auto job is placed again from the top of its
  list, so it can land on a different model than its first attempt.
- The history is trimmed to the chosen client and model at assignment, as
  for every job.

While it waits, `queue.waiting_for` is `a_free_client` when any candidate is
offered but busy, and `a_client` when none is offered. If it isn't placed in
time it fails with "No client offering a model in your Auto list was free
within {n} s."

## Placement

A single scheduler task makes every assignment, so two jobs can never take
the same last slot. It doesn't poll. It runs a pass when:

- a job was submitted or re-queued;
- an attempt ended;
- a client connected, disconnected or sent a new inventory;
- a deadline or a backoff came due.

Each pass walks the queued jobs oldest first (by when they last entered the
queue). A job that can't be placed is skipped, so it doesn't hold up the
jobs behind it.

A client is **eligible** for a job when all of these hold:

| Rule | Why |
|---|---|
| It's connected, and its inventory has the job's model `available`, `loading` or `loaded`. Echo counts only while `INFERENCE_ECHO_MODEL` is on. | It has to be able to answer now. |
| For a pinned job, it's the pinned client. For a pooled or Auto job, it's in the owner's pool, **checked again at every placement**. | Access can change while a job waits: a client deleted, later a loan revoked. |
| Its active attempts are fewer than `INFERENCE_MAX_CONCURRENT`. | That's how many replies a client generates at once; the server sends every client the same value in `welcome`. One more would be refused. |
| All of its active attempts use the job's model. | llama.cpp loads one model at a time. A request for another model mid-reply fails with `BusyWithAnotherModel`. |
| The job's `not_before` has passed. | Backoff after a refusal. |

Among eligible clients, `pick` (`src/jobs/pick.rs`, a pure function with its
own tests) chooses in this order:

1. **Not the client that just lost this job**, unless it's the only eligible
   one. Whatever lost it there (a flaky link, a wedged runtime) may happen
   again; but if it's the only choice, it may simply have reconnected.
2. **The best fit tier.** 0: the model fits on the GPU (or its fit is
   unknown); 1: partly on the GPU; 2: CPU only, or probably too big. A cold
   GPU beats a warm CPU. Nothing is excluded for it: the estimate
   (`src/models/fit.rs`) can be wrong, and the client is the one that
   refuses. Pinned jobs are unaffected (always tier 0). Tiers are cached per
   (client, model) and worked out again when the client's `info` or
   inventory arrives, or a model is installed on it.
3. **The model already `loaded`, then `loading`, then `available`.** A warm
   model answers in seconds; a cold one can take a minute to load.
4. **Fewest active attempts.**
5. **Idle longest**, which spreads the load, then `client_id`, so the choice
   is deterministic.

(The spec listed "not the client that just lost it" third. It's first here so
that it holds even when that client is the only one with the model loaded,
which is the common case right after a timeout.)

Assignment (`ReplyRunner::assign`) trims the history to that client's
context for that model, which is why it happens at assignment and not at
submit; creates the attempt; writes the job, the message and a
`job_attempts` row in one transaction; and sends `chat_request`.

A queued job that isn't placed within `JOB_QUEUE_TIMEOUT_SECS` of entering
the queue fails: "No client offering {model} was free within {n} s." for a
pooled job, "{client} wasn't free (or connected) within {n} s." for a pinned
one. A pinned job whose client is deleted fails at once.

While a job waits, the reply's stream carries
`queue: { position, waiting_for, client_label }`. `position` is 1-based among
the queued jobs that may use one of the same clients; it's an approximation,
since it ignores which model each wants and where each will end up.
`waiting_for` is `a_free_client` when clients that could run the job are
connected but busy, and `a_client` when none is.

## Attempts and outcomes

Each time a job is sent to a client is an **attempt**, with a new
`attempt_id` (sent as the request's `request_id`) and a row in
`job_attempts`. Every attempt ends with exactly one outcome.

| Cause | Outcome | What happens to the job |
|---|---|---|
| `chat_done` | `completed` | `completed` (final). |
| `chat_error` from the model or runtime | `failed` | `failed` (final). Not retried automatically, because the same input usually fails the same way. A person can Retry. |
| Stop, or the conversation or user was deleted | `cancelled` | `cancelled` (final). |
| The reply grew past `CHAT_MAX_REPLY_CHARS` | `failed` | `failed` (final). |
| The client's connection closed | `lost` | Re-queued if attempts remain, else `orphaned`. |
| Nothing from the client for `CHAT_IDLE_TIMEOUT_MS` | `timed_out` | `chat_cancel` is sent, then re-queued if attempts remain, else `orphaned`. |
| The client refused because it's busy, or its outbound queue was full | `refused` | Re-queued with `not_before = now + JOB_REFUSED_BACKOFF_MS`. Doesn't use up an attempt. After `JOB_MAX_REFUSALS` refusals in a row the job fails, so a confused client can't loop forever. |
| The server restarted mid-attempt | `interrupted` | Re-queued at startup if attempts remain, else `orphaned`. |

**Re-queueing** a job, in one write:

- it goes from `assigned` or `running` back to `queued`;
- the reply's partial text is cleared: the next attempt starts again;
- the message's client, client label and model are cleared;
- `queued_at` is set to now, so it re-enters the queue at the back;
- `deadline_at` is set to now plus `JOB_QUEUE_TIMEOUT_SECS`.

The reply's hub survives, so streams stay attached: they get a `requeued`
event (`{ attempt, max_attempts, reason, previous_client_label }`), then a
`status` (queued), then the fresh reply.

**Pinned jobs re-queue to the same client.** A pinned job whose client
dropped waits for it to reconnect, up to the deadline. Clients reconnect
within seconds after a network blip or a restart, so this turns most manual
retries into automatic ones.

**Attempts.** `JOB_MAX_ATTEMPTS` counts every attempt that reached a client,
except refusals. When the last one is lost, the job ends `orphaned` with an
error that says so: "The client disconnected before the reply finished (3
attempts)." A manual Retry gives the job a fresh budget:
`max_attempts = attempts + JOB_MAX_ATTEMPTS`. By default it keeps the job's
original target, so a pooled reply retries pooled.

**Refusals** come from the client's `chat_error`, which carries an optional
`code` (`protocol::ChatErrorCode`):

| `code` | Treated as |
|---|---|
| `busy`, `busy_with_another_model` | `refused` |
| `model_unavailable` | `refused` for a pooled or Auto job (another client may have the model); `failed` for a pinned one |
| none (an older client), or `other` | `failed`, as before the queue existed |

A server with the queue works with clients that don't send a code: their
errors are failures, as they always were. Deploy the server first, then the
clients.

## Stale results

Chunks and endings are applied only from a job's **current attempt**, on the
connection that attempt was sent to. Anything else is dropped and logged at
debug level. Re-queueing needs nothing more than that: a client that
reconnects and keeps sending for an attempt that has since been re-queued is
talking about an attempt that isn't current, so its chunks, and even its
`chat_done`, are ignored, and the reply being generated elsewhere isn't
affected.

## Restart recovery

`store::recover` runs at startup, before anything is served. Nothing is
running any more, so for each active job:

- its open attempt is closed as `interrupted`;
- if attempts remain, it goes back to `queued` (text cleared, fresh
  deadline);
- otherwise it ends `orphaned`, with "Interrupted by a server restart",
  keeping its partial text.

Every queued job then gets a fresh deadline and is loaded into the
scheduler. Clients take a few seconds to reconnect after a restart (their
backoff tops out at `RECONNECT_BACKOFF_MAX_MS`, 30 s by default); jobs simply
wait for them.

The migration that added the job tables only adds tables, so a deploy that
fails its health check rolls back to a build that knows nothing about jobs.
That build orphans active replies on its own startup and creates replies
without jobs. Recovery handles what it leaves behind:

- A reply that's active but has no job is orphaned, as that build would.
- Where a job is active but its reply has already finished, the reply wins:
  its status is copied to the job, the job's open attempt is closed as
  `interrupted`, and nothing is re-queued.

A reply from before the queue has no job; retrying it creates one.

## Settings

| Setting | Default | Range | Meaning |
|---|---|---|---|
| `JOB_QUEUE_TIMEOUT_SECS` | `120` | 5–3600 | How long a job may wait in the queue each time it's queued |
| `JOB_MAX_ATTEMPTS` | `3` | 1–10 | Attempts per submit or Retry, refusals not counted |
| `JOB_MAX_REFUSALS` | `5` | 1–50 | Refusals in a row before the job fails |
| `JOB_REFUSED_BACKOFF_MS` | `2000` | 100–60000 | Wait after a refusal before that job can be placed again |
| `JOB_QUEUE_MAX` | `200` | 1–10000 | Queued jobs across all users before submits get 429 |

`JOB_QUEUE_TIMEOUT_SECS` × 1000 must be at least `RECONNECT_BACKOFF_MAX_MS` +
`LIVENESS_TIMEOUT_MS`, checked at startup. Otherwise a pinned job could fail
before its client finishes even one reconnect cycle. With the defaults
that's 120 000 ≥ 34 000.

Related settings from elsewhere: `INFERENCE_MAX_CONCURRENT` (slots per
client), `CHAT_IDLE_TIMEOUT_MS` (when a quiet attempt times out), and
`CHAT_MAX_ACTIVE_REPLIES_PER_USER`.

## API

- `POST /api/conversations/{id}/messages` and
  `POST /api/messages/{id}/retry` take any of the three targets.
- `GET /api/chat/models` returns the picker's three sections,
  `{ auto, models, clients }`. Everything the user can send to is listed,
  busy or not, because sending to something busy simply queues:
  - `auto.priority`: the user's priority list, as
    `GET /api/me/model-priority` returns it;
  - `models`: each model offered in a usable state by at least one
    connected client in the user's pool, with `clients`, `free_clients`,
    `loaded_on` and `queued` (queued jobs naming it);
  - `clients`: every client the user can Use (for the admin, every client,
    with its `owner`), with `connected`, `busy` (no free slot) and
    `queued_for`. A connected client lists its usable models; a
    disconnected one is listed with `connected: false` and no models,
    because inventories only exist while connected.
- `GET`, `PUT` and `DELETE /api/me/model-priority`: the Auto priority list
  (see "Auto").
- Messages carry `target_kind` (`client`, `pool` or `auto`), so the
  dashboard can show "Auto → {model}" for a reply that ran under Auto.
- `GET /api/jobs?status=active|recent&limit=`: the user's jobs, each with
  its attempts (client label, model, times, outcome, error), how long it
  waited in the queue and how long its newest attempt ran. The admin can add
  `all=1` for everyone's. `GET /api/jobs/{id}` returns one. Both return
  metadata and the conversation id only, never message text.
- `GET /api/clients` reports `active_jobs` (attempts running on each client)
  and `queued_for` (queued jobs pinned to it).

## Adding a second job kind

Not built, but the queue is meant to carry other work (batch prompts,
non-inference GPU jobs). What it would take:

**On the server**

- A `JobKind` variant, and a migration that rebuilds `jobs` to extend the
  `kind` CHECK list (the test that compares the lists with the enums fails
  until there is one). Its jobs need their own subject instead of
  `message_id`, which is why that column is nullable and required only for
  `chat_reply`.
- An **executor**: what `ReplyRunner` is for chat replies. It creates the
  job row, calls `Scheduler::enqueue`, and implements what the scheduler
  calls back: `assign` (start an attempt on the chosen client and send the
  request), `fail_queued` (the job ran out of time in the queue) and
  `queue_changed`. It calls `Scheduler::release` when a job ends and
  `enqueue` again to re-queue it. `Scheduler::pass` dispatches a placement
  to the executor for its kind.
- Its writes must change `jobs` and `job_attempts` the way the reply
  runner's do, through one writer, so `store::recover` and the jobs API keep
  working. `recover` re-queues by job; the part that resets the reply's
  message is specific to `chat_reply` and needs a counterpart.
- If the kind needs more than "offers the model" (minimum VRAM, say), that
  goes in `requirements_json` and becomes one more eligibility rule when the
  scheduler builds its candidates.

**On the client**

- A new request message in `protocol/` (and its progress, result and error
  messages), as the inference spec planned, and a new method on `Inference`
  to run it.
- The session routes the request to that method the way it routes
  `chat_request` to `chat::respond`, and reports `busy` with a code so the
  server re-queues instead of failing.

**In between**

- `ws.rs` hands the new result messages to the executor.
- The stale-result rule (current attempt, on the connection it was sent to)
  applies unchanged.
- The dashboard's Jobs page shows any kind; it only needs a label for it.

## Lending and fairness

Access is checked again at every placement (`access::placement_clients`),
so revoking a loan, or switching its `pool` flag off, stops new placements
of the borrower's jobs on that client straight away. When a loan ends
(revoked by the owner or the admin, or given back by the borrower):

| The borrower's job | What happens |
|---|---|
| Running or assigned on the client (any target) | It finishes. The attempt isn't interrupted. |
| Queued, pinned to the client | Fails now with "{owner} stopped lending {client} to you." (or "You gave back {client}." if the borrower ended it). |
| Queued, pooled or Auto | Stays queued. It won't be placed on the client again, so it runs on another client in the borrower's pool, or times out after `JOB_QUEUE_TIMEOUT_SECS` as usual. |
| Running, then lost (disconnect or timeout) after the loan ended | Re-queued as usual. A pinned one then fails at the next placement ("You can no longer use that client."); a pooled one goes elsewhere. |

Why running attempts finish:

- Access decides where a job may start, never whether it runs. A running
  attempt was placed legitimately.
- A reply is bounded by `INFERENCE_MAX_TOKENS`, `CHAT_MAX_REPLY_CHARS` and
  the idle timeout, so the owner waits at most one reply per running
  attempt, and at most `CHAT_MAX_ACTIVE_REPLIES_PER_USER` of those.
- Stopping mid-reply throws away work that has to be redone elsewhere. A
  clean stop that doesn't use up an attempt would also need a new
  `AttemptOutcome` variant, and so a table-rebuild migration of
  `job_attempts`, for little gain.
- An owner who needs the machine *now* already has a hard stop: quitting the
  client app closes the connection, and the "lost" path re-queues pooled
  replies elsewhere.

The DELETE removes the loan's row first, then fails the borrower's queued
pinned replies (`Replies::fail_queued_pinned_to`, which also takes them out
of the scheduler's queue). A placement pass that runs in between fails them
with the scheduler's "You can no longer use that client." instead.

Placement is first in, first out across all users, with no priorities or
preemption, the admin included: access decides where a job may run, never
whether it goes first. The admin's pool is every client, so the admin's jobs
compete with owners for their clients, and simply wait their turn. Owners
and borrowers now compete for a lent client in the same way. At most
`CHAT_MAX_ACTIVE_REPLIES_PER_USER` of a borrower's replies can be running or
queued at once, which bounds how many of them can occupy it. There's no
fairness between owners and borrowers yet (such as owners first on their own
clients).

Also out of scope for now: hardware requirements beyond "offers the model",
a per-client concurrency limit, installing a model on an idle client so it
can take queued work, and splitting one job across clients.
