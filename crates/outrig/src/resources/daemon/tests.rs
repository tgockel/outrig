//! Test-only bootstrap stalls. No environment-controlled pause exists in a production daemon.
use std::time::Duration;

pub(super) fn bootstrap_budget() -> Option<Duration> {
    std::env::var("OUTRIG_TEST_RESOURCE_BOOT_BUDGET_MS")
        .ok()
        .map(|value| Duration::from_millis(value.parse().unwrap()))
}

pub(super) fn pause_bootstrap(point: &str) {
    if std::env::var("OUTRIG_TEST_RESOURCE_BOOT_POINT")
        .ok()
        .as_deref()
        != Some(point)
    {
        return;
    }
    let root =
        std::path::PathBuf::from(std::env::var_os("OUTRIG_TEST_RESOURCE_BOOT_ROOT").unwrap());
    std::fs::write(root.join("paused"), point).unwrap();
    while !root.join("resume").exists() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(feature = "e2e")]
#[test]
#[ignore = "private bootstrap test helper, launched only through the test wrapper"]
fn bootstrap_helper() {
    let nonce = std::env::var("OUTRIG_TEST_RESOURCE_BOOT_NONCE").expect("bootstrap test wrapper");
    super::run_resource_daemon(&nonce);
}

#[cfg(feature = "e2e")]
pub(in crate::resources) fn launcher(
    root: &std::path::Path,
    point: &str,
    budget_ms: u64,
) -> crate::resources::ResourceLauncher {
    use std::os::unix::fs::PermissionsExt;
    fn quote(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
    let wrapper = root.join("bootstrap-helper");
    let executable = std::env::current_exe().unwrap();
    std::fs::write(&wrapper, format!("#!/bin/sh\nset -eu\n[ \"$1\" = __resource-daemon ]\nexport OUTRIG_TEST_RESOURCE_BOOT_NONCE=\"$2\"\nexport OUTRIG_TEST_RESOURCE_BOOT_ROOT={}\nexport OUTRIG_TEST_RESOURCE_BOOT_POINT={}\nexport OUTRIG_TEST_RESOURCE_BOOT_BUDGET_MS={}\nexec {} --exact resources::daemon::tests::bootstrap_helper --ignored --nocapture --test-threads=1\n", quote(root.to_str().unwrap()), quote(point), budget_ms, quote(executable.to_str().unwrap()))).unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    crate::resources::ResourceLauncher::new(wrapper, "/usr/bin/podman".into()).unwrap()
}
