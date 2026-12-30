---
type: Runbook
title: Packaging and installation
description: How to build the distributable .tar.gz, what it contains, how it is verified, and how to install it.
tags: [runbook, packaging, deploy]
generated:
  by: process:okf-migrate
  at: 2026-12-29T18:26:00Z
---

# Building the package

```sh
scripts/package.sh
```

This builds the release binary and writes two files:

```
dist/acp-harness-v<version>-<target>.tar.gz
dist/acp-harness-v<version>-<target>.tar.gz.sha256
```

`<target>` is the host triple of the machine that built it, so a package built
on this machine is named
`acp-harness-v0.1.0-x86_64-unknown-linux-gnu.tar.gz`. The binary is built for
the building platform only — there is no cross-compilation; build on the target
platform, on the same libc family.

`scripts/package.sh --no-verify` skips the verification step if you only want
the tarball quickly.

# What is in the package

| File | Purpose |
|---|---|
| `acp-harness` | The release binary (0755) |
| `install.sh` | Installs into a user prefix, see below |
| `config.example.toml` | The commented default configuration |
| `README.md` | The project readme |

The example config is **generated from the binary itself**
(`--init-config` with a redirected `XDG_CONFIG_HOME`), so the package can never
drift from what the shipped version writes. Do not maintain a separate copy.

# What `install.sh` does

```sh
tar -xzf acp-harness-v0.1.0-*.tar.gz
cd acp-harness-v0.1.0-*/
./install.sh                  # installs to ~/.local
./install.sh --prefix /opt/x  # or anywhere else
```

- The binary goes to `<prefix>/bin/acp-harness`.
- `config.example.toml` is copied to
  `$XDG_CONFIG_HOME/acp-harness/config.toml` **only if none exists** — an
  existing configuration is never overwritten.
- It warns when `bwrap` is missing (the console tool refuses to run without it)
  and when `<prefix>/bin` is not on `PATH`.

# Verification

The script verifies its own output before reporting success: it extracts the
tarball to a scratch prefix, runs `install.sh --prefix <scratch>`, then runs the
installed binary's `--version` and `--print-config`. If any step fails the
script fails, so a green run means the tarball is installable, not merely
present. The scratch directories are removed afterwards.

`--print-config` is used rather than `--check` because `--check` needs a live
endpoint; packaging should not depend on one.

# Release checklist

1. Confirm the version in `Cargo.toml` is what you want to ship — the package
   name comes from it.
2. `cargo test` and `cargo test --test acp_integration` must pass.
3. `python3 scripts/acp_smoke.py` against a live endpoint must reach
   `stopReason=end_turn`.
4. `scripts/package.sh`.
5. Publish the `.tar.gz` together with its `.sha256`.

# Related

- [Build and test](/operations/build-and-test.md) — the verification that should precede packaging.
- [Config module](/modules/config.md) — what the example config contains.
