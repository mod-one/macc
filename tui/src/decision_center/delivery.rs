//! Durable response processing, kept separate from worker compliance receipts.
use super::*;

impl Center {
    pub(super) fn supervisor_delivery(&self, decision: &dm::Decision) -> Vec<String> {
        let Some(resolution) = &decision.resolution else {
            return Vec::new();
        };
        let original = serde_json::to_value(resolution).unwrap_or(Value::Null);
        let version = resolution
            .answered_version
            .map(|v| v.saturating_add(1))
            .unwrap_or(decision.version);
        let records = self
            .snapshot
            .as_ref()
            .and_then(|s| s["supervisor_responses"].as_array());
        let mut lines = Vec::new();
        for record in records.into_iter().flatten().filter(|r| {
            r["decision_id"] == decision.id
                && if r.get("original").is_some() {
                    r["original"]["resolution"] == original
                } else {
                    r["answer_version"] == version
                }
        }) {
            let status = record["status"].as_str().unwrap_or("unknown");
            lines.push(format!("Recipient: supervisor | {status}"));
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
