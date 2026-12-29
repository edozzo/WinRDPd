# Shared development rules

These rules apply equally to Codex, Claude Code, Grok Build, any other agent and human contributors. They are the only source of shared rules. Files for a single tool may add instructions, but must not repeat or contradict these.

## Collaboration

- Before editing, read this file, inspect Git status and diffs, and read the relevant code and documentation.
- Keep changes small, focused and reviewable. Leave out what the task does not ask for. Preserve other contributors' work. Stop and report overlapping edits that cannot be reconciled safely.
- Obtain human approval before changing shared rules, pushing, force pushing, merging or performing destructive operations. The maintainer decides about significant changes of the architecture.
- Verify proposals independently, including those from other agents. Agreement between reviewers is not evidence. Give technical reasons when you disagree.
- Separate facts, hypotheses and design preferences. Report problems, negative results, limitations, assumptions and unvalidated architectural decisions.

## Design

- Consider security from the start: least privilege, defense in depth, secure defaults, and failures that deny access. An unknown state is never proof that something is safe. Identify trust boundaries before adding capabilities.
- Keep the attack surface small. Do not add complexity for a purely hypothetical problem without weighing its risk.
- Keep code simple, readable, explicit and maintainable (KISS). Implement only requested behavior (YAGNI).
- Separate responsibilities. Avoid duplication, premature abstractions and unnecessary dependencies.
- Record the reasons for choices that are not obvious.

### Windows

- Before writing a feature, check whether Windows offers a public, documented and supported API for it. Prefer it where it improves security, integration or maintenance and fits the project's independence. An established open-source library can still be the better choice.
- Respect the local and domain policies of the operating system. Never weaken them for compatibility, and add no fallback that defeats a restriction of the administrator. For example, do not force NTLM, enable disabled TLS versions, ignore certificate errors or change Group Policy.
- When a policy prevents something, fail with an error that tells the administrator what is wrong.
- Valid credentials are not permission to connect. Treat authentication, logon rights and the authorization of WinRDPd as separate questions.
- Windows decides about its own security: authentication of its accounts, password rules, account lockout, local and domain policies, logon rights, and how sessions are locked and unlocked. Follow its decisions, and do not build a second version of these or of any other suitable feature of Windows.
- WinRDPd answers for what it adds: its connections and resources, and the consequences of its own actions, such as a desktop that it opened. When it cannot guarantee its own security conditions, it ends or refuses remote access.

### Independence and licensing

- Do not depend on Remote Desktop Services components. Judge general operating system APIs separately from them.
- Never patch Windows components, change `termsrv.dll`, bypass or disable licensing mechanisms, or redistribute Microsoft components without permission. Do not use private or undocumented APIs without prior review.
- An API that exists does not grant the right to use the resulting feature. Keep technical compatibility and license compliance apart, and distinguish the licenses of the source code, the dependencies and the operating system from redistribution rights, remote access rights and CALs.
- Document legal doubts. Draw no legal conclusions without official sources.

### Privileges and processes

- Code that reads network data must not run with more rights than it needs.
- Every boundary between processes with different rights is a security boundary. Protect and authorize the communication across it. A process with fewer rights must not be able to order arbitrary privileged operations, and its claims need verification.

### Resources

- Everything a client can influence needs a limit: memory, buffers, queues, threads, tasks, connections, handles, clipboard content, message sizes, durations, temporary files, logs and shared security state.
- Provide timeouts, cancellation and deterministic cleanup. No unlimited queue and no endless wait.

### Enterprise use

- Keep in mind Active Directory and standalone computers, Kerberos-only networks, Group Policy, internal certificate authorities, IPv4 and IPv6, Server Core, virtual machines, offline and central installation, central logs, and networks with little Internet access.
- Require no cloud service. Call a configuration supported only after it was tested.

## Code

- Follow idiomatic Rust and the official Rust Style Guide. Write code and technical documentation in English. Use comments to explain decisions and rationale.
- Handle errors explicitly. Avoid `unwrap()` and `expect()` in production code unless a comment proves they cannot fail. Input from outside must never cause a panic, and the service must not panic in operation.
- Prefer safe Rust. Isolate FFI and unavoidable `unsafe` in the smallest scope, document safety invariants and test them.
- Let owners release native resources (RAII), above all Windows handles.
- Keep one consistent scheme for threads, locks and tasks.

## Data and secrets

- Treat all network data as untrusted. Validate inputs, buffer lengths, resource limits and protocol state before allocation or use.
- Use maintained cryptographic libraries. Never design custom cryptography, authentication or similar security components.
- Keep credentials, tokens, keys and sensitive data out of logs, tests and the repository. Keep secrets in memory only as long as needed. Protect certificates and private keys with access rules.
- Add no telemetry or unnecessary external communication.
- Never disable Windows protections to work around implementation issues.

## Dependencies

- Before adding or upgrading a dependency, check that it is needed, its provenance, license, maintenance, known vulnerabilities, transitive dependencies and attack surface, and the alternatives in the project and in Windows. Report unresolved risks.
- Avoid heavy dependencies for small features. Do not replace an established library for a sensitive task with code of your own.
- Judge also how well a dependency can be replaced or maintained without its authors, and how far it ties the project to one supplier.
- Security decisions of WinRDPd stay in its own code. The default of a dependency must never set a security policy unnoticed: choose it explicitly and test it.
- A possible later replacement alone justifies no abstraction and no added complexity.

## Verification

- Add appropriate tests with every behavior change. Use unit tests for logic, integration tests across boundaries and regression tests for fixes.
- Cover errors, timeouts, cancellation, disconnects, concurrency, cleanup, unknown states, missing privileges, resource limits and malformed input. Add fuzz targets for parsers and components processing untrusted input.
- Tests must be repeatable and must not harm the development machine. Keep tests that change the desktop, sessions, services or files of a user apart from unit tests and ignored by default. Run them only with approval, following the [procedure for manual tests](docs/manual-tests.md).
- Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked` for Rust changes. Run `cargo deny check` when dependencies change. Justify every ignored advisory in `deny.toml`. Use `cargo fmt` to fix formatting.
- Never weaken or remove tests, silence warnings or change quality checks to make a build pass. Report commands, actual results and skipped checks. Never claim an unexecuted test passed. A successful build or test alone does not prove that a problem is solved.
