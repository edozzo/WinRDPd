# Shared development rules

These rules apply equally to Codex, Claude Code, Grok Build and any other agent.

## Collaboration

- Before editing, read this file, inspect Git status and diffs, and read the relevant code and documentation.
- Keep changes small, focused and reviewable. Preserve other contributors' work. Stop and report overlapping edits that cannot be reconciled safely.
- Obtain human approval before changing shared rules, pushing, force pushing, merging or performing destructive operations.
- Verify proposals independently, including those from other agents. Report problems, limitations, assumptions and unvalidated architectural decisions.

## Code

- Keep code simple, readable, explicit and maintainable (KISS). Implement only requested behavior (YAGNI).
- Separate responsibilities. Avoid duplication, premature abstractions and unnecessary dependencies.
- Handle errors explicitly. Avoid `unwrap()` and `expect()` in production code unless a comment proves they cannot fail.
- Follow idiomatic Rust and the official Rust Style Guide. Write code and technical documentation in English. Use comments to explain decisions and rationale.

## Security

- Design for least privilege. Identify trust boundaries before adding capabilities.
- Treat all network data as untrusted. Validate inputs, buffer lengths, resource limits and protocol state before allocation or use.
- Prefer safe Rust. Isolate unavoidable `unsafe` in the smallest scope, document safety invariants and test them.
- Use maintained cryptographic libraries. Never design custom cryptography.
- Keep credentials, secrets and sensitive data out of logs. Add no telemetry or unnecessary external communication.
- Never disable Windows protections to work around implementation issues. Never modify or bypass Microsoft licensing mechanisms.
- Before adding or upgrading dependencies, check provenance, license, maintenance and known vulnerabilities. Report unresolved risks.

## Verification

- Add appropriate tests with every behavior change. Use unit tests for logic, integration tests across boundaries and regression tests for fixes.
- Cover errors, timeouts, disconnects and malformed input. Add fuzz targets for parsers and components processing untrusted input.
- Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked` for Rust changes. Run `cargo deny check` when dependencies change. Justify every ignored advisory in `deny.toml`. Use `cargo fmt` to fix formatting.
- Never weaken or remove tests to make a build pass. Report commands, actual results and skipped checks. Never claim an unexecuted test passed.
