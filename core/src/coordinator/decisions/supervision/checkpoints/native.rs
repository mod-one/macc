//! Recover the publication receipt of a direct worker decision, including pre-existing runs.
use super::*;

pub(super) fn receipt(
    store: &Store,
    plan: &Plan,
    task: Option<&str>,
    policy: &Policy,
) -> crate::Result<Option<Value>> {
    // submit/answer commit the graph and resolution in one SQLite transaction.
    // commit_graph can emit supersessions between them; no unrelated event may intervene.
    let pair: Option<(String, String)> = sql(store.db.query_row(
        "SELECT g.payload, d.payload FROM events g JOIN events d ON d.seq = (
             SELECT MIN(seq) FROM events WHERE seq > g.seq AND kind != 'decision.superseded'
         ) WHERE g.plan_id=?1 AND g.kind='graph.patch.committed' AND json_extract(g.payload,'$.version')=?2
             AND d.plan_id=g.plan_id AND d.kind='decision.resolved'",
        rusqlite::params![plan.id, plan.graph_version], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional())?;
    let Some((publication, decision)) = pair else {
        return Ok(None);
    };
    let publication: Value = decode(&publication)?;
    let d: Decision = decode(&decision)?;
    let task = task.unwrap_or(&d.request.task_id);
    if d.plan_id != plan.id
        || d.requester_origin != "agent"
        || !matches!(d.request.kind.as_str(), "decision" | "clarification")
        || d.status != "resolved"
        || d != store.decision(&d.id)?
        || !store.decision_applies(plan, &d, task)?
        || publication::expired(&d)
    {
        return Ok(None);
    }
    let Some(r) = &d.resolution else {
        return Ok(None);
    };
    if !r.patch_applied
        || r.advisory
        || !r.conditions.is_empty()
        || r.policy_digest != digest(policy)
    {
        return Ok(None);
    }
    let publisher = match (r.origin.as_str(), r.response_mode) {
        ("delegated_autonomous", None) if r.actor == d.requester_actor => &r.actor,
        ("verified_existing_policy", None) if r.actor == "coordinator" => &d.requester_actor,
        (origin, Some(AnswerMode::Structured))
            if origin.starts_with("human")
                && r.outcome == "answer"
                && r.answered_version.and_then(|v| v.checked_add(1)) == Some(d.version) =>
        {
            &r.actor
        }
        _ => return Ok(None),
    };
    let Some(patch) = r
        .applied_patch
        .as_ref()
        .or_else(|| d.request.patch_for(r.selected_option_id.as_deref()))
    else {
        return Ok(None);
    };
    if patch.plan_id != plan.id
        || patch.base_graph_version.checked_add(1) != Some(plan.graph_version)
        || !patch.metadata_changes.is_empty()
        || publication["actor"].as_str() != Some(publisher.as_str())
        || publication["graph"] != plan.graph
        || publication["patch"] != json!(patch)
        || !exact_operation(store, plan, patch)?
    {
        return Ok(None);
    }
    store.verify_human_binding(&d, policy)?;
    Ok(Some(
        json!({"authority":"native_decision","origin":r.origin,"decision_id":d.id,
        "decision_version":d.version,"plan_id":plan.id,"base_graph_version":patch.base_graph_version,
        "graph_version":plan.graph_version,"patch_digest":digest(patch),"task_id":task}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_publication_receipt_is_task_scoped_and_revocable() {
        let (tmp, mut store, plan, _, policy) = crate::coordinator::decisions::tests::fixture();
        let request = serde_json::from_value(json!({
            "idempotency_key":"contract","kind":"decision","task_id":"A","risk":"critical",
            "question":"Which revision must be verified?", "investigated":["Read acceptance criteria"],
            "recommendation":"Keep verification open on the corrected revision",
            "proposed_patch":{"plan_id":plan.id,"base_graph_version":plan.graph_version,
                "idempotency_key":"revision","reason":"Correct revision",
                "operations":[{"op":"update_task","task_id":"A","changes":{"notes":"Revalidate the new revision"}}]}
        })).unwrap();
        let d = store
            .submit(&plan, request, "agent:A:fix", "agent", &policy)
            .unwrap();
        assert_eq!(d.status, "pending_human");
        let resolved = store
            .answer_details(
                &d.id,
                d.version,
                &AnswerInput {
                    response_mode: Some(AnswerMode::Structured),
                    text: "Publish the corrected revision".into(),
                    apply_patch: true,
                    ..Default::default()
                },
                "Human",
                &policy,
            )
            .unwrap();
        store.project(tmp.path()).unwrap();
        let current = store.plan(&plan.id).unwrap();
        assert_eq!(
            receipt(&store, &current, Some("A"), &policy)
                .unwrap()
                .unwrap()["decision_version"],
            resolved.version
        );
        assert!(receipt(&store, &current, Some("C"), &policy)
            .unwrap()
            .is_none());
        store
            .revoke(
                &d.id,
                resolved.version,
                "Human",
                "Withdraw publication authority",
            )
            .unwrap();
        assert!(receipt(&store, &current, Some("A"), &policy)
            .unwrap()
            .is_none());
    }
}
