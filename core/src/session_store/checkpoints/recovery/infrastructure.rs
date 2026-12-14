//! Recover older runners' lossy diagnostics only with matching attempt evidence.
//! Logs permit a guarded retry, never acceptance or publication.
use crate::coordinator::model::Task;
use serde_json::Value;
use std::path::Path;

fn eligible(task: &Task) -> bool {
    task.state == "blocked"
        && task.blocked_on_external.is_none()
        && !task.is_human_approval_gate()
        && task.task_runtime.pid.is_none()
}

fn during_attempt(task: &Task, stamp: &str) -> bool {
    let parse = |s: &str| chrono::DateTime::parse_from_rfc3339(s).ok();
    parse(stamp).is_some_and(|at| {
        task.task_runtime
            .started_at
            .as_deref()
            .and_then(parse)
            .is_some_and(|start| start <= at)
            && task
                .state_changed_at
                .as_deref()
                .and_then(parse)
                .is_some_and(|end| at <= end + chrono::Duration::seconds(1))
    })
}

pub fn authority_timeout(root: &Path, task: &Task) -> bool {
    let rt = &task.task_runtime;
    if !eligible(task) || rt.last_error_code.as_deref() != Some("E903") {
        return false;
    }
    if rt
        .last_error_message
        .as_deref()
        .is_some_and(|s| s.contains("MACC_SESSION_AUTHORITY_BUSY"))
    {
        return true;
    }
    if rt.last_error_origin.as_deref() != Some("precondition")
        || !rt
            .result_explanation
            .as_deref()
            .is_some_and(|s| s.starts_with("(no explanation provided:"))
    {
        return false;
    }
    let Some(worker) = rt
        .last_worktree_path
        .as_deref()
        .and_then(|p| Path::new(p).file_name()?.to_str())
    else {
        return false;
    };
    if !worker.starts_with("worker-") || task.id.contains(['/', '\\']) {
        return false;
    }
    let path = root
        .join(".macc/log/performer")
        .join(format!("{worker}--{}.md", task.id));
    let Ok(log) = std::fs::read_to_string(path) else {
        return false;
    };
    let Some((_, session)) = log.rsplit_once("## Performer session") else {
        return false;
    };
    const PREFIX: &str = "MACC_TASK_PRECONDITION: Validated task checkpoint required: ";
    const TIMEOUT: &str =
        "tool-sessions.json.lock during acquire session store authority lock: timed out";
    session
        .lines()
        .filter_map(|line| line.strip_prefix(PREFIX))
        .any(|detail| {
            detail.contains(TIMEOUT)
                && detail
                    .split_whitespace()
                    .next()
                    .is_some_and(|at| during_attempt(task, at))
        })
}

pub fn merge_checkpoint_failure(root: &Path, task: &Task) -> bool {
    let rt = &task.task_runtime;
    if !eligible(task)
        || !task.has_worktree_attached()
        || rt.current_phase.as_deref() != Some("fix")
        || rt.last_error_code.as_deref() != Some("E901")
    {
        return false;
    }
    let Some(message) = rt.last_error_message.as_deref() else {
        return false;
    };
    if message.contains("Checkpoint finalization failed:")
        && message.contains("Incomplete Git operation MERGE_HEAD")
    {
        return true;
    }
    if !message.contains("phase 'fix' failed") {
        return false;
    }
    let Some(run) = rt.run_id.as_deref() else {
        return false;
    };
    if task.id.contains(['/', '\\'])
        || matches!(task.id.as_str(), "." | "..")
        || run.contains(['/', '\\'])
    {
        return false;
    }
    let dir = root.join(".macc/log/performer").join(&task.id);
    let Ok(events) = std::fs::read_to_string(dir.join(format!("{run}.events.jsonl"))) else {
        return false;
    };
    let Some(event) = events
        .lines()
        .rev()
        .filter_map(|s| serde_json::from_str::<Value>(s).ok())
        .find(|e| {
            e["event_type"] == "phase_output_recorded"
                && e["phase"] == "fix"
                && e["task_id"] == task.id
                && e["run_id"] == run
        })
    else {
        return false;
    };
    let Ok(record) = serde_json::from_str::<Value>(event["message"].as_str().unwrap_or_default())
    else {
        return false;
    };
    let path = Path::new(record["evidence"].as_str().unwrap_or_default());
    if path.parent() != Some(dir.join("phases").as_path()) {
        return false;
    }
    let Ok(outcome) = std::fs::read(path.join("outcome.json")) else {
        return false;
    };
    let Ok(outcome) = serde_json::from_slice::<Value>(&outcome) else {
        return false;
    };
    let Ok(stderr) = std::fs::read_to_string(path.join("stderr.log")) else {
        return false;
    };
    outcome["task"] == task.id
        && outcome["phase"] == "fix"
        && outcome["attempt"] == record["attempt"]
        && outcome["process_success"] == false
        && during_attempt(task, outcome["recorded_at"].as_str().unwrap_or_default())
        && outcome["artifacts"]["stderr.log"]["digest"]
            == crate::coordinator::decisions::evidence_digest(stderr.as_bytes())
        && stderr.contains(
            "MACC_RUNNER_ERROR: E901\nMACC_TASK_RESULT_EXP: Checkpoint finalization failed:",
        )
        && stderr.contains("Incomplete Git operation MERGE_HEAD")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_lock_requires_the_correct_worker_and_attempt() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join(".macc/log/performer");
        std::fs::create_dir_all(&dir).unwrap();
        let mut task:Task=serde_json::from_value(json!({"id":"A","state":"blocked","state_changed_at":"2026-12-14T15:40:30Z",
            "task_runtime":{"last_error_code":"E903","last_error_origin":"precondition","started_at":"2026-12-14T15:40:08Z","last_worktree_path":"worker-03","result_explanation":"(no explanation provided: missing)"}})).unwrap();
        std::fs::write(dir.join("worker-03--A.md"),"## Performer session\nMACC_TASK_PRECONDITION: Validated task checkpoint required: 2026-12-14T15:40:29Z ERROR tool-sessions.json.lock during acquire session store authority lock: timed out").unwrap();
        assert!(authority_timeout(root, &task));
        task.task_runtime.started_at = Some("2026-12-14T15:40:30Z".into());
        assert!(!authority_timeout(root, &task));
    }

    #[test]
    fn legacy_merge_requires_matching_failed_phase_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let dir = root.join(".macc/log/performer/A");
        let phase = dir.join("phases/fix-attempt");
        std::fs::create_dir_all(&phase).unwrap();
        let task:Task=serde_json::from_value(json!({"id":"A","state":"blocked","state_changed_at":"2026-12-14T20:12:00Z",
            "worktree":{"branch":"feature","worktree_path":"worker-02"},
            "task_runtime":{"run_id":"run","last_error_code":"E901","current_phase":"fix","last_error_message":"phase 'fix' failed","started_at":"2026-12-14T20:00:00Z"}})).unwrap();
        let stderr="MACC_RUNNER_ERROR: E901\nMACC_TASK_RESULT_EXP: Checkpoint finalization failed: Incomplete Git operation MERGE_HEAD";
        std::fs::write(phase.join("stderr.log"), stderr).unwrap();
        let outcome = json!({"attempt":"id","task":"A","phase":"fix","process_success":false,"recorded_at":"2026-12-14T20:11:27Z","artifacts":{"stderr.log":{"digest":crate::coordinator::decisions::evidence_digest(stderr.as_bytes())}}});
        std::fs::write(phase.join("outcome.json"), outcome.to_string()).unwrap();
        let event = json!({"event_type":"phase_output_recorded","run_id":"run","task_id":"A","phase":"fix","message":json!({"evidence":phase,"attempt":"id"}).to_string()});
        std::fs::write(dir.join("run.events.jsonl"), event.to_string()).unwrap();
        assert!(merge_checkpoint_failure(root, &task));
        std::fs::write(phase.join("stderr.log"), format!("{stderr} altered")).unwrap();
        assert!(!merge_checkpoint_failure(root, &task));
    }
}
