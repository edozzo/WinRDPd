# Architecture review

- Status: analysis for the maintainer, 2026-12-27, as written before the changes. **Implemented since then:** 1, 2, 3, 4, 6 and the mitigations of 7 in the table below, the slice per row, the deadline for clients that do not read, the report of `RUNNING` and the rollback. The [remediation plan](docs/remediation.md) has the present state. Nothing else here is implemented or approved.
- Code: branch `m4-capture-lock` after lot 1
- Question: what could WinRDPd hand to Windows, simplify, centralize or drop?
- Method: reading the code, `cargo tree`, read-only queries of the installed service, and the linked documentation of Microsoft and Rust. No measurement of speed and no change of the system.

"Unverified" marks what neither the code nor a source nor a test shows.

## Summary

The division into processes is sound and should stay. Most of what Windows does better, WinRDPd already leaves to it: passwords, sessions, access rules, the login screen, input and capture. No large part should be replaced now. The best improvements are small: use more of what the service manager and the event log offer, and close gaps where a policy of the administrator has no effect.

### Most important opportunities

| # | Proposal | Decision | Priority | Effort | Needs a decision |
| --- | --- | --- | --- | --- | --- |
| 1 | One authority for login attempts, in the service ([ADR 0004](docs/adr/0004-central-attempt-limit.md)) | CENTRALIZE | High | Medium | Yes |
| 2 | Refuse accounts whose remote logon is denied ([analysis](docs/windows-accounts.md)) | NATIVE | High | Small | Yes |
| 3 | Another way to pass pipes to processes in other sessions (WRDP-010) | ISOLATE | High | Medium | Yes |
| 4 | Security events in the Windows Application log | NATIVE | Medium | Small | Yes, about the content |
| 5 | Keep the TLS key out of the network process | ISOLATE | Medium | Medium | Yes |
| 6 | Restart after a crash through the service manager | NATIVE | Medium | Small | Yes, because the duty to lock is lost |
| 7 | Only the privileges that the service needs, and process mitigations for the network process | ISOLATE | Medium | Small to medium | No, but live tests |
| 8 | Own certificates of a company from the Windows certificate store | NATIVE | Medium | Medium | Yes |
| 9 | Drop the HTTP client and the UDP transport that arrive through IronRDP | REMOVE | Low | Upstream | No |
| 10 | Session notifications instead of asking four times per second | INVESTIGATE | Low | Small | No |

### Simplifications with little risk

- Remove what `examples/` repeats from `src/`, once the experiments are no longer needed as evidence. The ADRs keep their results.
- Set the recovery actions of the service in the installer: one call, no new code at run time. See the condition under [operating system](#5-operating-system-and-sessions).
- One slice per row in the capture (WRDP-017) removes a question about `unsafe` code.

### Better left as it is

| Part | Why |
| --- | --- |
| IronRDP for the protocol | Maintained, in Rust, fuzzed here. Windows has no public API for an independent RDP server. |
| rustls instead of Schannel | No extra privileges, safe Rust, works with IronRDP. Costs the link to the Schannel policies, see [cryptography](#2-cryptography-and-certificates). |
| Separate network process with a restricted token | The main protection against faults in the protocol code |
| Credential provider | The documented way into the login screen |
| Anonymous pipes between the processes | No name that others could open. Only the way of passing them needs work. |
| DXGI and GDI, `SendInput`, `SendSAS`, `LockWorkStation`, WASAPI, OLE | Native already |
| Access rules of files as protection of the key | DPAPI would add nothing here, see below |
| No configuration file | There is only one setting |

### Duplicated responsibilities

| What | Where | Judgment |
| --- | --- | --- |
| Password check | Windows during NLA, then `LogonUserW` | **Needed.** IronRDP returns the name that the client claims, not the one that logged in. See the [threat model](docs/threat-model.md#forged-delegated-identity). |
| Limit of attempts | `src/server.rs` with NLA, `src/server/gate.rs` in the form | Should be one. GROK-004 comes from this. |
| Expiry of credentials | `src/service/offer.rs`, `src/login/lib.rs` | Should be one expiry that travels with the credentials (WRDP-003) |
| Rotation of the log | Service and console helper write and rename the same file | Can lose lines when both rename. Seen in the code only. The event log would end it. |
| Capture and TLS code | `src/` and `examples/` | Accepted in ADR 0001, can go later |

### Before the next milestones

1. WRDP-006 without NLA: a stranger can keep the only connection.
2. A live test of lot 1.
3. WRDP-010, because every live result depends on behavior that the documentation excludes.
4. The denied remote logon (2 above), before any use with real accounts.

### Open questions about licenses

These are doubts, not conclusions.

1. Whether the [Product Terms](docs/README.md#contractual-limits) ask for an RDS CAL "or other technology" also when somebody views the single console session. Open since the start.
2. Which rights Windows 10 and 11 give for remote access with software of others. Not examined.
3. The test machine runs an evaluation edition. Its terms for this use were not examined.
4. A binary release needs the license texts of about 290 packages. There is no file with these notices yet. `cargo deny` checks which licenses are allowed, not whether their texts are delivered.
5. WinRDPd calls functions that Microsoft documents under "Remote Desktop Services", in `wtsapi32.dll`. They work while TermService is stopped. That answers the technical question only.

## 1. Identity and authentication

| | |
| --- | --- |
| 1. Today | NLA through SSPI Negotiate, then `LogonUserW` with a network logon, then the SID is compared with two groups. The login screen performs the interactive logon through a credential provider. `serve` uses a random password. |
| 2. Files | `src/account.rs`, `src/service.rs`, `src/service/offer.rs`, `src/login/`, `src/server/gate.rs`, `src/attempts.rs`, `native_credssp.rs` in `ironrdp-acceptor` |
| 3. WinRDPd's part | Authorization by group, limit of attempts, handing over the credentials |
| 4. Native alternative | Logon rights for the authorization. The rest is native. |
| 5. APIs | [`LsaEnumerateAccountRights`](https://learn.microsoft.com/en-us/windows/win32/api/ntsecapi/nf-ntsecapi-lsaenumerateaccountrights), [account rights](https://learn.microsoft.com/en-us/windows/win32/secauthz/account-rights-constants), [`LogonUserW`](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-logonuserw), `LsaLogonUser` with the type [`RemoteInteractive`](https://learn.microsoft.com/en-us/windows/win32/api/ntsecapi/ne-ntsecapi-security_logon_type) |
| 6. Advantages | A denial by the administrator takes effect. Domain policies apply without own rules. |
| 7. Disadvantages | More FFI. The rights have to be collected for every SID of the token. `RemoteInteractive` is described as a terminal server session. Whether it fits without RDS is unverified. |
| 8. Security | Better: closes the gap between a valid password and the permission to connect |
| 9. Speed | A few local calls per login |
| 10. Maintenance | Less than own rules about accounts |
| 11. Dependencies | None. `windows` has the functions. |
| 12. Licenses | None. LSA is a general API of the operating system. |
| 13. Goals | Fits |
| 14. Risk | Medium: a mistake locks out administrators. Needs tests with several accounts. |
| 15. Recommendation | Check the denial first. Leave the groups as they are until the maintainer decides. |
| 16. Priority | High |

| Topic | Decision | Reason |
| --- | --- | --- |
| SSPI Negotiate | KEEP | Windows chooses the protocol, and no NTLM is forced |
| Kerberos | INVESTIGATE | The network process runs as LOCAL SERVICE, which is [anonymous on the network](https://learn.microsoft.com/en-us/windows/win32/services/localservice-account). Whether it can accept tickets is unverified. NETWORK SERVICE acts as the computer, but has more rights in a domain. |
| Second check with `LogonUserW` | KEEP | Protects against a forged name |
| Password rules, lockout, expiry | KEEP | Windows decides, WinRDPd copies nothing |
| Denied remote logon | NATIVE | See above |
| Limit of attempts | CENTRALIZE | ADR 0004 |
| Tokens and SIDs | KEEP | Small, owned by RAII types, compared by SID and not by name |
| Impersonation | KEEP | WinRDPd starts processes with the token of the user instead, which is easier to reason about |

## 2. Cryptography and certificates

| | |
| --- | --- |
| 1. Today | rustls with `aws-lc-rs`, TLS 1.2 and 1.3. A self-signed certificate from `rcgen`, valid until the year 4096. The key is a file, readable by SYSTEM and administrators, and goes through a pipe to the network process. |
| 2. Files | `src/server.rs`, `src/service/files.rs`, `src/ipc.rs` |
| 3. WinRDPd's part | Creation, storage and delivery of key and certificate |
| 4. Native alternative | Schannel for TLS, CNG for the key, the certificate store of the computer |
| 5. APIs | [Schannel](https://learn.microsoft.com/en-us/windows/win32/secauthn/cipher-suites-in-schannel), `NCryptSignHash`, [certificate stores](https://learn.microsoft.com/en-us/windows/win32/seccrypto/system-store-locations), [`CryptProtectData`](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata) |
| 6. Advantages | Schannel follows the TLS policies of the company. A key in CNG can be used without being readable. The store takes certificates of an internal CA with automatic renewal. |
| 7. Disadvantages | Schannel means much FFI, or another crate, in the process that is most exposed. rustls does not follow Schannel policies. |
| 8. Security | Today a fault in the network process exposes the key, and with it every later connection. A signature made by the service would end that. |
| 9. Speed | One more exchange per connection for the signature |
| 10. Maintenance | rustls: updates through Cargo. Schannel: updates through Windows, but own FFI. |
| 11. Dependencies | Schannel could remove `aws-lc-rs` from TLS, but `rcgen` uses it too |
| 12. Licenses | None expected. Texts for `aws-lc` must go into a release. |
| 13. Goals | Both fit |
| 14. Risk | High for Schannel, medium for the key |
| 15. Recommendation | Keep rustls. Move the signature to the service with the signing interface of rustls. Later accept a certificate from the store. |
| 16. Priority | Medium |

| Topic | Decision | Reason |
| --- | --- | --- |
| TLS library | KEEP | See above. Document that Schannel policies have no effect. Old versions are never offered. |
| Private key | ISOLATE | The network process needs signatures, not the key. The same interface could later use CNG. |
| Certificates of a company | NATIVE | Needs a setting for the choice, and a decision how clients learn to trust the server |
| Validation | KEEP | WinRDPd only presents a certificate. The client validates. |
| DPAPI | KEEP the access rules | With `CRYPTPROTECT_LOCAL_MACHINE` [any user of the computer can decrypt](https://learn.microsoft.com/en-us/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata). It adds nothing to a file that only administrators can read. |
| Random numbers | KEEP | `getrandom` calls the generator of Windows (`ProcessPrng`) |
| FIPS | DEFER | No claim is made. The validated module of `aws-lc` is not enabled. |

## 3. Security of the processes

| | |
| --- | --- |
| 1. Today | A SYSTEM service without network, a network process as LOCAL SERVICE with low integrity and no privileges, a SYSTEM helper in the console session, a process with the rights of the user. Job objects end them with the service and stop them from starting others. |
| 2. Files | `src/service.rs`, `src/service/process.rs`, `src/service/security.rs`, `src/ipc.rs`, `src/console.rs`, `src/session.rs` |
| 3. WinRDPd's part | Tokens, access rules, messages |
| 4. Native alternative | Limits that the service manager and the process creation can apply |
| 5. APIs | [Required privileges](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/ns-winsvc-service_required_privileges_infow), [service SID](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/ns-winsvc-service_sid_info), [mitigation policies](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute), [AppContainer](https://learn.microsoft.com/en-us/windows/win32/secauthz/appcontainer-isolation) |
| 6. Advantages | Less to gain from a fault, with few lines of code |
| 7. Disadvantages | Each limit can break a call that is used only rarely |
| 8. Security | Better in depth. SYSTEM stays powerful even with fewer privileges. |
| 9. Speed | None expected |
| 10. Maintenance | Each new feature must check the list of privileges |
| 11. Dependencies | None |
| 12. Licenses | None |
| 13. Goals | Fits |
| 14. Risk | Medium. Only live tests show a missing privilege. |
| 15. Recommendation | Mitigations for the network process first, then required privileges. AppContainer only as an experiment. |
| 16. Priority | Medium, WRDP-010 high |

| Topic | Decision | Reason |
| --- | --- | --- |
| Four processes | KEEP | Each has a different right that the others must not have |
| LocalSystem for the service | KEEP | `WTSQueryUserToken` and tokens for other sessions need it. The privileges can shrink. The installed service has no such list today. |
| Service SID | DEFER | The installed service has none. It would help only if files get rules for the service alone. |
| Restricted token, job objects | KEEP | They work, checked on the installed service |
| Passing the pipes | ISOLATE | `CreateProcessAsUserW` [excludes](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessasuserw) inheritance across sessions. A list of handles does not help, because it [still needs](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute) inheritance. Candidates: a named pipe with a random name, an access rule for one SID and a check of the process ID, or handles duplicated into the suspended process. The second creates no name, and `Child::give` already does it for the network process. How the child learns the numbers needs a test. |
| SYSTEM helper that takes orders from the network process | KEEP | Needed for the login screen. The orders are few and parsed strictly. |

## 4. Network

| | |
| --- | --- |
| 1. Today | One listener on every IPv4 interface, port 3390, one client at a time, 10 s for the negotiation, 120 s for the form |
| 2. Files | `src/main.rs`, `src/server.rs`, `src/server/gate.rs`, `src/attempts.rs`, `src/network.rs` |
| 3. WinRDPd's part | Limits, time limits, attempts |
| 4. Native alternative | Windows Firewall or the Filtering Platform for blocks |
| 5. APIs | [`INetFwPolicy2`](https://learn.microsoft.com/en-us/windows/win32/api/netfw/nn-netfw-inetfwpolicy2), [WFP](https://learn.microsoft.com/en-us/windows/win32/fwp/about-windows-filtering-platform), [`GetExtendedTcpTable`](https://learn.microsoft.com/en-us/windows/win32/api/iphlpapi/nf-iphlpapi-getextendedtcptable) |
| 6. Advantages | Blocks packets before the program sees them |
| 7. Disadvantages | Changes the computer, mixes with rules of the administrator, needs more rights |
| 8. Security | Little gain while there is only one connection |
| 9. Speed | Helps only against floods |
| 10. Maintenance | More FFI, and cleaning up after a crash with firewall rules |
| 11. Dependencies | None |
| 12. Licenses | None |
| 13. Goals | An automatic change of the firewall contradicts the present rule that the administrator decides |
| 14. Risk | Medium |
| 15. Recommendation | Leave the firewall to the administrator, but suggest a rule with an address limit (WRDP-018). Correct the time limits first. |
| 16. Priority | WRDP-006 high, the rest low |

| Topic | Decision | Reason |
| --- | --- | --- |
| Listener in the network process | KEEP | Moving it to the service is step 2 of ADR 0004, only if needed |
| Time limits | SIMPLIFY | Today each layer has its own, and none covers a client that does not read. One deadline that closes the socket would. |
| Shared state about abuse | CENTRALIZE | ADR 0004 |
| IPv6 | DEFER | Not offered. Add it together with the rules for addresses of ADR 0004, not before. |
| Port and interfaces as settings | DEFER | See configuration |
| Filtering Platform | DEFER | No evidence of need |

## 5. Operating system and sessions

| | |
| --- | --- |
| 1. Today | The service asks Windows every 250 ms who is at the console, follows with its helper, locks through a process of the user and presses Ctrl+Alt+Del with `SendSAS` |
| 2. Files | `src/service.rs`, `src/service/sessions.rs`, `src/service/relock.rs`, `src/console.rs`, `src/capture.rs`, `src/input.rs`, `src/clipboard.rs` |
| 3. WinRDPd's part | Rules about who sees what, the duty to lock |
| 4. Native alternative | Notifications of the service manager about sessions, recovery actions |
| 5. APIs | [`HandlerEx`](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/nc-winsvc-lphandler_function_ex) with `SERVICE_CONTROL_SESSIONCHANGE`, [`SERVICE_FAILURE_ACTIONS`](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/ns-winsvc-service_failure_actionsw), [service states](https://learn.microsoft.com/en-us/windows/win32/services/service-status-transitions) |
| 6. Advantages | Faster reaction, fewer calls, restart after a crash |
| 7. Disadvantages | A notification can be missed or arrive late, so asking stays necessary |
| 8. Security | A desktop of somebody else is hidden up to 250 ms earlier. The state itself must still be read. |
| 9. Speed | A few calls per second less, not measured |
| 10. Maintenance | Two sources of the same fact |
| 11. Dependencies | None |
| 12. Licenses | None |
| 13. Goals | Unverified whether the notifications arrive while TermService is stopped. The [similar function for windows](docs/README.md#where-termservice-matters) did work. |
| 14. Risk | Low if they only wake the loop, high if they replace it |
| 15. Recommendation | Keep asking. Use notifications only to wake up, if a measurement shows a benefit. |
| 16. Priority | Low. WRDP-014 medium. |

| Topic | Decision | Reason |
| --- | --- | --- |
| Asking every 250 ms | KEEP | Simple, and right after any missed event |
| Session notifications | INVESTIGATE | See above |
| Recovery actions | NATIVE | None are set, so a crash leaves the computer without the service, and perhaps with an open desktop. Condition: after a crash the service does not know its duty. It must not lock blindly, because the user at the console may be the owner. Decide this first. |
| Report of `RUNNING` | SIMPLIFY | Report it when the network process listens (WRDP-014) |
| Stop | KEEP | Lot 1 reports `STOP_PENDING` with a limit |
| Shutdown of Windows | KEEP | The service takes no notice. All sessions end with it, so there is nothing to lock. |
| Last resort if locking fails | INVESTIGATE | `WTSDisconnectSession` shows the login screen without help from the user's session. It changes the session, which could hang the test machine. |
| Capture, input, clipboard, sound | KEEP | Native, with owned handles. Known defects are in the [plan](docs/remediation.md). |

## 6. Configuration and administration

| | |
| --- | --- |
| 1. Today | One setting, `without-nla`, in the command line of the service. Address and limits are constants. The program installs, updates and removes itself. |
| 2. Files | `src/main.rs`, `src/service/install.rs`, `src/service/files.rs`, `src/service/registration.rs` |
| 3. WinRDPd's part | Everything |
| 4. Native alternative | Windows Installer for installation, registry and Group Policy for settings |
| 5. APIs | MSI, `RegGetValueW`, administrative templates (ADMX) |
| 6. Advantages | MSI undoes a failed update and can be distributed centrally. Group Policy manages many computers. |
| 7. Disadvantages | Another build tool, signing, rules for upgrades. A template for one setting is out of proportion. |
| 8. Security | Fewer own operations with files as administrator. MSI has its own pitfalls. |
| 9. Speed | None |
| 10. Maintenance | Less own code (340 lines), more build work |
| 11. Dependencies | A build tool such as WiX. Its license terms need a check before use. |
| 12. Licenses | See 11 |
| 13. Goals | Good for companies, not needed in the lab |
| 14. Risk | Medium |
| 15. Recommendation | Correct WRDP-015 and WRDP-016 in the present installer. Decide about MSI before the first release. |
| 16. Priority | Low now, medium before a release |

| Topic | Decision | Reason |
| --- | --- | --- |
| Setting in the command line | KEEP | Only administrators can change it, and an unknown value means NLA |
| Registry and Group Policy | DEFER | From the second or third setting on: one key below `HKEY_LOCAL_MACHINE`, a policy key above it, limits for every value. No settings for each user, because a user must not weaken the service. |
| Own installer | KEEP for now | See above |
| Rollback, removal | SIMPLIFY | Replace both files or none. Refuse a link as directory. |
| Server Core | INVESTIGATE | Never tried |

## 7. Logs and observation

| | |
| --- | --- |
| 1. Today | A text file of 1 MiB with one older copy, readable by administrators. Control characters are removed. |
| 2. Files | `src/log.rs`, `src/main.rs` |
| 3. WinRDPd's part | Format, rotation, protection |
| 4. Native alternative | Application log, ETW, performance counters |
| 5. APIs | [`ReportEventW`](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-reporteventw), [event sources](https://learn.microsoft.com/en-us/windows/win32/eventlog/event-sources), [ETW](https://learn.microsoft.com/en-us/windows/win32/etw/about-event-tracing), [performance counters](https://learn.microsoft.com/en-us/windows/win32/perfctrs/about-performance-counters) |
| 6. Advantages | Existing tools collect the events and forward them to a SIEM. Windows rotates and protects the log. |
| 7. Disadvantages | An event source must be registered and removed. The text comes from a message file, or appears with a notice. |
| 8. Security | Login, block and failed lock become visible to the administrator |
| 9. Speed | None at a few events per minute |
| 10. Maintenance | Event numbers become a promise |
| 11. Dependencies | None. The function is in `windows`, behind another feature. |
| 12. Licenses | None |
| 13. Goals | Fits |
| 14. Risk | Low |
| 15. Recommendation | Security events in the Application log, written only by the service. Keep the file for diagnosis. |
| 16. Priority | Medium |

| Topic | Decision | Reason |
| --- | --- | --- |
| Security events | NATIVE | Few, fixed numbers, never text from the network process without a mark |
| Security log | KEEP out | Closed to normal programs. Windows writes its logon events there itself. |
| ETW, performance counters | DEFER | No question yet that they would answer |
| Diagnostic file | KEEP | Simple. Let one process rename it. |
| Sensitive data | KEEP | No passwords. Account names and addresses are in the log, so its access rules matter. |

## 8. Dependencies and maintenance

| | |
| --- | --- |
| 1. Today | 13 direct dependencies. 286 packages in the program for Windows. 22 source files contain `unsafe`, almost all for Win32. |
| 2. Files | `Cargo.toml`, `Cargo.lock`, `deny.toml`, `fuzz/Cargo.lock` |
| 3. WinRDPd's part | Choice, updates, checks |
| 4. Native alternative | Only for small parts |
| 5. APIs | `BCryptGenRandom` instead of `getrandom` |
| 6. Advantages | One direct dependency less |
| 7. Disadvantages | One more `unsafe` block for no gain, and `getrandom` stays through others |
| 8. Security | The large tree is the bigger risk. Most of it comes through `ironrdp-server`. |
| 9. Speed | None |
| 10. Maintenance | Updates of IronRDP decide most of it |
| 11. Dependencies | `reqwest` (an HTTP client) arrives through `ironrdp-tokio`, and `ironrdp-rdpeudp-tokio` (UDP transport) through `ironrdp-server`. WinRDPd uses neither. |
| 12. Licenses | Permissive ones only, by `deny.toml`. Texts for a release are missing. |
| 13. Goals | Fits |
| 14. Risk | Low |
| 15. Recommendation | Ask IronRDP for features that leave both out. Do not maintain a fork for it. |
| 16. Priority | Low |

| Topic | Decision | Reason |
| --- | --- | --- |
| IronRDP | KEEP | See the summary. Its limits (WRDP-006, WRDP-008) may need changes upstream. |
| HTTP client, UDP transport | REMOVE | Upstream first |
| `getrandom`, `async-trait` | KEEP | Tiny. The traits of IronRDP need the second. |
| `windows` instead of handwritten declarations | KEEP | Generated from Microsoft's metadata |
| `unsafe` and FFI | KEEP | In small functions with reasons. `src/clipboard/files.rs`, `src/capture.rs` and `src/login/lib.rs` deserve the next look. |
| Fuzz dependencies | SIMPLIFY | Check them in CI too (GROK-018) |
| Proprietary components | KEEP out | None are included or patched |

## What this review did not check

- Kerberos, domains, smart cards, Server Core, Windows 10 and 11
- Speed and memory of any alternative
- Whether the privileges or mitigations named above break a feature
- The source of the dependencies beyond the places named here
- Legal questions
