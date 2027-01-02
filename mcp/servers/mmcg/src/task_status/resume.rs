use super::{task_state_revision, TaskInfo, TaskPhase, TaskState, STATUS_FRESHNESS_TIMEOUT};
use crate::bounded_fs::RootCapability;
use crate::verification_receipts::{self, CheckEvidenceStatus};
use std::path::Path;
use std::time::Instant;

pub(super) fn checkpoint(root: &Path, task: &TaskInfo, body: &str) -> Option<String> {
    let state = task.state.as_ref()?;
    if task.phase == TaskPhase::Held || task.phase == TaskPhase::Ready {
        return None;
    }
    let spec = crate::spec::parse_str(task.spec_path.to_str()?, body);
    if !verification_receipts::has_observed(&spec) {
        return None;
    }
    let mut text = inspect(root, task, state, &spec, body)
        .unwrap_or_else(|_| "Verification unavailable\n".into());
    text.push_str("Push, merge and CI unknown. Confirm externally before repeating a write. No release authorization.");
    Some(text)
}

fn inspect(
    repository: &Path,
    task: &TaskInfo,
    scanned: &TaskState,
    spec: &crate::spec::ParsedSpec,
    body: &str,
) -> Result<String, String> {
    let deadline = Instant::now() + STATUS_FRESHNESS_TIMEOUT.min(crate::git::git_timeout());
    let root = RootCapability::open(repository).map_err(|e| e.to_string())?;
    let state = crate::task_review::state(&root, &task.spec_path)?;
    if state.status != scanned.status
        || state.invocation_required != scanned.invocation_required
        || state.history_snapshot_sha256 != scanned.history_snapshot_sha256
        || state.spec_hash != crate::hex::sha256(body)
    {
        return Err("resume_task_changed".into());
    }
    crate::acceptance::validate(spec)?;
    let head = || {
        crate::git::resolve_head_controlled(root.canonical_root(), Some(deadline), None)
            .map_err(|e| e.to_string())
    };
    let local_head = head()?;
    let mut lines = format!(
        "Baseline {} | iteration {} | local HEAD {local_head}\n",
        state.baseline_ref, state.iteration
    );
    if state.status == "learned" {
        if task.phase != TaskPhase::Complete {
            return Err("resume_review_unresolved".into());
        }
        let (snapshot, ids) =
            crate::task_review::accepted_history(&root, &task.spec_path, &state, spec, deadline)?;
        lines.push_str(&format!(
            "Historical snapshot {snapshot} (current inputs unchecked)\n"
        ));
        for id in ids {
            lines.push_str(&format!("{id} historical verification/{id}.json\n"));
        }
    } else {
        let (checks, snapshot) = verification_receipts::inspect_resume(
            spec,
            repository,
            &crate::task_review::binding(&state)?,
            deadline,
        )?;
        if checks
            .iter()
            .any(|check| check.status == CheckEvidenceStatus::Current)
        {
            let snapshot = snapshot.ok_or("resume_snapshot_unavailable")?;
            lines.push_str(&format!("Current snapshot {snapshot}\n"));
        }
        for check in checks {
            let id = check.id;
            let status = match check.status {
                CheckEvidenceStatus::Current => "current",
                CheckEvidenceStatus::Failed => "recorded-failure",
                CheckEvidenceStatus::Pending => "pending",
                CheckEvidenceStatus::Missing => "missing",
                CheckEvidenceStatus::Stale => "stale",
                CheckEvidenceStatus::Unavailable => "unavailable",
            };
            lines.push_str(&format!("{id} {status} verification/{id}.json\n"));
        }
    }
    let latest = crate::task_review::state(&root, &task.spec_path)?;
    if task_state_revision(&state) != task_state_revision(&latest) || local_head != head()? {
        return Err("resume_task_changed".into());
    }
    root.verify().map_err(|e| e.to_string())?;
    Ok(lines)
}
