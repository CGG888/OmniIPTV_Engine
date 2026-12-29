//! Server-side no-data watchdog + automatic source failover.
//!
//! Every poll interval (config `[failover.watchdog] poll_interval_ms`, default
//! 2000 ms) it samples the front-server channel registry. A multicast group
//! that is being watched (`subscribers > 0`) but whose `packets/bytes` do not
//! grow for `no_data_polls` consecutive polls (default 3 → ≈6 s) is a "no
//! data" source:
//!
//! * the verdict is **persisted** per (channel, source index) into
//!   `channel_source_status.data_state` so it survives the channel draining or
//!   an engine restart (the console can still show "this source had no data");
//! * the engine then automatically switches that channel to its next available
//!   eligible source according to the role/ownership policy (official sources
//!   first, same operator by default; supplemental and cross-operator fallback
//!   require explicit opt-in). Manual console switches keep their next-source
//!   semantics. Both paths respect the circuit breaker; per-channel auto-switch cooldown
//!   `switch_cooldown_ms`, default 30 s) and kicks viewers of the dead group —
//!   the console player auto-retries the channel's *current* active source on
//!   EOF/error.
//!
//! Recovery: once a watched group starts growing again after having been
//! flagged, `data_state` is reset to `ok` so stale red marks do not linger.
//!
//! The per-tick work is split in two phases so no std MutexGuard is held
//! across an `.await` (the spawned future must stay Send).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::source_plane::{SourceKey, SourcePlane};
use omni_core_logic::channel_manager::{FailoverOrchestrator, WatchdogTunables};
use omni_core_network::{parse_multicast_addr, ChannelRegistry, SourceAddr, SourcePolicy};
use sqlx::{Pool, Sqlite};
use tokio::sync::RwLock;

type GroupKey = (String, u16);

/// Per-source streak for the unicast source-plane watchdog.
#[derive(Default)]
struct UniPrev {
    streak: u32,
    bad_persisted: bool,
    ok_written: bool,
}

#[derive(Default)]
struct Prev {
    packets: u64,
    bytes: u64,
    streak: u32,
    bad_persisted: bool,
    /// Whether an ok marker was already written for this streaming session
    /// (so sustained traffic does not rewrite the row every poll).
    ok_written: bool,
}

struct WatchdogInner {
    prev: Mutex<HashMap<GroupKey, Prev>>,
    /// Unicast source-plane streaks, keyed by `(channel, source index)`.
    uni_prev: Mutex<HashMap<SourceKey, UniPrev>>,
    last_switch: Mutex<HashMap<u32, Instant>>,
    stopped: Arc<AtomicBool>,
}

/// Immutable snapshot of the watchdog tunables taken at the top of each poll
/// round, so the shared handle is never held across a sleep/await.
#[derive(Debug, Clone, Copy)]
pub struct TunablesSnapshot {
    pub poll_interval_ms: u64,
    pub no_data_polls: u32,
    pub switch_cooldown_ms: u64,
}

/// What the watchdog decided during phase 1 (no awaits allowed there).
enum Action {
    /// Persist a bad verdict for (channel, source index). idx resolved later.
    PersistBad {
        cid: u32,
        addr: SourceAddr,
        kind: &'static str,
    },
    /// Real data is flowing again (or for the first time this session):
    /// write/refresh the ok marker (clears any previous bad verdict too).
    MarkOk { cid: u32, addr: SourceAddr },
    /// Switch the channel to its next available source and kick old viewers.
    Switch { cid: u32, old: Option<SourceAddr> },
    /// Persist a bad verdict for a unicast source-plane entry.
    PersistBadUni { key: SourceKey, kind: &'static str },
    /// Persist the ok marker for a unicast source-plane entry.
    MarkOkUni { key: SourceKey },
    /// Switch a channel whose active unicast source stalled/failed and tear
    /// down its shared upstream so viewers reconnect to the new active source.
    SwitchUni { cid: u32, key: SourceKey },
}

pub fn spawn(
    db: Pool<Sqlite>,
    channel_manager: Arc<RwLock<FailoverOrchestrator>>,
    registry: Arc<ChannelRegistry>,
    policy: Arc<SourcePolicy>,
    tunables: Arc<RwLock<WatchdogTunables>>,
    source_plane: Arc<SourcePlane>,
) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let inner = Arc::new(WatchdogInner {
        prev: Mutex::new(HashMap::new()),
        uni_prev: Mutex::new(HashMap::new()),
        last_switch: Mutex::new(HashMap::new()),
        stopped: Arc::clone(&stop),
    });
    let wd = Arc::clone(&inner);

    tokio::spawn(async move {
        loop {
            // Re-read the (runtime-adjustable) tunables every round. Build the
            // snapshot from the guard's fields (auto-deref) so no lock guard is
            // held across the sleep below.
            let snapshot = {
                let guard = tunables.read().await;
                TunablesSnapshot {
                    poll_interval_ms: guard.poll_interval_ms,
                    no_data_polls: guard.no_data_polls,
                    switch_cooldown_ms: guard.switch_cooldown_ms,
                }
            };
            tokio::time::sleep(Duration::from_millis(snapshot.poll_interval_ms)).await;
            if wd.stopped.load(Ordering::Relaxed) {
                break;
            }
            tick(
                &db,
                &channel_manager,
                &registry,
                &policy,
                &source_plane,
                &wd,
                &snapshot,
            )
            .await;
        }
    });
    stop
}

#[allow(clippy::too_many_arguments)]
async fn tick(
    db: &Pool<Sqlite>,
    cm: &Arc<RwLock<FailoverOrchestrator>>,
    registry: &Arc<ChannelRegistry>,
    policy: &Arc<SourcePolicy>,
    plane: &Arc<SourcePlane>,
    wd: &Arc<WatchdogInner>,
    tunables: &TunablesSnapshot,
) {
    let snap = registry.snapshot();
    let mut actions: Vec<Action> = Vec::new();
    let mut switched_now: Vec<u32> = Vec::new();
    let mut seen: std::collections::HashSet<GroupKey> = Default::default();

    // ---- Phase 1: collect decisions (sync only) ----------------------------
    {
        let mut prev_map = match wd.prev.lock() {
            Ok(m) => m,
            Err(_) => return,
        };
        let last_switch = match wd.last_switch.lock() {
            Ok(m) => m,
            Err(_) => return,
        };

        for ch in &snap.channels {
            if ch.lifecycle != "active" || ch.subscriber_count == 0 {
                continue;
            }
            let key = (ch.multicast_ip.to_string(), ch.port);
            seen.insert(key.clone());
            let pk = ch.packets_total;
            let bt = ch.bytes_total;

            let entry = prev_map.entry(key.clone()).or_insert_with(Prev::default);
            let grew = pk > entry.packets || bt > entry.bytes;
            let had_data = bt > 0 || pk > 0 || entry.bytes > 0 || entry.packets > 0;
            entry.packets = pk;
            entry.bytes = bt;

            let addr = SourceAddr::new(ch.multicast_ip, ch.port);
            let resolved = policy.resolve_channel(addr);

            if grew {
                // Actual data is being delivered to viewers. Mark the source
                // ok once per streaming session (covers external players too:
                // the engine observes their traffic and updates the badge,
                // without needing the in-page player report).
                if entry.bad_persisted || !entry.ok_written {
                    entry.bad_persisted = false;
                    entry.ok_written = true;
                    if let Some((cid, _)) = resolved {
                        actions.push(Action::MarkOk { cid, addr });
                    }
                }
                entry.streak = 0;
                continue;
            }
            entry.ok_written = false; // next data resume should re-mark ok
            entry.streak = entry.streak.saturating_add(1);
            if entry.streak < tunables.no_data_polls {
                continue;
            }

            let Some((cid, is_active)) = resolved else {
                continue;
            };
            if !is_active {
                continue; // only auto-switch the channel's ACTIVE multicast
            }

            if !entry.bad_persisted {
                entry.bad_persisted = true;
                let kind: &'static str = if had_data { "stalled" } else { "nodata" };
                actions.push(Action::PersistBad { cid, addr, kind });
            }

            if switched_now.contains(&cid) {
                continue;
            }
            let switch_cooldown = Duration::from_millis(tunables.switch_cooldown_ms);
            let cooled = last_switch
                .get(&cid)
                .map(|t| t.elapsed() >= switch_cooldown)
                .unwrap_or(true);
            if !cooled {
                continue;
            }
            let old = policy.active_of(cid);
            actions.push(Action::Switch { cid, old });
            switched_now.push(cid);
        }

        prev_map.retain(|k, _| seen.contains(k));
    }

    // ---- Phase 1b: unicast source-plane decisions (sync only) --------------
    {
        let active = plane.active_keys();
        let mut uni = match wd.uni_prev.lock() {
            Ok(m) => m,
            Err(_) => return,
        };
        let last_switch = match wd.last_switch.lock() {
            Ok(m) => m,
            Err(_) => return,
        };
        let mut seen_uni: std::collections::HashSet<SourceKey> = Default::default();
        for (key, verdict) in active {
            seen_uni.insert(key);
            let entry = uni.entry(key).or_default();
            match verdict {
                "ok" => {
                    entry.streak = 0;
                    if entry.bad_persisted || !entry.ok_written {
                        entry.bad_persisted = false;
                        entry.ok_written = true;
                        actions.push(Action::MarkOkUni { key });
                    }
                }
                "stalled" | "failed" => {
                    entry.ok_written = false;
                    entry.streak = entry.streak.saturating_add(1);
                    if entry.streak < tunables.no_data_polls {
                        continue;
                    }
                    if !entry.bad_persisted {
                        entry.bad_persisted = true;
                        let kind: &'static str = if verdict == "failed" {
                            "failed"
                        } else {
                            "stalled"
                        };
                        actions.push(Action::PersistBadUni { key, kind });
                    }
                    if switched_now.contains(&key.channel_id) {
                        continue;
                    }
                    let switch_cooldown = Duration::from_millis(tunables.switch_cooldown_ms);
                    let cooled = last_switch
                        .get(&key.channel_id)
                        .map(|t| t.elapsed() >= switch_cooldown)
                        .unwrap_or(true);
                    if !cooled {
                        continue;
                    }
                    actions.push(Action::SwitchUni {
                        cid: key.channel_id,
                        key,
                    });
                    switched_now.push(key.channel_id);
                }
                _ => {}
            }
        }
        uni.retain(|k, _| seen_uni.contains(k));
    }

    // ---- Phase 2: apply decisions (awaits allowed here) --------------------
    for act in actions {
        match act {
            Action::PersistBad { cid, addr, kind } => {
                if let Some(i) = source_index_of(cm, cid, addr).await {
                    persist_verdict(db, cid, i, kind).await;
                }
            }
            Action::MarkOk { cid, addr } => {
                if let Some(i) = source_index_of(cm, cid, addr).await {
                    mark_ok(db, cid, i).await;
                }
            }
            Action::PersistBadUni { key, kind } => {
                persist_verdict(db, key.channel_id, key.source_index, kind).await;
            }
            Action::MarkOkUni { key } => {
                mark_ok(db, key.channel_id, key.source_index).await;
            }
            Action::SwitchUni { cid, key } => {
                let switched = cm.write().await.switch_to_next_fallback(cid).await;
                if switched == Some(true) {
                    crate::state::refresh_policy_from(cm, policy).await;
                    // Drop the shared upstream so viewers reconnect through
                    // `/stream/:id` (or the keyed `/play/` entry) and pick up
                    // the channel's new active source.
                    plane.drop_upstreams(key);
                    tracing::info!(
                        "auto-failover: channel {} unicast source {} stalled/failed -> switched (shared upstream closed)",
                        cid,
                        key.source_index
                    );
                    if let Ok(mut ls) = wd.last_switch.lock() {
                        ls.insert(cid, Instant::now());
                    }
                } else {
                    tracing::warn!(
                        "auto-failover: channel {} unicast source stalled/failed but switch failed (breaker/no backup)",
                        cid
                    );
                    if let Ok(mut ls) = wd.last_switch.lock() {
                        ls.insert(cid, Instant::now());
                    }
                }
            }
            Action::Switch { cid, old } => {
                let switched = cm.write().await.switch_to_next_fallback(cid).await;
                if switched == Some(true) {
                    crate::state::refresh_policy_from(cm, policy).await;
                    if let Some(o) = old {
                        let n = registry.kick_addr(o.multicast_ip, o.port);
                        tracing::info!(
                            "auto-failover: channel {} no-data on {}:{} -> switched (kicked {} viewer group(s))",
                            cid, o.multicast_ip, o.port, n
                        );
                    } else {
                        tracing::info!("auto-failover: channel {} no-data -> switched", cid);
                    }
                    if let Ok(mut ls) = wd.last_switch.lock() {
                        ls.insert(cid, Instant::now());
                    }
                } else {
                    tracing::warn!(
                        "auto-failover: channel {} no-data but switch failed (breaker/no backup)",
                        cid
                    );
                    if let Ok(mut ls) = wd.last_switch.lock() {
                        ls.insert(cid, Instant::now()); // avoid tight retry loop
                    }
                }
            }
        }
    }
}

/// 0-based index of a multicast address inside the channel's source list
/// (`channel_source_status.source_index` uses that index).
async fn source_index_of(
    cm: &Arc<RwLock<FailoverOrchestrator>>,
    cid: u32,
    addr: SourceAddr,
) -> Option<u32> {
    let channels = cm.read().await.get_channels().await;
    let c = channels.iter().find(|c| c.id == cid)?;
    let i = c
        .sources
        .iter()
        .position(|s| parse_multicast_addr(&s.url) == Some(addr))?;
    Some(i as u32)
}

async fn persist_verdict(db: &Pool<Sqlite>, cid: u32, idx: u32, state: &str) {
    let at = now_ms();
    let _ = sqlx::query(
        "INSERT INTO channel_source_status (channel_id, source_index, ok, err, at_ms, data_state, data_at_ms)
         VALUES (?1, ?2, 0, NULL, ?3, ?4, ?5)
         ON CONFLICT(channel_id, source_index)
         DO UPDATE SET data_state = excluded.data_state, data_at_ms = excluded.data_at_ms",
    )
    .bind(cid as i64)
    .bind(idx as i64)
    .bind(at)
    .bind(state)
    .bind(at)
    .execute(db)
    .await;
}

/// Write/refresh the ok marker for one source. Clears any previous bad
/// verdict at the same time (server-side evidence the source delivers).
async fn mark_ok(db: &Pool<Sqlite>, cid: u32, idx: u32) {
    let now = now_ms();
    let _ = sqlx::query(
        "INSERT INTO channel_source_status (channel_id, source_index, ok, err, at_ms, data_state, data_at_ms)
         VALUES (?1, ?2, 1, NULL, ?3, 'ok', ?3)
         ON CONFLICT(channel_id, source_index)
         DO UPDATE SET ok = 1, err = NULL, at_ms = excluded.at_ms,
                       data_state = 'ok', data_at_ms = excluded.data_at_ms",
    )
    .bind(cid as i64)
    .bind(idx as i64)
    .bind(now)
    .execute(db)
    .await;
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
