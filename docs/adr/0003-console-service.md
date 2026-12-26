# ADR 0003: Console service with Windows accounts

- Status: the goal and both login modes are accepted by the maintainer. The design is proposed. Step 1 of the [order of work](#order-of-work) is implemented.
- Date: 2026-12-26
- Extends: [ADR 0001](0001-view-only-shadow-server.md) and [ADR 0002](0002-viewer-control.md)

## Goal

A client connects at any time, also when nobody is logged in, and works as the Windows user it names. TermService stays stopped.

The computer still has one console. Only one user is visible and one client connected at a time. Users who were there before keep their programs running in the background. Several clients working at the same time are wanted by the maintainer, and stay [research](../roadmap.md#several-sessions-at-the-same-time) until their quality is known. The processes below must therefore not assume a single session.

## Evidence

Milestone [M7](../roadmap.md#m7-can-the-console-be-reached-before-login-and-across-users) showed on the test machine that a SYSTEM service can follow the console through lock, Ctrl+Alt+Del, user switching, the login of another user and the logoff. Windows created the new console sessions itself.

## Login modes

| | With NLA (default) | Without NLA (option, off by default) |
| --- | --- | --- |
| Credentials | Sent by the client before anything is shown | Typed on the Windows login screen |
| Who sees the login screen | Nobody without a valid account | Everybody who can reach the port |
| Protection against guessing | Limit per address, before the Windows lockout applies | Only the Windows lockout policy |
| Work needed | Handing the credentials to the login screen | None beyond the console itself |

The second mode uses TLS. The original RDP encryption is not planned: it is broken by design, and mstsc has supported TLS for many years.

## Design

Separate processes, because the network must not talk to SYSTEM code directly:

| Process | Account | Task |
| --- | --- | --- |
| Service | SYSTEM, session 0 | Starts the others, follows the console session, sends Ctrl+Alt+Del |
| Network | LOCAL SERVICE, without privileges, low integrity | TLS, RDP and every byte from the client |
| Console helper | SYSTEM, console session | Captures the input desktop and sends input. Has no network access |

They talk through anonymous pipes. These have no name that another program could open, so the pipes need no authentication. The service passes them on when it starts a process. Messages have a fixed format and a maximum size, and the network process counts as untrusted: it can only send input, switch the capture on and off, ask for Ctrl+Alt+Del and write log lines.

The network process may start no other process. Its access rules admit only SYSTEM and administrators, so other programs that run as LOCAL SERVICE should not be able to open it. That is not tested. If it ends, the service starts it again. If the console helper ends or the console session changes, the service starts a new helper and the client stays connected.

The program and its data live below Program Files, where only administrators can write. The password, the TLS key and the log are in a directory that only administrators and SYSTEM can read.

With NLA, a credential provider hands the credentials to the login screen. That is the [documented interface](https://learn.microsoft.com/en-us/windows/win32/secauthn/credential-providers-in-windows). It is a DLL that Windows loads into the login screen, so it must stay very small. Typing the password through `SendInput`, as the experiment did, depends on what is on the screen and is not acceptable for real use.

## Requirements before Windows passwords are used

1. A TLS key that survives restarts, readable only by the service, so that clients can recognize the server.
2. Authorization by verified SID, as tested in M3. Deny by default.
3. A limit on login attempts for each address.
4. The delegated password stays in memory only until the login, and never reaches a log.

## Order of work

1. **Done.** Service, processes and pipes. The connection still uses NLA with a random password, created at the installation. The client then sees the login screen and types the Windows password there. The certificate is persistent already.
2. Windows accounts and attempt limits.
3. Credential provider, which completes the NLA mode.
4. The option without NLA.

## Limits

- Ctrl+Alt+Del needs the Windows policy `SoftwareSASGeneration`. Where it is not set, the installer must ask before changing it.
- Whoever is at the physical screen sees everything the client does, but gets no sign that a client is connected. `winrdpd serve` has a window for that, the service has none.
- Images pass through a pipe uncompressed. Shared memory would be faster, if measurements ever ask for it.
- Switching to another user hides the desktop of the current one.
