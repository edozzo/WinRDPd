# Threat model

Status — draft for human review, 2026-12-26. Scope: the view-only shadow server of [ADR 0001](adr/0001-view-only-shadow-server.md). Revise this page before each milestone that adds a capability.

## Assets

| Asset | Why it matters |
| --- | --- |
| Desktop content | May show any data the logged-in user can see. |
| Input control | Equals acting as the logged-in user. Not implemented. |
| Client password | CredSSP delegates it to the server in recoverable form. |
| TLS private key | Lets an attacker impersonate the server and receive delegated passwords. |
| Availability of the local session | Remote access must not disturb the local user. |

## Trust boundaries

1. **Network to server process.** Every byte is untrusted, including after authentication.
2. **Authenticated account to authorized viewer.** A valid Windows account is not permission to view this desktop.
3. **Viewer to local user.** Viewing requires consent from the user at the desktop, who can revoke it at any time.
4. **Server process to Windows.** The process runs as the consenting user, without elevation. The secure desktop stays out of reach.

An administrator, or malware already running as the user, is out of scope: both can read the desktop without WinRDPd.

## Threats and required controls

| Threat | Control | State |
| --- | --- | --- |
| Unauthenticated access or downgrade | Require NLA. Refuse TLS-only and standard RDP security. | Tested in the synthetic server |
| Exposure to a network | `winrdpd serve` listens on every IPv4 interface by [decision](adr/0001-view-only-shadow-server.md#decisions), and only on an explicit command. NLA and local consent protect the desktop. | Accepted for the dedicated virtual machine |
| Viewing without consent | Start capturing only after the local user agrees. End on stop, lock or loss of the desktop, and ask again. | Tested in `winrdpd` with a fake screen |
| Accidental approval | The window takes no focus, and Allow works only after one second. Refuse after 30 seconds. | Tested in `winrdpd` |
| Impersonated server | The certificate is self-signed and new at each start, so clients cannot verify it. Use a disposable password, which is worthless elsewhere. | Accepted until the certificate is persistent |
| Repeated questions | Only a client that knows the password can cause one. Closing the window stops the server. | No limit on repetition |
| Valid but unauthorized account | Authorize by SID, deny by default. | Tested in the synthetic server |
| Forged delegated identity | See below. | Tested in the synthetic server |
| Session takeover | Use `ConnectionPolicy::Reject`. The upstream default with NLA is `Preempt`. | Tested in the synthetic server |
| Password guessing | `winrdpd` uses a random password of 100 bits. Before Windows accounts are used, limit attempts per peer and record failures without credentials. | Random password in place, no limit on attempts |
| Stalled handshake | 10 s negotiation limit. Upstream limits finalization to 30 s. | Negotiation tested |
| Panic on malformed input | Never build with `panic = "abort"`: upstream relies on catching panics in CredSSP parsers. Keep fuzzing, and run the regression tests in release builds too. | Two cases tested in the synthetic server |
| Memory exhaustion | Produce frames on demand. Bound every producer that feeds the unbounded upstream event queue. | One captured image waits at most |
| Input through an optional channel | IronRDP always registers the AInput and Echo channels. Keep the input handler empty in view-only mode. | Empty handler, no dedicated test |
| Secrets in logs | At debug level, IronRDP logs CredSSP messages with NTLM tokens. Never enable debug or trace output for its acceptor and sspi crates. | No log subscriber is installed |
| TLS secrets on disk | `TlsIdentityCtx::make_acceptor` honors `SSLKEYLOGFILE`. Build the TLS configuration directly. | Done in the synthetic server |

### Forged delegated identity

With `CredsspBackend::Windows`, `ironrdp-acceptor` 0.14.0 returns the user name found in the delegated credentials. It neither queries the authenticated security context nor compares the two. A client can therefore authenticate as one valid account and claim another name. `upstream_reports_the_claimed_name_instead_of_the_authenticated_one` demonstrates it with two local accounts and a wrong password for the claimed one.

An allowlist must never trust the delegated name. `SingleAccountPolicy` validates the delegated password with `LogonUserW` and compares the SID of the resulting token. It refuses the forged login. Failed validations count towards the account lockout policy, so an attacker with one valid account can lock out another.

## Open questions

- Where a persistent TLS key should live, and how clients learn to trust its certificate.
- How the consent prompt resists spoofing by another local program.
- Which events an audit log needs, and who may read it.
