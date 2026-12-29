//! A task may cross an unrelated graph step only with proof of publication.
//! Direct editor authority never authorizes a changed worker contract.
use super::*;

pub(super) fn expired(decision: &Decision) -> bool {
    decision.requires_human_renewal
        || decision.request.expires_at.as_ref().is_some_and(|s| {
            chrono::DateTime::parse_from_rfc3339(s)
                .map_or(true, |expiry| expiry <= chrono::Utc::now())
        })
}

pub(super) fn verify(
    store: &Store,
    step: &Plan,
    affected: Option<&str>,
    p: &Policy,
) -> crate::Result<Option<Value>> {
    let (raw, direct): (String, Option<String>) = sql(store.db.query_row(
        "SELECT g.payload, a.payload FROM events g
         LEFT JOIN events a ON a.seq=g.seq-1 AND a.plan_id=g.plan_id AND a.kind='graph.authorized'
         WHERE g.plan_id=?1 AND g.kind='graph.patch.committed' AND json_extract(g.payload,'$.version')=?2",
        rusqlite::params![step.id, step.graph_version], |row| Ok((row.get(0)?,row.get(1)?))))?;
    let publication: Value = decode(&raw)?;
    let patch: Patch =
        serde_json::from_value(publication["patch"].clone()).map_err(|e| error(e.to_string()))?;
    if patch.plan_id != step.id
        || patch.base_graph_version.checked_add(1) != Some(step.graph_version)
        || publication["graph"] != step.graph
        || publication["actor"]
            .as_str()
            .is_none_or(|s| s.trim().is_empty())
        || !exact_operation(store, step, &patch)?
    {
        return Ok(None);
    }
    for id in &patch.decision_refs {
        let d = store.decision(id)?;
        if d.plan_id != step.id
            || d.status != "resolved"
            || expired(&d)
            || d.resolution.as_ref().is_none_or(|r| {
                r.advisory || !r.conditions.is_empty() || r.policy_digest != digest(p)
            })
        {
            return Ok(None);
        }
        store.verify_human_binding(&d, p)?;
    }
    let Some(raw) = direct else {
        let receipt = step_receipt(store, step, affected, p)?;
        return Ok(receipt.filter(|r| r["patch_digest"] == digest(&patch)));
    };
    let authority: Value = decode(&raw)?;
    if affected.is_some()
        || authority["actor"] != publication["actor"]
        || authority["policy_digest"] != digest(p)
        || authority["patch_digest"] != digest(&patch)
    {
        return Ok(None);
    }
    if p.trust_mode == "secure_approval" {
        let proof: Attestation = serde_json::from_value(authority["attestation"].clone())
            .map_err(|e| error(e.to_string()))?;
        let base = Plan {
            graph_version: patch.base_graph_version,
            ..step.clone()
        };
        let challenge = graph_challenge(&base, &patch, authority["source_digest"].as_str(), p);
        let at = authority["at"]
            .as_i64()
            .ok_or_else(|| error("Missing graph authorization time"))?;
        let actor = crate::coordinator::decisions::secure::verify_attestation(
            &store.root,
            p,
            &proof,
            "graph.mutate",
            &digest(&challenge),
            at,
        )?;
        if authority["actor"] != actor {
            return Ok(None);
        }
    }
    Ok(Some(
        json!({"authority":"graph_editor","actor":authority["actor"],
        "plan_id":step.id,"base_graph_version":patch.base_graph_version,
        "graph_version":step.graph_version,"patch_digest":digest(&patch)}),
    ))
}
