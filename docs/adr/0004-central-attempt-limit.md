# ADR 0004: Central limit for login attempts

- Status: **implemented**, with the [deviations](#deviations-in-the-implementation) below. The maintainer approved the direction on 2026-12-27, a central protection inspired by Fail2ban, and then asked for the implementation. The design still awaits review.
- Date: 2026-12-27
- Extends: [ADR 0003](0003-console-service.md)
- Findings: GROK-005, and it depends on GROK-004 and WRDP-013 of the [remediation plan](../remediation.md)

## Problem

`src/attempts.rs` counts failed logins for each address, in the memory of the network process. That has five weaknesses:

1. **The state dies with the process.** The service restarts the network process after a crash, and every block is gone.
2. **The least trusted process keeps it.** If an attacker controls that process, nothing limits the logins that it asks the service for.
3. **The two login modes count differently.** With NLA the limit is checked for each attempt. In the form it is checked once per connection, which allows seven attempts instead of five (GROK-004, reproduced).
4. **A success clears the whole address.** Somebody with a valid account can log in after every fourth guess and guess the password of another account without end.
5. **Nobody else sees it.** The service cannot log, show or lift a block.

## What a limit can and cannot do

With NLA, the password check happens between the network process and Windows. The service learns of a failure only from the network process. A network process under foreign control can therefore call Windows directly and guess passwords without telling anybody. **No counter of WinRDPd can prevent that.** Only the account lockout policy of Windows does. The same process also sees the password of everybody who logs in, as the [threat model](../threat-model.md) says.

A central limit does stop strangers who only have the network, which is the normal attack. It also limits what a hostile network process can ask the service for.

## Decision

The **service is the only authority**. It keeps the state in its own memory, in one new module without Windows calls. The network process asks and reports, but never decides.

```text
client ── TCP ──> network process                        service (SYSTEM)
                  accepts            ── Arrived(addr) ──> verifies the address, looks at the state
                                     <── allow / deny ──
                  NLA failed         ── Failed ─────────> counts
                  form or NLA login  ── LogIn ──────────> reserves an attempt, checks with Windows,
                                     <── Answer ───────   keeps or returns the reservation
```

### Origin of a connection

The service must not believe the address that the network process reports. Two steps:

- **Step 1.** The service looks for the address in the TCP table of Windows ([`GetExtendedTcpTable`](https://learn.microsoft.com/en-us/windows/win32/api/iphlpapi/nf-iphlpapi-getextendedtcptable) with the owner of each connection). It accepts only an address that has a connection to the network process on our port. It does this when the connection arrives, and later failures refer to that connection. A client that is already gone is refused. A hostile process can then only name addresses that were really connected.
- **Step 2, only if step 1 is not enough.** The service opens the listening socket, accepts connections without reading a byte, refuses blocked addresses, and passes the rest on with [`WSADuplicateSocketW`](https://learn.microsoft.com/en-us/windows/win32/api/winsock2/nf-winsock2-wsaduplicatesocketw). `ironrdp-server` can take such connections through its `ConnectionSource`. The origin is then certain, and the service can count every connection that ends without a verified login. But it changes the rule of ADR 0003 that the service opens no network connection. That needs a decision of its own.

Step 1 is enough for the first version.

### Rules

| Question | Proposal |
| --- | --- |
| What counts | Every attempt that reaches a password check. It is **reserved before the check**, so that a client that leaves early, or two attempts at once, cannot get around the limit. |
| Limit | 5 failures of an address in 10 minutes |
| Block | 10 minutes from the last failure. Each further block within 24 hours doubles it, up to 4 hours. |
| End | Automatic. An address without a failure for 24 hours is forgotten. |
| Success | Removes only the failures of the **same account** from that address |
| Accounts | WinRDPd never blocks an account. Otherwise a stranger could lock out its owner. Windows does that if the administrator wants it. |
| Requests to the service | At most 30 `LogIn` messages in 10 minutes in total. More end the network process, because only a hostile or broken one gets there while the limit for addresses works. |
| NLA and form | The same check in the service for both |

The numbers are a starting point. No measurement supports them yet.

### Addresses

- An IPv4 address inside IPv6 (`::ffff:a.b.c.d`) counts as the IPv4 address.
- IPv6 counts by /64 network, because one client usually owns all addresses in it. The zone of a link-local address is part of the key.
- The port never matters. Loopback is no exception.
- **Shared addresses.** Behind NAT, one attacker blocks everybody there for a while. The short first block and the doubling keep that bearable for one mistake. An exception list would be a way around the limit, so it is not planned. Whoever needs one should put a VPN in front.

### Limits of the state

- At most 1024 entries of fixed size, less than 200 kilobytes.
- If it is full, the oldest entry **that is not blocked** goes first. If all are blocked, new addresses share one common entry. Otherwise an attacker with many addresses could push out the own block.
- One thread of the service owns the state, so every change is atomic without locks.
- No names in the state, only a number for each account that failed, and never a password.

### If the authority is missing

The network process needs the service for every login anyway. If the service does not answer in time, the login is refused. If the service ends, the network process ends with it. If the state cannot be used, the service refuses logins and writes an event. There is no mode without protection.

### Persistence

**Not in the first version.** Only an administrator, a restart of the computer or a crash of the service clears the state, and a stranger causes none of them on purpose if the service is sound. If experience shows otherwise: a small file in the `private` directory, readable only by SYSTEM and administrators, written to a new name and then renamed, with a limit when reading. A damaged file counts as empty and causes an event. IP addresses may be personal data, so entries must expire on disk too.

### Protection of the state

The state is in the memory of a SYSTEM process. No pipe or file offers it to others. The messages of the network process keep their fixed format and maximum size, and get a fuzz target.

### Logs

The service writes to the Windows Application log with [`ReportEventW`](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-reporteventw): login accepted, refused, address blocked, block ended, state full, all blocks lifted. The entries contain the address and the account, never a password. Repeated events of one address are summed up once per minute, so that an attacker cannot flood the log. The Security log is closed to normal programs. Windows writes its own logon events there, without the address of the client.

### Administration

- **Lifting blocks:** `winrdpd unblock` sends a [user-defined control code](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/nf-winsvc-controlservice) (128 to 255) to the service, which lifts all blocks. The service manager checks the rights of the caller, so this needs no new channel. A single address cannot be named this way. That needs an administrative pipe, and waits until somebody needs it.
- **Configuration:** constants at first. If they become settings, they belong in one place in the registry below `HKEY_LOCAL_MACHINE`, with limits for each value, and a policy key can override them.

### Denial of service through the protection itself

- An address counts only after a complete TCP connection and a password attempt, so nobody can block a foreign address with forged packets.
- An attacker behind the same NAT can block neighbors. This is accepted, see above.
- A hostile network process can block the addresses that are connected right now, and it could refuse them anyway.
- The limit for all `LogIn` messages lets a hostile network process shut itself down, which it could do anyway.

### `winrdpd serve`

It runs as an ordinary user, with a random password of 100 bits that protects no account. It must not write to the state of a SYSTEM service. It should use the same module in its own process, so that the rules are the same. Whether this satisfies "all components share one state" is a question for the maintainer.

## Deviations in the implementation

- **No limit for all `LogIn` messages.** It would let an attacker with many addresses lock everybody out, and a hostile network process does not need the service to guess passwords.
- **Failures with NLA have no account.** A success therefore does not remove them, and five typing mistakes within ten minutes block the address even with successful logins in between.
- **Events have no message file.** Event Viewer adds a note that the description is missing, but shows the text. Only accepted logins, new blocks, lifted blocks and a failed lock are written. The file `private\log.txt` has the rest.
- **IPv4 only.** The service listens on IPv4, so only the module knows the rules for IPv6.
- `winrdpd serve` uses the same module in its own process.

## Alternatives

| Alternative | Security | Reliability | Speed | Maintenance | Result |
| --- | --- | --- | --- | --- | --- |
| **State in the memory of the service** | Kept by the most trusted process | No file, no extra process. Lost at a restart. | A lookup in a small table | One module, two messages | **Recommended** |
| Better counters in the network process | The least trusted process decides | Lost with every crash | Best | Smallest change | Not enough. The correction of GROK-004 is still useful now. |
| Separate protection service with its own pipe | No gain, because the existing service is already trusted | One more process that can fail | Slower | Installation, access rules and versions of a second service | No |
| Embedded database such as SQLite | Another parser and file in a SYSTEM process | Survives restarts | Fast enough | A large C dependency for a thousand entries | No. A file is enough if needed. |
| Account lockout of Windows alone | Works even against a hostile network process, but knows no address | Part of Windows | No cost | None | **Keep in addition.** Alone it lets strangers lock accounts. |
| Rules in Windows Firewall ([`INetFwPolicy2`](https://learn.microsoft.com/en-us/windows/win32/api/netfw/nn-netfw-inetfwpolicy2)) | Stops packets early | Rules stay after a crash. Policies can override local rules. | Slow to change | Changes the state of the computer and mixes with rules of the administrator | No. Perhaps later as an option. |
| Filters of the Windows Filtering Platform in a [dynamic session](https://learn.microsoft.com/en-us/windows/win32/api/fwpmtypes/ns-fwpmtypes-fwpm_session0) | As the firewall | Windows removes them when the session ends | Best against floods | Much FFI code | No. With one connection at a time, refusing after `accept` costs little. |

No alternative needs a new dependency except the database.

## Consequences

- The service gets two more messages from an untrusted process, and must parse them.
- A login takes one more exchange between two processes. That is much less than the password check.
- `Attempts` moves out of the network process. In `serve` it stays.
- Failures with NLA are still counted only if the network process reports them.

## Order of work

1. Correct GROK-004 and WRDP-013 in the present code, with regression tests. This is useful at once and defines the behavior.
2. Move the state to the service, with reservation, verified address and the limit for requests.
3. Events in the Application log, and `winrdpd unblock`.
4. Only after a decision: persistence, or a listening socket in the service.

## Validation

- Unit tests with a fake clock: limit, doubling, expiry, full table, a success after four failures, two reservations at once, a client that leaves before the answer.
- The same series of attempts with NLA, with the form, and mixed, over loopback. No more than five reach the password check.
- A crash of the network process keeps the block.
- An address without a connection is not accepted. IPv4 inside IPv6 and two addresses of one /64 count as one.
- A service that does not answer leads to a refusal within a fixed time.
- Fuzz target for the new messages.
- By hand, with approval: the lockout policy of Windows together with this limit.

## Questions for the maintainer

1. Is step 1 for the origin enough, or should the service own the listening socket?
2. Are the numbers acceptable, above all for clients behind NAT?
3. Is the same module without shared state acceptable for `winrdpd serve`?
4. Should `install` warn if the lockout policy of Windows is off, as on the test machine?
