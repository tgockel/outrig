//! Offline tests of GitHub's credential boundary and startup failure.

use std::process::Command;

use super::payload;
use super::testing::python;

#[test]
fn github_glue_offline() {
    let package = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(payload::package_dir())
        .unwrap();
    let output = Command::new(python())
        .args(["-I", "-c"])
        .arg(format!(
            "import sys; sys.path.insert(0, {package:?}); {}",
            include_str!("github_test.py")
        ))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn github_without_credentials_fails_before_ready() {
    use super::relay::rpyc_dir;
    use super::supervisor::{self, Factory, Spec};
    use serde_json::json;
    use std::ffi::OsString;

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let env = vec![(OsString::from("PATH"), OsString::from(""))];
    let error = runtime
        .block_on(supervisor::start(Spec {
            python: python(),
            rpyc_dir: rpyc_dir(),
            paths: vec![],
            bindings: vec![Factory {
                name: "github".into(),
                factory: "outrig.plugins.github:make".into(),
                args: json!([]),
                kwargs: json!({}),
                serialize: false,
            }],
            cwd: None,
            env: Some(&env),
            probe: None,
        }))
        .expect_err("no object is served without credentials")
        .to_string();
    for text in ["github", "GH_TOKEN", "GITHUB_TOKEN", "gh auth login"] {
        assert!(error.contains(text), "{error}");
    }
}
