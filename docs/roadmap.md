# Roadmap

Each milestone answers one question. Results decide what comes next, so later entries are intentions, not commitments. Architecture is recorded only after an experiment supports it.

Test machine: Windows Server 2022 Standard Evaluation, build 20348, Microsoft Basic Display Adapter, console session, TermService stopped, 2026-12-26.

## Done

### M1. Can this desktop be captured without RDS?

**Yes, on the test machine.** `examples/dxgi_probe` duplicated the 1024 × 768 output and read 35 and 36 images in two 3 second runs. The images were not blank. TermService stayed stopped.

Not covered: rotation, multiple monitors, formats other than BGRA8, hardware adapters.

### M2. Can IronRDP serve a client with mandatory NLA, without RDS?

**Yes, with the IronRDP client.** `examples/synthetic_server` serves a generated 800 × 600 pattern on loopback. TermService stayed stopped. Automated tests cover:

- an authenticated client that sees the frame counter advance
- refusal of a wrong password and of a client without NLA, with no display stream opened
- a silent client dropped at the negotiation timeout
- malformed negotiation input followed by a normal login
- a second connection that cannot evict the first
- ten abrupt disconnects, each followed by a new login

A separate manual run closed 200 connections in mid-handshake. The process held 128 handles before and after.

The maintainer also connected with mstsc 10.0.20348.1 and the disposable login. The pattern appeared and the counter advanced. Two sessions, of 6 and 15 seconds, ended without a server error. mstsc dropped and reopened the connection around its prompts. One attempt reached the 10 second negotiation limit, and a later one succeeded. Typing a password may take longer than that, so the limit needs review before M5: a longer one lets a silent peer hold the only connection slot for longer.

Not covered: handle counts across full sessions, long sessions. The automated client and the server share protocol crates, so those tests alone could miss a shared misreading of the specification.

### M2b. Does FreeRDP work?

**Yes, with FreeRDP 3.34.2** (`sdl-freerdp`, MSYS2 package 3.34.2-1), in one run on loopback with the disposable login. TermService stayed stopped.

- FreeRDP requested TLS, HYBRID and HYBRID_EX, and the server selected HYBRID_EX. CredSSP used version 6.
- The 800 × 600 pattern had the right colors. The counter went from 12 to 46 in about 3.4 seconds, as expected at 10 frames per second.
- A wrong password was refused with `STATUS_LOGON_FAILURE`, and `/sec:tls` with `HYBRID_REQUIRED_BY_SERVER`.
- The server accepted new connections after each case. It reported closing the client window as a connection reset, so M5 must treat a reset as a normal end of session.

Not covered: certificate checks (`/cert:ignore` was used), Windows accounts, the graphics pipeline, long sessions, FreeRDP on other systems.

### M3. Can Windows accounts be authenticated and authorized safely?

**Yes, for local accounts with a password.** With `--windows-account`, the synthetic server uses the Windows CredSSP backend and admits a single SID. TermService stayed stopped. Tests with two temporary unprivileged accounts showed that:

- the allowed account reaches the display
- a valid but unauthorized account, and a wrong password, are refused
- the upstream backend alone believes a [forged name](threat-model.md#forged-delegated-identity), and the policy refuses it

These tests are ignored by default because they need the accounts. The module `windows_accounts` in `examples/synthetic_server/e2e.rs` explains how to run them.

Not covered: domain accounts, Microsoft accounts, Kerberos, smart cards, lockout, attempt limits, mstsc.

### M4. Does capture stop when it must?

**Yes, on the test machine.** One manual run of `dxgi_probe --watch`, with one lock of about 4.5 seconds and two display mode changes. TermService stayed stopped.

- On lock, duplication failed with `DXGI_ERROR_ACCESS_LOST`. A new attempt failed with access denied, and none succeeded until unlock. No image arrived between the lock and unlock notifications.
- Lock, unlock and display change notifications all arrived.
- Each display change also ended duplication. A new one started at the new size, 1152 × 864 and then 1024 × 768.

The notifications were printed about 0.1 seconds after the access loss. The probe polls, so this does not establish which came first. Access loss alone does not tell a lock from a display change.

After unlock the probe could capture again at once. Windows does not ask for consent, so M5 must refuse to resume by itself.

Not covered: locks longer than a few seconds, the secure desktop without a lock (UAC, Ctrl+Alt+Del), user switching, repeated runs.

### Fuzzing the connection sequence

**The last run found no crash, hang or excessive memory use.** The targets in `fuzz/` run the IronRDP server on bytes in memory. `pre_auth` covers negotiation and CredSSP up to the login. `post_auth` covers the connection sequence and the session, with plain TLS in place of NLA. On 2026-12-26 each target ran for 45 minutes, about 960,000 connections, with AddressSanitizer and debug assertions. Coverage was still growing slowly, so longer runs may find more.

Both findings below can be triggered without credentials, and each has a regression test that also passes in a release build:

- One stray byte after the X.224 request stopped a debug build, through a debug assertion in `ironrdp-async` 0.14.0. Release builds discard the data. `Cargo.toml` now disables that assertion in development builds too.
- A malformed SPNEGO token makes `picky-krb` 0.13.3 panic. `ironrdp-acceptor` catches the panic and refuses the client, which works only [while panics unwind](threat-model.md#threats-and-required-controls).

Not covered: a completed CredSSP exchange, the Windows CredSSP backend, TLS records, timing, several connections at once, input and channel handlers beyond the defaults.

## In progress

### M5. Shadow server

The question: can the previous results form a server that shows the desktop safely to one viewer? `winrdpd serve` implements it. [ADR 0001](adr/0001-view-only-shadow-server.md) explains the design.

Automated tests, over loopback with a fake screen, show that:

- nothing is captured before the status window admits the viewer
- a client that connects while the session is locked is refused
- stopping, locking and losing the desktop disconnect the viewer with a reason, and an image already waiting is not sent
- a wrong password never reaches the window
- the window notices when the viewer leaves

A separate local test captured the real desktop at its full size.

The first version asked the local user to accept each connection. The maintainer [removed the question](adr/0001-view-only-shadow-server.md#why-there-is-no-question) after the first live tests.

The real desktop was viewed with mstsc, by the maintainer, and with FreeRDP 3.34.2, in an unattended run over loopback. The FreeRDP picture was live and had the right content. The maintainer also reached the server from a second virtual machine.

A client on the same machine that covers the whole screen shows a blank picture, because it displays itself. The desktop appears once the client window is smaller. Separately, the first image from DXGI was blank in 8 of 8 measurements, and the next one comes only when the screen changes. Every capture therefore starts with a copy made through GDI.

Still to check by hand: a lock during viewing, whether mstsc reconnects by itself after Stop, and long sessions.

The negotiation limit stays at 10 seconds. A client may need a second attempt if its user types the password slowly.

### M6. Keyboard and mouse

A client can control the desktop, as described in [ADR 0002](adr/0002-viewer-control.md). An automated run on the real desktop clicked into a text box, typed "aB" and released Shift when the viewer was stopped. In a release build the first picture arrived 0.15 to 0.23 seconds after the login, in three runs.

Still to check: mstsc and FreeRDP as clients, other keyboard layouts, the wheel and extended keys on the real desktop.

## In progress

### M7. Can the console be reached before login and across users?

Today the server shares only the desktop of the user who starts it. The goal is a service that shows the login screen, and then the desktop of whichever user logs in at the console, without TermService. The maintainer wants both ways to log in: Windows credentials sent in advance through NLA, and without NLA by typing them on the login screen.

The experiment `console_probe`, in commit `fbfa8f9`, had no network listener. The service has replaced it. A service runs as SYSTEM in session 0 and starts a helper in the console session. First run, with TermService stopped:

- The helper captured the normal desktop.
- After a lock it followed the change to the `Winlogon` desktop and captured the lock screen at full size. The first attempt failed with "the keyed mutex was abandoned", and the next one worked.
- The lock screen asks for Ctrl+Alt+Del. A key sent with `SendInput` did not get past it. Windows accepts that combination from software only through `SendSAS`, and from a service only if the policy `SoftwareSASGeneration` allows it. On the test machine it already does.

Second run, with a temporary unprivileged account:

- `SendSAS`, called by the service, opened the password page.
- "Switch user" made Windows create session 2 on the console. The session of the first user stayed, disconnected, and its programs kept running. The service started a helper in the new session within half a second.
- The helper selected the test account and typed its password. The desktop of that user appeared, and was captured, on the `Default` desktop of session 2.
- After its logoff Windows created session 3 with the login screen, and the service followed again.

TermService stayed stopped throughout. The account and its profile were removed.

**So the answer is yes, for one visible user at a time.** [ADR 0003](adr/0003-console-service.md) proposes the design. Not covered: several runs, a restart of the computer, a login when no user is logged in at all, domain accounts, other Windows versions.

### M8. Service

`winrdpd install` sets up the service of [ADR 0003](adr/0003-console-service.md), step 1. On the test machine on 2026-12-26, with TermService stopped and an IronRDP client over loopback:

- The desktop arrived after a login of 0.4 seconds.
- Ctrl+Alt+Del showed the secure desktop, and Escape returned to the normal one.
- The console changed to the login screen of a new session and back, with `tsdiscon` and `tscon`. The client stayed connected and saw both.
- After the console helper and then the network process were killed, the service started both again within about five seconds.
- The network process ran as LOCAL SERVICE with low integrity and only the privilege `SeChangeNotifyPrivilege`.
- The client followed a change of the resolution and back.
- An update kept the password and the certificate, and the removal left nothing behind.

`tests/service.rs` repeats the parts about the desktop, Ctrl+Alt+Del, the login screen and the resolution.

Still to check: mstsc as a client, a restart of the computer, typing a password on the login screen, UAC prompts, long sessions.

### M9. Login with a Windows account

Steps 2 and 3 of ADR 0003, on 2026-12-26 with TermService stopped, an IronRDP client over loopback and a temporary unprivileged account:

- A wrong password was refused, and so was the right one until the account was in Remote Desktop Users.
- A user who had never logged in reached the desktop with one login from the client. The session of the administrator went to the background and kept running.
- A second login returned to the same session at once. After a lock, the next login unlocked it.
- The client was disconnected when the administrator took the console back.
- The removal deleted the files and the registration of the login library.

The tests of the login screen, Ctrl+Alt+Del and the resolution from M8 now need an account. The one for the resolution was not repeated.

Still to check: mstsc as a client, domain and Microsoft accounts, expired passwords, a restart of the computer.

### M10. Pointer, resolution, clipboard, sound

On 2026-12-26, with the installed service, TermService stopped, an IronRDP client over loopback and an unprivileged account:

- The client got the shape of the pointer. After a restart Windows shows none until somebody moves the mouse.
- A client window of 1300 × 850 changed the console to 1280 × 800.
- Text went through the Run dialog and back.
- A directory with a file of 3 MB was pasted into Explorer in 1.3 seconds. The client then read the last 2 MB of the file, which Explorer had copied.
- The client heard 2.00 seconds of a tone of 440 Hz.
- With `install without-nla`, the login form led to the desktop. Repeated on 2026-12-27.

`tests/service.rs` repeats these. The tests for Ctrl+Alt+Del and for another user at the console passed in the same session.

A later run on the same day had failures. The service took the desktop for locked before Windows had locked it, so a client that returned at once stayed at the lock screen. The tests for files and rich text failed that way. The one for images copied the whole canvas of Paint. Both causes are corrected. **On 2026-12-27 all nine tests passed** on commit `806019b`, the one for Ctrl+Alt+Del and a new connection three times. The log shows a confirmed lock after every client that left by itself.

**The virtual machine hung four times during such tests** that day, at 12:14, 13:35, 14:58 and 15:47, and needed a hard restart. It hung twice more on 2026-12-27. The first three times a test had just moved the console to another session. The fourth time no session changed: the service had pressed Ctrl+Alt+Del to unlock the desktop. Windows still wrote events for two minutes after that, so at least a part of it kept running. The sixth hang, at 18:04 on 2026-12-27, also followed Ctrl+Alt+Del. There is no dump and the cause is not proven. A lack of memory at the host is suspected, see the [manual tests](manual-tests.md#requirements). The Qubes display agent was only waiting for a client, according to its log. An NMI from the host leaves a dump of a healthy machine, but had no effect during a hang.

Not covered: mstsc and FreeRDP for all of this, very large files.

### M11. Several monitors

**Implemented, but never run with a second monitor**, because the test machine has only one. The client sees the smallest area around all monitors as one picture. Desktop duplication tells when something changed, and GDI copies the picture. This avoids special cases for rotation and graphics adapters, but may be slower. The resolution stays as it is.

Unit tests cover the geometry and the pointer that moves between monitors. A local test copied a part of the real desktop that does not start at its corner. With one monitor the images take the same way as before.

The capture starts again whenever the list of monitors changes. If Windows does not report the changes of one monitor, the picture is copied twice per second instead, whether it changed or not. On 2026-12-27 local tests ran the list and the common picture on the real desktop with its only monitor.

To check on a computer with several monitors: the picture, clicks on each monitor, the pointer between them, different scaling, a monitor that is added or removed, the speed.

## Next

Two independent reviews found 40 points on 2026-12-27. The [remediation plan](remediation.md) lists them with their state. Almost all are corrected, including the central limit for login attempts of [ADR 0004](adr/0004-central-attempt-limit.md). The nine live tests passed. What remains are the steps by hand of the [manual tests](manual-tests.md) and the larger proposals of the [architecture review](../ARCHITECTURE-REVIEW.md), above all to keep the TLS key out of the network process.

## Research

### Several sessions at the same time

The maintainer considers this necessary. Windows keeps several logged-in sessions without TermService (M7), but only the console session has a display.

**A display for the others is not available.** An indirect display driver can serve remote sessions only if the Remote Desktop stack created its device. Otherwise [initialization fails](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/iddcx/ne-iddcx-iddcx_adapter_flags).

**Single windows can still be drawn.** One run on 2026-12-26 in a session disconnected with `tsdiscon`, TermService stopped:

| Tried in the background session | Result |
| --- | --- |
| Copying the screen, moving the pointer, `SendInput` | Failed. `SendInput` reported access denied. |
| `PrintWindow` on the taskbar, Explorer, Notepad, a console, the management console and the desktop | Drawn with plausible content, also for programs started in the background |
| `PrintWindow` on the Settings app | Almost empty, 6 colors |
| The clock in the taskbar | Missing |
| Text sent to Notepad as window messages | Arrived |
| Composing 8 windows into one picture | Looked like the desktop, 0.4 to 0.5 seconds with an unoptimized script |

So a background session could be offered with reduced quality. Not tested: menus, dragging, keyboard shortcuts, browsers, video, dialogs of other privileges, speed with optimized code. Input as window messages is not equivalent to real input, and some programs ignore it.

The [Product Terms](README.md#contractual-limits) mention hosting a graphical interface with RDS "or other technology". Several users at the same time are the clearest case for that clause. Settle it before use beyond the lab.

## Decisions for the maintainer

1. Qualified advice on the [RDS CAL clause](README.md#contractual-limits), before any use beyond the lab.
2. The questions at the end of the [remediation plan](remediation.md#decisions-for-the-maintainer).
