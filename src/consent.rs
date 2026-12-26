//! Who may view the desktop, and when. This module knows nothing about windows or RDP.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use tokio::sync::watch;

/// An unanswered request is refused after this time.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
/// A click meant for something else must not land on a button that just appeared.
const ALLOW_DELAY: Duration = Duration::from_secs(1);

/// Asks the local user for permission. Dropping it refuses or ends the viewing.
pub struct Request {
    viewer: String,
    allowed: watch::Sender<bool>,
}

impl Request {
    pub fn new(viewer: Option<SocketAddr>) -> (Self, Permission) {
        let (allowed, permission) = watch::channel(false);
        let viewer = viewer.map_or("unknown address".to_owned(), |peer| peer.ip().to_string());
        (Self { viewer, allowed }, Permission(permission))
    }
}

/// The viewer's side of a [`Request`]. Both methods are cancel safe.
pub struct Permission(watch::Receiver<bool>);

impl Permission {
    /// Waits for the answer.
    pub async fn granted(&mut self) -> bool {
        self.0.wait_for(|allowed| *allowed).await.is_ok()
    }

    /// Waits until the permission is withdrawn.
    pub async fn ended(&mut self) {
        while self.0.changed().await.is_ok() {}
    }
}

enum State {
    Idle,
    Asking { request: Request, since: Instant },
    Viewing { request: Request, since: Instant },
}

/// Holds at most one request, because the server admits one viewer.
pub struct Consent {
    state: State,
    locked: bool,
}

/// What the local user sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub text: String,
    /// `None` hides the button, `Some(false)` disables it.
    pub allow: Option<bool>,
    /// Label of the button that refuses or stops, if there is anything to stop.
    pub stop: Option<&'static str>,
}

impl Consent {
    pub fn new() -> Self {
        Self {
            state: State::Idle,
            locked: false,
        }
    }

    pub fn ask(&mut self, request: Request, now: Instant) {
        // Nobody can answer on a locked desktop.
        self.state = if self.locked {
            State::Idle
        } else {
            State::Asking {
                request,
                since: now,
            }
        };
    }

    pub fn allow(&mut self, now: Instant) {
        self.state = match std::mem::replace(&mut self.state, State::Idle) {
            State::Asking { request, since } if now.duration_since(since) >= ALLOW_DELAY => {
                request.allowed.send_replace(true);
                State::Viewing {
                    request,
                    since: now,
                }
            }
            unchanged => unchanged,
        };
    }

    /// Refuses the request or ends the viewing.
    pub fn stop(&mut self) {
        self.state = State::Idle;
    }

    /// Ends everything. Unlocking restores nothing: the viewer must ask again.
    pub fn lock(&mut self) {
        self.locked = true;
        self.stop();
    }

    pub fn unlock(&mut self) {
        self.locked = false;
    }

    /// Drops requests that expired or whose viewer left.
    pub fn tick(&mut self, now: Instant) {
        let over = match &self.state {
            State::Idle => false,
            State::Asking { request, since } => {
                request.allowed.is_closed() || now.duration_since(*since) >= ANSWER_TIMEOUT
            }
            State::Viewing { request, .. } => request.allowed.is_closed(),
        };
        if over {
            self.stop();
        }
    }

    pub fn is_asking(&self) -> bool {
        matches!(self.state, State::Asking { .. })
    }

    pub fn view(&self, now: Instant) -> View {
        match &self.state {
            State::Idle => View {
                text: "Nobody is viewing this screen.\n\nClose this window to stop the server."
                    .to_owned(),
                allow: None,
                stop: None,
            },
            State::Asking { request, since } => {
                let elapsed = now.duration_since(*since);
                let left = ANSWER_TIMEOUT.saturating_sub(elapsed).as_secs_f64().ceil();
                View {
                    text: format!(
                        "{} wants to view this screen.\n\nRefused automatically in {left} s.",
                        request.viewer
                    ),
                    allow: Some(elapsed >= ALLOW_DELAY),
                    stop: Some("Refuse"),
                }
            }
            State::Viewing { request, since } => {
                let seconds = now.duration_since(*since).as_secs();
                View {
                    // The first image Windows delivers is blank, and the next one comes only when
                    // the screen changes. The running time makes it change every second.
                    text: format!(
                        "{} IS VIEWING THIS SCREEN.\n\nTime: {}:{:02}",
                        request.viewer,
                        seconds / 60,
                        seconds % 60
                    ),
                    allow: None,
                    stop: Some("Stop"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asking() -> (Consent, Permission, Instant) {
        let now = Instant::now();
        let (request, permission) = Request::new(None);
        let mut consent = Consent::new();
        consent.ask(request, now);
        (consent, permission, now)
    }

    fn viewing() -> (Consent, Permission, Instant) {
        let (mut consent, permission, asked) = asking();
        let now = asked + ALLOW_DELAY;
        consent.allow(now);
        assert!(*permission.0.borrow());
        (consent, permission, now)
    }

    fn is_over(permission: &Permission) -> bool {
        permission.0.has_changed().is_err()
    }

    #[test]
    fn unanswered_request_is_refused_at_the_timeout() {
        let (mut consent, permission, asked) = asking();
        consent.tick(asked + ANSWER_TIMEOUT - Duration::from_millis(1));
        assert!(!is_over(&permission));
        consent.tick(asked + ANSWER_TIMEOUT);
        assert!(is_over(&permission));
        assert!(!*permission.0.borrow());
    }

    #[test]
    fn allow_is_ignored_right_after_the_request_appears() {
        let (mut consent, permission, asked) = asking();
        assert_eq!(consent.view(asked).allow, Some(false));
        consent.allow(asked + ALLOW_DELAY - Duration::from_millis(1));
        assert!(!*permission.0.borrow());
        assert!(consent.is_asking());

        assert_eq!(consent.view(asked + ALLOW_DELAY).allow, Some(true));
        consent.allow(asked + ALLOW_DELAY);
        assert!(*permission.0.borrow());
    }

    #[test]
    fn refusing_and_stopping_both_withdraw_the_permission() {
        for (mut consent, permission, _) in [asking(), viewing()] {
            consent.stop();
            assert!(is_over(&permission));
        }
    }

    #[test]
    fn lock_ends_everything_and_unlock_restores_nothing() {
        for (mut consent, permission, now) in [asking(), viewing()] {
            consent.lock();
            assert!(is_over(&permission));

            let (request, while_locked) = Request::new(None);
            consent.ask(request, now);
            assert!(is_over(&while_locked));

            consent.unlock();
            consent.allow(now + ALLOW_DELAY);
            assert_eq!(consent.view(now).stop, None);

            let (request, after_unlock) = Request::new(None);
            consent.ask(request, now);
            assert!(consent.is_asking());
            assert!(!*after_unlock.0.borrow());
        }
    }

    #[test]
    fn viewing_does_not_expire_but_ends_when_the_viewer_leaves() {
        let (mut consent, permission, now) = viewing();
        consent.tick(now + ANSWER_TIMEOUT * 100);
        assert_eq!(consent.view(now).stop, Some("Stop"));
        drop(permission);
        consent.tick(now);
        assert_eq!(consent.view(now).stop, None);
    }

    #[test]
    fn viewing_changes_the_screen_every_second() {
        let (consent, _permission, now) = viewing();
        let text = |seconds| consent.view(now + Duration::from_secs(seconds)).text;
        assert!(text(0).ends_with("Time: 0:00"));
        assert!(text(1).ends_with("Time: 0:01"));
        assert!(text(61).ends_with("Time: 1:01"));
    }

    #[test]
    fn view_names_the_viewer() {
        let now = Instant::now();
        let (request, _permission) = Request::new(Some(([192, 0, 2, 7], 50000).into()));
        let mut consent = Consent::new();
        consent.ask(request, now);
        assert!(consent.view(now).text.starts_with("192.0.2.7 wants"));
    }

    #[tokio::test]
    async fn permission_reports_refusal_grant_and_withdrawal() {
        let (mut consent, mut permission, _) = asking();
        consent.stop();
        assert!(!permission.granted().await);

        let (mut consent, mut permission, _) = viewing();
        assert!(permission.granted().await);
        consent.stop();
        permission.ended().await;
    }
}
