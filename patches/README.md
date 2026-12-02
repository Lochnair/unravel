# Patched dependencies

Copies of crates.io releases, patched in through `[patch.crates-io]` in
`Cargo.toml`. Only the library sources, manifest, readme and licence are kept;
examples, tests, benches and dev-dependencies are dropped.

## rsactor 0.17.0

rsactor uses `AtomicU64`, which doesn't exist on targets without 64-bit
atomics, such as 32-bit MIPS:

- `src/lib.rs`: the actor id counter in `spawn_with_options`.
- `src/dead_letter.rs`: the dead-letter count, with `test-utils`.
- `src/metrics/collector.rs`: the per-actor counters, with `metrics`.

On those targets it now comes from `portable-atomic` with its `fallback`
feature. Targets that have 64-bit atomics keep the standard one and don't
build `portable-atomic`.

To update: copy the new release's `src`, `Cargo.toml` (without the example,
test, bench and dev-dependency sections), `README.md` and `LICENSE-APACHE`
over this one, then reapply the `AtomicU64` imports and the `portable-atomic`
target dependency at the end of `Cargo.toml`.
