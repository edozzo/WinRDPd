//! Who is viewing the desktop, and until when. This module knows nothing about windows or RDP.

use std::net::SocketAddr;
use std::time::Instant;

use tokio::sync::watch;

/// Asks to view the desktop. Dropping it refuses or ends the viewing.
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

/// The viewer's side of a [`Request`]. Its methods are cancel safe.
#[derive(Clone)]
pub struct Permission(watch::Receiver<bool>);

impl Permission {
    /// Waits for the answer.
    pub async fn granted(&mut self) -> bool {
        self.0.wait_for(|allowed| *allowed).await.is_ok()
    }

    pub fn is_valid(&self) -> bool {
        // A withdrawn permission keeps its last value.
        *self.0.borrow() && self.0.has_changed().is_ok()
    }

    /// Waits until the permission is withdrawn.
    pub async fn ended(&mut self) {
        while self.0.changed().await.is_ok() {}
    }
}

/// Holds at most one viewer, because the server admits one.
pub struct Viewing {
    current: Option<(Request, Instant)>,
    locked: bool,
}

/// What the local user sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct View {
    pub text: String,
    pub can_stop: bool,
}

impl Viewing {
    pub fn new() -> Self {
        Self {
            current: None,
            locked: false,
        }
    }

    /// Admits a viewer that the server authenticated, unless the session is locked.
    pub fn start(&mut self, request: Request, now: Instant) {
        self.stop();
        if !self.locked {
            request.allowed.send_replace(true);
            self.current = Some((request, now));
        }
    }

    pub fn stop(&mut self) {
        self.current = None;
    }

    /// Ends the viewing. Unlocking does not restore it: the viewer must log in again.
    pub fn lock(&mut self) {
        self.locked = true;
        self.stop();
    }

    pub fn unlock(&mut self) {
        self.locked = false;
    }

    /// Notices that the viewer left.
    pub fn tick(&mut self) {
        self.current
            .take_if(|(request, _)| request.allowed.is_closed());
    }

    pub fn view(&self, now: Instant) -> View {
        match &self.current {
            None => View {
                text: "Nobody is connected.\n\nClose this window to stop the server.".to_owned(),
                can_stop: false,
            },
            Some((request, since)) => {
                let seconds = now.duration_since(*since).as_secs();
                View {
                    // The first image Windows delivers is blank, and the next one comes only when
                    // the screen changes. The running time makes it change every second.
                    text: format!(
                        "{} CONTROLS THIS COMPUTER.\n\nTime: {}:{:02}",
                        request.viewer,
                        seconds / 60,
                        seconds % 60
                    ),
                    can_stop: true,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn viewing() -> (Viewing, Permission, Instant) {
        let now = Instant::now();
        let (request, permission) = Request::new(Some(([192, 0, 2, 7], 50000).into()));
        let mut viewing = Viewing::new();
        viewing.start(request, now);
        assert!(*permission.0.borrow());
        (viewing, permission, now)
    }

    fn is_over(permission: &Permission) -> bool {
        permission.0.has_changed().is_err()
    }

    #[test]
    fn view_names_the_viewer_and_changes_every_second() {
        let (viewing, _permission, now) = viewing();
        let text = |seconds| viewing.view(now + Duration::from_secs(seconds)).text;
        assert!(text(0).starts_with("192.0.2.7 CONTROLS"));
        assert!(text(0).ends_with("Time: 0:00"));
        assert!(text(1).ends_with("Time: 0:01"));
        assert!(text(61).ends_with("Time: 1:01"));
    }

    #[test]
    fn stopping_withdraws_the_permission() {
        let (mut viewing, permission, now) = viewing();
        viewing.stop();
        assert!(is_over(&permission));
        assert!(!viewing.view(now).can_stop);
    }

    #[test]
    fn lock_ends_the_viewing_and_unlock_does_not_restore_it() {
        let (mut viewing, permission, now) = viewing();
        viewing.lock();
        assert!(is_over(&permission));

        let (request, while_locked) = Request::new(None);
        viewing.start(request, now);
        assert!(is_over(&while_locked));
        assert!(!*while_locked.0.borrow());

        viewing.unlock();
        assert!(!viewing.view(now).can_stop);
        let (request, after_unlock) = Request::new(None);
        viewing.start(request, now);
        assert!(*after_unlock.0.borrow());
    }

    #[test]
    fn viewing_ends_only_when_the_viewer_leaves() {
        let (mut viewing, permission, now) = viewing();
        viewing.tick();
        assert!(viewing.view(now).can_stop);
        drop(permission);
        viewing.tick();
        assert!(!viewing.view(now).can_stop);
    }

    #[tokio::test]
    async fn permission_reports_refusal_and_withdrawal() {
        let (request, mut permission) = Request::new(None);
        drop(request);
        assert!(!permission.granted().await);

        let (mut viewing, mut permission, _) = viewing();
        assert!(permission.granted().await);
        viewing.stop();
        permission.ended().await;
    }
}
