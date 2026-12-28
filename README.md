# WinRDPd

WinRDPd is a proposed open-source native Windows RDP server in Rust. It must work without Microsoft Remote Desktop Services (RDS), TermService or their licensing services. The first goal is a shadow server built on IronRDP.

**Early version, for a lab only.** `winrdpd serve` shares the desktop of the user who runs it with one client. **Whoever logs in with the password it prints can use the keyboard and mouse at once.** `winrdpd install` sets up a service that also shows the login screen and follows the console from one user to the next. [ADR 0001](docs/adr/0001-view-only-shadow-server.md) describes the project and its decisions, and [ADR 0002](docs/adr/0002-viewer-control.md) the control, and [ADR 0003](docs/adr/0003-console-service.md) the service. Independent interactive Windows sessions remain an open research question.

## Build locally

Use Windows Server 2022 x64, stable Rust 1.94 or later with the MSVC target, Visual Studio C++ Build Tools and a Windows SDK.

```powershell
cargo build --locked
cargo test --locked
```

The first build downloads and compiles the dependencies.

## Share this desktop

```powershell
cargo run --locked --release -- serve
```

This listens on **every IPv4 interface**, port 3390, and prints a disposable login. A window shows who is connected and lets you stop. Run it without administrator rights unless the client needs them. Closing it stops the server. Windows Firewall may block other computers until you add a rule.

## Install the service

**Only for a test machine in a network you trust.** There are no supported releases, and the [security policy](SECURITY.md) advises against any other use.

Log in from any RDP client with a Windows account that is an administrator or a member of Remote Desktop Users. The service brings that user to the console: it reconnects to the existing session, unlocks it, or logs the user in. Whoever used the console before keeps the session, with all programs, in the background. Whoever sits at the console **gets no sign that a client is connected**.

```powershell
# As administrator. The same command updates an installed version and keeps its certificate.
# It also sets the mode again: add without-nla each time you want it.
cargo run --locked --release -- install

# Removes the service and its whole directory.
cargo run --locked --release -- uninstall
```

**`C:\Program Files\WinRDPd` is reserved for the program.** It holds the program, the certificate with its key, and the log. `uninstall` deletes all of it, **also files that you put there yourself**. Keep nothing of your own in it, and do not replace it with a link to another directory.

The installer needs `winrdpd.exe` and `winrdpd_login.dll` in the same directory. Windows loads the library into the login screen. The installer adds no firewall rule, but prints the command for one. Unlocking, logging in and Ctrl+Alt+Del need the Windows policy `SoftwareSASGeneration` for services. Many clients send it with Ctrl+Alt+End.

Through the service, the clipboard works in both directions for text, images, HTML, rich text and files. The client hears what the session plays, if the computer has an output device and the Windows Audio service runs. The console changes to the largest resolution that fits the client window, or to the smallest one if none fits, until the client leaves. Several monitors appear as one picture and keep their resolution. If that picture would have more than 33,177,600 pixels (7680 × 4320) or a side above 65,535, the client sees only the primary monitor. That could only be tested in parts, because the test machine has one monitor.

`install without-nla` is for clients that cannot use NLA. They then get a login form of WinRDPd over TLS. **Everybody who can reach the port sees that form**, and can hold the only connection for two and a half minutes.

Five failed logins within ten minutes block an address for ten minutes, and longer when it goes on. `winrdpd unblock` lifts all blocks (as administrator). An account that Windows denies the logon through Remote Desktop Services is refused. A client that takes no data for 30 seconds is disconnected.

The certificate is self-signed, so a client warns at the first connection. **Compare its thumbprint** before you accept it. **If it differs, stop and enter no password**: you may be talking to another computer. This prints it on the server, as administrator: `certutil -hashfile "C:\Program Files\WinRDPd\private\certificate.der" SHA1` Tested so far with an IronRDP client. mstsc and FreeRDP were not tried with the service.

Logins, blocks and failed locks appear in the Windows Application log. The detailed log is `private\log.txt` in the installation directory, readable only by administrators.

Stopping the service can take up to 80 seconds, because it first locks a desktop that a login opened. Usually it takes less than one.

The next command runs invasive tests. **Use a virtual machine and an account that serve no other purpose.** They change the console session, close programs of that user without saving, and have hung the test machine several times. Read the [procedure](docs/manual-tests.md) first.

```powershell
# Checks the installed service with a test account.
$env:WINRDPD_USER = "..."; $env:WINRDPD_PASSWORD = "..."
cargo test --locked --test service -- --ignored --test-threads=1 --skip login_form
```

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
# Sends mutated client data to an in-memory server. The other targets are post_auth and ipc.
.\fuzz\run.ps1 pre_auth -Seconds 60
```

See the [decisions](docs/adr/0001-view-only-shadow-server.md), [technical assessment](docs/README.md), [roadmap](docs/roadmap.md), [remediation plan](docs/remediation.md), [compatibility](docs/compatibility.md), [accounts and policies](docs/windows-accounts.md), [architecture review](ARCHITECTURE-REVIEW.md), [threat model](docs/threat-model.md), [contribution guide](CONTRIBUTING.md) and [security policy](SECURITY.md).

## Acknowledgements

WinRDPd is built on top of [IronRDP](https://github.com/Devolutions/IronRDP), an open-source implementation of the Remote Desktop Protocol in Rust, developed and maintained by Devolutions and its contributors. We gratefully acknowledge their work and contribution to the open-source RDP ecosystem.

## License

Licensed under either the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in this project, as defined in the Apache-2.0 license, is dual licensed as above, without additional terms or conditions.
