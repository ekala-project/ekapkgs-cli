# Project Structure

```
crates/
  ekapkgs/                   # client binary — nix wrapper + cache push/pull
  ekapkgs-serve/             # server binary — gRPC + HTTP cache server
  ekapkgs-protocol/          # protobuf types + cert verification (no IO)
  ekapkgs-nix/               # nix CLI wrapping utilities
  ekapkgs-ui/                # logging, progress bars
  ekaos-switch/              # in-process switch engine for ekaos toplevels
  ekapkgs-integration-tests/ # integration test suite
proto/
  ekapkgs/v1/                # canonical .proto definitions
nix/                         # flake packaging, dev shell, NixOS module
  tests/                     # VM tests (ekaos-switch)
```

## Workspace Layout

Cargo workspace with 7 crates. All shared settings (edition, version, lints, dependencies) are defined in the root `Cargo.toml`.

- **Edition:** 2024
- **MSRV:** 1.91
- **License:** MPL-2.0
- **Resolver:** 3

## Key Crate Roles

| Crate | Purpose | Has IO? |
|---|---|---|
| `ekapkgs` | Client CLI — wraps nix commands, cache push/pull/auth, system/home management, search | Yes |
| `ekapkgs-serve` | Server — gRPC negotiation, HTTP compat, storage, tokens, GC | Yes |
| `ekapkgs-protocol` | Protobuf types, certificate verification | No |
| `ekapkgs-nix` | Nix command execution, eval, store path ops | Yes |
| `ekapkgs-ui` | Tracing setup, progress bars | No |
| `ekaos-switch` | Switches a running ekaos system to a new toplevel over systemd D-Bus; see [ekaos-switch](ekaos-switch.md) | Yes |
| `ekapkgs-integration-tests` | End-to-end tests spawning real server processes | Yes |
