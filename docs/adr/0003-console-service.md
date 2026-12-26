# ADR 0003: Console service with Windows accounts

- Status: the goal and both login modes are accepted by the maintainer. The design is proposed and not implemented.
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
| Network | Unprivileged service account | TLS, RDP and every byte from the client |
| Console helper | SYSTEM, console session | Captures the input desktop and sends input. Has no network access |

They talk through named pipes that only the intended process can open. Messages have a fixed format and a maximum size, and the network process counts as untrusted.

With NLA, a credential provider hands the credentials to the login screen. That is the [documented interface](https://learn.microsoft.com/en-us/windows/win32/secauthn/credential-providers-in-windows). It is a DLL that Windows loads into the login screen, so it must stay very small. Typing the password through `SendInput`, as the experiment did, depends on what is on the screen and is not acceptable for real use.

## Requirements before Windows passwords are used

1. A TLS key that survives restarts, readable only by the service, so that clients can recognize the server.
2. Authorization by verified SID, as tested in M3. Deny by default.
3. A limit on login attempts for each address.
4. The delegated password stays in memory only until the login, and never reaches a log.

## Order of work

1. Service, processes and pipes, without NLA mode, still with the disposable password for the connection. The client then sees the login screen and types there.
2. Persistent certificate, Windows accounts and attempt limits.
3. Credential provider, which completes the NLA mode.
4. The option without NLA.

## Limits

- Ctrl+Alt+Del needs the Windows policy `SoftwareSASGeneration`. Where it is not set, the installer must ask before changing it.
- Whoever is at the physical screen sees everything the client does.
- Switching to another user hides the desktop of the current one.
