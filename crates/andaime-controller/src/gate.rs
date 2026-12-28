//! Limits failed sign-in attempts per client: a few in a row, then one every few seconds.
//!
//! The owner token has 256 random bits, so guessing it is hopeless anyway; the gate keeps a
//! guesser from filling the log and the CPU. IPv6 clients are counted per /64, the block one
//! machine usually holds. The table of clients is bounded: when it is full, clients whose
//! budget has refilled are forgotten first, then the longest-idle one.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// Failed attempts allowed in a row.
const BURST: f64 = 5.0;
/// One more failed attempt is allowed after this long.
const REFILL_EVERY: Duration = Duration::from_secs(12);
/// Clients remembered at once.
const MAX_CLIENTS: usize = 4096;

#[derive(Clone, Copy, Debug)]
struct Budget {
    attempts: f64,
    at: Instant,
}

impl Budget {
    fn now(self, now: Instant) -> f64 {
        let refilled = now.saturating_duration_since(self.at).as_secs_f64() / REFILL_EVERY.as_secs_f64();
        (self.attempts + refilled).min(BURST)
    }
}

/// Sign-in attempt budgets by client.
#[derive(Debug, Default)]
pub struct LoginGate {
    clients: Mutex<HashMap<IpAddr, Budget>>,
}

impl LoginGate {
    /// Whether `ip` may try now; if not, how long until it may.
    ///
    /// # Errors
    /// The client used up its attempts; the wait until the next one.
    pub fn check(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        let clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        match clients.get(&client(ip)).map(|b| b.now(now)) {
            Some(left) if left < 1.0 => {
                let wait = REFILL_EVERY.as_secs_f64() * (1.0 - left);
                Err(Duration::try_from_secs_f64(wait).unwrap_or(REFILL_EVERY))
            }
            _ => Ok(()),
        }
    }

    /// Counts a failed attempt by `ip` if its budget allows one, in one step, so concurrent
    /// failures can never be checked more than the budget allows.
    ///
    /// # Errors
    /// The client used up its attempts (nothing is counted); the wait until the next one.
    pub fn fail(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        let key = client(ip);
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(left) = clients.get(&key).map(|b| b.now(now))
            && left < 1.0
        {
            let wait = REFILL_EVERY.as_secs_f64() * (1.0 - left);
            return Err(Duration::try_from_secs_f64(wait).unwrap_or(REFILL_EVERY));
        }
        Self::count(&mut clients, key, now);
        Ok(())
    }

    /// Counts a failed attempt by `ip`.
    pub fn failed(&self, ip: IpAddr, now: Instant) {
        let key = client(ip);
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        Self::count(&mut clients, key, now);
    }

    fn count(clients: &mut HashMap<IpAddr, Budget>, key: IpAddr, now: Instant) {
        if !clients.contains_key(&key) && clients.len() >= MAX_CLIENTS {
            clients.retain(|_, b| b.now(now) < BURST);
            if clients.len() >= MAX_CLIENTS
                && let Some(idle) = clients.iter().min_by_key(|(_, b)| b.at).map(|(k, _)| *k)
            {
                clients.remove(&idle);
            }
        }
        let budget = clients.entry(key).or_insert(Budget { attempts: BURST, at: now });
        *budget = Budget { attempts: (budget.now(now) - 1.0).max(0.0), at: now };
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.clients.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

/// The address the budget is kept for: IPv4 as is, IPv6 by its /64.
pub(crate) fn client(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let block = v6.to_bits() & !((1u128 << 64) - 1);
            IpAddr::V6(std::net::Ipv6Addr::from_bits(block))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn a_few_failures_then_one_every_refill() {
        let gate = LoginGate::default();
        let t0 = Instant::now();
        let a = ip("203.0.113.7");
        for _ in 0..5 {
            assert!(gate.check(a, t0).is_ok());
            gate.failed(a, t0);
        }
        let wait = gate.check(a, t0).unwrap_err();
        assert_eq!(wait, REFILL_EVERY);
        assert!(gate.check(ip("203.0.113.8"), t0).is_ok(), "other clients are not affected");
        assert!(gate.check(a, t0 + REFILL_EVERY / 2).is_err());
        assert!(gate.check(a, t0 + REFILL_EVERY).is_ok());
        gate.failed(a, t0 + REFILL_EVERY);
        assert!(gate.check(a, t0 + REFILL_EVERY).is_err(), "one refilled attempt, used");
        assert!(gate.check(a, t0 + REFILL_EVERY * 7).is_ok());
    }

    #[test]
    fn fail_checks_and_counts_in_one_step_even_from_many_threads() {
        let gate = std::sync::Arc::new(LoginGate::default());
        let now = Instant::now();
        let ip: IpAddr = "192.0.2.7".parse().unwrap();
        let threads: Vec<_> = (0..32)
            .map(|_| {
                let gate = std::sync::Arc::clone(&gate);
                std::thread::spawn(move || gate.fail(ip, now).is_ok())
            })
            .collect();
        let allowed = threads.into_iter().map(|t| t.join().unwrap()).filter(|ok| *ok).count();
        assert_eq!(allowed, 5, "exactly the burst, however the threads interleave");
        assert!(gate.fail(ip, now + REFILL_EVERY).is_ok(), "one more after a refill");
        assert!(gate.fail(ip, now + REFILL_EVERY).is_err());
    }

    #[test]
    fn ipv6_clients_are_counted_per_64() {
        let gate = LoginGate::default();
        let t0 = Instant::now();
        for i in 0..5 {
            gate.failed(ip(&format!("2001:db8:1:2::{i}")), t0);
        }
        assert!(gate.check(ip("2001:db8:1:2::ffff"), t0).is_err());
        assert!(gate.check(ip("2001:db8:1:3::1"), t0).is_ok());
        assert_eq!(client(ip("::ffff:192.0.2.1")), ip("192.0.2.1"));
    }

    #[test]
    fn the_table_stays_bounded() {
        let gate = LoginGate::default();
        let t0 = Instant::now();
        for i in 0..(MAX_CLIENTS + 50) {
            let addr = IpAddr::V4(std::net::Ipv4Addr::from_bits(u32::try_from(i).unwrap()));
            gate.failed(addr, t0 + Duration::from_millis(u64::try_from(i).unwrap()));
        }
        assert_eq!(gate.len(), MAX_CLIENTS);
        let newest = IpAddr::V4(std::net::Ipv4Addr::from_bits(u32::try_from(MAX_CLIENTS + 49).unwrap()));
        assert!(gate.clients.lock().unwrap().contains_key(&newest));
    }
}
