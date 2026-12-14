use serde_json::Value;
#[cfg(unix)]
use std::{ffi::OsString, path::Path};
use std::{fs, path::PathBuf, process::Command};
use xray::{
    diagnostic::{Diagnostic, FileResults, RunResults, Severity},
    fix::Fix,
    runner::build_sarif_json,
};

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("xray-{name}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn skip_process_scenarios_on_cross_runner() -> bool {
    std::env::var_os("XRAY_SKIP_PROCESS_SCENARIOS").is_some()
}

#[cfg(unix)]
fn path_with_first(dir: &Path) -> OsString {
    std::env::join_paths(
        std::iter::once(dir.to_path_buf()).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )),
    )
    .unwrap()
}

#[test]
fn ci_and_release_keep_an_active_apple_silicon_runner() {
    fn apple_silicon_runner(workflow: &str) -> &str {
        let mut runner = None;
        for line in workflow.lines().map(str::trim) {
            if let Some(os) = line.strip_prefix("- os: ") {
                runner = Some(os);
            } else if line == "target: aarch64-apple-darwin" {
                return runner.expect("the Apple Silicon target must declare its runner");
            }
        }
        panic!("missing the Apple Silicon target");
    }

    let ci = include_str!("../.github/workflows/ci.yml");
    let release = include_str!("../.github/workflows/release.yml");
    let runner = apple_silicon_runner(ci);
    assert_eq!(runner, apple_silicon_runner(release));
    assert_ne!(runner, "macos-14", "macOS 14 was retired in November 2026");
    assert!(runner.starts_with("macos-"));
}

#[test]
fn sarif_cli_keeps_advisory_fixes_and_notebook_positions_separate() {
    if skip_process_scenarios_on_cross_runner() {
        return;
    }
    let dir = TestDir::new("sarif-regressions");
    let source = r#"import math
import numpy as np
import pandas as pd
import xarray as xr
label = '🌏'; ds = xr.open_dataset('a.nc')
array = ds.to_array()
many = xr.open_mfdataset('*.nc')
values = np.arange(10)
roots = math.sqrt(values)
matrix = np.matrix([[1, 2]])
frame = pd.DataFrame({'x': [1]})
mapped = frame.applymap(str)
"#;
    fs::write(dir.0.join("climate #1.py"), source).unwrap();
    fs::write(
        dir.0.join("analysis.ipynb"),
        serde_json::json!({ "cells": [{ "cell_type": "code", "source": source }] }).to_string(),
    )
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_xray"))
        .current_dir(&dir.0)
        .args([
            "--no-cache",
            "--format",
            "sarif",
            "--fail-on",
            "never",
            "climate #1.py",
            "analysis.ipynb",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let log: Value = serde_json::from_slice(&output.stdout).unwrap();
    let run = &log["runs"][0];
    assert_eq!(run["columnKind"], "unicodeCodePoints");
    assert!(
        run["originalUriBaseIds"]["SRCROOT"]["uri"]
            .as_str()
            .unwrap()
            .starts_with("file://")
    );
    let rules = run["tool"]["driver"]["rules"].as_array().unwrap();
    assert!(
        rules
            .iter()
            .any(|rule| rule["id"] == "XR001" && rule["helpUri"].is_string())
    );

    let results = run["results"].as_array().unwrap();
    for result in results {
        assert!(result.get("helpUri").is_none());
        assert!(result.get("fixes").is_none(), "unexpected edit in {result}");
    }
    for rule in ["XR001", "XR008", "NP004", "NP006", "NP007"] {
        assert!(
            results.iter().any(|result| {
                result["ruleId"] == rule && result["properties"]["suggestion"].is_string()
            }),
            "expected advisory guidance for {rule}"
        );
    }
    let python_finding = results
        .iter()
        .find(|r| r["ruleId"] == "XR001" && r["properties"]["notebookCell"].is_null())
        .unwrap();
    let location = &python_finding["locations"][0]["physicalLocation"];
    assert_eq!(location["artifactLocation"]["uri"], "climate%20%231.py");
    assert_eq!(location["region"]["startColumn"], 19);
    assert!(python_finding["properties"]["suggestion"].is_string());

    let advisory = results.iter().find(|r| r["ruleId"] == "XR006").unwrap();
    assert!(advisory["properties"]["fixHint"].is_string());

    let notebook_finding = results
        .iter()
        .find(|r| r["ruleId"] == "XR001" && r["properties"]["notebookCell"] == 1)
        .unwrap();
    assert_eq!(notebook_finding["properties"]["notebookLine"], 5);
    assert!(notebook_finding["properties"]["suggestion"].is_string());
    let location = &notebook_finding["locations"][0]["physicalLocation"];
    assert_eq!(location["artifactLocation"]["uri"], "analysis.ipynb");
    assert!(location.get("region").is_none());
}

#[test]
fn sarif_library_emits_explicit_edits_for_python_only() {
    let dir = TestDir::new("sarif-explicit-fix");
    let script = dir.0.join("climate #2.py");
    let source = "label = '🌏'; result = 1\n";
    fs::write(&script, source).unwrap();
    let script = script.to_str().unwrap();
    let position = source.find('1').unwrap();
    let edit = Fix::new(source, position, position + 1, "2", "replace test value");
    let diagnostic =
        Diagnostic::new("XR001", Severity::Warning, script, 1, position + 1, "test").with_fix(edit);
    let results = RunResults {
        files: vec![
            FileResults {
                path: script.into(),
                diagnostics: vec![diagnostic.clone()],
            },
            FileResults {
                path: "analysis.ipynb".into(),
                diagnostics: vec![diagnostic.in_cell("analysis.ipynb", 1)],
            },
        ],
        paths: vec![script.into(), "analysis.ipynb".into()],
    };
    let log: Value = serde_json::from_str(&build_sarif_json(&results).unwrap()).unwrap();
    let run = &log["runs"][0];
    let finding = &run["results"][0];
    let location = &finding["locations"][0]["physicalLocation"];
    let artifact = &location["artifactLocation"];
    let uri = artifact["uri"].as_str().unwrap();
    assert!(
        uri.starts_with("file://") && uri.ends_with("/climate%20%232.py"),
        "{uri}"
    );
    assert!(artifact.get("uriBaseId").is_none());
    assert_eq!(run["columnKind"], "unicodeCodePoints");
    assert_eq!(location["region"]["startColumn"], 23);

    let change = &finding["fixes"][0]["artifactChanges"][0];
    assert_eq!(&change["artifactLocation"], artifact);
    let edit = &change["replacements"][0];
    assert_eq!(edit["insertedContent"]["text"], "2");
    assert_eq!(
        edit["deletedRegion"],
        serde_json::json!({
            "startLine": 1, "startColumn": 23, "endLine": 1, "endColumn": 24,
        })
    );

    let notebook_finding = &run["results"][1];
    assert_eq!(notebook_finding["properties"]["notebookCell"], 1);
    assert!(notebook_finding.get("fixes").is_none());
}

#[cfg(unix)]
#[test]
fn action_uses_default_paths_with_no_config_under_system_bash() {
    use std::os::unix::fs::symlink;

    if skip_process_scenarios_on_cross_runner() {
        return;
    }
    let dir = TestDir::new("action-default-inputs");
    symlink(env!("CARGO_BIN_EXE_xray"), dir.0.join("xray")).unwrap();
    fs::write(
        dir.0.join("analysis.py"),
        "import numpy as np\nx = np.zeros(1)\n",
    )
    .unwrap();
    fs::write(
        dir.0.join("analysis.ipynb"),
        r#"{"cells":[{"cell_type":"code","source":"import numpy as np\nx = np.zeros(1)\n"}]}"#,
    )
    .unwrap();
    let output_file = dir.0.join("outputs");
    let output = Command::new("/bin/bash")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/run-action.sh"
        ))
        .current_dir(&dir.0)
        .env("PATH", path_with_first(&dir.0))
        .env("GITHUB_WORKSPACE", &dir.0)
        .env("GITHUB_OUTPUT", &output_file)
        .env("INPUT_FORMAT", "sarif")
        .env("INPUT_MIN_SEVERITY", "hint")
        .env("INPUT_FAIL_ON", "error")
        .env("INPUT_PATHS", "")
        .env("INPUT_CONFIG", "")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = dir.0.join("xray-results.sarif");
    let log: Value = serde_json::from_slice(&fs::read(&report).unwrap()).unwrap();
    assert_eq!(log["runs"][0]["results"].as_array().unwrap().len(), 2);
    assert_eq!(
        fs::read_to_string(output_file).unwrap(),
        format!("issues-found=2\nsarif-file={}\n", report.display())
    );
}

#[cfg(unix)]
#[test]
fn action_installs_only_under_the_runner_temp_directory() {
    use std::os::unix::fs::PermissionsExt;

    if skip_process_scenarios_on_cross_runner() {
        return;
    }
    let dir = TestDir::new("action-install");
    let fake_curl = dir.0.join("curl");
    fs::write(
        &fake_curl,
        r#"#!/bin/bash
set -eu
if [[ $# == 2 ]]; then
  [[ $2 == https://api.github.com/repos/greensh16/xray-cs/releases/latest ]]
  printf '{"tag_name":"v1.3.1"}\n'
else
  [[ $2 == https://github.com/greensh16/xray-cs/releases/download/v1.3.1/xray-* ]]
  [[ $3 == -o && $4 == "$RUNNER_TEMP"/xray.*/xray ]]
  printf '#!/bin/bash\nprintf "xray smoke test\\n"\n' > "$4"
fi
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_curl, fs::Permissions::from_mode(0o755)).unwrap();
    let runner_temp = dir.0.join("runner temp");
    fs::create_dir(&runner_temp).unwrap();
    let github_path = dir.0.join("github_path");
    let output = Command::new("/bin/bash")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/scripts/install-action.sh"
        ))
        .env("PATH", path_with_first(&dir.0))
        .env("INPUT_XRAY_VERSION", "latest")
        .env("RUNNER_TEMP", &runner_temp)
        .env("GITHUB_PATH", &github_path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let installed = PathBuf::from(fs::read_to_string(github_path).unwrap().trim());
    assert_eq!(installed.parent(), Some(runner_temp.as_path()));
    assert!(installed.join("xray").is_file());
    assert!(String::from_utf8_lossy(&output.stdout).contains("xray smoke test"));
}
