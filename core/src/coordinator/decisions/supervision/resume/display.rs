//! Read recorded observations without running checkpoint recovery or updating jobs.
use super::*;
use crate::coordinator::model::Task;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResumeImpact {
    Coordinator,
    Worker,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeBlocker {
    pub job_id: String,
    pub plan_id: String,
    pub task_id: String,
    pub run_id: String,
    pub epoch: i64,
    pub impact: ResumeImpact,
    pub reason: String,
    pub needs_review: bool,
}

/// A current refusal for this plan and task without a recorded incident.
/// Deliberately carries no run identity and cannot replace stop-specific advice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlinkedResume {
    pub job_id: String,
    pub plan_id: String,
    pub task_id: String,
    pub impact: ResumeImpact,
    pub status: String,
    pub reason: String,
    pub checked_at: Option<String>,
    pub checkpoint_id: Option<String>,
}

impl ResponseResume {
    pub fn review_binding(&self) -> Option<(&str, &str)> {
        let id = self.checkpoint_id.as_deref()?;
        let sha = self.review_sha256.as_deref()?;
        (self.status == "needs_review" && !id.is_empty() && !sha.is_empty()).then_some((id, sha))
    }

    /// Check the exact saved observation independently of whether it vetoes
    /// the entire launch. The checkpoint service still validates the digest.
    pub fn review_impact(&self, root: &Path, job_id: &str) -> crate::Result<ResumeImpact> {
        let stale =
            || error("Retained review changed. Refresh the Inbox and review the current response.");
        let (store, plan) = read_active_plan(root)?;
        if self.plan_id != plan.id || self.review_binding().is_none() {
            return Err(stale());
        }
        let job = store.supervised_response(job_id)?;
        if job.id != job_id || !job.resume.contains(self) {
            return Err(stale());
        }
        store.resume_impact(&job, self)?.ok_or_else(stale)
    }

    pub fn blocked(&self) -> bool {
        matches!(
            self.status.as_str(),
            "blocked" | "needs_review" | "waiting_resource"
        )
    }
}

impl Store {
    /// A launch candidate can still be isolated when another root can run.
    /// Use the same failed set and dependency rule as check_supervised_resume.
    pub(crate) fn resume_impact(
        &self,
        job: &SupervisedResponse,
        item: &ResponseResume,
    ) -> crate::Result<Option<ResumeImpact>> {
        if !item.blocked() || item.plan_id != job.plan_id || !tracks_execution(job) {
            return Ok(None);
        }
        let plan = self.plan(&job.plan_id)?;
        if !self.response_current(&plan, job)?
            || !super::super::checkpoints::unchanged_since(
                self,
                &plan,
                item.graph_version,
                &item.task_id,
            )?
        {
            return Ok(None);
        }
        if !item.blocks_launch {
            return Ok(Some(ResumeImpact::Worker));
        }
        // An invalid source or registry prevents the plan-level preflight
        // itself, before the coordinator can isolate individual tasks.
        let Ok(registry) = registry_for_plan(&self.root, &plan) else {
            return Ok(Some(ResumeImpact::Coordinator));
        };
        let failed = self.resume_failures(&plan)?;
        if !failed.contains(item) {
            return Ok(None);
        }
        Ok(Some(
            if independent_work(&plan.graph, &registry, &failed)? {
                ResumeImpact::Worker
            } else {
                ResumeImpact::Coordinator
            },
        ))
    }
}

fn matching<'a>(
    jobs: &'a [SupervisedResponse],
    plan_id: &str,
    task: &Task,
    run_id: &str,
    epoch: i64,
) -> Option<(&'a SupervisedResponse, &'a ResponseResume)> {
    let rt = &task.task_runtime;
    if plan_id.is_empty()
        || run_id.is_empty()
        || rt.run_id.as_deref() != Some(run_id)
        || rt.coordinator_epoch != Some(epoch)
    {
        return None;
    }
    jobs.iter()
        .filter(|job| job.plan_id == plan_id && tracks_execution(job))
        .filter_map(|job| {
            job.resume.iter().find(|item| {
                item.plan_id == plan_id && item.task_id == task.id
                    && item.origin_run_id.as_deref() == Some(run_id)
                    && item.origin_epoch == Some(epoch)
                    && item.origin_claim_id == rt.claim_id
            }).map(|item| (job, item))
        })
        // A later matching observation can supersede an earlier refusal.
        .max_by_key(|(job, _)| job.applied_at.as_ref().unwrap_or(&job.recorded_at))
        .filter(|(_, item)| item.blocked())
}

pub(crate) fn stop_responses(
    root: &Path,
    plan_id: Option<&str>,
    task: &Task,
    run_id: &str,
    epoch: i64,
) -> crate::Result<(Option<ResumeBlocker>, Vec<UnlinkedResume>)> {
    let Some(plan_id) = plan_id.filter(|id| !id.is_empty()) else {
        return Ok(Default::default());
    };
    let Some(store) = Store::inspect_registered(root)? else {
        return Ok(Default::default());
    };
    let jobs = store.response_jobs(Some(plan_id), false)?;
    let mut linked = None;
    if let Some((job, item)) = matching(&jobs, plan_id, task, run_id, epoch) {
        linked = store.resume_impact(job, item)?.map(|impact| ResumeBlocker {
            job_id: job.id.clone(),
            plan_id: plan_id.into(),
            task_id: task.id.clone(),
            run_id: run_id.into(),
            epoch,
            impact,
            reason: refusal_reason(item),
            needs_review: item.status == "needs_review",
        });
    }

    // A job can cover several tasks. Never infer an origin from the current
    // registry, a matching task name alone, or a partial/conflicting receipt.
    let mut unlinked = Vec::new();
    for job in &jobs {
        for item in &job.resume {
            if item.task_id != task.id
                || item.plan_id != plan_id
                || item.origin_run_id.is_some()
                || item.origin_epoch.is_some()
                || item.origin_claim_id.is_some()
                || !item.blocked()
            {
                continue;
            }
            if let Some(impact) = store.resume_impact(job, item)? {
                unlinked.push(UnlinkedResume {
                    job_id: job.id.clone(),
                    plan_id: item.plan_id.clone(),
                    task_id: item.task_id.clone(),
                    impact,
                    status: item.status.clone(),
                    reason: refusal_reason(item),
                    checked_at: item.checked_at.clone(),
                    checkpoint_id: item.checkpoint_id.clone(),
                });
            }
        }
    }
    // Surface plan-wide refusals first, without hiding other pending checks.
    unlinked.sort_by(|a, b| {
        (b.impact == ResumeImpact::Coordinator, &b.checked_at)
            .cmp(&(a.impact == ResumeImpact::Coordinator, &a.checked_at))
    });
    Ok((linked, unlinked))
}

fn refusal_reason(item: &ResponseResume) -> String {
    item.reason
        .clone()
        .unwrap_or_else(|| "Retained work needs inspection".into())
}

#[cfg(test)]
fn applied_job() -> (tempfile::TempDir, Store, Plan, SupervisedResponse) {
    let (tmp, mut store, plan, _, policy) = crate::coordinator::decisions::tests::fixture();
    let job = answer(&mut store, &plan, &policy);
    (tmp, store, plan, job)
}

#[cfg(test)]
fn answer(store: &mut Store, plan: &Plan, policy: &Policy) -> SupervisedResponse {
    let request = serde_json::from_value(json!({
        "idempotency_key":format!("stop-{}",plan.id),"task_id":"A","kind":"decision","risk":"high",
        "question":"Which environment?", "investigated":["Read test contract"],
        "recommendation":"Use the existing test environment"
    }))
    .unwrap();
    let d = store
        .submit(plan, request, "worker", "agent", policy)
        .unwrap();
    let input = AnswerInput {
        text: "Use the existing environment.".into(),
        ..Default::default()
    };
    store
        .answer_details(&d.id, d.version, &input, "Human", policy)
        .unwrap();
    let mut job = store
        .supervisor_responses()
        .unwrap()
        .into_iter()
        .find(|job| job.decision_id == d.id)
        .unwrap();
    job.status = "applied".into();
    job
}

#[test]
fn matching_is_per_attempt_even_in_multi_task_responses() {
    let (_tmp, _store, plan, mut job) = applied_job();
    let mut task = Task {
        id: "A".into(),
        ..Default::default()
    };
    task.task_runtime.run_id = Some("run".into());
    task.task_runtime.coordinator_epoch = Some(1);
    let item = ResponseResume {
        task_id: task.id.clone(),
        plan_id: plan.id.clone(),
        status: "blocked".into(),
        origin_run_id: Some("run".into()),
        origin_epoch: Some(1),
        ..Default::default()
    };
    job.resume = vec![
        ResponseResume {
            task_id: "B".into(),
            status: "needs_review".into(),
            ..item.clone()
        },
        item.clone(),
    ];
    let mut other = job.clone();
    other.recorded_at = "2099-01-01T00:00:00Z".into();
    other.resume[1].origin_epoch = None;
    let mut jobs = vec![job, other];
    let select = |jobs: &[SupervisedResponse]| {
        matching(jobs, &plan.id, &task, "run", 1).map(|(_, i)| i.clone())
    };
    assert_eq!(select(&jobs), Some(item.clone()));
    jobs[1].resume[1].origin_epoch = Some(1);
    jobs[1].plan_id = "other".into();
    assert_eq!(select(&jobs), Some(item));
    jobs[1].plan_id = plan.id.clone();
    jobs[1].resume[1].status = "context_acknowledged".into();
    assert!(select(&jobs).is_none());
}

#[test]
fn pre_upgrade_refusal_stays_unlinked_with_overlapping_task_ids() {
    let (tmp, mut store, plan, job) = applied_job();
    let mut task = Task {
        id: "A".into(),
        ..Default::default()
    };
    task.task_runtime.run_id = Some("stopped".into());
    task.task_runtime.coordinator_epoch = Some(7);
    task.task_runtime.claim_id = Some("current-claim".into());
    let mut legacy = json!(job);
    legacy["resume"] = json!([
        {"plan_id": plan.id, "task_id":"B", "graph_version":plan.graph_version,
         "status":"blocked","reason":"another task"},
        {"plan_id": plan.id, "task_id":"A", "graph_version":plan.graph_version,
         "status":"blocked","blocks_launch":true,"checked_at":"2026-12-28T13:43:27Z",
         "reason":"source_hashes changed","checkpoint_id":"old-checkpoint"}
    ]);
    let save = |store: &mut Store, value: &Value| {
        let response = serde_json::from_value(value.clone()).unwrap();
        store.save_supervised_response(&response).unwrap();
    };
    save(&mut store, &legacy);
    let root = tmp.path();
    std::fs::copy(root.join("prd.json"), root.join("other.json")).unwrap();
    let mut registry = TaskRegistry::from_value(&plan.graph).unwrap();
    let other_plan = store
        .ensure_plan(root, Path::new("other.json"), "main", &registry)
        .unwrap();
    let mut other = json!(answer(&mut store, &other_plan, &policy(root).unwrap()));
    other["resume"] = json!([legacy["resume"][1]]);
    other["resume"][0]["plan_id"] = json!(other_plan.id);
    other["resume"][0]["reason"] = json!("foreign refusal");
    save(&mut store, &other);
    let read = || stop_responses(tmp.path(), Some(&plan.id), &task, "stopped", 7).unwrap();
    let (linked, notices) = read();
    assert!(linked.is_none());
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].job_id, job.id);
    assert_eq!(notices[0].reason, "source_hashes changed");
    assert_eq!(notices[0].checkpoint_id.as_deref(), Some("old-checkpoint"));
    let saved = store.supervised_response(&job.id).unwrap();
    assert_eq!(saved, serde_json::from_value(legacy.clone()).unwrap());
    assert!(json!(saved)["resume"][1].get("origin_run_id").is_none());

    use crate::coordinator_storage::{CoordinatorRun, CoordinatorStoragePaths, SqliteStorage};
    let paths = crate::ProjectPaths::from_root(root);
    let db = SqliteStorage::new(CoordinatorStoragePaths::from_project_paths(&paths));
    db.upsert_coordinator_run(&CoordinatorRun {
        run_id: "stopped".into(),
        epoch: 7,
        pid: 1,
        hostname: "test".into(),
        started_at: "2026-12-22T10:00:00Z".into(),
        last_tick_at: None,
        stopped_at: Some("2026-12-22T11:00:00Z".into()),
        status: "blocked".into(),
        version: "test".into(),
        stop_reason: Some("Original stop".into()),
    })
    .unwrap();
    registry
        .extra
        .insert("decision_plan_id".into(), json!(plan.id));
    registry.tasks[0] = task.clone();
    registry.tasks[0].state = "blocked".into();
    let summary = crate::service::run_summary::load_project_run_summary(&paths, &db, &registry)
        .unwrap()
        .unwrap();
    assert!(summary.resume_blocker.is_none());
    assert_eq!(summary.unlinked_responses, notices);
    assert_eq!(summary.cause, "Original stop");
    assert!(stop_responses(tmp.path(), None, &task, "stopped", 7)
        .unwrap()
        .1
        .is_empty());
    for (field, value) in [
        ("origin_run_id", json!("other")),
        ("origin_epoch", json!(5)),
        ("origin_claim_id", json!("other-claim")),
        ("status", json!("superseded")),
        ("plan_id", json!("other-plan")),
    ] {
        let mut changed = legacy.clone();
        changed["resume"][1][field] = value;
        save(&mut store, &changed);
        assert_eq!(read(), Default::default(), "{field}");
    }
}
