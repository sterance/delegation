//! Live, in-memory state: which clients are connected, each one's recent
//! metric samples and latest model inventory, and `last_seen_at` values not
//! yet flushed to SQLite.
//!
//! None of the samples are ever persisted. Restarting the server starts
//! with no connections and no history, and a new `epoch` tells the
//! dashboard its sequence numbers have reset.

use crate::config::MetricsLimits;
use crate::metrics;
use protocol::{GpuMetrics, Inventory, LocalModel, Metrics, ModelState, ServerMessage};
use rand::RngExt as _;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};
use tokio::sync::{mpsc, Notify};

/// Messages queued for one connection's socket beyond this are refused
/// rather than buffered without bound.
const OUTBOUND_QUEUE: usize = 64;

/// One accepted sample, as `GET /api/clients` returns it.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Sample {
    /// Server-wide: one counter across all clients, +1 per accepted sample.
    pub seq: u64,
    /// When the server received the tick, with milliseconds.
    pub received_at: String,
    pub cpu_percent: f32,
    pub ram_total_bytes: u64,
    pub ram_available_bytes: u64,
    pub swap_total_bytes: Option<u64>,
    pub swap_used_bytes: Option<u64>,
    pub gpus: Vec<GpuMetrics>,
    /// `null` when the client has no readable CPU sensor.
    pub cpu_temp_celsius: Option<f32>,
}

/// Handed to a connection task when it registers. `kick` fires when the
/// connection must close: the same client connected again, or it was
/// deleted from the dashboard. `outbound` carries messages other tasks
/// (chat requests) want written to this connection's socket.
pub struct ConnHandle {
    pub id: u64,
    pub kick: Arc<Notify>,
    pub outbound: mpsc::Receiver<ServerMessage>,
}

/// Where to send a message for a connected client: its connection id (to
/// match replies against), its outbound queue, and what models it has.
pub struct ConnSender {
    pub conn_id: u64,
    /// None until the client's first `model_inventory`.
    pub inventory: Option<Arc<Inventory>>,
    pub tx: mpsc::Sender<ServerMessage>,
}

impl ConnSender {
    /// The model, if the client has it.
    pub fn model(&self, id: &str) -> Option<&LocalModel> {
        self.inventory.as_ref()?.models.iter().find(|m| m.id == id)
    }
}

/// A model can answer chat in these states (a `loading` one will once it's
/// loaded, so a request for it waits rather than failing).
pub fn usable(state: ModelState) -> bool {
    matches!(state, ModelState::Available | ModelState::Loading | ModelState::Loaded)
}

#[derive(Debug, PartialEq)]
pub enum SampleOutcome {
    Accepted {
        seq: u64,
    },
    Rejected(String),
    /// The connection was replaced or kicked while this tick was in flight.
    NotConnected,
}

/// What `GET /api/clients` needs, read under one lock so `latest_seq` and the
/// samples agree: a sample is never newer than the cursor the dashboard
/// gets back, so it can't be skipped on the next poll.
pub struct Snapshot {
    pub latest_seq: u64,
    pub connected: HashMap<String, Vec<Sample>>,
    pub last_seen: HashMap<String, String>,
}

pub struct Live {
    /// Random per process start.
    pub epoch: String,
    /// Notified when a client connects, disconnects or sends a new
    /// inventory: the job scheduler's cue that a queued job may now have
    /// somewhere to go (it uses this as its one wake-up signal).
    pub changed: Arc<Notify>,
    limits: MetricsLimits,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    conns: HashMap<String, Conn>,
    last_seen: HashMap<String, LastSeen>,
    latest_seq: u64,
    next_conn_id: u64,
}

struct Conn {
    id: u64,
    kick: Arc<Notify>,
    outbound: mpsc::Sender<ServerMessage>,
    /// From the client's latest `model_inventory`; None until it sends one.
    inventory: Option<Arc<Inventory>>,
    samples: VecDeque<Sample>,
    last_accepted: Option<Instant>,
}

struct LastSeen {
    at: SystemTime,
    /// Changed since it was last written to SQLite.
    dirty: bool,
}

impl Live {
    pub fn new(limits: MetricsLimits) -> Self {
        let bytes: [u8; 8] = rand::rng().random();
        Live {
            epoch: bytes.iter().map(|b| format!("{b:02x}")).collect(),
            changed: Arc::new(Notify::new()),
            limits,
            inner: Mutex::new(Inner::default()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // Nothing here can panic mid-update, but don't let a poisoned lock
        // take the whole server down if something ever does.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Marks the client connected with an empty history. A connection the
    /// same client already had is kicked: the client only ever reconnects
    /// after giving up on the old one, even if the server hasn't noticed yet.
    pub fn register(&self, client_id: &str) -> ConnHandle {
        let mut inner = self.lock();
        inner.next_conn_id += 1;
        let id = inner.next_conn_id;
        let kick = Arc::new(Notify::new());
        let (outbound_tx, outbound) = mpsc::channel(OUTBOUND_QUEUE);
        let old = inner.conns.insert(
            client_id.to_string(),
            Conn {
                id,
                kick: kick.clone(),
                outbound: outbound_tx,
                inventory: None,
                samples: VecDeque::with_capacity(self.limits.history_samples),
                last_accepted: None,
            },
        );
        if let Some(old) = old {
            // notify_one stores a permit, so this lands even if the old task
            // isn't waiting on it right now.
            old.kick.notify_one();
        }
        touch(&mut inner, client_id);
        self.changed.notify_one();
        ConnHandle { id, kick, outbound }
    }

    /// Removes the connection and its history, if `conn_id` is still the
    /// client's current connection (a replaced one mustn't remove its
    /// successor). Returns whether it did.
    pub fn unregister(&self, client_id: &str, conn_id: u64) -> bool {
        let mut inner = self.lock();
        if inner.conns.get(client_id).is_some_and(|c| c.id == conn_id) {
            inner.conns.remove(client_id);
            self.changed.notify_one();
            true
        } else {
            false
        }
    }

    /// Replaces `conn_id`'s inventory. Returns false if that connection is
    /// no longer the client's current one.
    pub fn set_inventory(&self, client_id: &str, conn_id: u64, inventory: Inventory) -> bool {
        let mut inner = self.lock();
        match inner.conns.get_mut(client_id).filter(|c| c.id == conn_id) {
            Some(conn) => {
                conn.inventory = Some(Arc::new(inventory));
                self.changed.notify_one();
                true
            }
            None => false,
        }
    }

    /// A connected client's latest inventory.
    pub fn inventory(&self, client_id: &str) -> Option<Arc<Inventory>> {
        self.lock().conns.get(client_id)?.inventory.clone()
    }

    /// The client's current connection, if it's connected.
    pub fn sender(&self, client_id: &str) -> Option<ConnSender> {
        let inner = self.lock();
        inner.conns.get(client_id).map(|c| ConnSender {
            conn_id: c.id,
            inventory: c.inventory.clone(),
            tx: c.outbound.clone(),
        })
    }

    /// Every model a connected client could chat with right now, as
    /// (client_id, model).
    pub fn models(&self) -> Vec<(String, LocalModel)> {
        let inner = self.lock();
        inner
            .conns
            .iter()
            .filter_map(|(id, c)| Some((id, c.inventory.clone()?)))
            .flat_map(|(id, inv)| {
                inv.models
                    .iter()
                    .filter(|m| usable(m.state))
                    .map(|m| (id.clone(), m.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Any inbound frame: proof of life.
    pub fn touch(&self, client_id: &str) {
        touch(&mut self.lock(), client_id);
    }

    pub fn record_sample(&self, client_id: &str, conn_id: u64, m: Metrics, now: Instant) -> SampleOutcome {
        if let Err(reason) = metrics::validate(&m, &self.limits) {
            return SampleOutcome::Rejected(reason);
        }
        let mut inner = self.lock();
        let Inner { conns, latest_seq, .. } = &mut *inner;
        let Some(conn) = conns.get_mut(client_id).filter(|c| c.id == conn_id) else {
            return SampleOutcome::NotConnected;
        };
        if let Some(prev) = conn.last_accepted {
            let gap = now.saturating_duration_since(prev);
            if gap < self.limits.min_spacing {
                return SampleOutcome::Rejected(format!(
                    "arrived {} ms after the previous sample, less than {} ms",
                    gap.as_millis(),
                    self.limits.min_spacing.as_millis()
                ));
            }
        }
        *latest_seq += 1;
        let seq = *latest_seq;
        conn.last_accepted = Some(now);
        if conn.samples.len() >= self.limits.history_samples {
            conn.samples.pop_front();
        }
        conn.samples.push_back(Sample {
            seq,
            received_at: protocol::utc_timestamp(SystemTime::now(), true),
            cpu_percent: m.cpu_percent,
            ram_total_bytes: m.ram_total_bytes,
            ram_available_bytes: m.ram_available_bytes,
            swap_total_bytes: m.swap_total_bytes,
            swap_used_bytes: m.swap_used_bytes,
            gpus: m.gpus,
            cpu_temp_celsius: m.cpu_temp_celsius,
        });
        SampleOutcome::Accepted { seq }
    }

    /// Samples with `seq > since` for every connected client, oldest first.
    pub fn snapshot(&self, since: u64) -> Snapshot {
        let inner = self.lock();
        Snapshot {
            latest_seq: inner.latest_seq,
            connected: inner
                .conns
                .iter()
                .map(|(id, conn)| {
                    let samples = conn.samples.iter().filter(|s| s.seq > since).cloned().collect();
                    (id.clone(), samples)
                })
                .collect(),
            last_seen: inner
                .last_seen
                .iter()
                .map(|(id, seen)| (id.clone(), protocol::utc_timestamp(seen.at, false)))
                .collect(),
        }
    }

    /// The deleted-client path: closes its connection (if any) and drops its
    /// unflushed `last_seen_at`.
    pub fn forget(&self, client_id: &str) {
        let mut inner = self.lock();
        inner.last_seen.remove(client_id);
        if let Some(conn) = inner.conns.get(client_id) {
            conn.kick.notify_one();
        }
    }

    /// Every `last_seen_at` changed since the last flush, as (client_id,
    /// timestamp), marking them clean. `only` limits it to one client.
    pub fn take_dirty(&self, only: Option<&str>) -> Vec<(String, String)> {
        let mut inner = self.lock();
        inner
            .last_seen
            .iter_mut()
            .filter(|(id, seen)| seen.dirty && only.is_none_or(|only| only == id.as_str()))
            .map(|(id, seen)| {
                seen.dirty = false;
                (id.clone(), protocol::utc_timestamp(seen.at, false))
            })
            .collect()
    }

    /// Puts back rows a failed flush didn't write, so the next one retries.
    pub fn mark_dirty(&self, rows: &[(String, String)]) {
        let mut inner = self.lock();
        for (id, _) in rows {
            if let Some(seen) = inner.last_seen.get_mut(id) {
                seen.dirty = true;
            }
        }
    }
}

fn touch(inner: &mut Inner, client_id: &str) {
    inner.last_seen.insert(
        client_id.to_string(),
        LastSeen {
            at: SystemTime::now(),
            dirty: true,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    use std::time::Duration;

    fn live(history: usize) -> Live {
        Live::new(MetricsLimits {
            history_samples: history,
            min_spacing: Duration::from_millis(500),
            max_gpus: 16,
            max_string_len: 128,
        })
    }

    fn metrics(cpu: f32) -> Metrics {
        Metrics {
            sample_age_ms: 0,
            cpu_percent: cpu,
            ram_total_bytes: 10,
            ram_available_bytes: 5,
            swap_total_bytes: None,
            swap_used_bytes: None,
            gpus: vec![],
            cpu_temp_celsius: None,
        }
    }

    #[test]
    fn ring_buffer_trims_and_seq_is_server_wide() {
        let live = live(3);
        let a = live.register("a");
        let b = live.register("b");
        let t0 = Instant::now();
        for i in 0..5u32 {
            let t = t0 + Duration::from_secs(i.into());
            assert!(matches!(
                live.record_sample("a", a.id, metrics(i as f32), t),
                SampleOutcome::Accepted { .. }
            ));
            assert!(matches!(
                live.record_sample("b", b.id, metrics(50.0), t),
                SampleOutcome::Accepted { .. }
            ));
        }
        let snap = live.snapshot(0);
        assert_eq!(snap.latest_seq, 10);
        let a_samples = &snap.connected["a"];
        assert_eq!(a_samples.len(), 3, "trimmed to METRICS_HISTORY_SAMPLES");
        assert_eq!(a_samples.iter().map(|s| s.seq).collect::<Vec<_>>(), vec![5, 7, 9]);
        assert_eq!(a_samples[2].cpu_percent, 4.0);
        assert!(a_samples[0].received_at.ends_with('Z') && a_samples[0].received_at.contains('.'));

        let since = live.snapshot(8);
        assert_eq!(since.connected["a"].iter().map(|s| s.seq).collect::<Vec<_>>(), vec![9]);
        assert_eq!(since.connected["b"].iter().map(|s| s.seq).collect::<Vec<_>>(), vec![10]);
        assert!(live.snapshot(10).connected["a"].is_empty());
    }

    #[test]
    fn samples_closer_than_min_spacing_are_dropped() {
        let live = live(60);
        let c = live.register("c");
        let t0 = Instant::now();
        assert!(matches!(
            live.record_sample("c", c.id, metrics(1.0), t0),
            SampleOutcome::Accepted { seq: 1 }
        ));
        let too_soon = live.record_sample("c", c.id, metrics(2.0), t0 + Duration::from_millis(499));
        assert!(matches!(too_soon, SampleOutcome::Rejected(r) if r.contains("less than 500 ms")));
        // Measured from the last *accepted* sample.
        assert!(matches!(
            live.record_sample("c", c.id, metrics(3.0), t0 + Duration::from_millis(500)),
            SampleOutcome::Accepted { seq: 2 }
        ));
    }

    #[test]
    fn invalid_samples_are_rejected_without_using_a_seq() {
        let live = live(60);
        let c = live.register("c");
        assert!(matches!(
            live.record_sample("c", c.id, metrics(f32::NAN), Instant::now()),
            SampleOutcome::Rejected(_)
        ));
        assert_eq!(live.snapshot(0).latest_seq, 0);
        assert!(live.snapshot(0).connected["c"].is_empty());
    }

    #[test]
    fn reconnect_kicks_the_old_connection_and_disconnect_clears_history() {
        let live = live(60);
        let first = live.register("c");
        live.record_sample("c", first.id, metrics(1.0), Instant::now());
        let second = live.register("c");
        // The old connection's kick fired, and it can no longer add samples
        // or unregister its successor.
        assert!(futures_now(first.kick.notified()));
        assert_eq!(
            live.record_sample("c", first.id, metrics(1.0), Instant::now()),
            SampleOutcome::NotConnected
        );
        assert!(!live.unregister("c", first.id));
        assert!(
            live.snapshot(0).connected["c"].is_empty(),
            "new connection starts empty"
        );
        assert!(live.unregister("c", second.id));
        assert!(!live.snapshot(0).connected.contains_key("c"));
    }

    #[test]
    fn last_seen_is_tracked_dirty_until_taken() {
        let live = live(60);
        let _c = live.register("c");
        live.touch("d");
        assert!(live.snapshot(0).last_seen.contains_key("c"));

        let only_c = live.take_dirty(Some("c"));
        assert_eq!(only_c.len(), 1);
        assert_eq!(only_c[0].0, "c");
        let rest = live.take_dirty(None);
        assert_eq!(rest.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), vec!["d"]);
        assert!(live.take_dirty(None).is_empty(), "nothing changed since");

        live.mark_dirty(&rest);
        assert_eq!(live.take_dirty(None).len(), 1, "a failed flush is retried");
        live.touch("c");
        assert_eq!(live.take_dirty(None).len(), 1);

        live.forget("c");
        assert!(!live.snapshot(0).last_seen.contains_key("c"));
    }

    fn model(id: &str, state: ModelState) -> LocalModel {
        LocalModel {
            id: id.into(),
            display_name: id.to_uppercase(),
            backend: protocol::Backend::LlamaCpp,
            state,
            size_bytes: 1,
            context_length: None,
            meta: Default::default(),
            error: None,
            settings: Default::default(),
            run: None,
        }
    }

    #[test]
    fn inventories_follow_the_current_connection() {
        let live = live(60);
        let first = live.register("c");
        let inventory = Inventory {
            models: vec![
                model("ready", ModelState::Available),
                model("pulling", ModelState::Downloading),
                model("broken", ModelState::Failed),
            ],
            ..Inventory::default()
        };
        assert!(live.set_inventory("c", first.id, inventory.clone()));
        let usable: Vec<String> = live.models().into_iter().map(|(_, m)| m.id).collect();
        assert_eq!(usable, vec!["ready"], "only models that can answer");
        let sender = live.sender("c").unwrap();
        assert_eq!(sender.conn_id, first.id);
        assert_eq!(sender.model("pulling").map(|m| m.state), Some(ModelState::Downloading));
        assert!(sender.model("nope").is_none());
        assert_eq!(live.inventory("c").unwrap().models.len(), 3);

        // A reconnect starts with no inventory, and the old connection can't set it.
        let second = live.register("c");
        assert!(live.models().is_empty());
        assert!(live.inventory("c").is_none());
        assert!(!live.set_inventory("c", first.id, inventory));
        assert_eq!(live.sender("c").map(|s| s.conn_id), Some(second.id));

        live.unregister("c", second.id);
        assert!(live.sender("c").is_none());
    }

    #[tokio::test]
    async fn sender_reaches_the_connections_outbound_queue() {
        let live = live(60);
        let mut conn = live.register("c");
        live.sender("c")
            .unwrap()
            .tx
            .try_send(ServerMessage::ChatCancel { request_id: "r".into() })
            .unwrap();
        assert!(matches!(
            conn.outbound.recv().await,
            Some(ServerMessage::ChatCancel { request_id }) if request_id == "r"
        ));
    }

    /// Whether a `Notified` future is already complete (a stored permit).
    fn futures_now(fut: tokio::sync::futures::Notified<'_>) -> bool {
        let mut fut = std::pin::pin!(fut);
        let waker = std::task::Waker::noop();
        fut.as_mut().poll(&mut std::task::Context::from_waker(waker)).is_ready()
    }
}
