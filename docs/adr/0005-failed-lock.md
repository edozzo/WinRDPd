# ADR 0005: When the desktop cannot be locked

- Status: **principle accepted by the maintainer on 2026-12-29.** Windows decides about security policies and sessions. WinRDPd adds no automatic disconnection, no watchdog and no replacement for a feature of Windows. The present behavior stays, so nothing had to be implemented. The [validation](#validation) at run time is open and must happen before the merge.
- Date: 2026-12-28
- Concerns: the duty to lock of [ADR 0003](0003-console-service.md#design)

## Problem

A login from afar opens a desktop at the computer. When the client leaves, the service locks it again. If every attempt fails for 30 seconds, the service writes a warning and stops trying. The desktop then stays open for whoever sits at the computer. The remote access itself has already ended.

WinRDPd opened that desktop, so the consequence is its responsibility. How a session is locked, and when it needs a password again, is decided by Windows and its administrator.

## What Windows offers

| | Lock | Disconnect | Log off |
| --- | --- | --- | --- |
| Function | [`LockWorkStation`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-lockworkstation) | [`WTSDisconnectSession`](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsdisconnectsession) | [`WTSLogoffSession`](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtslogoffsession) |
| Who may call it | Only a process on the interactive desktop of a logged-on user | A service with the right to disconnect | A service with the right to reset |
| Result | Asynchronous. Success means only that it began. | Can wait for the end | Can wait for the end |
| Session | Stays at the console | Stays, but leaves the console. Windows shows a login screen there. | Ends |
| Programs | Keep running | Keep running, without a visible desktop | End. Unsaved work can be lost. |
| Return | Windows asks for the password | Through the login screen. That it always asks for the password is **expected, not tested**. | New login |

A disconnection is therefore not a stronger lock. It removes the desktop from the console, and protects only as far as the way back is protected. Three facts speak for care:

- Microsoft says about the command [`tsdiscon`](https://learn.microsoft.com/en-us/windows-server/administration/windows-commands/tsdiscon) that the console session cannot be disconnected. On the test machine it worked, with the command and with the function, and the service already uses the function to change users. The documentation does not promise it.
- The virtual machine hung several times after the console had moved to another session. The [cause is not proven](../roadmap.md#m10-pointer-resolution-clipboard-sound).
- Programs lose their display. What capture, video, games and programs with hardware access do then was not tried.

## Policies that apply

- [`DisableLockComputer`](https://learn.microsoft.com/en-us/windows/client-management/mdm/policy-csp-admx-ctrlaltdel) stops users from locking the computer. Its text speaks of the keyboard. Whether `LockWorkStation` fails too was not tried. If it does, the failure is a decision of the administrator. WinRDPd must report it, and must not work around it in silence.
- [Machine inactivity limit](https://learn.microsoft.com/en-us/previous-versions/windows/it-pro/windows-10/security/threat-protection/security-policy-settings/interactive-logon-machine-inactivity-limit) makes Windows itself lock a session without input. It works without WinRDPd, so it should also help after a failed lock or a crash. That was not tried here. By its documentation it needs an active screen saver.
- The time limit for [disconnected sessions](https://learn.microsoft.com/en-us/windows/client-management/mdm/policy-csp-admx-terminalserver) can end a session and its programs. The text excludes the console. What it does to a former console session while TermService is stopped is unknown.

## Decision

1. **Keep the present behavior**: repeated attempts within a limit, then an event. No disconnection and no logoff.
2. **Recommend the inactivity limit of Windows** to administrators as a second line of defense. WinRDPd never sets it. **It is no equivalent of an immediate lock**: until the limit has passed, whoever sits at the computer can use the desktop, and every input starts the time again.
3. **Find out whether the case exists.** No failed lock was ever seen on a real desktop. With the maintainer present, try the policy above and a session in which no program can start.
4. **Refuse access that is known to end badly.** If step 3 shows that a policy prevents the lock, the proposal is to refuse a remote login that would open a locked desktop, with an error that names the policy. This needs its own approval once the results are known. This follows the principle that WinRDPd ends or refuses remote access when it cannot guarantee its own conditions. It also leaves the policy alone.

An earlier version proposed to offer the disconnection later as a choice of the administrator. The maintainer's decision excludes an automatic one, so that step is gone.

## Residual risk

- **A lock that fails for 30 seconds leaves the desktop open** to whoever sits at the computer, with the rights of the user who logged in from afar. WinRDPd opened it, reports an event, and does nothing more. Nobody gets remote access through this.
- If a policy prevents the lock, this happens after **every** remote login that opened a locked desktop. Until step 3 is done, nobody knows whether that is possible.
- An event helps only if somebody reads it.
- Physical access to the computer is needed. Where strangers can reach the screen or a virtual console, use WinRDPd only after the validation.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Disconnect at once | See the three facts above |
| Log off | Destroys unsaved work of a user who did nothing wrong |
| Try forever | Would lock out a user who comes back much later, again and again |
| Set the inactivity limit during installation | Changes a policy of the administrator |

## Validation

Step 3, and step 4 if it is approved, need an installed service, a test account and approval by the [procedure for manual tests](../manual-tests.md).
