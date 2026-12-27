# Windows accounts and policies

Status: analysis from code and documentation, 2026-12-27. No policy was changed, and no domain, expired or restricted account was tried. The maintainer decided that Windows stays responsible for account policies, and that WinRDPd must respect them without copying them.

## Five separate questions

| Question | Who decides | Where |
| --- | --- | --- |
| **Authentication**: does the password belong to the account? | Windows, twice: during NLA through SSPI Negotiate, then through `LogonUserW` | `ironrdp-acceptor`, `src/account.rs` |
| **Logon rights**: may the account log on in this way? | Windows, for the type of logon that WinRDPd asks for | `LOGON32_LOGON_NETWORK` in `src/account.rs`, later the login screen |
| **Remote authorization of Windows**: `SeRemoteInteractiveLogonRight` and its denial | **Nobody.** WinRDPd does not ask | Gap 1 below |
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
| `SeDenyRemoteInteractiveLogonRight`, `SeRemoteInteractiveLogonRight` | **Not applied** | Read in the code |
| Restrictions of NTLM, Kerberos only | NLA uses Negotiate and forces no protocol. Where NTLM is forbidden, NLA works only if Kerberos does. | Kerberos never tried |
| TLS policies for Schannel | **Not applied**: the TLS library is rustls, which offers TLS 1.2 and 1.3 only | Read in the code |
| Smart card required | Refused, because WinRDPd accepts only passwords | Expected |

## Gaps

1. **A denied remote logon is not noticed.** An administrator who denies "log on through Remote Desktop Services" to an account expects that no remote desktop works. WinRDPd still admits that account if it is in one of the two groups. The name of the policy mentions RDS, so it is a question of policy whether it should count here. The safe answer is yes.
2. **An existing session needs no interactive logon.** `WTSConnectSessionW` returns to it after the network logon only. A right that was taken away after the first login is noticed late.
3. **Kerberos is unproven.** The network process runs as LOCAL SERVICE, which [presents anonymous credentials on the network](https://learn.microsoft.com/en-us/windows/win32/services/localservice-account). Whether it can accept a Kerberos ticket for this computer is unknown. If it cannot, NLA fails in a network without NTLM. It then refuses the login, which is safe.
4. **The Security log cannot name the client.** `LogonUserW` has no parameter for the address of the client, so the address of a failed login is only in the log of WinRDPd.

## Proposal

Not implemented. It needs the approval of the maintainer.

1. Refuse accounts that hold `SeDenyRemoteInteractiveLogonRight`, through any SID of their token, with [`LsaEnumerateAccountRights`](https://learn.microsoft.com/en-us/windows/win32/api/ntsecapi/nf-ntsecapi-lsaenumerateaccountrights) or `LsaEnumerateAccountsWithUserRight`. A denial is the clear case. An error while asking must refuse too.
2. Decide whether `SeRemoteInteractiveLogonRight` should replace the check for the two groups. By default Windows gives this right to the same groups on servers, but an administrator may have changed it. On a domain controller the defaults differ.
3. Try a disabled account, an expired password, logon hours, both denials, a lockout and a domain account on a separate test machine. Changing policies needs a separate approval.

The [limit for repeated attempts](adr/0004-central-attempt-limit.md) is a separate task and replaces none of this.
