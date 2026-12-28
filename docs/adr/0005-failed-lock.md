# ADR 0005: When the desktop cannot be locked

- Status: **proposed. Nothing of it is implemented.** The maintainer did not approve an automatic disconnection of the session on 2026-12-28 and asked for this analysis first.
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

## Proposal

1. **Keep the present behavior**: repeated attempts within a limit, then an event. No disconnection and no logoff.
2. **Recommend the inactivity limit of Windows** to administrators as a second line of defense. WinRDPd never sets it.
3. **Find out whether the case exists.** No failed lock was ever seen on a real desktop. With the maintainer present, try the policy above and a session in which no program can start.
4. **Refuse access that is known to end badly.** If step 3 shows that a policy prevents the lock, refuse a remote login that would open a locked desktop, with an error that names the policy. This follows the principle that WinRDPd ends or refuses remote access when it cannot guarantee its own conditions. It also leaves the policy alone.
5. **Decide about a disconnection only afterwards.** If a failure remains that step 4 cannot foresee, offer the disconnection as a choice of the administrator, off by default. Before that, tests must show that the way back asks for the password, and what happens to running programs.

## Alternatives

| Alternative | Why not |
| --- | --- |
| Disconnect at once | See the three facts above |
| Log off | Destroys unsaved work of a user who did nothing wrong |
| Try forever | Would lock out a user who comes back much later, again and again |
| Set the inactivity limit during installation | Changes a policy of the administrator |

## Validation

Steps 3 to 5 need an installed service, a test account and approval by the [procedure for manual tests](../manual-tests.md).
