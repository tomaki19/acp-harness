---
type: Runbook
title: Packaging and installation
description: How to build the distributable .tar.gz, what it contains, how it is verified, and how to install it.
tags: [runbook, packaging, deploy]
generated:
  by: claude-code/opus-5.6
  at: 2026-12-31T09:57:00Z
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
`acp-harness-v0.2.0-x86_64-unknown-linux-gnu.tar.gz`. The binary is built for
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
tar -xzf acp-harness-v0.2.0-*.tar.gz
cd acp-harness-v0.2.0-*/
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
installed binary's `--version` and `--print-config`, with a scratch
`XDG_CONFIG_HOME` so your own configuration is neither read nor written. If any step fails the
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

# Releasing through GitHub Actions

`.github/workflows/release.yml` does all of this on push. On `main` and on
pull requests it runs the tests and packages the tarball (uploaded as a
workflow artifact); on a `v*` tag it additionally publishes a GitHub release
with the `.tar.gz` and its `.sha256` as assets. The workflow installs
bubblewrap first, because the sandbox tests run bwrap for real and the
packaging verification runs the installed binary. Ubuntu's AppArmor blocks
unprivileged user namespaces, so a step allows them and then checks `bwrap`; this
step has not yet run on a real runner.

So the release checklist reduces to:

1. Confirm the version in `Cargo.toml` is what you want to ship — the package
   name comes from it, and the tag should match it (`v0.2.0` for version
   `0.2.0`).
2. Push a `v*` tag: `git tag v0.2.0 && git push origin v0.2.0`.
3. The release appears with the tarball and its checksum as assets.

The workflow reuses `scripts/package.sh` rather than duplicating its staging
and verification steps, so a green run means the same thing it means locally:
the tarball is installable, not merely present. The binary is built for the
runner's host triple (`x86_64-unknown-linux-gnu`); there is no
cross-compilation, so another architecture means another runner in the
workflow's matrix, not a `--target` flag.

The release job tolerates re-runs. `gh release create` with assets is not
atomic: it creates a draft, uploads, then publishes. A run cancelled in that
window leaves a draft behind, so a re-run uploads to the existing release
with `--clobber` and publishes it with `--draft=false` instead of failing.
The job has no checkout step, so `GH_REPO` points `gh` at the repository of
the run; without it `gh` cannot resolve a repository from a git remote.

# Related

- [Build and test](/operations/build-and-test.md) — the verification that should precede packaging.
- [Config module](/modules/config.md) — what the example config contains.
