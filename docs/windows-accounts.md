# Windows accounts and policies

Status: analysis from code and documentation, 2026-12-27. No policy was changed, and no domain, expired or restricted account was tried. The maintainer decided that Windows stays responsible for account policies, and that WinRDPd must respect them without copying them.

## Separate questions

| Question | Who decides | Where |
| --- | --- | --- |
| **Authentication**: does the password belong to the account? | Windows, twice: during NLA through SSPI Negotiate, then through `LogonUserW` | `ironrdp-acceptor`, `src/account.rs` |
| **Logon rights**: may the account log on in this way? | Windows, for the type of logon that WinRDPd asks for | `LOGON32_LOGON_NETWORK` in `src/account.rs`, later the login screen |
| **Remote authorization of Windows**: a denial through `SeDenyRemoteInteractiveLogonRight` | WinRDPd asks Windows and refuses | `src/service/rights.rs`, gap 1 below |
| The matching permission, `SeRemoteInteractiveLogonRight` | **Nobody.** WinRDPd does not ask | Point 2 of the [proposal](#proposal) |
| **Authorization of WinRDPd**: administrator or member of Remote Desktop Users, by SID | WinRDPd | `Account::may_connect` |
| **Policy of the operating system**: lockout, expiry, hours, protocols | Windows, as part of each logon | See the next table |

A successful `LogonUserW` proves the password and the right to log on **over the network**. It does not prove the right to a remote desktop.

## Which policies apply

"Expected" means that it follows from the documentation. It was not tried here.

| Policy | Effect in WinRDPd | Certainty |
| --- | --- | --- |
| Complexity, minimum length, history | Windows checks them when a password is set. WinRDPd never sets one. | Follows from the design |
| Account lockout | Every failed logon counts, with NLA and in the form. | [Documented](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-logonuserw) as a normal logon, not tried |
| Disabled account, expired password, logon hours, allowed computers | `LogonUserW` fails, and the login is refused. The client cannot change an expired password. | Expected |
| `SeDenyNetworkLogonRight`, `SeNetworkLogonRight` | Refused. The [rights](https://learn.microsoft.com/en-us/windows/win32/secauthz/account-rights-constants) belong to the logon type. | Expected |
| `SeDenyInteractiveLogonRight`, `SeInteractiveLogonRight` | Applied by the login screen when WinRDPd logs somebody in or unlocks. **Not** when the session is already there and unlocked. | Expected, see gap 2 |
| `SeDenyRemoteInteractiveLogonRight` | Refused, for the account and the groups of its token. An error while asking refuses too. | Implemented, not tried with a real denial |
| `SeRemoteInteractiveLogonRight` | **Not applied** | Read in the code |
| Restrictions of NTLM, Kerberos only | NLA uses Negotiate and forces no protocol. Where NTLM is forbidden, NLA works only if Kerberos does. | Kerberos never tried |
| TLS policies for Schannel | **Not applied**: the TLS library is rustls, which offers TLS 1.2 and 1.3 only | Read in the code |
| Smart card required | Refused, because WinRDPd accepts only passwords | Expected |

## Gaps

1. **A denied remote logon counts since 2026-12-27.** The name of the policy mentions RDS, but an administrator who denies it expects that no remote desktop works. A denial through a group that the token has only for denials (as with UAC) is not detected.
2. **An existing session needs no interactive logon.** `WTSConnectSessionW` returns to it after the network logon only. A right that was taken away after the first login is noticed late.
3. **Kerberos is unproven.** The network process runs as LOCAL SERVICE, which [presents anonymous credentials on the network](https://learn.microsoft.com/en-us/windows/win32/services/localservice-account). Whether it can accept a Kerberos ticket for this computer is unknown. If it cannot, NLA fails in a network without NTLM. It then refuses the login, which is safe.
4. **The Security log cannot name the client.** `LogonUserW` has no parameter for the address of the client, so the address of a failed login is only in the log of WinRDPd.

## Sessions in the background

When another user takes the console, the session before it stays without a lock (GROK-006). Windows decides how a user returns to it. WinRDPd adds no password check and no rule of its own. The risk is **not accepted yet**: the maintainer decides after the tests below.

Two ways lead back, and only the second one comes from WinRDPd:

| Way back | Who decides | Question for the tests |
| --- | --- | --- |
| Somebody at the computer chooses the user on the login screen | Windows | Does it ask for the password? If not, that is how Windows and its policies are set, and not a defect of WinRDPd. |
| A client logs in, and the service calls `WTSConnectSessionW` | WinRDPd, after it verified the password and the authorization | The login screen is not involved, so rules for an interactive logon do not apply, see gap 2. That is an effect of WinRDPd. |

To try with the maintainer present, first without and then with a client: a local account, a domain account, a disconnected session, a change of users at the login screen, and the local and domain policies about locking and about disconnected sessions. The test machine is in no domain, so that part needs another one.

## Proposal

Points 2 and 3 are open and need the approval of the maintainer.

1. **Done.** Refuse accounts that hold `SeDenyRemoteInteractiveLogonRight`, with [`LsaEnumerateAccountRights`](https://learn.microsoft.com/en-us/windows/win32/api/ntsecapi/nf-ntsecapi-lsaenumerateaccountrights).
2. Decide whether `SeRemoteInteractiveLogonRight` should replace the check for the two groups. By default Windows gives this right to the same groups on servers, but an administrator may have changed it. On a domain controller the defaults differ.
3. Try a disabled account, an expired password, logon hours, both denials, a lockout and a domain account on a separate test machine. Changing policies needs a separate approval.

The [limit for repeated attempts](adr/0004-central-attempt-limit.md) is a separate task and replaces none of this.
