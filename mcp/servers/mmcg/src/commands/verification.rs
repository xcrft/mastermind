//! Explicit foreground verification execution. Read-only commands never call this.

use std::path::{Path, PathBuf};

pub fn dispatch(
    spec: &Path,
    root: PathBuf,
    id: &str,
    failure_log: bool,
    json: bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    let (root, spec) = super::task_paths(spec, root)?;
    let (receipt, warning) =
        mmcg::verification_receipts::run_recording_fix_with_log(&spec, &root, id, failure_log)?;
    if let Some(error) = warning {
        eprintln!("warning: lesson candidate not recorded: {error}");
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&receipt)?);
    } else {
        println!(
            "Verification {}: {:?} (exit {:?}, {} ms). Local runner record; not independent attestation.",
            receipt.check_id, receipt.status, receipt.exit_code, receipt.duration_ms
        );
        if let Some(reason) = &receipt.reason {
            println!("{reason}");
        }
    }
    Ok(receipt.passed())
}
