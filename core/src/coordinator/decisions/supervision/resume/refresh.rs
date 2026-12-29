//! Git inspection can take minutes. Keep it outside the decision writer lock
//! and validate even an unchanged observation before using it for launch.
use super::*;

const MAX_INSPECTIONS: usize = 3;

struct Pending {
    inspect: bool,
    replacement: Option<recovery::Replacement>,
}

impl Store {
    fn tracked_responses(&self, plan: &Plan) -> crate::Result<Vec<SupervisedResponse>> {
        Ok(self
            .response_jobs(Some(&plan.id), false)?
            .into_iter()
            .filter(tracks_execution)
            .collect())
    }

    pub(super) fn refresh_plan_resumes(
        &mut self,
        plan: &Plan,
        launch: bool,
    ) -> crate::Result<Vec<ResponseResume>> {
        let mut baseline = self.tracked_responses(plan)?;
        let mut inspected = baseline.clone();
        for job in &mut inspected {
            if job.resume.is_empty() {
                job.resume = targets(self, plan, job)?;
            }
        }
        let mut pending: Vec<_> = inspected
            .iter()
            .map(|job| {
                job.resume
                    .iter()
                    .map(|_| Pending {
                        inspect: true,
                        replacement: None,
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        for pass in 1..=MAX_INSPECTIONS {
            for (job, items) in inspected.iter_mut().zip(&mut pending) {
                if items.iter().any(|item| item.inspect) {
                    self.inspect_response(plan, job, launch, items, pass)?;
                }
            }

            // The snapshot includes every relevant response, including the ones
            // that were already ready and did not need a local write.
            let _guard = self.mutation_lock()?;
            let saved = self.tracked_responses(plan)?;
            if self.plan(&plan.id)? != *plan || saved.len() != baseline.len() {
                return changed(launch);
            }
            for (i, current) in saved.into_iter().enumerate() {
                if current == baseline[i] {
                    continue;
                }
                // Retry only competing observations. A different answer, job
                // status or plan must never inherit an old launch check.
                let prior = &mut baseline[i];
                let candidate = &mut inspected[i];
                if current.resume.len() != candidate.resume.len() {
                    return changed(launch);
                }
                for (j, item) in current.resume.iter().enumerate() {
                    let checked = &mut candidate.resume[j];
                    if !same_target(checked, item) {
                        return changed(launch);
                    }
                    if prior.resume.get(j) != Some(item) {
                        checked.clone_from(item);
                        pending[i][j].inspect = true;
                    }
                }
                prior.resume.clone_from(&current.resume);
                if current != *prior {
                    return changed(launch);
                }
            }
            if pending.iter().flatten().any(|item| item.inspect) {
                continue;
            }

            let mut failed = Vec::new();
            for (job, prior) in inspected.into_iter().zip(&baseline) {
                if job.resume != prior.resume {
                    self.save_supervised_response(&job)?;
                }
                failed.extend(job.resume.into_iter().filter(|item| item.blocks_launch));
            }
            return Ok(failed);
        }
        Err(crate::MaccError::Coordinator {
            code: "resume_observation_changed",
            message: format!("{} Concurrent resume refresh for plan {} after {MAX_INSPECTIONS} inspections. Retry the launch check.", crate::prd_queue::reporting::RESOURCE_WAIT, plan.id),
        })
    }

    fn inspect_response(
        &self,
        plan: &Plan,
        job: &mut SupervisedResponse,
        launch: bool,
        pending: &mut [Pending],
        pass: usize,
    ) -> crate::Result<()> {
        let registry = crate::prd_queue::plan_registry::validate_source(&self.root, plan, false)
            .and_then(|()| {
                crate::prd_queue::plan_registry::for_graph(&self.root, plan, &Default::default())
            });
        // Projection and ownership errors invalidate the whole selected plan.
        if launch {
            if let Err(cause) = registry {
                return Err(cause);
            }
        }
        let current = self.response_current(plan, job)?;
        for (item, work) in job.resume.iter_mut().zip(pending) {
            if !work.inspect {
                continue;
            }
            work.inspect = false;
            let old = item.clone();
            item.blocks_launch = false;
            item.checkpoint_id = None;
            item.review_sha256 = None;
            if !current
                || !super::checkpoints::unchanged_since(
                    self,
                    plan,
                    item.graph_version,
                    &item.task_id,
                )?
            {
                item.status = "superseded".into();
                item.reason =
                        Some("The plan or its decision authority changed. A current execution receipt is required.".into());
            } else if let Ok(registry) = &registry {
                if let Err(cause) = self.observe_resume(
                    plan,
                    job.applied_at.as_deref().unwrap_or(&job.recorded_at),
                    registry,
                    item,
                    work.replacement.as_ref(),
                ) {
                    let crate::MaccError::CheckpointSuperseded { id, current_id } = &cause else {
                        return Err(cause);
                    };
                    if pass < MAX_INSPECTIONS {
                        // A session writer need not change the response job.
                        // Retry only this item, outside the decision lock, with
                        // fresh registry, authority, receipts and lease evidence.
                        if let Some(retry) = &mut work.replacement {
                            retry.current.clone_from(current_id);
                        } else {
                            work.replacement = Some(recovery::Replacement {
                                original: id.clone(),
                                current: current_id.clone(),
                                claim: registry
                                    .find_task(&item.task_id)
                                    .and_then(|t| t.task_runtime.claim_id.clone()),
                            });
                        }
                        work.inspect = true;
                        *item = old;
                        continue;
                    }
                    item.wait_for_resource(&cause);
                }
            } else if let Err(cause) = &registry {
                item.status = "blocked".into();
                item.blocks_launch = true;
                item.reason = Some(cause.to_string());
            }
            if *item != old {
                item.checked_at = Some(now());
            }
        }

        Ok(())
    }
}

fn same_target(a: &ResponseResume, b: &ResponseResume) -> bool {
    a.plan_id == b.plan_id
        && a.task_id == b.task_id
        && a.graph_version == b.graph_version
        && a.origin_run_id == b.origin_run_id
        && a.origin_epoch == b.origin_epoch
        && a.origin_claim_id == b.origin_claim_id
}

fn changed(launch: bool) -> crate::Result<Vec<ResponseResume>> {
    if launch {
        return Err(error(
            "Supervised plan changed during restart checks; retry launch",
        ));
    }
    // A background pass cannot publish observations for a superseded plan.
    Ok(Vec::new())
}
