# Vendored crates

## tract-linalg 0.21.4

A copy of the crates.io package (sha256 of the `.crate` file:
`b58f074c94c74ea736a75b7ac6f696add05c62fc4745d1c420cf7d4d42eb7b2b`), used through
`[patch.crates-io]` in `../Cargo.toml`. It is not a workspace member, so fmt, clippy and
`--workspace` skip it. Cargo prints compiler warnings for it, which it hides for crates from
crates.io. They come from the original code.

**What was changed:** only the macOS `has_amx()` in `src/arm64.rs`, with its helpers
`amx_from_sysctls()` and `sysctl()`. Upstream always returns `true`. Here it returns `false` if

- the sysctl `hw.optional.arm.FEAT_SME` is 1, or
- `machdep.cpu.brand_string` contains `(Virtual)`.

tract then uses its NEON kernels. Every other Mac, such as M1 to M3, keeps using AMX. The tests
are in `../crates/omnimic-denoise/tests/amx.rs`.

**Why:** Apple replaced AMX with SME. On an M6 the DFN3 denoiser died with SIGILL in
`apple_amx_mmm_f32_32x32`. Later 0.21.x releases (checked: 0.21.5, .7, .10, .13) only exclude
virtual CPUs, and `deep_filter` needs exactly 0.21.4.

**When to remove it:** when `deep_filter` works with a tract release that does not use AMX on
chips with SME. Then delete this directory, the `[patch.crates-io]` entry, the workspace's
`exclude`, the `vendor` lines in `../crates/omnimic/build.rs`, and the test of
`amx_from_sysctls()`. Keep the DFN3 tests, and run them on a Mac with SME.
