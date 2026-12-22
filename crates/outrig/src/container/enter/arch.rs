// Architecture names shared by the launcher and host-side image diagnostics.
// Compare against the build target, not the machine running podman: both the
// embedded launcher and Python are built for this target, including cross builds.

pub(crate) const TARGET_ARCH: &str = std::env::consts::ARCH;

/// OCI uses Go's names; ELF diagnostics use Rust's. Unknown names remain data.
fn normalized(arch: &str) -> &str {
    match arch {
        "amd64" => "x86_64",
        "arm64" => "aarch64",
        other => other,
    }
}

/// Missing image metadata is not evidence of a mismatch.
pub(crate) fn mismatches_target(arch: &str) -> bool {
    !arch.is_empty() && normalized(arch) != TARGET_ARCH
}

/// A legible name even for a machine this build does not support.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn elf_machine_name(machine: u16) -> String {
    match machine {
        62 => "x86_64".to_string(),
        183 => "aarch64".to_string(),
        other => format!("unknown ELF machine {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oci_aliases_match_elf_names() {
        assert_eq!(normalized("amd64"), elf_machine_name(62));
        assert_eq!(normalized("arm64"), elf_machine_name(183));
        for (oci, rust) in [("amd64", "x86_64"), ("arm64", "aarch64")] {
            assert_eq!(mismatches_target(oci), rust != TARGET_ARCH);
        }
    }

    #[test]
    fn native_and_missing_metadata_are_quiet_but_unknown_machines_are_not() {
        assert!(!mismatches_target(TARGET_ARCH));
        assert!(!mismatches_target(""));
        let unknown = elf_machine_name(65535);
        assert_eq!(unknown, "unknown ELF machine 65535");
        assert!(mismatches_target(&unknown));
        assert!(mismatches_target("riscv64"));
    }
}
