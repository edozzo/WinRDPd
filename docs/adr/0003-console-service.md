# ADR 0003: Console service with Windows accounts

- Status: the goal and both login modes are accepted by the maintainer. The design is proposed. All steps of the [order of work](#order-of-work) are implemented.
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
| Credentials | Sent by the client before anything is shown | Typed into a form that the network process draws |
| Who sees the form | Nobody, there is none | Everybody who can reach the port |
| Protection against guessing | Limit per address, before the Windows lockout applies | The same, and three tries per connection |
| Work needed | Handing the credentials to the login screen | The form. The credentials then take the same way |

The first plan was to show the login screen of Windows without NLA. A stranger could then have waited there for somebody else to log in.

The second mode uses TLS. The original RDP encryption is not planned: it is broken by design, and mstsc has supported TLS for many years.

## Design

Separate processes, because the network must not talk to SYSTEM code directly:

| Process | Account | Task |
| --- | --- | --- |
| Service | SYSTEM, session 0 | Starts the others, follows the console session, sends Ctrl+Alt+Del |
| Network | LOCAL SERVICE, without privileges, low integrity | TLS, RDP and every byte from the client |
| Console helper | SYSTEM, console session | Captures the input desktop and sends input. Has no network access |
| User process | The user at the console | Clipboard and sound, so that data of the client never reaches a process that runs as SYSTEM |

The network process gets anonymous pipes when it starts, because it runs in the session of the service. Windows does not support inherited handles in another session, so the console helper and the user process open named pipes. Their names are random, only SYSTEM and the account of the process may open them, each exists once, and the service checks the number of the process that opened it. Another program of the same user could at most make the start fail. Messages have a fixed format and a maximum size, and the network process counts as untrusted: it can only ask for a login, send input, switch the capture on and off, ask for Ctrl+Alt+Del and write log lines. It gets access to the console only after a login that the service itself verified, and loses it when the client leaves.

The network process may start no other process, create no new code and load no libraries from other computers or from files of low integrity. Its access rules admit only SYSTEM and administrators, so other programs that run as LOCAL SERVICE should not be able to open it. That is not tested. If it ends, the service starts it again. If the console helper ends or the console session changes, the service starts a new helper and the client stays connected.

The program and its data live below Program Files, where only administrators can write. The TLS key and the log are in a directory that only administrators and SYSTEM can read.

When a user logs in, the service:

1. checks the password with Windows and takes the account from the result, not from the name the client sent
2. admits administrators and members of Remote Desktop Users, by SID
3. connects the existing session of that user to the console, or disconnects the session of somebody else so that Windows shows a login screen
4. hands the credentials to the login screen, if it is locked or nobody is logged in

When the client leaves, the service locks the desktop, unless it was open before the login. Otherwise a login from afar would leave the computer open to whoever is in front of it. A program with the rights of the user does this, because Windows accepts it from no other.

The duty to lock ends only when Windows reports the desktop as locked, or when a limit is over:

- A login may still finish after the client left, so the service waits up to 40 seconds for the desktop.
- Once the desktop is open, a failed attempt is repeated every second for 30 seconds. The service then writes a warning to its log and stops trying. The next login of the same user takes the duty up again.
- If Windows does not tell whether the desktop is locked, that proves neither. The service tries to lock it, and does not press Ctrl+Alt+Del for a login.
- A service that stops completes the duty first. It reports `SERVICE_STOP_PENDING` and needs less than 80 seconds, usually less than one.

If another user takes the console later, the client is disconnected. After five failed logins an address is refused for ten minutes, see [ADR 0004](0004-central-attempt-limit.md).

The service reports that it runs only once clients can connect. If that takes longer than 20 seconds, it ends with an error. Windows starts it again after a crash, but not after such an end.

With NLA, a credential provider hands the credentials to the login screen. That is the [documented interface](https://learn.microsoft.com/en-us/windows/win32/secauthn/credential-providers-in-windows). It is a DLL that Windows loads into the login screen, so it must stay very small. The service creates a named pipe for it only while a login waits. Only SYSTEM can open the pipe, and only a login screen in the console session gets the credentials. They serve once and expire after 30 seconds. UAC prompts are not affected. Typing the password through `SendInput`, as the experiment did, depends on what is on the screen and is not acceptable for real use.

## Requirements before Windows passwords are used

1. A TLS key that survives restarts, readable only by the service, so that clients can recognize the server.
2. Authorization by verified SID, as tested in M3. Deny by default.
3. A limit on login attempts for each address.
4. The delegated password stays in memory only until the login, and never reaches a log.

## Order of work

1. **Done.** Service, processes, pipes and persistent certificate.
2. **Done.** Windows accounts and attempt limits.
3. **Done.** Credential provider, which completes the NLA mode.
4. **Done.** The option without NLA.

## Limits

- A user cannot type the password of another user into the login screen and continue as that user: the client is then disconnected and must log in again.
- Windows ignores Win+L from `SendInput`. Lock through Ctrl+Alt+Del.
- Memory that held a password is not wiped in every place.
- The desktop stays open if the service crashes or is killed before it locked it, or if every attempt fails. The log tells about the second case only. [ADR 0005](0005-failed-lock.md) discusses the failed attempts, and the [next section](#residual-risk-after-a-crash) the crash.
- If Windows did not tell whether the desktop was open before the login, it is locked afterwards, even if somebody was using it.
- When another user takes the console, the session of the first one goes to the background without a lock. Whether the way back always asks for the password is [not tested](../windows-accounts.md#sessions-in-the-background).
- Ctrl+Alt+Del needs the Windows policy `SoftwareSASGeneration`. Where it does not include services, the installer warns and changes nothing.
- Whoever is at the physical screen sees everything the client does, but gets no sign that a client is connected. `winrdpd serve` has a window for that, the service has none.
- Images pass through a pipe uncompressed. Shared memory would be faster, if measurements ever ask for it.
- Switching to another user hides the desktop of the current one.

## Residual risk after a crash

**Accepted for a later milestone by the maintainer on 2026-12-28.** If the service crashes or is killed while a login from afar has the desktop open, nobody locks it. It stays open to whoever sits at the computer, until a user or a policy of Windows locks it. A restart of the computer ends the session and with it the risk.

- The service control manager starts the service again after five seconds, but keeps no state for it. The new service does not know the duty and does not lock blindly, because a local user may be working there.
- The log and the Application log show the restart, but not that a desktop may be open.
- The [inactivity limit of Windows](0005-failed-lock.md#policies-that-apply) is the only known protection that does not depend on WinRDPd. The administrator decides about it.

Before WinRDPd stores anything itself, use what Windows has. [Recovery actions](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/ns-winsvc-service_failure_actionsw) can restart a service or run a command, but as the account of the service. It cannot lock the desktop, because `LockWorkStation` needs a process of the user. A [volatile registry key](https://learn.microsoft.com/en-us/windows/win32/api/winreg/nf-winreg-regcreatekeyexw) looks like the smallest place for the duty: it survives a crash and disappears with a full shutdown, like the session. That is an idea and not a decision. A watchdog or a second service is not planned.
