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

impl ResponseResume {
    pub fn blocked(&self) -> bool {
        matches!(self.status.as_str(), "blocked" | "needs_review")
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

pub(crate) fn stop_blocker(
    root: &Path,
    registry: &TaskRegistry,
    task: &Task,
    run_id: &str,
    epoch: i64,
) -> crate::Result<Option<ResumeBlocker>> {
    let Some(plan_id) = registry
        .extra
        .get("decision_plan_id")
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    let Some(store) = Store::inspect_registered(root)? else {
        return Ok(None);
    };
    let jobs = store.response_jobs(Some(plan_id), false)?;
    let Some((job, item)) = matching(&jobs, plan_id, task, run_id, epoch) else {
        return Ok(None);
    };
    Ok(store.resume_impact(job, item)?.map(|impact| ResumeBlocker {
        job_id: job.id.clone(),
        plan_id: plan_id.into(),
        task_id: task.id.clone(),
        run_id: run_id.into(),
        epoch,
        impact,
        reason: item
            .reason
            .clone()
            .unwrap_or_else(|| "Retained work needs inspection".into()),
        needs_review: item.status == "needs_review",
    }))
}

#[test]
fn matching_is_per_attempt_even_in_multi_task_responses() {
    let (_tmp, mut store, plan, _, policy) = crate::coordinator::decisions::tests::fixture();
    let request = serde_json::from_value(json!({
        "idempotency_key":"stop","task_id":"A","kind":"decision","risk":"high",
        "question":"Which environment?", "investigated":["Read test contract"],
        "recommendation":"Use the existing test environment"
    }))
    .unwrap();
    let d = store
        .submit(&plan, request, "worker", "agent", &policy)
        .unwrap();
    let input = AnswerInput {
        text: "Use the existing environment.".into(),
        ..Default::default()
    };
    store
        .answer_details(&d.id, d.version, &input, "Human", &policy)
        .unwrap();
    let mut job = store.supervisor_responses().unwrap().pop().unwrap();
    job.status = "applied".into();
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
