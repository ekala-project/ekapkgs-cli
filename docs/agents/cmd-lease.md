# Command: `ekapkgs lease`

Lends a machine's Nix builder to another machine for a fixed time. Neither
side needs SSH, open ports or a shared account. Code:
`crates/ekapkgs/src/commands/lease/`. User docs: the "Build leases" section
of the README.

- `lease grant` (lender): prints a one-time ticket and serves the lease
  until it expires or Ctrl-C.
- `lease connect` (borrower): redeems the ticket and exposes the lender to
  the local Nix as a `unix://` builder.

## Modules

| File | Role |
|---|---|
| `mod.rs` | CLI dispatch, `Relays` (default / disabled / custom), `bind_endpoint`, `wait_for_address`, `parse_duration`, and the end-to-end tests |
| `ticket.rs` | `Ticket`: encoding, decoding, and the Nix machines line (`builders_line`) |
| `wire.rs` | The lease protocol on top of iroh: ALPN, the redemption handshake, status codes, `splice` |
| `grant.rs` | The lender: `Lease` (admission state), `serve`, one `nix daemon` per session, preflight |
| `connect.rs` | The borrower: reading the ticket, the local Unix socket, `proxy`, `run_with_lease` |

## How it fits together

```
nix (borrower) ──unix socket──▶ lease connect ══iroh/QUIC══▶ lease grant ──stdio──▶ nix daemon --stdio
                                 one bi-stream per socket connection    one daemon per stream
```

- **Transport:** iroh (`presets::Minimal`). Endpoints never publish to a
  discovery service: the lender's `EndpointAddr` (public key, relay URLs,
  direct addresses) travels in the ticket. The borrower uses the relays
  listed in the ticket unless it passes `--relay`/`--no-relay`. A ticket
  without relays means direct addresses only.
- **Ticket:** `ekalease1` followed by base64url (no padding) of JSON
  `{addr, secret, expires_at, systems, features, jobs}`. The digit in the
  prefix is the format version: bump it if the JSON changes incompatibly.
  The secret is 32 random bytes from `getrandom`.
- **Handshake (`wire.rs`):** ALPN `ekapkgs/lease/1`. The first
  bidirectional stream is the control stream. The borrower sends
  `EKLEASE1` plus the 32-byte secret. The lender replies with 9 bytes: a
  status byte (`Ok`, `BadSecret`, `AlreadyRedeemed`, `Expired`) and the
  expiry as little-endian u64 Unix seconds. Each side waits at most 15 s.
  On refusal the lender closes the connection with code 403.
- **Sessions:** every bidirectional stream after the control stream is one
  Nix worker-protocol session, copied byte for byte. `splice` finishes the
  QUIC stream when the local side reaches EOF, and shuts down and drops
  the local writer when the peer finishes. Dropping the child's stdin is
  what ends the daemon session.

## Security model

These are invariants. Keep them when you change the code.

- **The borrower is an untrusted Nix client.** Each session runs
  `nix daemon --stdio --force-untrusted --process-ops`
  (`SessionCommand::nix_daemon`), with the experimental features
  `daemon-trust-override` and `mounted-ssh-store` turned on for that
  command only. `--process-ops` is required: without it, some Nix
  versions (e.g. Determinate Nix 3.21) pass a stdio session on to the
  system daemon unchanged, and the borrower is then trusted as much as the
  lending user. `preflight` runs the daemon with stdin at EOF and refuses
  to lend if stderr mentions any of those flags or features, which
  happens when Nix doesn't support them.
- **Redemption happens once, and binds the lease to one iroh endpoint.**
  `Lease::admit` compares the secret in constant time (`subtle`). The
  first good redemption records the borrower's `EndpointId`. After that,
  the same endpoint may reconnect (e.g. after a network change), and any
  other endpoint gets `AlreadyRedeemed`. A wrong secret doesn't use up the
  lease. A new `connect` run binds a new endpoint, so reusing a ticket is
  refused.
- **The lease ends at its deadline.** `serve` stops at `deadline`, Ctrl-C,
  or when the endpoint closes. It then shuts down every connection task,
  and `kill_on_drop` kills the daemons. On the borrower, a command still
  running at expiry fails with "the lease expired before ... finished".
- **The local socket is private.** The default path is
  `$XDG_RUNTIME_DIR/ekapkgs/lease-<lender-short-id>.sock`. The directory
  is 0700 and the socket 0600, so only the user and root (the Nix daemon)
  can connect. `bind_socket` replaces a stale socket but refuses one that
  is still in use.
- **What the borrower can still do:** read any path in the lender's store
  while the lease lasts. Both the user docs and the `grant` warning say
  so. Don't remove that warning.

## Concurrency and limits

- The lender caps concurrent sessions at `jobs * 2 + 2`
  (`Lease::sessions`, a semaphore), leaving room for the queries Nix makes
  besides builds. When it's full, new streams wait for a free slot.
- Default `jobs`: the lender's `max-jobs` (`auto` means one per CPU).
  Default systems: `system` plus `extra-platforms`. Default features:
  `system-features`. All are read with `nix config show`.
- `builders_line` produces the machines format: `unix://SOCKET SYSTEMS -
  JOBS 1 FEATURES -`, with `-` for an empty list.

## Borrower behaviour

- The ticket comes from the argument, or from stdin when it's omitted or
  `-` (with a prompt on a TTY). Stdin keeps it out of `ps` and the shell
  history.
- With a command after `--`, `connect` appends
  `builders = ...` and `builders-use-substitutes = true` to `NIX_CONFIG`
  for the child, proxies until the child exits, then exits with the
  child's status.
- Without a command, it prints `--builders '...'` and proxies until
  Ctrl-C or expiry.
- It warns, but doesn't fail, when `nix store info --json` reports
  `trusted: false`, because the daemon ignores `builders` from untrusted
  users.

## Testing

`cargo test -p ekapkgs lease`. The tests in `mod.rs` run a real lender and
borrower over iroh with relays disabled, using `cat` as the session
program, so every stream echoes. They cover single redemption,
concurrent sessions, reconnecting from the same endpoint, refusing
another endpoint, refusing a wrong secret, and cutting off sessions at the
deadline. `ticket.rs` and `connect.rs` cover ticket encoding, the machines
line and choosing relays. Nothing tests a real `nix daemon` session; try a
build over a lease by hand after changing `SessionCommand`, `splice` or the
preflight.
