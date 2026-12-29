# Remediation plan

Status: 2026-12-28. Two independent reviews, by Codex and Grok, examined commit `21c2198` and reported 40 findings. Claude, who wrote part of the code, judged them. This page keeps the results. The reports themselves are working files and not part of the repository.

**All lots are implemented on the branch `m4-capture-lock`**, except the points that the table calls open. The maintainer asked for this on 2026-12-27. "Live test open" means that automatic tests pass, but the case of the finding was not tried on an installed service. The nine live tests passed on 2026-12-27 (see the [roadmap](roadmap.md)), but they cover normal use and not these cases. A check of every entry against the code on 2026-12-28 found five that claimed too much: WRDP-015, WRDP-018, WRDP-019, WRDP-022 and GROK-012. The table shows the corrected state, with later changes.

Results: **C** confirmed, **P** confirmed in part, **D** duplicate, **B** by design, **I** insufficient evidence, **F** false positive, **R** needs a test at run time. Priorities are those after the assessment, P1 the highest.

## Lots

| Lot | Content | Findings | Why at this place |
| --- | --- | --- | --- |
| **1. Lock** — implemented | Retry, stop of the service, unknown state | WRDP-001, WRDP-002, GROK-001, GROK-007, GROK-002 (lock), GROK-012 (lock) | It blocked the merge |
| **2. Safe tests and CI** | Unique names, no `taskkill` by name, time limits, release build, fuzz targets, warnings about exposure | WRDP-009, WRDP-018, WRDP-019, WRDP-020, GROK-018 | Before the next live series, which must also confirm lot 1 |
| **3. Limits and timeouts** | End clients that do not read, writes outside the runtime, limited queues, generations | **WRDP-006 (P1)**, WRDP-007, WRDP-008, A-1, WRDP-005 | WRDP-006 needs no login. It does not depend on lot 2, because loopback tests are enough. |
| **4. Login** | Limit for each attempt, one expiry for credentials, safe revocation in the login library | GROK-004, WRDP-013, WRDP-003, WRDP-004, GROK-009, GROK-012 (rest) | Defines the behavior that lot 5 moves |
| **5. Central limit** | [ADR 0004](adr/0004-central-attempt-limit.md) | GROK-005 | Needs lot 4 and the decision about the ADR |
| **6. Service and privileges** | Channel between sessions, readiness, rollback, safe removal, release of keys, handles | WRDP-010, WRDP-011, WRDP-012, WRDP-014, WRDP-015, WRDP-016, GROK-002 (keys), GROK-003, GROK-016 | WRDP-010 needs a design decision first |
| **7. Architecture** | What the maintainer selects from the [architecture review](../ARCHITECTURE-REVIEW.md) and from [accounts and policies](windows-accounts.md) | None | After the defects |
| **8. Polish and final check** | Small corrections, documents, complete live series, two monitors, pull request | WRDP-017, WRDP-021, WRDP-022, GROK-006, GROK-010, GROK-013, GROK-014, GROK-015 | Last |

This differs from the order in the brief only in one point: lots 2 and 3 are independent and can run in parallel, because WRDP-006 now has the highest priority.

## Findings

| ID | Reviewer | Priority | Result | State | Reason | Depends on | Tests | Lot |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| WRDP-001 | Codex | P1 | C | **Corrected**, live test open | A failed lock was logged and forgotten | — | Failure, retry, limit, quick return, other user: done | 1 |
| WRDP-002 | Codex | P2 | C | **Corrected**, live test open | An unknown lock state counted as an open desktop | — | Table of all values, unknown state in the lock: done | 1 |
| WRDP-003 | Codex | P2 | C | **Corrected** | Credentials live up to 60 s instead of the promised 30 | — | Handed over at second 29, used at 31 | 4 |
| WRDP-004 | Codex | P2 | P | **Corrected** | A callback can start after `UnAdvise`. The part about COM threads is unproven. | GROK-009 | Revocation during a callback, failed start of the thread | 4 |
| WRDP-005 | Codex | P2 | P | **Corrected** | A replaced reader can still deliver one message. No leak between users shown. | — | Reader stopped after decoding, then replaced | 3 |
| WRDP-006 | Codex | **P1** without NLA, P2 with | C | **Corrected** | A client that does not read keeps the only connection. Raised from P2 after the new test below. | — | Stop, lock and form limit with a client that does not read, with and without NLA | 3 |
| WRDP-007 | Codex | P2 | C | **Corrected** | Blocking writes on the only thread of the runtime | — | A timer runs while a reader stands still | 3 |
| WRDP-008 | Codex | P2 | C | **Corrected** | Answers of the clipboard queue without limit, 100 MiB reached | A-1 | Bytes stay below a limit until sent | 3 |
| WRDP-009 | Codex | P2 | C | **Corrected**, live test open | Tests delete fixed names and end programs of a user | — | Only what the test created is deleted | 2 |
| WRDP-010 | Codex | P2 | C | **Corrected**, live test open | Handles are inherited across sessions, which the documentation excludes | Decision | Live: login, switch, restart, lock | 6 |
| WRDP-011 | Codex | P3 | C | **Corrected**, live test open | The pause after a failure can keep the helper of another session | — | Failure in A, start in B, return to A | 6 |
| WRDP-012 | Codex | P2 | C | **Corrected**, live test open | Closing the window can skip the release of keys | — | Release before the end, within a limit | 6 |
| WRDP-013 | Codex | P3 | C | **Corrected** | The block lasts less than the promised ten minutes | — | Failures at a distance | 4 |
| WRDP-014 | Codex | P2 | C | **Corrected**, live test open | The service reports `RUNNING` before it listens | — | Port in use, damaged identity | 6 |
| WRDP-015 | Codex | P2 | C | **Corrected** on 2026-12-28, live test and [one decision](#decisions-for-the-maintainer) open | A failed update can mix versions. The first correction restored the files but not the mode, so the old version could return without NLA. | — | Failure in each step, also of the way back, with a fake service | 6 |
| WRDP-016 | Codex | P3 | B | **Corrected** | The directory is reserved. New: a link **in place of** the directory is followed, see below. | — | Link inside, link as directory, wrong path | 6 |
| WRDP-017 | Codex | P3 | I | **Corrected** | No proof that padding bytes are uninitialized. A slice per row ends the question. | — | Existing tests of padding | 8 |
| WRDP-018 | Codex | P2 | C | **Corrected** on 2026-12-28. Before, the guide did not say to stop when the thumbprint differs. | The suggested firewall rule has no address limit. No word on checking the certificate. | — | Review of the text | 2 |
| WRDP-019 | Codex | P2 | C | **Corrected**, next CI run open | CI builds neither release nor fuzz targets. The builds passed in CI, but the tests ran only in debug mode until 2026-12-28. | — | CI run | 2 |
| WRDP-020 | Codex | P3 | C | **Corrected**, live test open | Service tests without time limits | — | A silent server ends the test | 2 |
| WRDP-021 | Codex | P3 | C | No change: a stream of Windows does the same, shown by a test | A short read at the end of a file reports `S_OK` | — | Complete, short and broken reads | 8 |
| WRDP-022 | Codex | P3 | C | **Corrected** on 2026-12-28. Before, the Rust version and the limit for several monitors were missing. | Requirements and tested clients are missing in the guide | — | Review of the text | 8 |
| GROK-001 | Grok | P1 | D of WRDP-001 | **Corrected** with it | Same code and cause | WRDP-001 | Those of WRDP-001 | 1 |
| GROK-002 | Grok | P1 lock, P2 keys | C | **Corrected**, live test open | One attempt at the stop, no release of keys | GROK-003 for the keys | Stop during a login: done. Keys: by hand | 1, 6 |
| GROK-003 | Grok | P2 | R | **Corrected**, live test open | Keys may stay down after a switch of users | Live test | Shift down during the switch | 6 |
| GROK-004 | Grok | P2 | C | **Corrected** | Seven attempts instead of five without NLA | — | Every split of attempts into connections | 4 |
| GROK-005 | Grok | P3 | P | **Corrected**, live test open | The limit is in the least trusted process | GROK-004, WRDP-013 | See the ADR | 5 |
| GROK-006 | Grok | P3 | P | **Open**: [documented](windows-accounts.md#sessions-in-the-background), risk not accepted before a live test | A session in the background is never locked | Live test | Return asks for the password | 8 |
| GROK-007 | Grok | P2 | D of WRDP-002 | **Corrected** with it | Same line and cause | WRDP-002 | Those of WRDP-002 | 1 |
| GROK-008 | Grok | — | F | **No change** | The protocol matches answers by order only. The proposed correction would shift all later answers. | — | — | — |
| GROK-009 | Grok | P2 | C | **Corrected** | Credentials can arrive after `UnAdvise` | — | Revocation while reading | 4 |
| GROK-010 | Grok | P3 | P | Open, not measured | Windows calls without a time limit in the supervisor. No endless wait seen. | Measurement first | Log of slow calls | 8 |
| GROK-011 | Grok | P3 | I | No change without evidence | No graphics adapter known where it matters | — | — | — |
| GROK-012 | Grok | P2 | C | **Corrected** on 2026-12-29, live test open | Tests lack error paths | Each correction | Expiry in the library: done. [Valid account without authorization](#valid-account-without-authorization): done with a real token, not with a second account on an installed service | 1, 4 |
| GROK-013 | Grok | P3 | C | **Corrected** | `docs/README.md` describes an early state | — | Review of the text | 8 |
| GROK-014 | Grok | P3 | C | Open, no harm known | `Stat` reports zero for an unknown size | — | Copy with Explorer | 8 |
| GROK-015 | Grok | P3 | C | **Corrected** | The number of actions is not checked when reading, the bytes are | — | Message with 257 actions | 8 |
| GROK-016 | Grok | P3 | C | **Corrected**, live test open | Handles stay in the network process after a failed handover | — | Number of handles after a failure | 6 |
| GROK-017 | Grok | P3 | B | No change | Readers wait because sessions are long | — | — | — |
| GROK-018 | Grok | P3 | P | **Corrected** on 2026-12-28, CI run open | No fixed Rust version, no check of the fuzz dependencies. `cargo audit` would repeat `cargo deny`. | — | CI run | 2 |

A-1 is an observation of Claude, not one of the 40: beyond 64 unanswered paste requests, answers may shift by one. It comes from reading the code and is unproven. A limit below 64 would end it.

## What lot 1 changed

- **Problem.** The desktop that a login opened could stay open at the computer: after one failed attempt to lock, after a stop of the service during a login, or if Windows did not know the lock state.
- **Cause.** A single Boolean value stood for "there was a desktop", and was taken for "it is locked". Every value other than "locked" counted as open.
- **Solution.** The duty ends only with a confirmed lock or a limit. See [ADR 0003](adr/0003-console-service.md#design). Three more ways to lose the duty were found while correcting it and closed too: an error while changing the session, a refused login while somebody was connected, and a failure of the supervisor.
- **Alternatives.** Endless retries were refused, because a user who comes back much later would be locked out again and again. Ending the duty when another user appears was refused, because Windows can report the old session for a moment. Disconnecting the session when locking fails would be a strong last resort, but changes sessions, which can hang the test machine. [ADR 0005](adr/0005-failed-lock.md) compares the choices.
- **Tests.** Nine tests with a fake console and clock, and two of the lock state. With five old or wrong behaviors put back one at a time, one to five of these tests failed each time.
- **Remaining risk.** On an installed service only the normal lock after a client left was seen, not a failed one and not a stop of the service during a login. A crash of the service still loses the duty. The calls that change the session, inside `Entry::new`, have no automatic test, because they need a real console.

## What the other lots changed

| Lot | Change | What to know |
| --- | --- | --- |
| 2 | Service tests use unique names, end only the program that they started and have time limits. CI builds the release and checks the fuzz targets. The suggested firewall rule admits the own subnet only. | Since 2026-12-28 CI also uses a fixed Rust version, runs the tests in release mode and checks the dependencies of the fuzz crate. |
| 3 | A client that takes no data for 30 seconds is disconnected, and any client 5 seconds after its session ended. Pipes are written by own threads with a limit. Unanswered clipboard requests are limited to 32, unsent ones to 256. | A very slow network can now end a session. |
| 4, 5 | [ADR 0004](adr/0004-central-attempt-limit.md), and one expiry that travels with the credentials | See the deviations there |
| 6 | Named pipes to processes in other sessions, release of keys at every end, `RUNNING` only once clients can connect, a failed update brings back both files, and since 2026-12-28 the mode and the kind of start too | A start that fails for 20 seconds ends the service with an error |
| 7 | Restart after a crash by Windows, events in the Application log, denied remote logon, process mitigations for the network process | **After a crash the service does not know its duty to lock.** It does not lock blindly. |
| 8 | Small corrections | — |

## Valid account without authorization

The right password of an account that is neither an administrator nor a member of Remote Desktop Users must not let anybody in. These tests need no second account and change nothing on the computer:

| Boundary | Test |
| --- | --- |
| Windows decides about the groups | A copy of the token of the test process in which both groups count no more. The same user passes with them and fails without. |
| The service decides about the login | A password check that succeeds and returns that token. The login is refused, counts as a failure, and blocks the address after five. Then Windows is not even asked. |
| The answer reaches the network process | A late answer to an earlier login that was admitted does not admit this one |
| IronRDP gets the decision after NLA | Refused, and not counted twice |

Still open, with the maintainer present: a real second account on the installed service, with and without NLA, whose refusal must also leave the console as it was. The denial by policy (`SeDenyRemoteInteractiveLogonRight`) was not tried with an account that has it.

## Evidence gathered on 2026-12-27

All tests ran on loopback or in a temporary directory, on a copy of the code.

| Test | Result |
| --- | --- |
| Form without NLA, connections with 2, 2 and 3 wrong passwords | 7 checks, limit 5 (GROK-004) |
| Client logged in with NLA stops reading, then the viewer is stopped | The place was still taken after 10 s. A client that read again freed it after 6 s (WRDP-006). |
| **New:** client **before the login**, without NLA, types without reading and uses a small receive buffer. Limit of the form shortened to 5 s | **The place was still taken after 25 s**, when the test ended. The same client while reading was disconnected after 5.1 s, and the next one was in after 10.3 s (WRDP-006). With the default buffer size the effect did not appear. |
| 100 answers of 1 MiB for the clipboard | 104,857,600 bytes in the queue (WRDP-008) |
| **New:** removal of a directory that contains a junction | The target keeps its files. The directory stays until the next restart. |
| **New:** removal when the directory **is** a junction | **The files of the target were deleted** (WRDP-016). Only an administrator can create this state below Program Files. |

## Uninstallation

The directory below Program Files belongs to the program alone, by decision of the maintainer. `uninstall` removes all of it.

| Requirement | State |
| --- | --- |
| Fixed target | Yes. The path comes from Windows and a constant, never from an argument or the environment. |
| Links inside are not followed | Yes, tested for a junction |
| The directory itself is no link | Yes. Installation and removal refuse a reparse point, tested with a junction. An administrator could still swap it between the check and the removal. |
| Nothing else is removed | The service and its two registry keys, by fixed names. The policy, firewall rules and user profiles stay. |
| Strange paths | An error of Windows ends the removal. No other path is tried. |

| Kind of data | Where | At an update | At the removal |
| --- | --- | --- | --- |
| Programs | Directory | Replaced | Deleted |
| Configuration | Command line of the service | Replaced, or restored if the update fails | Deleted with the service |
| Certificate and key | `private` | Kept | Deleted. Clients see a new certificate after another installation. |
| Log | `private` | Kept | Deleted. Copy it first if you need it. |
| Other persistent data | None | — | — |

## Decisions for the maintainer

Decided on 2026-12-28:

- **Failed lock.** No automatic disconnection. Accepted on 2026-12-29 in [ADR 0005](adr/0005-failed-lock.md), which also names the residual risk. The test at run time must happen before the merge.
- **Crash of the service.** Remembering the duty to lock waits for a later milestone. The [residual risk](adr/0003-console-service.md#residual-risk-after-a-crash) is documented.
- **Session in the background (GROK-006).** Windows decides about the way back. The risk is accepted or refused only after [live tests](windows-accounts.md#sessions-in-the-background).
- **CI.** Fixed Rust version, tests in release mode, check of the fuzz dependencies: approved and done.

Open:

1. **Disabled service.** `install` enables a service that was disabled and starts one that was stopped. It cannot tell the decision of an administrator from a rollback of its own that failed. An update should respect the first and repair the second. The maintainer asked on 2026-12-29 for a proposal before any change.
2. The remaining questions of [ADR 0004](adr/0004-central-attempt-limit.md#questions-for-the-maintainer).
