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

## Next

### M2b. Do independent clients work?

Connect with mstsc and FreeRDP to the synthetic server. Record versions and negotiated features. **Needs a person at the console** for the credential and certificate prompts.

### M3. Can Windows accounts be authenticated and authorized safely?

Use `CredsspBackend::Windows`, validate the delegated password with Windows, and authorize by token SID. Prove that a forged delegated name is refused. See the [threat model](threat-model.md#forged-delegated-identity). The maintainer approved disposable local accounts on the test machine.

### M4. Does capture stop when it must?

Extend the probe to lock, unlock, display change and access loss. Check that session notifications arrive while TermService is stopped.

### M5. View-only shadow server

Combine M1 to M4: explicit local consent, visible status, revocation, one viewer, no input. Starts only after M3 and M4 succeed. Add fuzzing of the connection sequence first, because the upstream fuzz targets do not reference the acceptor, server or CredSSP code.

## Research

**Independent sessions.** No documented mechanism without RDS is known. See [where TermService matters](README.md#where-termservice-matters). Kept as a goal, with no design work until a documented mechanism is found.

## Decisions for the maintainer

1. Qualified advice on the [RDS CAL clause](README.md#contractual-limits), before any use beyond the lab.
