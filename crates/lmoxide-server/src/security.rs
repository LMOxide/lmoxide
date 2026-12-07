//! Protection for servers reachable from the internet: per-address connection limits and
//! failure throttling (password guesses, forged cookies).

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

/// Open connections per address.
static CONNECTIONS: LazyLock<Mutex<HashMap<IpAddr, u32>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Counts a new connection from `ip`; `None` if the address already has `max` open.
pub fn connection(ip: IpAddr, max: u32) -> Option<ConnectionGuard> {
    let mut c = CONNECTIONS.lock().unwrap();
    let n = c.entry(ip).or_default();
    if *n >= max {
        return None;
    }
    *n += 1;
    Some(ConnectionGuard(ip))
}

pub struct ConnectionGuard(IpAddr);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        let mut c = CONNECTIONS.lock().unwrap();
        if let Some(n) = c.get_mut(&self.0) {
            *n -= 1;
            if *n == 0 {
                c.remove(&self.0);
            }
        }
    }
}

/// Failures allowed per key within [`WINDOW`] before it is locked out for the rest of it.
const MAX_FAILURES: usize = 10;
/// Wrong passwords allowed for one account from all addresses together ([`allowed_n`]): high,
/// so that others can't lock a player out, but a ceiling for guessing from many addresses.
pub const MAX_ACCOUNT_FAILURES: usize = 100;
const WINDOW: Duration = Duration::from_secs(15 * 60);
/// Keys kept before expired ones are swept out (and the most a sweep leaves).
const SWEEP_AT: usize = 50_000;

/// Recent failures by key (`ip:<addr>`, `user:<addr>:<name>`, `user:<name>`).
static FAILURES: LazyLock<Mutex<HashMap<String, Vec<Instant>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Whether `key` may try again (fewer than [`MAX_FAILURES`] recent failures).
pub fn allowed(key: &str) -> bool {
    allowed_n(key, MAX_FAILURES)
}

/// Whether `key` may try again (fewer than `max` recent failures).
pub fn allowed_n(key: &str, max: usize) -> bool {
    let mut f = FAILURES.lock().unwrap();
    let now = Instant::now();
    let Some(times) = f.get_mut(key) else { return true };
    times.retain(|t| now.duration_since(*t) < WINDOW);
    let ok = times.len() < max;
    if times.is_empty() {
        f.remove(key);
    }
    ok
}

/// The lockout key of an address: IPv6 addresses by their /64 (one subscriber's whole range;
/// counting each address apart would let one attacker rotate through 2^64 of them).
pub fn ip_key(ip: std::net::IpAddr) -> String {
    match ip.to_canonical() {
        std::net::IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("ip:{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
        }
        v4 => format!("ip:{v4}"),
    }
}

pub fn failed(key: &str) {
    let mut f = FAILURES.lock().unwrap();
    record_failure(&mut f, key, Instant::now());
}

fn record_failure(f: &mut HashMap<String, Vec<Instant>>, key: &str, now: Instant) {
    // keys nobody asks about again would stay forever: sweep the expired ones out, and if
    // that isn't enough, start over (a flood of distinct keys)
    if f.len() >= SWEEP_AT && !f.contains_key(key) {
        f.retain(|_, times| times.last().is_some_and(|t| now.duration_since(*t) < WINDOW));
        if f.len() >= SWEEP_AT {
            // still full of live keys (a flood of distinct ones): drop the quarter with the
            // fewest and oldest failures. Not all of them: that would also forget the keys
            // under real attack (an account's ceiling), which have many.
            let mut keys: Vec<(usize, Instant, String)> = f.iter().map(|(k, t)| (t.len(), t.last().copied().unwrap_or(now), k.clone())).collect();
            keys.sort_unstable();
            for (_, _, k) in keys.into_iter().take(SWEEP_AT / 4) {
                f.remove(&k);
            }
        }
    }
    let times = f.entry(key.to_string()).or_default();
    times.push(now);
    // keep memory bounded if a key is hammered
    if times.len() > MAX_ACCOUNT_FAILURES {
        times.drain(..times.len() - MAX_ACCOUNT_FAILURES);
    }
}

pub fn succeeded(key: &str) {
    FAILURES.lock().unwrap().remove(key);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lockout_after_failures() {
        let key = "user:test-lockout";
        for _ in 0..MAX_FAILURES {
            assert!(allowed(key));
            failed(key);
        }
        assert!(!allowed(key));
        succeeded(key);
        assert!(allowed(key));
    }

    #[test]
    fn allowed_n_counts_up_to_its_own_ceiling() {
        let key = "user:test-allowed-n";
        for _ in 0..MAX_FAILURES {
            failed(key);
        }
        assert!(!allowed(key));
        assert!(allowed_n(key, MAX_ACCOUNT_FAILURES));
        for _ in MAX_FAILURES..MAX_ACCOUNT_FAILURES {
            failed(key);
        }
        assert!(!allowed_n(key, MAX_ACCOUNT_FAILURES));
    }

    #[test]
    fn sweep_drops_expired_keys() {
        let mut f = HashMap::new();
        let now = Instant::now();
        let old = now.checked_sub(WINDOW + Duration::from_secs(1)).unwrap();
        for i in 0..SWEEP_AT - 1 {
            f.insert(format!("ip:old-{i}"), vec![old]);
        }
        f.insert("ip:recent".to_string(), vec![now]);
        record_failure(&mut f, "ip:new", now);
        assert_eq!(f.len(), 2);
        assert!(f.contains_key("ip:recent") && f.contains_key("ip:new"));
    }

    #[test]
    fn a_full_map_keeps_the_keys_under_attack() {
        let mut f = HashMap::new();
        let now = Instant::now();
        // an account with many recent failures, then a flood of distinct one-failure keys
        f.insert("user:victim".to_string(), vec![now; MAX_ACCOUNT_FAILURES]);
        for i in 0..SWEEP_AT + 10 {
            record_failure(&mut f, &format!("ip:flood-{i}"), now);
        }
        assert!(f.len() < SWEEP_AT + 10, "bounded");
        assert_eq!(f["user:victim"].len(), MAX_ACCOUNT_FAILURES, "the account's ceiling isn't forgotten");
    }

    #[test]
    fn ipv6_addresses_count_by_their_64() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::9".parse().unwrap();
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(ip_key(a), ip_key(b));
        assert_ne!(ip_key(a), ip_key(c));
        assert_eq!(ip_key("192.0.2.7".parse().unwrap()), "ip:192.0.2.7");
        assert_eq!(ip_key("::ffff:192.0.2.7".parse().unwrap()), "ip:192.0.2.7");
    }

    #[test]
    fn connection_limit() {
        let ip: IpAddr = "192.0.2.7".parse().unwrap();
        let a = connection(ip, 2).unwrap();
        let _b = connection(ip, 2).unwrap();
        assert!(connection(ip, 2).is_none());
        drop(a);
        assert!(connection(ip, 2).is_some());
    }
}
