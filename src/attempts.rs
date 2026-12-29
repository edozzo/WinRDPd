//! Limits login attempts from one address, before Windows locks the account for everybody.
//!
//! The service owns the state, because the network process may fall into foreign hands. This module
//! knows nothing about processes or Windows. See `docs/adr/0004-central-attempt-limit.md`.

use std::collections::HashMap;
use std::hash::{BuildHasher as _, RandomState};
use std::net::{IpAddr, Ipv4Addr};
use std::time::{Duration, Instant};

/// Failures within [`WINDOW`] that cause a block.
const LIMIT: usize = 5;
const WINDOW: Duration = Duration::from_secs(10 * 60);
/// The first block. Each further one takes twice as long as the one before.
const FIRST_BLOCK: Duration = Duration::from_secs(10 * 60);
const LONGEST_BLOCK: Duration = Duration::from_secs(4 * 60 * 60);
/// How long earlier blocks count.
const MEMORY: Duration = Duration::from_secs(24 * 60 * 60);
/// Bounds the memory that strangers can use.
const ADDRESSES: usize = 1024;

/// Who counts as one client.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Origin {
    V4(Ipv4Addr),
    /// The first 64 bits, because one client usually has all addresses behind them.
    V6([u16; 4]),
    /// Everybody who does not fit into the table while all entries are blocked.
    Crowd,
}

impl From<IpAddr> for Origin {
    fn from(address: IpAddr) -> Self {
        match address.to_canonical() {
            IpAddr::V4(address) => Self::V4(address),
            IpAddr::V6(address) => {
                let [a, b, c, d, ..] = address.segments();
                Self::V6([a, b, c, d])
            }
        }
    }
}

struct Record {
    /// When, and for which account if that is known. Never more than [`LIMIT`].
    failures: Vec<(Instant, Option<u64>)>,
    last: Instant,
    blocked_until: Option<Instant>,
    /// How many blocks there were.
    blocks: u32,
}

impl Record {
    fn is_blocked(&self, now: Instant) -> bool {
        self.blocked_until.is_some_and(|end| now < end)
    }

    fn is_outdated(&self, now: Instant) -> bool {
        let memory = if self.blocks > 0 { MEMORY } else { WINDOW };
        !self.is_blocked(now) && now.duration_since(self.last) >= memory
    }
}

#[derive(Default)]
struct Attempts(HashMap<Origin, Record>);

impl Attempts {
    fn origin(&self, address: IpAddr, now: Instant) -> Origin {
        let origin = Origin::from(address);
        let has_room = || {
            self.0
                .iter()
                .any(|(origin, record)| *origin != Origin::Crowd && !record.is_blocked(now))
        };
        if self.0.contains_key(&origin) || self.0.len() < ADDRESSES || has_room() {
            origin
        } else {
            Origin::Crowd
        }
    }

    fn is_blocked(&self, address: IpAddr, now: Instant) -> bool {
        let origin = self.origin(address, now);
        self.0
            .get(&origin)
            .is_some_and(|record| record.is_blocked(now))
    }

    /// Counts an attempt as a failure, unless the address is blocked.
    fn failed(&mut self, address: IpAddr, account: Option<u64>, now: Instant) -> Verdict {
        self.0.retain(|_, record| !record.is_outdated(now));
        let origin = self.origin(address, now);
        if origin != Origin::Crowd
            && !self.0.contains_key(&origin)
            && self.0.len() >= ADDRESSES
            && let Some(oldest) = self
                .0
                .iter()
                .filter(|(origin, record)| **origin != Origin::Crowd && !record.is_blocked(now))
                .min_by_key(|(_, record)| record.last)
                .map(|(origin, _)| *origin)
        {
            self.0.remove(&oldest);
        }
        let record = self.0.entry(origin).or_insert_with(|| Record {
            failures: Vec::new(),
            last: now,
            blocked_until: None,
            blocks: 0,
        });
        if record.is_blocked(now) {
            return Verdict::Blocked;
        }
        if record.blocked_until.take().is_some() {
            record.failures.clear();
        }
        record
            .failures
            .retain(|(time, _)| now.duration_since(*time) < WINDOW);
        record.failures.push((now, account));
        record.last = now;
        if record.failures.len() < LIMIT {
            return Verdict::Counted;
        }
        let block = FIRST_BLOCK.saturating_mul(1 << record.blocks.min(16));
        record.blocks = record.blocks.saturating_add(1);
        record.blocked_until = Some(now + block.min(LONGEST_BLOCK));
        Verdict::CountedAndBlocked
    }

    /// Takes back the attempt that was counted last, and earlier failures of the same account.
    /// Those of other accounts stay, so that nobody can guess without end by logging in between.
    fn succeeded(&mut self, address: IpAddr, account: u64, now: Instant) {
        let origin = self.origin(address, now);
        let Some(record) = self.0.get_mut(&origin) else {
            return;
        };
        record.failures.retain(|(_, other)| *other != Some(account));
        // Only the attempt that succeeded can have caused it.
        if record.blocked_until.take().is_some() {
            record.blocks = record.blocks.saturating_sub(1);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// Not counted. The attempt must not take place.
    Blocked,
    Counted,
    /// The last one for now.
    CountedAndBlocked,
}

/// Guards the only place of the server.
#[derive(Default)]
pub struct Door {
    attempts: Attempts,
    /// The client that has the place.
    client: Option<IpAddr>,
    /// Turns names into numbers, so that no name stays in memory.
    names: RandomState,
    /// Whether the last attempt caused a block that nobody was told about.
    news: bool,
}

impl Door {
    /// A client connected. Returns whether it may try to log in.
    pub fn arrived(&mut self, client: IpAddr, now: Instant) -> bool {
        self.client = Some(client);
        !self.attempts.is_blocked(client, now)
    }

    pub fn left(&mut self) {
        self.client = None;
    }

    /// Must come before the password is checked, because the client may leave in the meantime.
    /// Returns whether the check may take place. Without a client it may not.
    pub fn may_try(&mut self, domain: &str, username: &str, now: Instant) -> bool {
        let account = self.account(domain, username);
        self.count(Some(account), now)
    }

    /// The attempt that [`Self::may_try`] allowed was successful.
    pub fn succeeded(&mut self, domain: &str, username: &str, now: Instant) {
        let account = self.account(domain, username);
        if let Some(client) = self.client {
            self.attempts.succeeded(client, account, now);
            self.news = false;
        }
    }

    /// Windows refused a password that this program never saw.
    pub fn failed(&mut self, now: Instant) {
        self.count(None, now);
    }

    /// The current client, if its last attempt caused a block.
    pub fn newly_blocked(&mut self, now: Instant) -> Option<IpAddr> {
        let client = self.client.filter(|_| self.news)?;
        self.news = false;
        self.attempts.is_blocked(client, now).then_some(client)
    }

    /// Lifts all blocks and forgets all failures.
    pub fn forget(&mut self) {
        self.attempts = Attempts::default();
    }

    fn count(&mut self, account: Option<u64>, now: Instant) -> bool {
        let Some(client) = self.client else {
            return false;
        };
        let verdict = self.attempts.failed(client, account, now);
        self.news |= verdict == Verdict::CountedAndBlocked;
        verdict != Verdict::Blocked
    }

    /// Different spellings of the same account count as different ones, which only makes the limit
    /// stricter.
    fn account(&self, domain: &str, username: &str) -> u64 {
        self.names
            .hash_one((domain.to_lowercase(), username.to_lowercase()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ONE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
    const OTHER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));
    const SECOND: Duration = Duration::from_secs(1);

    fn block(attempts: &mut Attempts, address: IpAddr, now: Instant) {
        for number in 1..=LIMIT {
            assert!(!attempts.is_blocked(address, now));
            let verdict = attempts.failed(address, None, now);
            assert_eq!(verdict == Verdict::CountedAndBlocked, number == LIMIT);
        }
        assert_eq!(attempts.failed(address, None, now), Verdict::Blocked);
    }

    #[test]
    fn repeated_failures_block_only_their_address() {
        let start = Instant::now();
        let mut attempts = Attempts::default();
        block(&mut attempts, ONE, start);
        assert!(!attempts.is_blocked(OTHER, start));
    }

    #[test]
    fn block_starts_with_the_last_failure_and_doubles() {
        let mut now = Instant::now();
        let mut attempts = Attempts::default();
        for _ in 1..LIMIT {
            attempts.failed(ONE, None, now);
        }
        // The first failures are almost forgotten.
        now += WINDOW - SECOND;
        attempts.failed(ONE, None, now);
        let mut length = FIRST_BLOCK;
        for _ in 0..8 {
            assert!(attempts.is_blocked(ONE, now + length - SECOND));
            now += length;
            assert!(!attempts.is_blocked(ONE, now));
            block(&mut attempts, ONE, now);
            length = (length * 2).min(LONGEST_BLOCK);
        }
        // After a quiet day the first block is short again.
        now += MEMORY + LONGEST_BLOCK;
        block(&mut attempts, ONE, now);
        assert!(!attempts.is_blocked(ONE, now + FIRST_BLOCK));
    }

    #[test]
    fn old_failures_do_not_count() {
        let mut now = Instant::now();
        let mut attempts = Attempts::default();
        for _ in 0..3 * LIMIT {
            attempts.failed(ONE, None, now);
            assert!(!attempts.is_blocked(ONE, now));
            now += WINDOW / 4;
        }
    }

    #[test]
    fn own_account_does_not_help_to_guess_another() {
        let now = Instant::now();
        let mut door = Door::default();
        assert!(door.arrived(ONE, now));
        let mut guesses = 0;
        for _ in 0..20 {
            for _ in 0..LIMIT - 1 {
                guesses += u32::from(door.may_try("", "victim", now));
            }
            if door.may_try("", "own", now) {
                door.succeeded("", "own", now);
            }
        }
        assert_eq!(guesses, LIMIT as u32);
    }

    #[test]
    fn success_forgets_the_failures_of_its_account() {
        let now = Instant::now();
        let mut door = Door::default();
        door.arrived(ONE, now);
        for _ in 0..20 {
            // The last attempt that is allowed succeeds.
            for _ in 0..LIMIT {
                assert!(door.may_try("PC", "Anna", now));
            }
            door.succeeded("pc", "anna", now);
            assert_eq!(door.newly_blocked(now), None);
        }
        for number in 1..=2 * LIMIT {
            door.failed(now);
            // Told once.
            assert_eq!(door.newly_blocked(now).is_some(), number == LIMIT);
        }
    }

    #[test]
    fn nobody_tries_without_a_connection() {
        let now = Instant::now();
        let mut door = Door::default();
        assert!(!door.may_try("", "a", now));
        door.arrived(ONE, now);
        assert!(door.may_try("", "a", now));
        door.left();
        assert!(!door.may_try("", "a", now));
    }

    #[test]
    fn addresses_of_one_client_count_together() {
        let now = Instant::now();
        let mut attempts = Attempts::default();
        block(&mut attempts, ONE, now);
        assert!(attempts.is_blocked("::ffff:10.0.0.1".parse().unwrap(), now));
        block(&mut attempts, "2001:db8:1:2::1".parse().unwrap(), now);
        assert!(attempts.is_blocked("2001:db8:1:2:3::4".parse().unwrap(), now));
        assert!(!attempts.is_blocked("2001:db8:1:3::1".parse().unwrap(), now));
    }

    #[test]
    fn many_addresses_neither_fill_memory_nor_push_out_a_block() {
        let now = Instant::now();
        let address = |number: u32| IpAddr::V4(number.into());
        let mut attempts = Attempts::default();
        block(&mut attempts, ONE, now);
        for number in 0..2 * ADDRESSES as u32 {
            attempts.failed(address(number), None, now + SECOND);
        }
        assert_eq!(attempts.0.len(), ADDRESSES);
        assert!(attempts.is_blocked(ONE, now + SECOND));
        // Once everybody is blocked, the others share one entry.
        for number in 0..2 * ADDRESSES as u32 {
            for _ in 0..LIMIT {
                attempts.failed(address(number), None, now + SECOND);
            }
        }
        assert!(attempts.0.len() <= ADDRESSES + 1);
        assert!(attempts.is_blocked(address(9_999_999), now + SECOND));
        assert!(!attempts.is_blocked(address(9_999_999), now + SECOND + FIRST_BLOCK));
    }
}
