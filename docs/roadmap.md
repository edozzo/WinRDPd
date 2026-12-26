# Roadmap

Each milestone answers one question. Results decide what comes next, so later entries are intentions, not commitments. Architecture is recorded only after an experiment supports it.

Test machine: Windows Server 2022 Standard Evaluation, build 20348, Microsoft Basic Display Adapter, console session, TermService stopped, 2026-12-26.

## Done

### M1. Can this desktop be captured without RDS?

**Yes, on the test machine.** `examples/dxgi_probe.rs` duplicated the 1024 × 768 output and read 35 and 36 images in two 3 second runs. The images were not blank. TermService stayed stopped.

Not covered: lock and unlock, display changes, rotation, multiple monitors, formats other than BGRA8, hardware adapters.

### M2. Can IronRDP serve a client with mandatory NLA, without RDS?

**Yes, with the IronRDP client.** `examples/synthetic_server` serves a generated 800 × 600 pattern on loopback. TermService stayed stopped. Automated tests cover:

- an authenticated client that sees the frame counter advance
- refusal of a wrong password and of a client without NLA, with no display stream opened
- a silent client dropped at the negotiation timeout
- malformed negotiation input followed by a normal login
- a second connection that cannot evict the first
- ten abrupt disconnects, each followed by a new login

A separate manual run closed 200 connections in mid-handshake. The process held 128 handles before and after.

Not covered: mstsc, FreeRDP, Windows accounts, handle counts across full sessions, long sessions. The client and server share protocol crates, so a shared misreading of the specification would go unnoticed.

### M3. Can Windows accounts be authenticated and authorized safely?

**Yes, for local accounts with a password.** With `--windows-account`, the synthetic server uses the Windows CredSSP backend and admits a single SID. TermService stayed stopped. Tests with two temporary unprivileged accounts showed that:

- the allowed account reaches the display
- a valid but unauthorized account, and a wrong password, are refused
- the upstream backend alone believes a [forged name](threat-model.md#forged-delegated-identity), and the policy refuses it

These tests are ignored by default because they need the accounts. The module `windows_accounts` in `examples/synthetic_server/e2e.rs` explains how to run them.

Not covered: domain accounts, Microsoft accounts, Kerberos, smart cards, lockout, attempt limits, mstsc.

## Next

### M2b. Do independent clients work?

Connect with mstsc and FreeRDP to the synthetic server. Record versions and negotiated features. **Needs a person at the console** for the credential and certificate prompts.

### M4. Does capture stop when it must?

Extend the probe to lock, unlock, display change and access loss. Check that session notifications arrive while TermService is stopped.

### M5. View-only shadow server

Combine the previous milestones: explicit local consent, visible status, revocation, one viewer, no input. Starts only after M4 succeeds. Add fuzzing of the connection sequence first, because the upstream fuzz targets do not reference the acceptor, server or CredSSP code.

## Research

**Independent sessions.** No documented mechanism without RDS is known. See [where TermService matters](README.md#where-termservice-matters). Kept as a goal, with no design work until a documented mechanism is found.

## Decisions for the maintainer

1. Qualified advice on the [RDS CAL clause](README.md#contractual-limits), before any use beyond the lab.
