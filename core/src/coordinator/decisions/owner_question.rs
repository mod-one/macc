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
        let topic = format!(
            "{PREFIX}{}",
            digest(&(&self.task_id, &self.topic, contract))
        );
        if let Some(old) = store.decisions(&plan.id)?.into_iter().find(|d| {
            d.is_owner_question()
                && d.request.topic.as_deref() == Some(&topic)
                && d.request.task_id == self.task_id
                && d.subject_digest == contract
        }) {
            return Ok(old);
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
