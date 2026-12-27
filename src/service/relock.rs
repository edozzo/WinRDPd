//! Locks the desktop again that a login from afar opened.
//!
//! Otherwise whoever is at the physical screen could use it after the client left.

use std::thread;
use std::time::{Duration, Instant};

use super::process::Child;
use super::sessions::{self, Access};
use crate::account::Sid;
use crate::log::log;

/// Longer than credentials live, because a login may still finish after the client left.
const PATIENCE: Duration = Duration::from_secs(40);
/// How long Windows may take to accept the request.
const LOCK_TIMEOUT: Duration = Duration::from_secs(2);
const LOCK_POLL: Duration = Duration::from_millis(20);

#[derive(Default)]
pub struct Relock {
    /// Whose desktop to lock, if it was not open before the login.
    user: Option<Sid>,
    /// When the client left.
    left: Option<Instant>,
}

impl Relock {
    /// A client logged in. The desktop may have been open before.
    pub fn arrived(&mut self, user: &Sid, was_open: bool) {
        // It may be open only because it was not locked yet after the previous client.
        if !was_open || self.user.as_ref() != Some(user) {
            self.user = (!was_open).then(|| user.clone());
        }
        self.left = None;
    }

    pub fn left(&mut self) {
        self.left.get_or_insert_with(Instant::now);
    }

    /// Locks the desktop once the client left and the desktop is there.
    pub fn advance(&mut self) {
        self.advance_with(Instant::now(), |user| {
            let Ok(Access::Own(session)) = sessions::open_to(user) else {
                return false;
            };
            if !sessions::shows_desktop(session, user).unwrap_or(false) {
                return false;
            }
            if let Err(error) = lock(user, session) {
                log(&format!("cannot lock the desktop: {error}"));
            }
            true
        });
    }

    /// The function returns whether there was a desktop to lock.
    fn advance_with(&mut self, now: Instant, lock: impl FnOnce(&Sid) -> bool) {
        let (Some(user), Some(left)) = (&self.user, self.left) else {
            return;
        };
        if lock(user) || now.duration_since(left) > PATIENCE {
            self.user = None;
        }
    }
}

/// Windows lets only a program of the user lock the desktop.
fn lock(user: &Sid, session: u32) -> Result<(), Box<dyn std::error::Error>> {
    let account = sessions::token_of(user, session)?;
    if !Child::start_lock(&account)?.has_ended_within(LOCK_TIMEOUT) {
        return Err("Windows did not answer".into());
    }
    // Windows locks only after the program ended. A client that logs in before that would find the
    // desktop open, get no help with the lock screen, and leave the desktop open afterwards.
    if !comes_true(LOCK_TIMEOUT, || {
        !sessions::shows_desktop(session, user).unwrap_or(true)
    }) {
        return Err("it stayed open".into());
    }
    log("locked the desktop after the client left");
    Ok(())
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

    /// Returns whether the desktop is locked after this time.
    fn locks(relock: &mut Relock, now: Instant, is_there: bool) -> bool {
        let mut asked = false;
        relock.advance_with(now, |_| {
            asked = true;
            is_there
        });
        asked && is_there
    }

    #[test]
    fn only_a_desktop_that_the_login_opened_is_locked_and_only_once() {
        let (user, now) = (Sid::for_test(1), Instant::now());
        let mut relock = Relock::default();
        relock.arrived(&user, false);
        assert!(!locks(&mut relock, now, true), "the client is still there");
        relock.left();
        // The login may still be under way.
        assert!(!locks(&mut relock, now, false));
        assert!(locks(&mut relock, now, true));
        assert!(!locks(&mut relock, now, true));

        relock.arrived(&user, true);
        relock.left();
        assert!(!locks(&mut relock, now, true), "somebody was there before");
    }

    #[test]
    fn a_quick_return_does_not_leave_the_desktop_open() {
        let (user, other, now) = (Sid::for_test(1), Sid::for_test(2), Instant::now());
        let mut relock = Relock::default();
        relock.arrived(&user, false);
        relock.left();
        relock.arrived(&user, true);
        assert!(!locks(&mut relock, now, true));
        relock.left();
        assert!(locks(&mut relock, now, true));

        relock.arrived(&user, false);
        relock.left();
        relock.arrived(&other, true);
        relock.left();
        assert!(!locks(&mut relock, now, true));
    }

    #[test]
    fn a_login_that_never_finished_is_forgotten() {
        let user = Sid::for_test(1);
        let mut relock = Relock::default();
        relock.arrived(&user, false);
        relock.left();
        let later = Instant::now() + PATIENCE + Duration::from_secs(1);
        assert!(!locks(&mut relock, later, false));
        assert!(!locks(&mut relock, later, true));
    }
}
