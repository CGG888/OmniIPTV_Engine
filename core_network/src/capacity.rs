//! fd-budget management for the channel/subscription admission caps.
//!
//! Every active channel costs 1 UDP fd; every subscription costs a TCP fd
//! plus a 2-fd pipe. The old fixed caps (64 channels / 256 subscriptions)
//! were sized for a 1024-fd `ulimit`, and a player that full-scans hundreds
//! of channels saturates them in seconds — new zaps then get refused while
//! the caps stay pinned (observed: 13+ s at both caps simultaneously).
//!
//! Instead of guessing, we raise `RLIMIT_NOFILE` when permitted (root on
//! OpenWrt can) and derive caps from the *effective* soft limit, so the same
//! binary adapts to a 1024-fd box and a 65535-fd box. Operators can still
//! override both via `[network] max_channels` / `max_subscriptions`.

use std::io;

/// File descriptors reserved for the front listener, the internal axum
/// backend listener, SQLite, the log file and assorted transient fds.
const FD_RESERVE: u64 = 32;

/// Soft limit to raise `RLIMIT_NOFILE` to when the process is allowed to.
const NOFILE_FLOOR: u64 = 16 * 1024;

/// Upper bounds for auto-derived caps (threads also matter on a router, but a
/// channel-wall / multi-player deployment was observed holding 300+ channels
/// and ~800 streams concurrently, so the caps must not pinch real demand).
const MAX_CHANNELS: u64 = 1024;
const MAX_SUBSCRIPTIONS: u64 = 4096;

fn rlimit_nofile() -> Option<libc::rlimit> {
    let mut lim = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    let ret = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) };
    if ret != 0 {
        return None;
    }
    Some(lim)
}

/// Best-effort raise of `RLIMIT_NOFILE` toward `floor`; never fails the
/// caller. Returns the effective soft limit afterwards (unchanged when the
/// process lacks permission to raise it).
pub fn raise_nofile(floor: u64) -> u64 {
    let Some(lim) = rlimit_nofile() else {
        return floor;
    };
    let target_cur = floor.max(lim.rlim_cur);
    let target_max = floor.max(lim.rlim_max);
    if target_cur > lim.rlim_cur || target_max > lim.rlim_max {
        // First try raising both (needs CAP_SYS_RESOURCE when the hard limit
        // is below the floor); fall back to raising only the soft limit.
        let both = libc::rlimit {
            rlim_cur: target_cur,
            rlim_max: target_max,
        };
        if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &both) } != 0 {
            let soft_only = libc::rlimit {
                rlim_cur: target_cur,
                rlim_max: lim.rlim_max,
            };
            if target_cur > lim.rlim_cur {
                let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &soft_only) };
            }
        }
    }
    rlimit_nofile().map(|l| l.rlim_cur).unwrap_or_else(|| {
        // getrlimit failed (unlikely); keep the old value we saw.
        lim.rlim_cur
    })
}

/// Derive sensible `(max_channels, max_subscriptions)` from an fd budget.
/// Each subscription costs 3 fds, each channel 1. Channels get a smaller per-
/// fd share than subscriptions (a stream wall can need hundreds of concurrent
/// channels); worst-case `channels + 3*subs + reserve` never exceeds the
/// budget.
pub fn derive_channel_caps(nofile: u64) -> (usize, usize) {
    let usable = nofile.saturating_sub(FD_RESERVE);
    let channels = (usable / 6).clamp(32, MAX_CHANNELS);
    let subs = ((usable - channels) / 3).clamp(128, MAX_SUBSCRIPTIONS);
    (channels as usize, subs as usize)
}

/// Convenience: raise toward the built-in floor, then derive caps from the
/// resulting soft limit.
pub fn resolved_channel_caps() -> (usize, usize, u64) {
    let nofile = raise_nofile(NOFILE_FLOOR);
    let (channels, subs) = derive_channel_caps(nofile);
    (channels, subs, nofile)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_conservative_caps_at_1024_fds() {
        // 1024-fd box without permission to raise: stay inside the budget.
        let (ch, subs) = derive_channel_caps(1024);
        // Worst case: ch * 1 + subs * 3 + reserve <= 1024
        assert!(
            ch + subs * 3 + FD_RESERVE as usize <= 1024,
            "caps exceed fd budget"
        );
        assert!(ch >= 64, "1024-fd box should still fit a 64-channel player");
    }

    #[test]
    fn derives_generous_caps_at_high_limits() {
        // A 16k-fd box (root-raised floor) must fit a channel wall.
        let (ch, subs) = derive_channel_caps(16 * 1024);
        assert!(
            ch >= 512,
            "16k-fd box should allow 500+ concurrent channels"
        );
        assert!(subs >= 1024, "16k-fd box should allow 1000+ subscriptions");
        // Worst-case fd use still inside budget.
        assert!(ch + subs * 3 + FD_RESERVE as usize <= 16 * 1024);
        // And the very high limit saturates at the ceilings.
        let (ch2, subs2) = derive_channel_caps(64 * 1024);
        assert_eq!(ch2, MAX_CHANNELS as usize);
        assert_eq!(subs2, MAX_SUBSCRIPTIONS as usize);
    }
}
