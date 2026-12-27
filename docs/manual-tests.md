# Manual and invasive tests

These tests change sessions, the desktop or files of a user. They are ignored by default. Run them one group at a time, with the approval of the maintainer, who must be able to reach the host of the virtual machine.

**Never run `cargo test -- --ignored` without a filter.** The filter `--skip login_form` in the README selects the tests for a service installed with NLA.

## What the tests touch

| Tests | Effect | Limit of the damage |
| --- | --- | --- |
| `tests/service.rs`, all | Log in through the installed service, change the console session, lock the desktop afterwards | Whoever is at the console loses it to the test account |
| `images_…`, `rich_text_…` | End Paint or WordPad of the test user with `taskkill /f` | **Every** Paint or WordPad window of that user closes without saving |
| `files_…` | Delete `C:\Users\Public\winrdpd-files` with everything in it | A directory with this name that existed before is lost |
| `client_hears_…` | Overwrite and delete `C:\Users\Public\winrdpd-test.wav`, play a tone | A file with this name is lost |
| `client_must_leave_…` | Move the current session back to the console with `tscon` | Needs a run from another account |
| `src/server/tests/desktop.rs` | Move the mouse and type on the current desktop | Input goes to whatever has the focus if the test window loses it |
| `src/capture.rs`, `src/display.rs` | Capture the current desktop, move the mouse | Nothing is saved |
| `windows_accounts` in `examples/synthetic_server/e2e.rs` | Failed logins with two test accounts | May lock these accounts |

Review finding WRDP-009 covers the shared names and `taskkill`. Until it is fixed, the test account must be used for nothing else.

## Requirements

1. A virtual machine used only for WinRDPd, with a snapshot or a backup from the same day.
2. A local account used only for these tests, in Remote Desktop Users and not an administrator, that has logged in once.
3. A console password that was checked recently. The tests lock the desktop.
4. All work saved, no program open in either account.
5. The maintainer at the host, with the command for an NMI ready. On Qubes in dom0: `sudo xl trigger <vm> nmi`. Windows then writes `C:\Windows\MEMORY.DMP`. This was checked on 2026-12-27.
6. The version to test installed by the maintainer. Note the commit and the previous version.

The virtual machine has hung five times during tests that changed sessions or unlocked the desktop. The cause is unknown, so expect it to happen again.

## Test of the lock after lot 1

Not run yet. Watch `private\log.txt` from an administrator console. Each step starts with the test user logged in once and the console showing the login or lock screen.

| # | Step | Expected result |
| --- | --- | --- |
| 1 | Connect, wait for the desktop, close the client | The console locks within about a second. The log says "locked the desktop after the client left". |
| 2 | Connect, close the client before the desktop appears | The desktop locks as soon as it appears. |
| 3 | Connect, wait for the desktop, then `sc.exe stop WinRDPd` | The log says "locking the desktop before the service ends", then "locked the desktop". The service stops within a few seconds, and the console is locked. |
| 4 | Connect, and stop the service before the desktop appears | `sc.exe query WinRDPd` shows `STOP_PENDING` for 80 seconds at most. The console never stays at an open desktop. |
| 5 | Unlock at the console, connect as the same user, close the client | The desktop stays open, because it was open before. |
| 6 | Connect, wait for the desktop, close the client and connect again at once, then close | The second login reaches the desktop. The console is locked at the end. |
| 7 | Run the installer over the running service while a client is connected | The update succeeds, and the desktop is locked in between. |

A failed lock cannot be provoked safely on a real desktop. The unit tests with a fake console cover it.

## When to stop

Stop the whole series, not only the test, if:

- the console shows an open desktop where the table expects a locked one
- the log contains "gave up locking the desktop"
- the virtual machine reacts more slowly than before, or not at all for 60 seconds
- a login at the console fails
- a test changes something that the first table does not list

## Recovery

1. The virtual machine does not react: wait two minutes, send the NMI, wait for the restart, and keep the dump. Restart hard only if the NMI has no effect. Note the time and the last test.
2. The desktop stayed open: lock it by hand, then keep the log.
3. The service does not stop: wait 80 seconds, then `sc.exe query WinRDPd`. Only then end `winrdpd.exe` in the task manager, and lock the desktop by hand.
4. The new version does not work: run the installer of the previous version, which keeps the certificate.
5. A login at the console fails: restore the snapshot.
6. Afterwards, look for `winrdpd-files` and `winrdpd-test.wav` in `C:\Users\Public`, and log off the test account.

Record date, commit, Windows build, each step with its result, and what was not run.
