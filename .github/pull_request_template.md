## What and why

<!-- What does this change, and why? Link the issue it fixes ("Fixes #123"). -->

## How it was tested

<!-- Commands you ran, platforms, Mumble version; P2P and/or SFU mode. -->

## Checklist

- [ ] `cargo fmt --all -- --check` passes
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` passes (or the core-crate subset if you cannot build `mvid-app`)
- [ ] Tests added or updated, and `cargo test` passes for the crates I touched
- [ ] `scripts/check-deploy-config.sh` passes (if `mvid-bridge` config or `deploy/` changed)
- [ ] Docs updated (`README.md`, `docs/`) if behaviour, configuration or the protocol changed
- [ ] Protocol / IPC changes are backwards compatible, or `IPC_VERSION` / the signal version was bumped and documented in `docs/PROTOCOL.md`
- [ ] New dependencies have licenses allowed by `deny.toml`; LiveKit crates stay pinned exactly
