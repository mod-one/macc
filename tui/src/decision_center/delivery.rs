//! Durable response processing, kept separate from worker compliance receipts.
use super::*;

impl Center {
    pub(super) fn matches_delivery(record: &Value, decision: &dm::Decision) -> bool {
        let Some(resolution) = &decision.resolution else {
            return false;
        };
        record["decision_id"] == decision.id
            && if record.get("original").is_some() {
                record["original"]["resolution"]
                    == serde_json::to_value(resolution).unwrap_or(Value::Null)
            } else {
                record["answer_version"]
                    == resolution
                        .answered_version
                        .map(|v| v.saturating_add(1))
                        .unwrap_or(decision.version)
            }
    }

    pub(super) fn supervisor_delivery(&self, decision: &dm::Decision) -> Vec<String> {
        let Some(resolution) = &decision.resolution else {
            return Vec::new();
        };
        let original = serde_json::to_value(resolution).unwrap_or(Value::Null);
        let records = self
            .snapshot
            .as_ref()
            .and_then(|s| s["supervisor_responses"].as_array());
        let mut lines = Vec::new();
        let snapshot = self.snapshot.as_ref();
        let directives: Vec<_> = snapshot
            .and_then(|s| s["project_instructions"].as_array())
            .into_iter()
            .flatten()
            .filter(|d| {
                d["original"]["id"] == decision.id && d["original"]["resolution"] == original
            })
            .collect();
        let plans: Vec<_> = snapshot
            .and_then(|s| s["project_instruction_plans"].as_array())
            .into_iter()
            .flatten()
            .filter(|p| {
                directives
                    .iter()
                    .any(|d| d["id"] == p["directive_id"] && d["version"] == p["directive_version"])
            })
            .collect();
        if !plans.is_empty() {
            lines.push(format!(
                "Project instruction: {} PRD result(s); each plan is reviewed separately",
                plans.len()
            ));
            for plan in &plans {
                lines.push(format!(
                    "{}: {} | {}",
                    plan["source"].as_str().unwrap_or("unknown PRD"),
                    plan["status"].as_str().unwrap_or("pending"),
                    plan["detail"].as_str().unwrap_or("")
                ));
            }
        }
        for record in records
            .into_iter()
            .flatten()
            .filter(|r| Self::matches_delivery(r, decision))
        {
            let status = record["status"].as_str().unwrap_or("unknown");
            if record["original"]["status"] == "blocked_external" {
                lines.push(format!("Resume check diagnosis | {status}"));
            } else {
                lines.push(format!("Recipient: supervisor | {status}"));
            }
            if let Some(plan) = plans.iter().find(|p| p["response_id"] == record["id"]) {
                lines.push(format!(
                    "PRD: {}",
                    plan["source"].as_str().unwrap_or("unknown")
                ));
            }
            for (label, key) in [
                ("Recorded", "recorded_at"),
                ("Delivered", "delivered_at"),
                ("ACK", "acknowledged_at"),
                ("Effects applied", "applied_at"),
            ] {
                lines.push(format!(
                    "{label}: {}",
                    record[key].as_str().unwrap_or("pending")
                ));
            }
            if status == "queued" {
                lines.push("Waiting for supervisor processing. If stopped, start it explicitly; sending did not start it.".into());
            }
            if status == "no_change" {
                lines.push("No effects applied; this is not a successful verification.".into());
            }
            let resumes = record["resume"].as_array();
            if matches!(status, "applied" | "no_change")
                && resumes.is_none_or(|rows| rows.is_empty())
            {
                lines.push(
                    "Worker resume: not verified. Applied effects do not prove execution.".into(),
                );
            }
            for resume in resumes.into_iter().flatten() {
                lines.push(format!(
                    "Worker {} / plan v{}: {}",
                    resume["task_id"].as_str().unwrap_or("unknown"),
                    resume["graph_version"],
                    resume["status"].as_str().unwrap_or("pending")
                ));
                if resume["status"] == "needs_review" {
                    if let (Some(id), Some(sha)) = (
                        resume["checkpoint_id"].as_str(),
                        resume["review_sha256"].as_str(),
                    ) {
                        lines.push(format!("Checkpoint {id} · SHA-256 {sha}"));
                    } else {
                        lines.push(
                            "Missing review token. Refresh the response before confirming.".into(),
                        );
                    }
                }
                if let Some(reason) = resume["reason"].as_str() {
                    lines.push(reason.into());
                }
                lines.push(format!(
                    "Worker started: {} | Context ACK observed: {}",
                    resume["worker_started_at"]
                        .as_str()
                        .unwrap_or("not observed"),
                    resume["acknowledged_at"].as_str().unwrap_or("pending")
                ));
            }
            for (label, key) in [
                (
                    "Supervisor interpretation (not original text)",
                    "interpretation",
                ),
                ("Detail", "detail"),
                (
                    "Effects proposal to review in inbox",
                    "proposal_decision_id",
                ),
            ] {
                if let Some(text) = record[key].as_str().filter(|s| !s.is_empty()) {
                    lines.push(format!("{label}: {text}"));
                }
            }
        }
        lines
    }
}
