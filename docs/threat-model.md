# Threat model

Status — draft for human review, 2026-12-26. Scope: the shadow server of [ADR 0001](adr/0001-view-only-shadow-server.md), [ADR 0002](adr/0002-viewer-control.md) and the service of [ADR 0003](adr/0003-console-service.md). Revise this page before each milestone that adds a capability.

## Assets

| Asset | Why it matters |
| --- | --- |
| Desktop content | May show any data the logged-in user can see. |
| Input control | Equals acting as the logged-in user. |
| Client password | CredSSP delegates it to the server in recoverable form. |
| TLS private key | Lets an attacker impersonate the server and receive delegated passwords. |
| Availability of the local session | Remote access must not disturb the local user. |

## Trust boundaries

1. **Network to server process.** Every byte is untrusted, including after authentication.
2. **Authenticated account to authorized viewer.** A valid Windows account is not permission to view this desktop.
3. **Viewer to local user.** The password decides who may view and control. The user at the desktop sees who is connected and can stop it at any time.
4. **Server process to Windows.** The process runs as the user whose desktop it shows, without elevation. The secure desktop stays out of reach.
5. **Network process to the rest of the service.** The process that reads network data has few rights. The service and the console helper run as SYSTEM and treat its messages as hostile. A client of the service reaches the login screen, UAC prompts and whichever user is at the console.

An administrator, or malware already running as the user, is out of scope: both can read the desktop without WinRDPd.

## Threats and required controls

| Threat | Control | State |
| --- | --- | --- |
| Unauthenticated access or downgrade | Require NLA. Refuse TLS-only and standard RDP security. | Tested in the synthetic server |
| Exposure to a network | `winrdpd serve` listens on every IPv4 interface by [decision](adr/0001-view-only-shadow-server.md#decisions), and only on an explicit command. NLA with a random password of 100 bits protects it. | Accepted for the dedicated virtual machine |
| Exposure of the service to a network | It listens on every IPv4 interface permanently. Windows passwords protect it, which may be weak. Only administrators and remote desktop users are admitted, and the limit on attempts applies. NLA is required unless it was installed with `without-nla`. | Accepted for the dedicated virtual machine |
| Physical access after a remote login | The service locks the desktop when the client leaves, unless it was open before the login. It repeats failed attempts, also while it stops, and gives up only after a [limit](adr/0003-console-service.md#design). | Rules, failures and limits tested in `winrdpd` with a fake console. An earlier version locked the desktop in live runs. The repetition and the stop are not yet tested on an installed service. A failed lock leaves the desktop open: [residual risk](adr/0005-failed-lock.md#residual-risk). |
| Crash of the service while a remote login has the desktop open | None by WinRDPd: the new service does not know its duty. An inactivity limit of Windows would lock the desktop. | [Residual risk](adr/0003-console-service.md#residual-risk-after-a-crash), accepted for a later milestone |
| Session in the background without a lock | Windows guards the way back at the login screen. A client needs the password and the authorization. | [Not tested, not accepted yet](windows-accounts.md#sessions-in-the-background) |
| Failed update that leaves a weaker mode | The installer restores files, mode and kind of start together. If that fails, it disables the service. | Order and failures tested in `winrdpd` with a fake service, not on an installed one |
| Viewing unnoticed | An always visible window shows who is viewing. End on stop, lock or loss of the desktop. By [decision](adr/0001-view-only-shadow-server.md#why-there-is-no-question) nobody has to accept a viewer. | Tested in `winrdpd` with a fake screen |
| Viewing unnoticed through the service | None yet: the service shows no sign on the desktop. | Accepted for the dedicated virtual machine |
| Bug in the network code | It runs as LOCAL SERVICE without privileges, with low integrity, without child processes and without the right to create code. Without a login verified by the service it has no access to the console. The service never waits for it, so it cannot keep a view open by not reading. | Checked on the installed service, `ipc` fuzz target for its messages |
| Theft of Windows passwords | The network process sees the password of whoever logs in, so a fault there exposes it. The service and the login library keep it until the login, at most 30 seconds. It is never stored or logged. | Accepted, inherent to CredSSP |
| Fault in the login library | Windows loads it into every login screen, so a crash could hinder all logins. It is small, does nothing without the service and ignores UAC prompts. | Tested on one computer |
| Desktop of another user | A client sees the console only while its own user, or nobody, is logged in there. | Tested on the installed service |
| Valid but unauthorized account | The service admits administrators and remote desktop users only, and denies by default. A refusal counts as a failed attempt. | Tested in `winrdpd` with a real token without these groups, and once by hand on the installed service |
| Hostile clipboard content | Only known formats, checked for size and structure. It reaches Windows only through a process with the rights of the user, and only when somebody pastes. | Tested in `winrdpd`, `ipc` fuzz target |
| Login form without NLA | Off by default. No image of the desktop and no input to it before the login. The limit on attempts applies, also to clients that leave before the answer. Input that waits for the form is bounded. A client that stops reading is disconnected. | Tested in `winrdpd` with a fake screen, once on the installed service |
| Files of the client | Accept only relative paths that stay in the target directory and name no device. Refuse the whole list otherwise. The names arrive when the client copies, the content only when somebody pastes. | Tested in `winrdpd` over loopback, `ipc` fuzz target for its messages |
| Pasted files that are malicious | None: they are not marked as coming from another computer, so Windows may not warn before it opens them. | Accepted for the dedicated virtual machine |
| Files of the desktop | The client can read only what somebody at the desktop copied, through a process with the rights of the user. Links inside a copied directory are left out. | Reading by list and index tested in `winrdpd` with a fake desktop |
| Forged delegated identity | See below. | Tested in the synthetic server |
| Session takeover | Use `ConnectionPolicy::Reject`. The upstream default with NLA is `Preempt`. | Tested in the synthetic server |
| Password guessing | Five failures block an address for ten minutes, then longer. The service counts, not the network process, and verifies the address in the TCP table of Windows. A hostile network process can still guess through Windows directly. Only the lockout policy of Windows stops that. `winrdpd serve` uses a random password of 100 bits. | Limit tested in `winrdpd` with a fake screen |
| Client that does not read | Disconnected after 30 seconds without progress, and 5 seconds after its session ended. What waits for it is limited. | Tested in `winrdpd` over loopback |
| Another program opens the pipe of a helper | Random name, access rule for one account, check of the process number | Tested in `winrdpd` with the own process |
| Stalled handshake | 10 s negotiation limit. Upstream limits finalization to 30 s. | Negotiation tested |
| Panic on malformed input | Never build with `panic = "abort"`: upstream relies on catching panics in CredSSP parsers. Keep fuzzing, and run the regression tests in release builds too. | Two cases tested in the synthetic server |
| Memory exhaustion | Produce frames on demand. Bound every producer that feeds the unbounded upstream event queue. | One captured image waits at most |
| Input outside a session | One handler receives the input of every channel, including AInput. It passes only while the viewer is admitted, and held keys are released at the end. | Tested in `winrdpd`, AInput not tested separately |
| Input to privileged programs | Windows blocks it while `winrdpd` runs without elevation. Do not run it elevated without need. | Relies on Windows, not tested |
| Secrets in logs | At debug level, IronRDP logs CredSSP messages with NTLM tokens. Never enable debug or trace output for its acceptor and sspi crates. | No log subscriber is installed |
| TLS secrets on disk | `TlsIdentityCtx::make_acceptor` honors `SSLKEYLOGFILE`. Build the TLS configuration directly. | Done in the synthetic server |

### Forged delegated identity

With `CredsspBackend::Windows`, `ironrdp-acceptor` 0.14.0 returns the user name found in the delegated credentials. It neither queries the authenticated security context nor compares the two. A client can therefore authenticate as one valid account and claim another name. `upstream_reports_the_claimed_name_instead_of_the_authenticated_one` demonstrates it with two local accounts and a wrong password for the claimed one.

An allowlist must never trust the delegated name. `SingleAccountPolicy` validates the delegated password with `LogonUserW` and compares the SID of the resulting token. It refuses the forged login. Failed validations count towards the account lockout policy, so an attacker with one valid account can lock out another.

## Open questions

- How clients learn to trust the certificate of the server.
- When to ask the local user again, for computers used by other people.
- Which events an audit log needs, and who may read it.
