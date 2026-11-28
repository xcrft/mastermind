//! Explicit foreground verification execution. Read-only commands never call this.

use std::path::{Path, PathBuf};

pub fn dispatch(
    spec: &Path,
    root: PathBuf,
    id: &str,
    json: bool,
) -> Result<bool, Box<dyn std::error::Error>> {
    let (root, spec) = super::task_paths(spec, root)?;
    let (receipt, fixed) = mmcg::verification_receipts::run_observing_fix(&spec, &root, id)?;
    if let Some((fixed, receipt_path)) = fixed {
        // The receipt is already published, so a lessons failure must not
        // change the verification outcome. It is reported and left alone.
        if let Err(error) =
            mmcg::lessons::append_check_fixed_candidate(&root, &spec, &receipt_path, &fixed)
        {
            eprintln!("warning: lesson candidate not recorded: {error}");
        }
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&receipt)?);
    } else {
        println!(
            "Verification {}: {:?} (exit {:?}, {} ms). Local runner record; not independent attestation.",
            receipt.check_id, receipt.status, receipt.exit_code, receipt.duration_ms
        );
    }
    Ok(receipt.passed())
}
