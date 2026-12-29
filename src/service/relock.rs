//! Locks the desktop again that a login from afar opened.
//!
//! Otherwise whoever is at the physical screen could use it after the client left. The duty ends
//! only when the desktop is known to be locked, or when a limit is over, which the log then tells.

use std::error::Error;
use std::thread;
use std::time::{Duration, Instant};

use super::event::{self, Event};
use super::process::Child;
use super::sessions::{self, Access, Desktop};
use crate::account::Sid;
use crate::log::log;

/// How long to wait for the desktop. Longer than credentials live, because a login may still
/// finish after the client left.
const PATIENCE: Duration = Duration::from_secs(40);
/// How long to try again once the desktop is open.
const PERSISTENCE: Duration = Duration::from_secs(30);
/// Between two attempts, which each start a process.
const PAUSE: Duration = Duration::from_secs(1);
/// How long Windows may take to accept the request, and then to lock.
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_POLL: Duration = Duration::from_millis(20);
/// How long [`Relock::finish`] may take: both limits, and the attempt that runs when they end.
pub const LONGEST: Duration = Duration::from_secs(80);

#[derive(Default)]
pub struct Relock {
    /// Whose desktop to lock, if it was not open before the login.
    user: Option<Sid>,
    phase: Phase,
}

#[derive(Default)]
enum Phase {
    /// The client may still be there.
    #[default]
    Present,
    Left {
        since: Instant,
        /// When the desktop was first seen open after the client left.
        opened: Option<Instant>,
        tried: Option<Instant>,
    },
    /// The desktop may be open. Another login of the same user takes the duty up again.
    GaveUp,
}

/// What the console shows, as far as the duty is concerned.
#[derive(Clone, Copy)]
enum Look {
    Open(u32),
    Closed,
    /// Windows does not tell. The session is missing if not even that is known.
    Unclear(Option<u32>),
    /// The user is not at the console.
    Absent,
}

/// What this module needs from Windows. Tests replace it.
trait Windows {
    fn now(&self) -> Instant;
    fn pause(&mut self);
    fn look(&mut self, user: &Sid) -> Look;
    /// Succeeds only if the desktop is locked afterwards.
    fn lock(&mut self, user: &Sid, session: u32) -> Result<(), Box<dyn Error>>;
}

impl Relock {
    /// A client logged in. The desktop may have been open before.
    pub fn arrived(&mut self, user: &Sid, was_open: bool) {
        // It may be open only because it was not locked yet after the previous client.
        if !was_open || self.user.as_ref() != Some(user) {
            self.user = (!was_open).then(|| user.clone());
        }
        self.phase = Phase::Present;
    }

    pub fn left(&mut self) {
        self.left_at(Instant::now());
    }

    fn left_at(&mut self, now: Instant) {
        if let Phase::Present = self.phase {
            self.phase = Phase::Left {
                since: now,
                opened: None,
                tried: None,
            };
        }
    }

    /// Whether there is still something to do, now or after the client leaves.
    pub fn is_pending(&self) -> bool {
        self.user.is_some() && !matches!(self.phase, Phase::GaveUp)
    }

    /// Locks the desktop once the client left and the desktop is there.
    pub fn advance(&mut self) {
        self.advance_with(&mut Console);
    }

    /// Does what is left to do, for a service that stops. Takes [`LONGEST`] at most.
    pub fn finish(&mut self) {
        self.finish_with(&mut Console);
    }

    fn finish_with(&mut self, windows: &mut impl Windows) {
        self.left_at(windows.now());
        self.advance_with(windows);
        while self.is_pending() {
            windows.pause();
            self.advance_with(windows);
        }
    }

    fn advance_with(&mut self, windows: &mut impl Windows) {
        let Some(user) = &self.user else {
            return;
        };
        let Phase::Left {
            since,
            opened,
            tried,
        } = &mut self.phase
        else {
            return;
        };
        let now = windows.now();
        let look = windows.look(user);
        let session = match look {
            Look::Open(session) => {
                opened.get_or_insert(now);
                Some(session)
            }
            // The login is over and nobody else can finish one, so it stays locked.
            Look::Closed if opened.is_some() => {
                self.user = None;
                return;
            }
            Look::Unclear(session) => session,
            // The login may still be under way. Even another user at the console does not end the
            // duty, because Windows may only be about to change the session.
            Look::Closed | Look::Absent => None,
        };
        if let Some(session) = session
            && tried.is_none_or(|tried| now.duration_since(tried) >= PAUSE)
        {
            match windows.lock(user, session) {
                Ok(()) => {
                    log("locked the desktop after the client left");
                    self.user = None;
                    return;
                }
                Err(error) => log(&format!("cannot lock the desktop: {error}")),
            }
            *tried = Some(windows.now());
        }
        let limit = opened.map_or(*since + PATIENCE, |opened| opened + PERSISTENCE);
        if windows.now() < limit {
            return;
        }
        match look {
            Look::Open(_) | Look::Unclear(_) => {
                event::report(
                    Event::LockFailed,
                    "WARNING: gave up locking the desktop. It may be open at the computer.",
                );
                self.phase = Phase::GaveUp;
            }
            Look::Closed | Look::Absent => {
                log("no desktop to lock after the client left");
                self.user = None;
            }
        }
    }
}

struct Console;

impl Windows for Console {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn pause(&mut self) {
        thread::sleep(super::POLL);
    }

    fn look(&mut self, user: &Sid) -> Look {
        let session = match sessions::open_to(user) {
            Ok(Access::Own(session)) => session,
            Ok(Access::LoginScreen(_) | Access::OtherUser | Access::Changing) => {
                return Look::Absent;
            }
            Err(_) => return Look::Unclear(None),
        };
        match sessions::desktop(session, user) {
            Ok(Desktop::Open) => Look::Open(session),
            Ok(Desktop::Closed) => Look::Closed,
            Ok(Desktop::Unclear) | Err(_) => Look::Unclear(Some(session)),
        }
    }

    /// Windows lets only a program of the user lock the desktop.
    fn lock(&mut self, user: &Sid, session: u32) -> Result<(), Box<dyn Error>> {
        let account = sessions::token_of(user, session)?;
        if !Child::start_lock(&account)?.has_ended_within(LOCK_TIMEOUT) {
            return Err("Windows did not answer".into());
        }
        // Windows locks only after the program ended. A client that logs in before that would find
        // the desktop open, get no help with the lock screen, and leave the desktop open
        // afterwards.
        if !comes_true(LOCK_TIMEOUT, || {
            matches!(sessions::desktop(session, user), Ok(Desktop::Closed))
        }) {
            return Err("Windows does not report it as locked".into());
        }
        Ok(())
    }
}

/// Asks again and again until the answer is yes or the time is over.
fn comes_true(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while !condition() {
        if start.elapsed() >= limit {
            return false;
        }
        thread::sleep(LOCK_POLL);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION: u32 = 1;
    const STEP: Duration = Duration::from_millis(250);

    /// A console whose time passes only in `pause`.
    struct Fake {
        now: Instant,
        shows: Look,
        /// What the console shows from this moment on.
        next: Option<(Instant, Look)>,
        /// How many attempts fail before one succeeds.
        failures: usize,
        attempts: usize,
        /// How long each attempt takes.
        delay: Duration,
    }

    impl Fake {
        fn new(shows: Look) -> Self {
            Self {
                now: Instant::now(),
                shows,
                next: None,
                failures: 0,
                attempts: 0,
                delay: Duration::ZERO,
            }
        }

        fn after(mut self, delay: Duration, shows: Look) -> Self {
            self.next = Some((self.now + delay, shows));
            self
        }

        fn failing(mut self, failures: usize) -> Self {
            self.failures = failures;
            self
        }

        fn is_locked(&self) -> bool {
            matches!(self.shows, Look::Closed)
        }
    }

    impl Windows for Fake {
        fn now(&self) -> Instant {
            self.now
        }

        fn pause(&mut self) {
            self.now += STEP;
        }

        fn look(&mut self, _user: &Sid) -> Look {
            if let Some((at, shows)) = self.next
                && self.now >= at
            {
                self.shows = shows;
                self.next = None;
            }
            self.shows
        }

        fn lock(&mut self, _user: &Sid, session: u32) -> Result<(), Box<dyn Error>> {
            assert_eq!(session, SESSION);
            self.attempts += 1;
            self.now += self.delay;
            if self.attempts <= self.failures {
                return Err("test".into());
            }
            self.shows = Look::Closed;
            Ok(())
        }
    }

    /// The duty after a client that opened the desktop left.
    fn owed(windows: &Fake) -> Relock {
        let mut relock = Relock::default();
        relock.arrived(&Sid::for_test(1), false);
        relock.left_at(windows.now);
        relock
    }

    #[test]
    fn waiting_ends_with_the_change_or_the_time() {
        let mut looks = 0;
        assert!(comes_true(Duration::from_secs(60), || {
            looks += 1;
            looks == 3
        }));
        assert_eq!(looks, 3);
        assert!(!comes_true(LOCK_POLL, || false));
    }

    #[test]
    fn only_a_desktop_that_the_login_opened_is_locked_and_only_once() {
        let user = Sid::for_test(1);
        let mut windows = Fake::new(Look::Open(SESSION));
        let mut relock = Relock::default();
        relock.arrived(&user, false);
        relock.advance_with(&mut windows);
        assert_eq!(windows.attempts, 0, "the client is still there");
        relock.left_at(windows.now);
        relock.advance_with(&mut windows);
        assert!(windows.is_locked() && !relock.is_pending());

        // Whoever unlocks it later has the password.
        windows.shows = Look::Open(SESSION);
        relock.advance_with(&mut windows);
        relock.arrived(&user, true);
        relock.finish_with(&mut windows);
        assert_eq!(windows.attempts, 1, "somebody was there before");
    }

    #[test]
    fn a_failed_lock_is_tried_again() {
        let mut windows = Fake::new(Look::Open(SESSION)).failing(3);
        let start = windows.now;
        let mut relock = owed(&windows);
        relock.advance_with(&mut windows);
        assert!(relock.is_pending(), "the failure must not end the duty");
        relock.finish_with(&mut windows);
        assert!(windows.is_locked());
        assert_eq!(windows.attempts, 4);
        assert_eq!(windows.now - start, 3 * PAUSE);
    }

    #[test]
    fn attempts_end_with_the_limit_and_the_duty_returns_with_the_user() {
        let mut windows = Fake::new(Look::Open(SESSION)).failing(usize::MAX);
        let start = windows.now;
        let mut relock = owed(&windows);
        relock.finish_with(&mut windows);
        assert_eq!(windows.now - start, PERSISTENCE);
        assert_eq!(windows.attempts, 31);
        relock.advance_with(&mut windows);
        assert_eq!(windows.attempts, 31);

        // The desktop is open only because it could not be locked.
        windows.failures = 0;
        relock.arrived(&Sid::for_test(1), true);
        relock.finish_with(&mut windows);
        assert!(windows.is_locked());
    }

    #[test]
    fn a_login_that_finishes_after_the_client_left_is_locked() {
        for before in [Look::Closed, Look::Absent, Look::Unclear(None)] {
            // As late as possible, and the first attempts still fail.
            let late = PATIENCE - STEP;
            let mut windows = Fake::new(before)
                .after(late, Look::Open(SESSION))
                .failing(5);
            let mut relock = owed(&windows);
            relock.finish_with(&mut windows);
            assert!(windows.is_locked());
            assert_eq!(windows.attempts, 6);
        }
    }

    #[test]
    fn a_login_that_never_finished_is_forgotten() {
        for shows in [Look::Closed, Look::Absent] {
            let mut windows = Fake::new(shows);
            let start = windows.now;
            let mut relock = owed(&windows);
            relock.finish_with(&mut windows);
            assert_eq!(windows.now - start, PATIENCE);
            windows.shows = Look::Open(SESSION);
            relock.advance_with(&mut windows);
            assert_eq!(windows.attempts, 0, "somebody else opened it");
        }
    }

    #[test]
    fn an_unclear_state_is_neither_open_nor_locked() {
        // It is worth an attempt, whose result counts.
        let mut windows = Fake::new(Look::Unclear(Some(SESSION))).failing(1);
        let mut relock = owed(&windows);
        relock.finish_with(&mut windows);
        assert!(windows.is_locked());
        assert_eq!(windows.attempts, 2);

        // An unclear moment before the end of a login must not end the duty.
        let mut windows = Fake::new(Look::Unclear(Some(SESSION)))
            .after(STEP, Look::Closed)
            .failing(1);
        let mut relock = owed(&windows);
        relock.advance_with(&mut windows);
        windows.pause();
        relock.advance_with(&mut windows);
        assert!(relock.is_pending());

        // Without a session there is nothing to try, and the time is limited.
        let mut windows = Fake::new(Look::Unclear(None));
        let start = windows.now;
        let mut relock = owed(&windows);
        relock.finish_with(&mut windows);
        assert_eq!((windows.attempts, windows.now - start), (0, PATIENCE));
        assert!(matches!(relock.phase, Phase::GaveUp));
    }

    #[test]
    fn a_lock_that_takes_effect_late_is_not_repeated() {
        let mut windows = Fake::new(Look::Open(SESSION))
            .after(STEP, Look::Closed)
            .failing(1);
        let mut relock = owed(&windows);
        relock.finish_with(&mut windows);
        assert_eq!(windows.attempts, 1);
        // The user returns with the password.
        windows.shows = Look::Open(SESSION);
        relock.advance_with(&mut windows);
        assert_eq!(windows.attempts, 1);
    }

    #[test]
    fn a_quick_return_does_not_leave_the_desktop_open() {
        let (user, other) = (Sid::for_test(1), Sid::for_test(2));
        let mut windows = Fake::new(Look::Open(SESSION)).failing(1);
        let mut relock = owed(&windows);
        relock.advance_with(&mut windows);
        relock.arrived(&user, true);
        windows.now += 2 * PATIENCE;
        relock.advance_with(&mut windows);
        assert_eq!(windows.attempts, 1, "the client is there again");
        relock.finish_with(&mut windows);
        assert!(windows.is_locked());

        // The desktop of somebody who was there before stays as it is.
        let mut windows = Fake::new(Look::Open(SESSION));
        let mut relock = owed(&windows);
        relock.arrived(&other, true);
        relock.finish_with(&mut windows);
        assert_eq!(windows.attempts, 0);
    }

    #[test]
    fn stopping_waits_only_as_long_as_promised() {
        // Everything as late and as slow as possible.
        let mut windows = Fake::new(Look::Absent)
            .after(PATIENCE - STEP, Look::Open(SESSION))
            .failing(usize::MAX);
        windows.delay = 2 * LOCK_TIMEOUT;
        let start = windows.now;
        let mut relock = owed(&windows);
        relock.finish_with(&mut windows);
        assert!(windows.now - start <= LONGEST);

        let mut windows = Fake::new(Look::Open(SESSION));
        let start = windows.now;
        Relock::default().finish_with(&mut windows);
        assert_eq!((windows.attempts, windows.now - start), (0, Duration::ZERO));
    }
}
