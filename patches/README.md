# Patched dependencies

Copies of crates.io releases, patched in through `[patch.crates-io]` in
`Cargo.toml`. Only the library sources and manifest are kept; examples, tests,
benches and dev-dependencies are dropped.

## ractor 0.16.6

`src/actor/actor_id.rs` allocates actor ids from a static `AtomicU64`, which
doesn't exist on targets without 64-bit atomics, such as 32-bit MIPS. There
it now comes from `portable-atomic` with its `fallback` feature. Targets that
have 64-bit atomics keep the standard one and don't build `portable-atomic`.

To update: copy the new release's `src`, `Cargo.toml` (without the example,
test, bench and dev-dependency sections) and `README.md` over this one, then
reapply the `AtomicU64` import and the `portable-atomic` target dependency at
the end of `Cargo.toml`.
