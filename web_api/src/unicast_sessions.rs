//! 单播 / 回看（HTTP、RTSP）会话登记 —— 让 `/status` 也能看到单播与回看。
//!
//! 为什么需要单独一张表：`ChannelRegistry` 记录的是**组播**（IGMP join + 每频道
//! 一条接收线程 + 订阅者管道），而单播 / 回看走的是 axum 里的 `/http/*`、`/rtsp/*`
//! 代理，既不 join 组播也不进注册表 —— 于是在 `/status` 上"什么都没发生"。实机日志里
//! 单播/回看其实一直在正常取流（302 → 播放列表改写 → TS 分片 206），但面板上空空如也，
//! 使用者只能判断成"不能用"。
//!
//! 这里按**播放会话**聚合：一次播放会先取播放列表、再连续取分片，路径前缀
//! （`/<provider>/<channel>`）稳定而 `IASHttpSessionId` 这类查询参数会变，所以用
//! 路径前缀做分组键，每次请求刷新活跃时间。超过 [`IDLE_TIMEOUT`] 没有请求的会话在
//! 读取快照时被清掉。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// `std::sync::atomic::AtomicU64` does not exist on mipsel (no 64-bit atomics);
// `omni_compat` supplies the Mutex-backed fallback there. The mips gate caught
// exactly this (`unresolved import std::sync::atomic::AtomicU64`) — the same
// shim every other long counter in the engine uses.
use omni_compat::AtomicU64;

/// Fallback when nothing configured it (matches `[server]
/// unicast_session_idle_secs`'s default).
const DEFAULT_IDLE_SECS: u64 = 30;
/// Clamp for the configured value: below a few seconds a slow HLS player would
/// flicker on the panel, above an hour a dead session lingers forever.
const MIN_IDLE_SECS: u64 = 5;
const MAX_IDLE_SECS: u64 = 3600;
/// How long a kicked player is refused on the same upstream after the panel's
/// `断开` action. An HLS player reconnects within one segment interval, so
/// merely dropping the current socket would look like a hiccup, not a stop;
/// refusing it for a minute makes the stop stick (and the player reports an
/// error instead of silently resuming). One minute also expires before the
/// operator's own catch-up session windows rotate.
const KICK_BLOCK_SECS: u64 = 60;
/// 分组用的路径前缀段数：运营商路径是 `/<provider>/<channel>/index.m3u8`，分片是
/// `/<provider>/<channel>/1/1000/<日期>/<段>.ts`，所以前**两**段就足以把"播放列表 +
/// 分片"归到一路播放，又不会把不同频道混在一起。
const GROUP_DEPTH: usize = 2;

/// 单播会话快照（`/status` 直接序列化本结构）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct UnicastSession {
    /// `hls`（播放列表 + 分片）/ `http`（单条 HTTP 流）/ `rtsp`。
    pub kind: &'static str,
    /// `live`（单播直播）/ `catchup`（回看 / 时移）。
    ///
    /// 同一条 `/http/*` 通路既承载直播单播也承载回看（回看只是 query 里多了
    /// `playseek` / `starttime` 之类的时间参数），面板上必须分得清：判据与
    /// `seek::is_catchup` 同源（= 引擎真正会改写的那些参数），所以标签不会和
    /// "引擎到底把它当什么处理"打架。
    pub mode: &'static str,
    /// 上游 authority（`host:port`）。
    pub authority: String,
    /// 分组前缀（展示用）。
    pub group: String,
    /// 最近一次请求的路径。
    pub example_path: String,
    /// 播放器地址（来自前端服务器注入的 `X-Omni-Peer`）。
    pub peer: String,
    pub requests: u64,
    /// 从上游（运营商单播地址 `authority`）**读入**的字节数 —— 这一路的 RX。
    /// HLS 一节 = 分片体（chunked 已解码后的载荷）；RTSP = TCP 上读到的交织包
    /// （含 RTP 头）。
    pub rx_bytes: u64,
    /// **写出给播放器**的字节数 —— 这一路的 TX（HLS 分片/播放列表载荷、
    /// RTSP 去头后的 TS）。
    pub tx_bytes: u64,
    /// 最近一次上游状态码。
    pub last_status: u16,
    /// 最近一次回看窗口解释/改写（P0-2）；`None` = 本会话没有可解析的窗口。
    /// 随 `/api/diag` 的 `streaming.unicast[]` 一起输出，`/status` 明细行展示。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<RewriteInfo>,
    pub age_secs: u64,
    pub idle_secs: u64,
}

/// One parsed catch-up window of a play, as the engine read it (P0-2).
///
/// Built from `seek::QueryTrace` on every request that carries a readable seek
/// value; the session keeps the **latest** one (HLS segments replay the query,
/// a segment without a readable window does not erase what the playlist said).
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct RewriteInfo {
    /// Parameter name found in the query (`playseek` / `starttime` / …).
    pub parameter: String,
    /// Client-supplied (decoded) value.
    pub from: String,
    /// Value forwarded upstream; equals `from` when nothing changed.
    pub to: String,
    /// Discovery rule: `auto` / `configured seek_name` / `url seek_name`.
    pub rule: String,
    /// Timezone source for bare values: `ua` / `config` / `utc`.
    pub timezone: String,
    /// Resolved timezone offset, seconds east of UTC.
    pub tz_offset_secs: i32,
    /// Whether the forwarded value differs from the client value.
    pub rewritten: bool,
}

impl From<crate::seek::QueryTrace> for RewriteInfo {
    fn from(t: crate::seek::QueryTrace) -> Self {
        Self {
            parameter: t.parameter,
            from: t.from,
            to: t.to,
            rule: t.rule.to_string(),
            timezone: t.tz_source.to_string(),
            tz_offset_secs: t.tz_offset_secs,
            rewritten: t.rewritten,
        }
    }
}

#[derive(Debug, Clone)]
struct Entry {
    kind: &'static str,
    mode: &'static str,
    authority: String,
    group: String,
    example_path: String,
    peer: String,
    requests: u64,
    /// Upstream-read bytes (this session's RX) / client-written bytes (its TX).
    /// Kept apart because a unicast play is **both** directions at once — it
    /// enters on the IPTV NIC and leaves on the LAN NIC — while the panel used to
    /// show one merged number, which made "RX vs TX" on the top cards impossible
    /// to reconcile with this table.
    rx_bytes: u64,
    tx_bytes: u64,
    last_status: u16,
    /// Latest parsed catch-up window (see [`RewriteInfo`]).
    rewrite: Option<RewriteInfo>,
    /// Channel this play resolved to (`ctc` channel row id) and the 0-based
    /// source ordinal inside it. Filled by [`Registry::note_channel`] from the
    /// upstream path; `None` until resolved (or when the URL belongs to no
    /// channel in the library, e.g. a hand-written playlist entry).
    ///
    /// Why the registry needs it: (a) the panel's 「断开」 and the row itself are
    /// per *play*, but the channel library's health markers are per *source*, and
    /// (b) when a player zaps to another channel its old play must disappear at
    /// once — a 30 s idle sweep is far too slow to look like "switching
    /// channels", and the old rows made the panel read as if several sources of
    /// the previous channel were still being watched.
    channel_id: Option<u32>,
    source_index: Option<u32>,
    started: Instant,
    last_seen: Instant,
    /// Set by [`Registry::cancel`] so an in-flight response body / RTSP pump can
    /// stop mid-stream instead of serving the killer's peer until EOF.
    cancel: Arc<AtomicBool>,
}

/// 单播会话登记表（进程内，无持久化）。
pub struct Registry {
    sessions: Mutex<HashMap<String, Entry>>,
    /// `peer|authority` → refuse-until. Populated by [`Registry::cancel`] so a
    /// stopped player cannot reconnect its manifest/segments immediately (HLS
    /// playlists are re-requested every few seconds).
    blocked: Mutex<HashMap<String, Instant>>,
    /// How long a session survives without requests (`[server]
    /// unicast_session_idle_secs`). Runtime-updatable: a settings save applies
    /// immediately, like the IGMP leave delay.
    idle_secs: AtomicU64,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            blocked: Mutex::new(HashMap::new()),
            idle_secs: AtomicU64::new(DEFAULT_IDLE_SECS),
        }
    }
}

impl Registry {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Set the idle retention in seconds (clamped to a sane range).
    pub fn set_idle_secs(&self, secs: u64) {
        self.idle_secs
            .store(secs.clamp(MIN_IDLE_SECS, MAX_IDLE_SECS), Ordering::Relaxed);
    }

    /// Current idle retention.
    pub fn idle_secs(&self) -> u64 {
        self.idle_secs.load(Ordering::Relaxed)
    }

    fn idle_timeout(&self) -> Duration {
        Duration::from_secs(self.idle_secs())
    }

    /// 登记或刷新一个会话，返回可在流式响应期间继续记账的句柄。
    ///
    /// `mode` 是 `live` / `catchup`（见 [`UnicastSession::mode`]）；它进分组键，
    /// 因为"看直播"和"回看同一频道"是两次不同的播放，混成一行会让面板误报。
    /// `kind` **不进**分组键：一次 HLS 播放 = 播放列表请求 + 一连串分片请求，
    /// 它们的 `kind` 分别是 `hls` / `http`，但那是**同一次播放**——按 kind 分组会
    /// 让面板上同一路播放显示成两行（而且字节数被拆开）。`kind` 只作为行标签，
    /// 且只要这一组里出现过播放列表就标成 `hls`（对"这是一次 HLS 播放"而言，
    /// 那才是关键信息），与到达顺序无关。
    ///
    /// `peer` **进**分组键（只取 IP，见 [`peer_ip`]）：单播 / 回看是"每个播放器
    /// 一路"（各自一套 `accountinfo`），合并成一行就没法单独断开某个客户端，也
    /// 说不清"谁在播"；但端口不能进键——播放列表、分片、seek 各自开连接，端口
    /// 每次都可能不同。组播表保持按频道聚合（多个观众一条，明细里逐个踢）。
    /// Returns the streaming handle plus `true` when this call **created** the
    /// session (first request of a play). Callers use that to run one-off work
    /// per play instead of per request: resolving the channel source for the
    /// health marker and pruning the player's previous channel would otherwise
    /// hit the database on every HLS segment.
    pub fn begin(
        self: &Arc<Self>,
        kind: &'static str,
        mode: &'static str,
        authority: &str,
        path: &str,
        peer: &str,
    ) -> (Handle, bool) {
        let group = group_key(path);
        let key = format!("{}|{}|{}|{}", mode, authority, group, peer_ip(peer));
        let now = Instant::now();
        let idle = self.idle_timeout();
        let created;
        let cancel;
        {
            let mut map = self.sessions.lock().unwrap();
            // 顺手清理过期会话，避免"早已结束的播放"一直挂在面板上。
            map.retain(|_, e| now.duration_since(e.last_seen) < idle);
            created = !map.contains_key(&key);
            let entry = map.entry(key.clone()).or_insert_with(|| Entry {
                kind,
                mode,
                authority: authority.to_string(),
                group: group.clone(),
                example_path: path.to_string(),
                peer: peer.to_string(),
                requests: 0,
                rx_bytes: 0,
                tx_bytes: 0,
                last_status: 0,
                rewrite: None,
                channel_id: None,
                source_index: None,
                started: now,
                last_seen: now,
                cancel: Arc::new(AtomicBool::new(false)),
            });
            // The handle must share the entry's cancel flag, not a new one: a
            // segment request that refreshes an existing play used to get a fresh
            // `Arc`, so a 「断开」 flipped the entry's flag but the in-flight body
            // kept streaming.
            cancel = Arc::clone(&entry.cancel);
            if kind == "hls" {
                entry.kind = "hls";
            }
            entry.requests = entry.requests.saturating_add(1);
            entry.last_seen = now;
            entry.example_path = path.to_string();
            if !peer.is_empty() {
                entry.peer = peer.to_string();
            }
        }
        (
            Handle {
                registry: Arc::clone(self),
                key,
                cancel,
            },
            created,
        )
    }

    /// Attach the channel library identity to a play, and make the player's
    /// **previous channel** disappear in the same step.
    ///
    /// A player can only watch one channel at a time; when it zaps, the new
    /// play's first request carries a different channel id, so every other play
    /// of the same player IP that belongs to a different channel is cancelled
    /// immediately (its in-flight body sees [`Handle::cancelled`] and stops).
    /// Rows without a resolved channel (`channel_id: None`) are left alone: the
    /// path may simply not be in the library, and sweeping it could hide a
    /// legitimate second stream.
    pub fn note_channel(&self, handle: &Handle, channel_id: u32, source_index: u32) {
        let mut map = self.sessions.lock().unwrap();
        let want_ip = match map.get(&handle.key) {
            Some(entry) => peer_ip(&entry.peer).to_string(),
            None => return,
        };
        let mut stale: Vec<String> = Vec::new();
        for (key, entry) in map.iter() {
            if key == &handle.key || peer_ip(&entry.peer) != want_ip {
                continue;
            }
            if matches!(entry.channel_id, Some(id) if id != channel_id) {
                stale.push(key.clone());
            }
        }
        for key in stale {
            if let Some(entry) = map.remove(&key) {
                entry.cancel.store(true, Ordering::Relaxed);
            }
        }
        if let Some(entry) = map.get_mut(&handle.key) {
            entry.channel_id = Some(channel_id);
            entry.source_index = Some(source_index);
        }
    }

    /// Remember the latest parsed catch-up window for this play (P0-2).
    ///
    /// Called per request; a request without a readable window (a plain live
    /// segment, or a catch-up segment that only carries ZTE bookkeeping names)
    /// leaves the playlist's interpretation in place.
    pub fn note_rewrite(&self, handle: &Handle, info: RewriteInfo) {
        if let Some(entry) = self.sessions.lock().unwrap().get_mut(&handle.key) {
            entry.rewrite = Some(info);
        }
    }

    /// 当前会话快照（按活跃时间倒序）。
    pub fn snapshot(&self) -> Vec<UnicastSession> {
        let now = Instant::now();
        let idle = self.idle_timeout();
        let mut map = self.sessions.lock().unwrap();
        map.retain(|_, e| now.duration_since(e.last_seen) < idle);
        let mut out: Vec<UnicastSession> = map
            .values()
            .map(|e| UnicastSession {
                kind: e.kind,
                mode: e.mode,
                authority: e.authority.clone(),
                group: e.group.clone(),
                example_path: e.example_path.clone(),
                peer: e.peer.clone(),
                requests: e.requests,
                rx_bytes: e.rx_bytes,
                tx_bytes: e.tx_bytes,
                last_status: e.last_status,
                rewrite: e.rewrite.clone(),
                age_secs: now.duration_since(e.started).as_secs(),
                idle_secs: now.duration_since(e.last_seen).as_secs(),
            })
            .collect();
        out.sort_by(|a, b| a.idle_secs.cmp(&b.idle_secs));
        out
    }

    /// 活跃会话数（面板计数用）。
    pub fn active_count(&self) -> usize {
        self.snapshot().len()
    }

    /// 断开一个播放器在某条上游上的单播 / 回看会话（面板的「断开」按钮）。
    ///
    /// 两件事一起做，缺一不可：①把在途响应体/RTSP 泵的取消位打开，让正在传输的
    /// 连接立刻收尾（HLS 分片、RTSP 交织流都走 [`Handle::cancelled`]）；②按
    /// `peer IP|authority` 封禁 [`KICK_BLOCK_SECS`]，否则 HLS 播放器几秒后就会重新
    /// 请求播放列表，面板上看起来"断开无效"。返回被移除的会话数。
    pub fn cancel(&self, peer: &str, authority: &str) -> usize {
        let ip = peer_ip(peer);
        let mut map = self.sessions.lock().unwrap();
        let keys: Vec<String> = map
            .iter()
            .filter(|(_, e)| e.authority.eq_ignore_ascii_case(authority) && peer_ip(&e.peer) == ip)
            .map(|(k, _)| k.clone())
            .collect();
        for key in &keys {
            if let Some(entry) = map.remove(key) {
                entry.cancel.store(true, Ordering::Relaxed);
            }
        }
        drop(map);
        if !peer.is_empty() && !authority.is_empty() {
            let until = Instant::now() + Duration::from_secs(KICK_BLOCK_SECS);
            self.blocked
                .lock()
                .unwrap()
                .insert(block_key(peer, authority), until);
        }
        keys.len()
    }

    /// 这个播放器是否还在「断开」后的封禁期内（`http_proxy` / `rtsp_proxy`
    /// 入口据此直接回 403，不再建会话）。
    pub fn is_blocked(&self, peer: &str, authority: &str) -> bool {
        if peer.is_empty() || authority.is_empty() {
            return false;
        }
        let key = block_key(peer, authority);
        let now = Instant::now();
        let mut map = self.blocked.lock().unwrap();
        map.retain(|_, until| *until > now);
        map.contains_key(&key)
    }
}

/// 封禁键：播放器 **IP** + 上游 authority（同一播放器看不同频道互不影响）。
///
/// 只取 IP、不带端口：HTTP / HLS 播放器每取一个分片都可能开新连接（源端口随之
/// 变化），按 `ip:port` 封禁会让"断开"只挡住旧端口那一瞬间、下个分片照样进来。
fn block_key(peer: &str, authority: &str) -> String {
    format!("{}|{}", peer_ip(peer), authority.to_ascii_lowercase())
}

/// `192.168.1.9:5000` → `192.168.1.9`；`[::1]:5000` → `[::1]`。
///
/// 端口不是播放器身份的一部分：同一个播放器为播放列表、分片、seek 会开多条 TCP
/// 连接，端口每次都可能不同；按端口分组会让面板上同一路播放裂成好几行，也没法
/// 做"踢了它一分钟内别回来"。
fn peer_ip(peer: &str) -> &str {
    let peer = peer.trim();
    if peer.starts_with('[') {
        // IPv6 literal with a port: return the bracketed address as-is.
        return match peer.find("]:") {
            Some(i) => &peer[..=i],
            None => peer,
        };
    }
    match peer.rsplit_once(':') {
        Some((ip, port)) if !ip.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => ip,
        _ => peer,
    }
}

/// 会话句柄：`http_proxy` / `rtsp_proxy` 持有它，流式响应期间继续累加字节数。
#[derive(Clone)]
pub struct Handle {
    registry: Arc<Registry>,
    key: String,
    /// Shared with the session entry; flipped by [`Registry::cancel`].
    cancel: Arc<AtomicBool>,
}

impl Handle {
    /// Whether the panel kicked this play. The streaming loops check it per
    /// chunk / per interleaved frame so a kick ends the response immediately.
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn with_entry<F: FnOnce(&mut Entry)>(&self, f: F) {
        if let Some(e) = self.registry.sessions.lock().unwrap().get_mut(&self.key) {
            f(e);
            e.last_seen = Instant::now();
        }
    }

    /// Channel-library binding of this play (`(channel id, 0-based source
    /// ordinal)`), once resolved. Lets a later request of the same play (an
    /// HLS segment, a reconnect) reuse the binding without re-scanning the
    /// channel list on every request.
    pub fn bound_source(&self) -> Option<(u32, u32)> {
        let map = self.registry.sessions.lock().unwrap();
        let e = map.get(&self.key)?;
        Some((e.channel_id?, e.source_index?))
    }

    /// 记录上游状态码。
    pub fn status(&self, code: u16) {
        self.with_entry(|e| e.last_status = code);
    }

    /// 累加**从上游读入**的字节数（这一路播放的 RX）。
    ///
    /// 与 [`Handle::add_tx`] 分开记：单播/回看同时占用两个方向（上游 → 引擎 →
    /// 播放器），合并成一个数就无法回答"下行 RX 里有多少是单播来的"。
    pub fn add_rx(&self, n: u64) {
        if n == 0 {
            return;
        }
        self.with_entry(|e| e.rx_bytes = e.rx_bytes.saturating_add(n));
    }

    /// 累加**写出给播放器**的字节数（这一路播放的 TX；播放列表整包、流式分片按块）。
    pub fn add_tx(&self, n: u64) {
        if n == 0 {
            return;
        }
        self.with_entry(|e| e.tx_bytes = e.tx_bytes.saturating_add(n));
    }
}

/// `/000000002000/201500000063/index.m3u8` → `/000000002000/201500000063`
fn group_key(path: &str) -> String {
    let mut out = String::new();
    for seg in path.split('/').filter(|s| !s.is_empty()).take(GROUP_DEPTH) {
        out.push('/');
        out.push_str(seg);
    }
    if out.is_empty() {
        "/".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_key_folds_a_playlist_and_its_segments_into_one_session() {
        assert_eq!(
            group_key("/000000002000/201500000063/index.m3u8"),
            "/000000002000/201500000063"
        );
        assert_eq!(
            group_key("/000000002000/201500000063/1000.m3u8"),
            "/000000002000/201500000063"
        );
        assert_eq!(
            group_key("/000000002000/201500000063/1/1000/202609/x.ts"),
            "/000000002000/201500000063"
        );
        // A short path is used as-is; an empty one collapses to "/".
        assert_eq!(group_key("/a.ts"), "/a.ts");
        assert_eq!(group_key(""), "/");
    }

    /// P0-2: the session keeps the latest parsed window and exposes it in the
    /// snapshot; a later request without a readable window does not erase it.
    #[test]
    fn session_records_the_latest_catchup_rewrite() {
        let reg = Registry::new();
        let (h, _) = reg.begin(
            "hls",
            "catchup",
            "10.0.0.5:8080",
            "/p/ch/index.m3u8",
            "192.168.1.9:5000",
        );
        assert!(reg.snapshot()[0].rewrite.is_none());
        let trace = crate::seek::QueryTrace {
            parameter: "playseek".into(),
            from: "20240101120000".into(),
            to: "20240101040000".into(),
            rule: "auto",
            tz_source: "config",
            tz_offset_secs: 8 * 3600,
            rewritten: true,
        };
        reg.note_rewrite(&h, trace.clone().into());
        let snap = reg.snapshot();
        let w = snap[0].rewrite.as_ref().expect("rewrite recorded");
        assert_eq!(w.parameter, "playseek");
        assert_eq!(w.to, "20240101040000");
        assert!(w.rewritten);
        // The segment refreshes the session without a window: previous info stays.
        let _ = reg.begin(
            "http",
            "catchup",
            "10.0.0.5:8080",
            "/p/ch/1/seg.ts",
            "192.168.1.9:5000",
        );
        let snap = reg.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].rewrite.as_ref().unwrap().from, "20240101120000");
        // The JSON shape carries the diagnostic fields for /api/diag + /status.
        let json = serde_json::to_string(&snap[0]).unwrap();
        assert!(json.contains("\"tz_offset_secs\":28800"), "{json}");
        assert!(json.contains("\"rewritten\":true"), "{json}");
    }

    #[test]
    fn sessions_are_grouped_counted_and_swept() {
        let reg = Registry::new();
        let (h1, _) = reg.begin(
            "hls",
            "live",
            "10.0.0.5:8080",
            "/p/ch/index.m3u8",
            "192.168.1.9:5000",
        );
        h1.status(200);
        h1.add_rx(700);
        h1.add_tx(354);
        // The segments of the same play land in the same session.
        let (h2, _) = reg.begin(
            "hls",
            "live",
            "10.0.0.5:8080",
            "/p/ch/1/seg1.ts",
            "192.168.1.9:5000",
        );
        h2.add_rx(1000);
        h2.add_tx(1000);
        // A different channel or authority is a different session.
        reg.begin(
            "hls",
            "live",
            "10.0.0.5:8080",
            "/p/other/index.m3u8",
            "192.168.1.9:5000",
        );
        reg.begin("rtsp", "live", "10.0.0.6:554", "/live", "192.168.1.9:5000");
        // Watching the *same* channel as catch-up is a different play: the mode
        // is part of the identity, so the panel never merges 直播 with 回看.
        reg.begin(
            "hls",
            "catchup",
            "10.0.0.5:8080",
            "/p/ch/index.m3u8",
            "192.168.1.9:5000",
        );

        let snaps = reg.snapshot();
        assert_eq!(snaps.len(), 4);
        let ours = snaps
            .iter()
            .find(|s| s.group == "/p/ch" && s.mode == "live")
            .expect("the channel's live session");
        assert_eq!(ours.requests, 2);
        assert_eq!(ours.tx_bytes, 1354);
        assert_eq!(ours.rx_bytes, 1700);
        assert_eq!(ours.last_status, 200);
        assert_eq!(ours.peer, "192.168.1.9:5000");
        let replay = snaps
            .iter()
            .find(|s| s.group == "/p/ch" && s.mode == "catchup")
            .expect("the catch-up session of the same channel");
        assert_eq!(replay.requests, 1);
    }

    /// 一次播放一行：播放列表（`hls`）与它的分片（`http`）必须合并，且整行标成
    /// `hls`（哪怕分片先到），否则面板上同一路播放会显示成两行、字节数还被拆开。
    /// 播放器为分片另开连接时源端口会变，但那仍是同一路播放（端口不进分组键）。
    #[test]
    fn a_play_is_one_row_whatever_kind_its_requests_have() {
        let reg = Registry::new();
        // 分片先到（播放器可能先请求分片），再取播放列表；两次的源端口不同。
        let (seg, _) = reg.begin(
            "http",
            "catchup",
            "10.0.0.5:8080",
            "/p/ch/1/1000/x.ts",
            "192.168.1.9:5",
        );
        seg.add_tx(7520);
        let (man, _) = reg.begin(
            "hls",
            "catchup",
            "10.0.0.5:8080",
            "/p/ch/index.m3u8",
            "192.168.1.9:6",
        );
        man.add_tx(120);

        let snaps = reg.snapshot();
        assert_eq!(snaps.len(), 1, "playlist + segments are one play");
        assert_eq!(snaps[0].mode, "catchup");
        assert_eq!(
            snaps[0].kind, "hls",
            "a play that has a manifest is an HLS play"
        );
        assert_eq!(snaps[0].requests, 2);
        assert_eq!(snaps[0].tx_bytes, 7640, "the row counts the whole play");
    }

    /// 面板「断开」：只干掉这个播放器在**这条上游**上的会话，在途响应体通过
    /// `cancelled()` 立刻收尾，并在封禁窗口内拒绝同一组合重连；别的播放器、
    /// 别的上游都不受影响。
    #[test]
    fn cancel_kicks_one_peer_and_blocks_its_reconnect() {
        let reg = Registry::new();
        let (h, _) = reg.begin(
            "hls",
            "live",
            "10.0.0.5:8080",
            "/p/ch/index.m3u8",
            "192.168.1.9:5000",
        );
        reg.begin(
            "hls",
            "live",
            "10.0.0.5:8080",
            "/p/ch/index.m3u8",
            "192.168.1.20:6000",
        );

        assert_eq!(reg.cancel("192.168.1.9:5000", "10.0.0.5:8080"), 1);
        assert!(h.cancelled(), "the in-flight body must see the kick");
        assert_eq!(reg.snapshot().len(), 1, "only the kicked play is gone");
        assert!(reg.is_blocked("192.168.1.9:5000", "10.0.0.5:8080"));
        // 播放器重连会换源端口（分片、seek 各自开连接），封禁必须按 IP 生效。
        assert!(
            reg.is_blocked("192.168.1.9:7777", "10.0.0.5:8080"),
            "the ban follows the player, not the TCP source port"
        );
        assert!(
            !reg.is_blocked("192.168.1.20:6000", "10.0.0.5:8080"),
            "another viewer keeps playing"
        );
        assert!(
            !reg.is_blocked("192.168.1.9:5000", "10.0.0.6:8080"),
            "the same viewer may still play another upstream"
        );
        // A second kick with nothing left to remove still (re)arms the block.
        assert_eq!(reg.cancel("192.168.1.9:5000", "10.0.0.5:8080"), 0);
        assert!(reg.is_blocked("192.168.1.9:5000", "10.0.0.5:8080"));
    }

    /// 切台：同一个播放器开始看另一个频道时，旧频道的单播行必须**立刻**消失
    /// （30 s 空闲清扫太慢，看起来像"旧频道的所有单播还在播"），而别的播放器、
    /// 以及还没解析出频道的会话都不受影响。
    #[test]
    fn zapping_cancels_the_previous_channel_of_the_same_player() {
        let reg = Registry::new();
        let (old, _) = reg.begin(
            "hls",
            "live",
            "10.0.0.5:8080",
            "/p/cctv1/index.m3u8",
            "192.168.1.9:5000",
        );
        reg.note_channel(&old, 1, 2);
        // 另一个播放器看同一频道：切台与它无关。
        let (other, _) = reg.begin(
            "hls",
            "live",
            "10.0.0.5:8080",
            "/p/cctv1/index.m3u8",
            "192.168.1.20:6000",
        );
        reg.note_channel(&other, 1, 2);
        // 没有解析出频道的会话（路径不在频道库里）：不能被误杀。
        let (loose, _) = reg.begin(
            "http",
            "live",
            "10.0.0.9:80",
            "/misc/clip.ts",
            "192.168.1.9:5002",
        );

        // 同一个播放器切到 CCTV-2（新源端口也一样）。
        let (new, created) = reg.begin(
            "hls",
            "live",
            "10.0.0.5:8080",
            "/p/cctv2/index.m3u8",
            "192.168.1.9:5001",
        );
        assert!(created, "a different channel is a different session");
        reg.note_channel(&new, 2, 1);

        assert!(old.cancelled(), "the old channel's in-flight body stops");
        assert!(!other.cancelled(), "another viewer is untouched");
        assert!(
            !loose.cancelled(),
            "a session outside the library is untouched"
        );
        let rows = reg.snapshot();
        assert_eq!(rows.len(), 3, "CCTV-1 row of the zapper is gone");
        assert!(
            !rows
                .iter()
                .any(|r| r.group == "/p/cctv1" && r.peer.starts_with("192.168.1.9")),
            "the zapper's CCTV-1 row disappeared"
        );
    }
}
