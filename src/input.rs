//! Keyboard and mouse of the viewer, passed to Windows while the viewing lasts.
//!
//! Windows drops input for programs with more privileges than this process, for UAC prompts
//! and for the lock screen.

#![allow(unsafe_code, reason = "SendInput is only reachable through FFI")]

use std::collections::BTreeSet;
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_server::{KeyboardEvent, MouseButton, MouseEvent, RdpServerInputHandler};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::{XBUTTON1, XBUTTON2};

use crate::display;
use crate::viewing::Permission;

/// Something that stays down until it is released.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Held {
    /// A key of the viewer's keyboard. The local keyboard layout gives it a meaning.
    Key {
        code: u8,
        extended: bool,
    },
    Unicode(u16),
    Left,
    Right,
    Middle,
    X1,
    X2,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Down(Held),
    Up(Held),
    /// Position in the visible area, where 65536 stands for its whole width or height.
    MoveTo(i32, i32),
    MoveBy(i32, i32),
    /// Positive values scroll up.
    Wheel(i32),
    /// Positive values scroll right.
    HorizontalWheel(i32),
}

/// More than anybody types or moves while the login form is busy.
const DIVERTED_LIMIT: usize = 1024;

type Output = Box<dyn FnMut(&[Action]) + Send>;
type Size = (NonZeroU16, NonZeroU16);
/// More than anybody has fingers for, but few enough to release quickly.
const DOWN_LIMIT: usize = 256;

/// Receives the input of whichever client is connected. Clones share their state.
#[derive(Clone)]
pub struct Control(Arc<Mutex<State>>);

struct State {
    /// Exists only during a session, and must also still be valid.
    session: Option<(Permission, Size)>,
    held: BTreeSet<Held>,
    output: Output,
    /// Takes the input instead of the output, also after its receiver is gone.
    diverted: Option<mpsc::Sender<Action>>,
}

/// Input passes until this is dropped or the permission ends.
pub struct Session {
    control: Control,
    watcher: JoinHandle<()>,
}

impl Control {
    pub fn new(output: impl FnMut(&[Action]) + Send + 'static) -> Self {
        Self(Arc::new(Mutex::new(State {
            session: None,
            held: BTreeSet::new(),
            output: Box::new(output),
            diverted: None,
        })))
    }

    /// Sends all input to the receiver, and none to the output, until it is restored. Input that
    /// nobody takes in time is dropped, because it may come from a stranger.
    pub fn divert(&self) -> mpsc::Receiver<Action> {
        let (sender, receiver) = mpsc::channel(DIVERTED_LIMIT);
        self.state().diverted = Some(sender);
        receiver
    }

    /// Sends input to the output again, but no release of a key that went down before.
    pub fn restore(&self) {
        let mut state = self.state();
        state.held.clear();
        state.diverted = None;
    }

    /// Releases all keys at once, for a program that is about to end.
    pub fn end(&self) {
        self.state().end();
    }

    /// Must run inside a Tokio runtime.
    pub fn begin(&self, permission: Permission, size: Size) -> Session {
        self.state().session = Some((permission.clone(), size));
        let control = self.clone();
        // Separate from the connection, which may be stuck on a client that does not read.
        let watcher = tokio::spawn(async move {
            let mut permission = permission;
            permission.ended().await;
            control.state().end();
        });
        Session {
            control: self.clone(),
            watcher,
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // The state is valid after every statement, so a panic elsewhere does not matter.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The keys and buttons that are down because of the actions it saw.
#[derive(Default)]
pub struct Down(BTreeSet<Held>);

impl Down {
    pub fn watch(&mut self, actions: &[Action]) {
        for action in actions {
            match action {
                Action::Down(held) => {
                    // Limited, because the actions may come from a hostile process.
                    if self.0.len() < DOWN_LIMIT {
                        self.0.insert(*held);
                    }
                }
                Action::Up(held) => {
                    self.0.remove(held);
                }
                _ => {}
            }
        }
    }

    /// The actions that release everything.
    pub fn release(&mut self) -> Vec<Action> {
        std::mem::take(&mut self.0)
            .into_iter()
            .map(Action::Up)
            .collect()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.watcher.abort();
        self.control.state().end();
    }
}

impl State {
    fn put(&mut self, actions: &[Action]) {
        if let Some(diverted) = &self.diverted {
            for action in actions {
                let _ = diverted.try_send(*action);
            }
        } else {
            (self.output)(actions);
        }
    }

    /// Releases everything, so that no key stays down after the viewer left.
    fn end(&mut self) {
        self.session = None;
        self.release_all();
    }

    fn release_all(&mut self) {
        let releases: Vec<_> = std::mem::take(&mut self.held)
            .into_iter()
            .map(Action::Up)
            .collect();
        if !releases.is_empty() {
            self.put(&releases);
        }
    }

    /// Returns the display size while input is allowed.
    fn active(&self) -> Option<Size> {
        self.session
            .as_ref()
            .filter(|(permission, _)| permission.is_valid())
            .map(|(_, size)| *size)
    }

    fn set(&mut self, movement: Option<Action>, held: Held, down: bool) {
        let mut actions: Vec<_> = movement.into_iter().collect();
        if down {
            // A repeated press is a key held down, which programs expect to see.
            self.held.insert(held);
            actions.push(Action::Down(held));
        } else if self.held.remove(&held) {
            actions.push(Action::Up(held));
        }
        // Otherwise the local user may be the one who holds it.
        if !actions.is_empty() {
            self.put(&actions);
        }
    }
}

fn position((width, height): Size, x: u16, y: u16) -> Action {
    // Points at the center of the pixel, so that rounding cannot select its neighbor.
    let scale = |value: u16, length: NonZeroU16| {
        let value = i32::from(value.min(length.get() - 1));
        // At most 65535 * 65536 + 32768, which needs 64 bits. The quotient is below 65536.
        ((i64::from(value) * 65536 + 32768) / i64::from(length.get())) as i32
    };
    Action::MoveTo(scale(x, width), scale(y, height))
}

fn held_button(button: MouseButton) -> Option<Held> {
    Some(match button {
        MouseButton::Left => Held::Left,
        MouseButton::Right => Held::Right,
        MouseButton::Middle => Held::Middle,
        MouseButton::X1 => Held::X1,
        MouseButton::X2 => Held::X2,
        _ => return None,
    })
}

impl RdpServerInputHandler for Control {
    fn keyboard(&mut self, event: KeyboardEvent) {
        let mut state = self.state();
        if state.active().is_none() {
            return;
        }
        match event {
            // Only the Pause key uses the second prefix, which SendInput cannot express.
            KeyboardEvent::Pressed {
                extended1: true, ..
            }
            | KeyboardEvent::Released {
                extended1: true, ..
            } => {}
            KeyboardEvent::Pressed { code, extended, .. } => {
                state.set(None, Held::Key { code, extended }, true);
            }
            KeyboardEvent::Released { code, extended, .. } => {
                state.set(None, Held::Key { code, extended }, false);
            }
            KeyboardEvent::UnicodePressed(unit) => state.set(None, Held::Unicode(unit), true),
            KeyboardEvent::UnicodeReleased(unit) => state.set(None, Held::Unicode(unit), false),
            // Sent when the client window gets the focus. Releases were lost in between.
            KeyboardEvent::Synchronize(_) => state.release_all(),
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        let mut state = self.state();
        let Some(size) = state.active() else {
            return;
        };
        let action = match event {
            MouseEvent::Move { x, y } => position(size, x, y),
            MouseEvent::RelMove { x, y } => Action::MoveBy(x, y),
            MouseEvent::Button {
                x,
                y,
                button,
                pressed,
            } => {
                if let Some(button) = held_button(button) {
                    state.set(Some(position(size, x, y)), button, pressed);
                }
                return;
            }
            MouseEvent::ButtonRel {
                x,
                y,
                button,
                pressed,
            } => {
                if let Some(button) = held_button(button) {
                    state.set(Some(Action::MoveBy(x, y)), button, pressed);
                }
                return;
            }
            MouseEvent::VerticalScroll { value } => Action::Wheel(value.into()),
            MouseEvent::HorizontalScroll { value } => Action::HorizontalWheel(value.into()),
            MouseEvent::Scroll { x, y } => {
                state.put(&[Action::HorizontalWheel(x), Action::Wheel(y)]);
                return;
            }
            _ => return,
        };
        state.put(&[action]);
    }
}

/// Passes the actions to Windows as one uninterrupted sequence.
pub fn send(actions: &[Action]) {
    let inputs: Vec<_> = actions.iter().map(|action| input(*action)).collect();
    // The result is ignored: Windows refuses input on secure desktops, and there is nobody to
    // tell. It does not even report input withheld from programs with more privileges.
    // SAFETY: every element is initialized, and the size matches its type.
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
}

fn input(action: Action) -> INPUT {
    match action {
        Action::Down(held) => held_input(held, true),
        Action::Up(held) => held_input(held, false),
        Action::MoveTo(x, y) => {
            let mut flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE;
            // Otherwise Windows counts from the corner of the primary monitor.
            if display::is_complete() {
                flags |= MOUSEEVENTF_VIRTUALDESK;
            }
            mouse_input(x, y, 0, flags)
        }
        Action::MoveBy(x, y) => mouse_input(x, y, 0, MOUSEEVENTF_MOVE),
        Action::Wheel(amount) => mouse_input(0, 0, amount, MOUSEEVENTF_WHEEL),
        Action::HorizontalWheel(amount) => mouse_input(0, 0, amount, MOUSEEVENTF_HWHEEL),
    }
}

fn held_input(held: Held, down: bool) -> INPUT {
    let button = |data: u16, on, off| mouse_input(0, 0, data.into(), if down { on } else { off });
    let (scan, mut flags) = match held {
        Held::Left => return button(0, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        Held::Right => return button(0, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        Held::Middle => return button(0, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
        Held::X1 => return button(XBUTTON1, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP),
        Held::X2 => return button(XBUTTON2, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP),
        Held::Unicode(unit) => (unit, KEYEVENTF_UNICODE),
        Held::Key {
            code,
            extended: false,
        } => (code.into(), KEYEVENTF_SCANCODE),
        Held::Key {
            code,
            extended: true,
        } => (code.into(), KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY),
    };
    if !down {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn mouse_input(x: i32, y: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: x,
                dy: y,
                // Wheel amounts are signed, although the field is not.
                mouseData: data.cast_unsigned(),
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::viewing::{Request, Viewing};

    const A: Held = Held::Key {
        code: 0x1E,
        extended: false,
    };

    struct Lab {
        control: Control,
        session: Session,
        viewing: Viewing,
        actions: Arc<Mutex<Vec<Action>>>,
    }

    impl Lab {
        fn new() -> Self {
            let actions = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&actions);
            let control = Control::new(move |new| log.lock().unwrap().extend_from_slice(new));
            let (request, permission) = Request::new(None);
            let mut viewing = Viewing::new();
            viewing.start(request, Instant::now());
            let size = (
                NonZeroU16::new(1024).unwrap(),
                NonZeroU16::new(768).unwrap(),
            );
            let session = control.begin(permission, size);
            Self {
                control,
                session,
                viewing,
                actions,
            }
        }

        fn key(&mut self, pressed: bool) {
            let (code, extended, extended1) = (0x1E, false, false);
            self.control.keyboard(if pressed {
                KeyboardEvent::Pressed {
                    code,
                    extended,
                    extended1,
                }
            } else {
                KeyboardEvent::Released {
                    code,
                    extended,
                    extended1,
                }
            });
        }

        fn take(&self) -> Vec<Action> {
            std::mem::take(&mut self.actions.lock().unwrap())
        }
    }

    #[tokio::test]
    async fn keys_pass_and_foreign_releases_do_not() {
        let mut lab = Lab::new();
        lab.key(false);
        assert_eq!(lab.take(), []);
        lab.key(true);
        lab.key(true);
        lab.key(false);
        assert_eq!(
            lab.take(),
            [Action::Down(A), Action::Down(A), Action::Up(A)]
        );
    }

    #[tokio::test]
    async fn diverted_input_is_bounded_and_never_reaches_the_output() {
        let mut lab = Lab::new();
        let mut diverted = lab.control.divert();
        for _ in 0..2 * DIVERTED_LIMIT {
            lab.key(true);
        }
        assert_eq!(diverted.len(), DIVERTED_LIMIT);
        assert_eq!(diverted.recv().await, Some(Action::Down(A)));
        assert_eq!(lab.take(), []);
    }

    #[test]
    fn what_is_down_is_released_once() {
        let mut down = Down::default();
        down.watch(&[
            Action::Down(Held::Left),
            Action::Down(Held::Right),
            Action::Down(Held::Left),
            Action::MoveTo(1, 1),
            Action::Up(Held::Right),
        ]);
        assert_eq!(down.release(), [Action::Up(Held::Left)]);
        assert_eq!(down.release(), []);
    }

    #[tokio::test]
    async fn a_click_moves_first() {
        let mut lab = Lab::new();
        lab.control.mouse(MouseEvent::Button {
            x: 0,
            y: 0,
            button: MouseButton::Left,
            pressed: true,
        });
        assert_eq!(
            lab.take(),
            [Action::MoveTo(32, 42), Action::Down(Held::Left)]
        );
    }

    #[test]
    fn every_position_selects_its_own_pixel() {
        // Direct3D 11 textures, and so captured displays, end at 16384 pixels.
        for length in [1, 2, 1023, 1024, 1366, 1920, 16384] {
            let side = NonZeroU16::new(length).unwrap();
            for x in 0..=length {
                let Action::MoveTo(scaled, _) = position((side, side), x, 0) else {
                    unreachable!()
                };
                assert!((0..65536).contains(&scaled));
                // How Windows turns the value back into a pixel.
                let pixel = i64::from(scaled) * i64::from(length) / 65536;
                assert_eq!(pixel, i64::from(x.min(length - 1)), "{x} of {length}");
            }
        }
    }

    #[tokio::test]
    async fn focus_change_releases_held_keys() {
        let mut lab = Lab::new();
        lab.key(true);
        lab.control.keyboard(KeyboardEvent::Synchronize(
            ironrdp_pdu::input::fast_path::SynchronizeFlags::empty(),
        ));
        assert_eq!(lab.take(), [Action::Down(A), Action::Up(A)]);
    }

    #[tokio::test]
    async fn stop_blocks_input_at_once_and_releases_held_keys() {
        let mut lab = Lab::new();
        lab.key(true);
        lab.take();
        lab.viewing.stop();
        // The release runs in its own task, which has not had a turn yet.
        lab.key(true);
        lab.control.mouse(MouseEvent::Move { x: 1, y: 1 });
        assert_eq!(lab.take(), []);
        while lab.actions.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(lab.take(), [Action::Up(A)]);
    }

    #[tokio::test]
    async fn leaving_releases_held_keys_and_frees_the_permission() {
        let mut lab = Lab::new();
        lab.key(true);
        lab.take();
        drop(lab.session);
        assert_eq!(*lab.actions.lock().unwrap(), [Action::Up(A)]);
        // The window learns about it, because nothing keeps the permission alive.
        while lab.viewing.view(Instant::now()).can_stop {
            tokio::task::yield_now().await;
            lab.viewing.tick();
        }
    }
}
