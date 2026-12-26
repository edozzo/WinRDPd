//! Limits failed logins from one address, before Windows locks the account for everybody.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

const LIMIT: u32 = 5;
const WINDOW: Duration = Duration::from_secs(10 * 60);
/// Bounds the memory that strangers can use.
const ADDRESSES: usize = 1024;

/// Failures and the time of the first one, for each address.
#[derive(Default)]
pub struct Attempts(HashMap<IpAddr, (u32, Instant)>);

impl Attempts {
    pub fn is_blocked(&self, address: IpAddr, now: Instant) -> bool {
        self.0.get(&address).is_some_and(|(failures, since)| {
            *failures >= LIMIT && now.duration_since(*since) < WINDOW
        })
    }

    pub fn failed(&mut self, address: IpAddr, now: Instant) {
        self.0
            .retain(|_, (_, since)| now.duration_since(*since) < WINDOW);
        if self.0.len() >= ADDRESSES
            && !self.0.contains_key(&address)
            && let Some(oldest) = self
                .0
                .iter()
                .min_by_key(|(_, (_, since))| *since)
                .map(|(address, _)| *address)
        {
            self.0.remove(&oldest);
        }
        self.0.entry(address).or_insert((0, now)).0 += 1;
    }

    pub fn succeeded(&mut self, address: IpAddr) {
        self.0.remove(&address);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));
    const OTHER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2));

    #[test]
    fn repeated_failures_block_only_their_address_and_only_for_a_while() {
        let start = Instant::now();
        let mut attempts = Attempts::default();
        for _ in 0..LIMIT {
            assert!(!attempts.is_blocked(ONE, start));
            attempts.failed(ONE, start);
        }
        assert!(attempts.is_blocked(ONE, start));
        assert!(!attempts.is_blocked(OTHER, start));
        assert!(!attempts.is_blocked(ONE, start + WINDOW));
        attempts.failed(ONE, start + WINDOW);
        assert!(!attempts.is_blocked(ONE, start + WINDOW));
    }

    #[test]
    fn a_success_forgets_the_failures() {
        let start = Instant::now();
        let mut attempts = Attempts::default();
        for _ in 0..LIMIT {
            attempts.failed(ONE, start);
        }
        attempts.succeeded(ONE);
        assert!(!attempts.is_blocked(ONE, start));
    }

    #[test]
    fn memory_is_bounded() {
        let start = Instant::now();
        let mut attempts = Attempts::default();
        for number in 0..2 * ADDRESSES as u32 {
            attempts.failed(IpAddr::V4(number.into()), start);
        }
        assert_eq!(attempts.0.len(), ADDRESSES);
    }
}
