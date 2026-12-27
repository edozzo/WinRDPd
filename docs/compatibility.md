# Windows compatibility

Status: facts collected on 2026-12-27. The decision about older versions of Windows is postponed by the maintainer. No version is supported yet, because there are [no supported releases](../SECURITY.md).

## What was tested

| Windows | State |
| --- | --- |
| Server 2022 Standard Evaluation, build 20348, x64, with desktop, one monitor, in a Qubes virtual machine, TermService stopped | Every result in the [roadmap](roadmap.md) comes from here |
| GitHub runner `windows-2022` | Builds and runs the tests that need no desktop |
| Everything else: other Server versions, Windows 10 and 11, Server Core, ARM64, computers in a domain | Never tried |

## Technical minimum

This is what the documentation requires, not a promise that it works.

| Part | Minimum for clients | Minimum for servers | Source |
| --- | --- | --- | --- |
| Rust target `x86_64-pc-windows-msvc` | Windows 10 | Server 2016 | [Platform support](https://doc.rust-lang.org/rustc/platform-support.html) |
| Scaling per monitor, `SetThreadDpiAwarenessContext` with version 2 | Windows 10, version 1703 for the matching process function | Server 2016 | [SetProcessDpiAwarenessContext](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-setprocessdpiawarenesscontext) |
| Desktop duplication | Windows 8 | Server 2012 | [DuplicateOutput](https://learn.microsoft.com/en-us/windows/win32/api/dxgi1_2/nf-dxgi1_2-idxgioutput1-duplicateoutput) |
| Lock state, `WTSINFOEXW` | Windows 7 | Server 2008 R2 | [WTSINFOEX_LEVEL1](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/ns-wtsapi32-wtsinfoex_level1_w) |
| Ctrl+Alt+Del, `SendSAS` | Windows 7 | Server 2008 R2 | [SendSAS](https://learn.microsoft.com/en-us/windows/win32/api/sas/nf-sas-sendsas) |
| Sessions, `WTSConnectSessionW` | Vista SP1 | Server 2008 | [WTSConnectSessionW](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/nf-wtsapi32-wtsconnectsessionw) |
| Credential provider | Vista | Server 2008 | [ICredentialProvider](https://learn.microsoft.com/en-us/windows/win32/api/credentialprovider/nn-credentialprovider-icredentialprovider) |

The Rust standard library sets the limit: **Windows 10 or Server 2016, x64**. No Windows API in the table asks for more than Windows 10 version 1703.

## Known limitations

- Windows 7 and Server 2008 R2 report the lock state [the wrong way round](https://learn.microsoft.com/en-us/windows/win32/api/wtsapi32/ns-wtsapi32-wtsinfoex_level1_w). WinRDPd would take a locked desktop for an open one. The minimum above excludes them, and nothing may lower it without handling this.
- Handles are inherited by processes in another session, which the documentation of [CreateProcessAsUserW](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-createprocessasuserw) excludes. It works on build 20348. Another build may refuse it. See finding WRDP-010 in the [remediation plan](remediation.md).
- `SendSAS` needs the policy `SoftwareSASGeneration`.
- The service listens on IPv4 only.
- Server Core has no Explorer, and may lack parts that the clipboard, sound and login form use. Not tried.

## Cost of supporting older versions

| Range | Cost |
| --- | --- |
| Server 2019 and 2016, Windows 10 and 11 | Probably no other code. Each version needs a test machine and a full series of [manual tests](manual-tests.md) for each release. The hangs seen so far make that expensive. |
| Older than Windows 10 and Server 2016 | Another Rust target or an old compiler without fixes, special cases for the lock state, scaling and random numbers, and Windows versions with little or no maintenance. **Not recommended.** |

No workaround was added for any older version. A proposal for the later decision: support Server 2022 first, then add versions one by one after a full test series.
