//! A missing product rule is a task clarification. A proposed answer is not authority.
use super::*;
use serde_json::json;

const PREFIX: &str = "supervisor-owner:";

pub(super) fn owner_only(request: &Request, origin: &str) -> bool {
    origin == "coordinator"
        && request.kind == "clarification"
        && request
            .topic
            .as_deref()
            .is_some_and(|t| t.starts_with(PREFIX))
}

impl Decision {
    /// Direct subject match only. Use Store::applicable_owner_answers before
    /// relying on a decision across plan revisions.
    pub fn current_owner_answer(&self, plan: &Plan) -> bool {
        self.is_owner_question()
            && self.status == "resolved"
            && self.plan_id == plan.id
            && self.resolution.as_ref().is_some_and(|r| !r.advisory)
            && graph::task(&plan.graph, &self.request.task_id)
                .is_ok_and(|task| digest(&task_contract(task)) == self.subject_digest)
    }

    pub fn is_owner_question(&self) -> bool {
        owner_only(&self.request, &self.requester_origin)
    }
}

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerQuestion {
    pub task_id: String,
    pub topic: String,
    pub question: String,
    pub context: String,
    pub investigated: Vec<String>,
    pub recommendation: String,
}

impl OwnerQuestion {
    /// Match the exact task, topic and original subject. The caller supplies
    /// decisions whose authority on the active plan has already been checked.
    pub fn matches_answer(&self, answer: &Decision) -> bool {
        answer.is_owner_question()
            && answer.status == "resolved"
            && answer.request.task_id == self.task_id
            && answer.resolution.as_ref().is_some_and(|r| !r.advisory)
            && self.same_topic(answer)
    }

    fn topic_key(&self, subject: &str) -> String {
        format!("{PREFIX}{}", digest(&(&self.task_id, &self.topic, subject)))
    }

    fn same_topic(&self, d: &Decision) -> bool {
        let key = self.topic_key(&d.subject_digest);
        d.request.topic.as_deref().is_some_and(|topic| {
            topic == key
                || topic
                    .strip_prefix(&key)
                    .and_then(|s| s.strip_prefix("/renew/"))
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        })
    }

    pub fn validate(&self) -> crate::Result<()> {
        if self.topic.is_empty()
            || self.topic.len() > 96
            || !self
                .topic
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || self.investigated.is_empty()
            || self
                .investigated
                .iter()
                .chain([
                    &self.task_id,
                    &self.question,
                    &self.context,
                    &self.recommendation,
                ])
                .any(|s| s.trim().is_empty())
        {
            return Err(error("Owner clarification needs a stable topic slug, task, question, context, investigation and recommendation"));
        }
        Ok(())
    }

    pub(crate) fn submit(&self, root: &std::path::Path, contract: &str) -> crate::Result<Decision> {
        self.validate()?;
        let (mut store, plan) = active_plan(root)?;
        if digest(&task_contract(graph::task(&plan.graph, &self.task_id)?)) != contract {
            return Err(error(
                "Owner question task contract changed during diagnosis",
            ));
        }
        let mut topic = self.topic_key(contract);
        let answers = store.applicable_owner_answers(&plan, &self.task_id)?;
        if let Some(old) = store.decisions(&plan.id)?.into_iter().rev().find(|d| {
            d.is_owner_question() && d.request.task_id == self.task_id && self.same_topic(d)
        }) {
            if let Some(answer) = answers.into_iter().find(|d| d.id == old.id) {
                return Ok(answer);
            }
            // An answer in reconciliation already has an owner. Do not
            // open a competing question while its publication is pending.
            if !matches!(
                old.status.as_str(),
                "resolved" | "revoked" | "superseded" | "expired"
            ) {
                return Ok(old);
            }
            // Semantic deduplication also includes the topic. A revoked or
            // superseded decision must never be returned by that fallback.
            topic.push_str(&format!("/renew/{}", old.id));
        }
        let request = serde_json::from_value(json!({
            "task_id": self.task_id, "scope":"task", "kind":"clarification",
            "topic":topic, "idempotency_key":topic, "question":self.question,
            "context":self.context, "investigated":self.investigated,
            "recommendation":self.recommendation, "impact":{"product_scope":true}
        }))
        .map_err(|e| error(e.to_string()))?;
        store.submit(&plan, request, "supervisor", "coordinator", &policy(root)?)
    }
}
