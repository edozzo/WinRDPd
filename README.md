# WinRDPd

WinRDPd is a proposed open-source native Windows RDP server in Rust. It must work without Microsoft Remote Desktop Services (RDS), TermService or their licensing services. The first goal is a view-only shadow server built on IronRDP.

**Bootstrap only.** The binary prints its version and exits. It opens no listener and installs no service. Working code lives in `examples/` as experiments. Independent interactive Windows sessions remain an open research question.

## Build locally

Use Windows Server 2022 x64, stable Rust with the MSVC target and Rust 2024 support, Visual Studio C++ Build Tools and a Windows SDK.

```powershell
cargo build --locked
cargo test --locked
```

The first test build downloads and compiles the experiments' dependencies.

## Run the experiments

```powershell
# Checks that DXGI can capture this desktop. Prints metadata only.
cargo run --locked --example dxgi_probe

# Reports how capture reacts while you lock, unlock or change the display mode.
cargo run --locked --example dxgi_probe -- --watch 60

# Serves a synthetic pattern on 127.0.0.1:3390 and prints a disposable login.
cargo run --locked --example synthetic_server

# The same, but admits only the Windows account that runs it.
cargo run --locked --example synthetic_server -- --windows-account
```

## Fuzz the connection sequence

This needs a nightly toolchain and the AddressSanitizer runtime of Visual Studio. The first build takes several minutes.

```powershell
# Sends mutated client data to an in-memory server. The other target is post_auth.
.\fuzz\run.ps1 pre_auth -Seconds 60
```

See the [technical assessment](docs/README.md), [roadmap](docs/roadmap.md), [threat model](docs/threat-model.md), [contribution guide](CONTRIBUTING.md) and [security policy](SECURITY.md).

## License

Licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in this project, as defined in the Apache-2.0 license, is dual licensed as above, without additional terms or conditions.
