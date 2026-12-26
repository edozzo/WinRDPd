# ADR 0002: Keyboard and mouse control

- Status: the decision to allow control is accepted by the maintainer. The design is proposed.
- Date: 2026-12-26
- Changes: decision 2 of [ADR 0001](0001-view-only-shadow-server.md), which discarded client input

## Decision

Whoever logs in with the disposable password controls the keyboard and mouse of the desktop, without a separate permission or a view-only option.

This gives the client everything the user who runs `winrdpd` can do. It is acceptable in the dedicated virtual machine. Review it before any other use.

## Design

`src/input.rs` turns the events of the client into `SendInput` calls.

- Input passes only between the admission of the viewer and the end of the permission. Stop, a lock, a lost desktop and a lost connection all block it at once.
- Keys and buttons that are still down are then released. This does not wait for the connection, which may be stuck.
- A release passes only if the same client pressed the key, so the client cannot release keys of the local user by accident.
- Keys travel as scan codes. The keyboard layout of the server gives them a meaning.

## Limits

- Windows drops input for programs with more privileges than `winrdpd`, for UAC prompts and for the lock screen. It does not report this.
- The Pause key does not work, and Caps Lock and Num Lock are not synchronized when the client gets the focus.
- Keys that are down while the session locks may not be released, because Windows accepts no input at that moment. Not tested.
- The local user and the client share one pointer and one keyboard.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Separate buttons for viewing and control | Needs someone at the desktop, which ADR 0001 already gave up. |
| Run elevated to reach every program | Gives a network client administrator rights, and still does not reach the lock screen. |
| Virtual input driver | Needs driver signing and more privileges. |

## Validation

Unit tests cover coordinates, held keys, stop and disconnection. A test over loopback shows that input before admission is discarded. One more test, ignored by default because it uses the real desktop, connects a client, clicks into a text box, types, and stops the viewer while Shift is down. It passed in debug and release builds.
