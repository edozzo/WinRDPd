# ADR 0001: Shadow server

- Status: accepted in part. The table under [Decisions](#decisions) tells what the maintainer accepted and what still awaits review.
- Date: 2026-12-26
- Scope: the first usable version, milestone M5 of the [roadmap](../roadmap.md)
- Changed by: [ADR 0002](0002-viewer-control.md), which adds keyboard and mouse control

## The project

WinRDPd lets someone view the desktop of a Windows user from another computer with a normal RDP client. It is written in Rust and is open source. It must work without Remote Desktop Services, TermService or their licensing services, and must never modify or bypass Microsoft licensing.

The first version shares the desktop of the user who runs it with one client. Separate Windows sessions for several users stay a [research goal](../roadmap.md#research), because no documented way to create them without RDS is known.

For now the project is private. It runs in a virtual machine used only for this work.

## Context

Experiments on Windows Server 2022, with TermService stopped, showed that:

- DXGI can capture the desktop, and stops by itself when the session locks (M1, M4)
- IronRDP can serve mstsc, FreeRDP and its own client with mandatory NLA (M2, M2b)
- Windows accounts can be authorized safely, but only with an extra check of the identity (M3)
- after an unlock Windows allows capture again without asking anyone, so ending the session is our job (M4)

## Decisions

| # | Decision | State |
| --- | --- | --- |
| 1 | Do not depend on RDS or TermService. | Accepted by the maintainer |
| 2 | Start with a view-only shadow server. Client input is discarded. | Accepted, then replaced by [ADR 0002](0002-viewer-control.md) |
| 3 | A login with the password is enough. Nobody has to accept the connection. | Accepted by the maintainer after the first live test |
| 4 | A screen lock disconnects the viewer, who can log in again after the unlock. | Proposed |
| 5 | Listen on every IPv4 interface, port 3390. | Accepted by the maintainer, for the dedicated virtual machine |
| 6 | Admit one viewer. A second connection cannot replace the first. | Accepted by the maintainer |
| 7 | Use IronRDP for the protocol and DXGI desktop duplication for the images. | Proposed, supported by M1, M2 and M2b |
| 8 | Log in with a random password created at each start, not with a Windows account. | Proposed |
| 9 | Run as one ordinary process of the user whose desktop it shows, without a service or elevation. | Proposed |
| 10 | End the session on any loss of the desktop, including a change of resolution. | Proposed |

### Why a disposable password

The TLS certificate is self-signed and new at each start, so a client cannot recognize the server. CredSSP hands the client's password to whatever server it reached. Someone impersonating the server would therefore obtain a Windows password, but only a worthless random one with this choice. It also has 100 random bits, so guessing it is not practical, and failed logins cannot lock a Windows account. Windows accounts can follow once the certificate is persistent and clients can check it.

### Why there is no question

The first version asked the local user to accept each connection within 30 seconds. In the first live tests this only got in the way: the viewer saw a black screen until someone answered, and nobody could test alone. The project runs in a virtual machine that exists for it, and the password already decides who gets in. The maintainer removed the question on 2026-12-26.

The status window stays. It shows who is viewing and can stop it. Bring the question back, at least as an option, before WinRDPd runs on a computer that someone else uses.

## Design

One process with three kinds of threads:

```text
main thread               server thread                 capture thread
status window    <-- asks --  IronRDP, NLA, one viewer
                 -- allows -> starts the capture  ---->  DXGI, 20 images/s at most
                              sends images        <----  one image waiting at most
```

- `src/viewing.rs` decides who is viewing and until when. It has no Windows or RDP code, so every rule has a plain unit test.
- `src/window.rs` shows who is viewing and a Stop button. It is always visible and on top.
- `src/server.rs` runs IronRDP. It announces a viewer to the window only after a successful login.
- `src/capture.rs` holds the Direct3D code.

The window owns the permission, and the server only holds the receiving end. Stopping, locking, closing the window or a failure of its thread all drop the permission, which ends the session. The viewer is told that the server ended the session, so that its client does not reconnect by itself. The capture starts only after the window has admitted the viewer, so nobody can view while the window is gone or the session is locked.

## Alternatives

| Alternative | Why not now |
| --- | --- |
| Windows Remote Desktop shadowing | Needs RDS, which decision 1 excludes. |
| FreeRDP server components | C code and FFI to review. Upstream marks its Windows shadow subsystem as unmaintained. |
| Loopback only by default | Safer, but the viewer is on another computer. Decision 5 accepts the exposure. |
| Asking the local user each time | Tried first. See [above](#why-there-is-no-question). |
| Resizing the RDP session | Worth adding later. It must keep the permission across a new activation of the protocol. |

## Consequences

- Whoever has the password sees the desktop at once, also when nobody is there. The status window is the only local sign.
- Anyone who can reach the port can see that the server exists and can occupy the only connection slot for up to 10 seconds at a time.
- The client shows a certificate warning, because nothing vouches for the certificate.
- Stop disconnects the viewer but does not lock them out. Closing the window stops the server, and the next start creates another password.
- The viewer does not see the local mouse pointer when the graphics hardware draws it.
- The experiments in `examples/` stay as evidence for M1 to M4. Part of their capture and TLS code is repeated in `src/`.

## Validation

Automated tests cover the viewing rules, the window, and the server over loopback with a fake screen. The [roadmap](../roadmap.md#m5-shadow-server) lists the results and the manual checks that are still open. The [threat model](../threat-model.md) lists the controls.

Review this decision before allowing Windows accounts, or use outside the dedicated virtual machine.
