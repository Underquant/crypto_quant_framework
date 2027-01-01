//! Integration tests for the `quant-backtest` binary exit codes and outputs.

use std::path::PathBuf;
use std::process::Command;

fn fixture(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../fixtures/p6")
        .join(relative)
}

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_quant-backtest")
}

#[test]
fn cli_runs_golden_fixture_and_verifies_expected_hash() {
    let dir = tempfile::tempdir().expect("tempdir");
    let output_path = dir.path().join("result.json");
    let output = Command::new(binary())
        .arg("--scenario")
        .arg(fixture("scenario.json"))
        .arg("--events")
        .arg(fixture("events.jsonl"))
        .arg("--output")
        .arg(&output_path)
        .arg("--expect-hash")
        .arg("c6370382d9acc7d3d5ec07cffec6d9b8")
        .output()
        .expect("run binary");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "output file mode must not print JSON"
    );
    let stderr = String::from_utf8(output.stderr).expect("utf8 stderr");
    assert!(
        stderr.contains("c6370382d9acc7d3d5ec07cffec6d9b8"),
        "{stderr}"
    );
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&output_path).expect("read result"))
            .expect("parse result");
    let golden: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fixture("golden_result.json")).expect("read golden"))
            .expect("parse golden");
    assert_eq!(written, golden);
}

#[test]
fn cli_prints_json_to_stdout_when_output_omitted() {
    let output = Command::new(binary())
        .arg("--scenario")
        .arg(fixture("scenario.json"))
        .output()
        .expect("run binary");
    assert!(output.status.success());
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("stdout is JSON");
    assert_eq!(
        value["replay_hash"],
        serde_json::Value::String("c6370382d9acc7d3d5ec07cffec6d9b8".into())
    );
}

#[test]
fn cli_expect_hash_mismatch_exits_nonzero() {
    let output = Command::new(binary())
        .arg("--scenario")
        .arg(fixture("scenario.json"))
        .arg("--expect-hash")
        .arg("00000000000000000000000000000000")
        .output()
        .expect("run binary");
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).expect("utf8 stderr");
    assert!(stderr.contains("replay hash mismatch"), "{stderr}");
    assert!(
        stderr.contains("expected 00000000000000000000000000000000"),
        "{stderr}"
    );
    assert!(
        stderr.contains("c6370382d9acc7d3d5ec07cffec6d9b8"),
        "{stderr}"
    );
}

#[test]
fn cli_bad_inputs_exit_nonzero_with_message() {
    let missing = Command::new(binary())
        .arg("--scenario")
        .arg("/definitely/not/a/scenario.json")
        .output()
        .expect("run binary");
    assert!(!missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("backtest error:"));

    let bad_flag = Command::new(binary())
        .arg("--definitely-not-a-flag")
        .output()
        .expect("run binary");
    assert!(!bad_flag.status.success());
    assert!(String::from_utf8_lossy(&bad_flag.stderr).contains("unknown argument"));
}
