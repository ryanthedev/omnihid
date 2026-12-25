//! The patch in `vendor/tract-linalg`: DFN3 must use AMX only on Macs that have it.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]
use std::process::Command;
use tract_data::prelude::DatumType;
use tract_linalg::arm64::{amx_from_sysctls, has_amx};

#[test]
fn amx_only_without_sme_and_on_real_hardware() {
    for (feat_sme, brand, amx) in [
        // M1 to M3: the sysctl is 0, or missing on an older macOS.
        (Some(0), Some("Apple M2 Max"), true),
        (None, Some("Apple M2 Max"), true),
        (Some(1), Some("Apple M6"), false),
        (Some(1), None, false),
        (Some(0), Some("Apple M2 (Virtual)"), false),
        (None, Some("Apple M2 (Virtual)"), false),
        (Some(1), Some("Apple M6 (Virtual)"), false),
        (Some(0), None, true),
        (None, None, true),
    ] {
        assert_eq!(
            amx_from_sysctls(feat_sme, brand),
            amx,
            "{feat_sme:?} {brand:?}"
        );
    }
}

/// What the `sysctl` tool prints, or `None` if there is no such value.
fn sysctl(name: &str) -> Option<String> {
    let output = Command::new("/usr/sbin/sysctl")
        .args(["-n", name])
        .output()
        .unwrap();
    let value = String::from_utf8(output.stdout).unwrap().trim().to_owned();
    (output.status.success() && !value.is_empty()).then_some(value)
}

#[test]
fn this_mac_gets_the_matching_kernels() {
    let feat_sme = sysctl("hw.optional.arm.FEAT_SME").map(|value| value.parse().unwrap());
    let brand = sysctl("machdep.cpu.brand_string");
    let amx = amx_from_sysctls(feat_sme, brand.as_deref());
    assert_eq!(has_amx(), amx);

    let ops = tract_linalg::ops();
    let f32 = DatumType::F32;
    let matrix = ops.mmm(f32, f32, f32, None, None, None).unwrap();
    let vector = ops.mmm(f32, f32, f32, None, None, Some(1)).unwrap();
    let family = if amx { "apple_amx_" } else { "arm64simd_" };
    for kernel in [matrix.kernel_name(), vector.kernel_name()] {
        assert!(kernel.starts_with(family), "{kernel}");
    }
}
