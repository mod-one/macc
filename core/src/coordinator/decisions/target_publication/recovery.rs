use super::*;

/// Older performers recorded a proposed step as prose. Only offer it for
/// human review when the retained invocation names this exact decision/version.
fn retained_request<'a>(
    task: &'a crate::coordinator::model::Task,
    plan: &Plan,
) -> Option<(&'a str, u64, &'a str)> {
    let rt = &task.task_runtime;
    if task.state != "blocked"
        || rt.last_error_code.as_deref() != Some("E903")
        || rt.last_error_origin.as_deref() != Some("precondition")
        || rt.extra.get("decision_context")?.get("plan_id")?.as_str()? != plan.id
    {
        return None;
    }
    let [reason] = rt.unmet_preconditions.as_slice() else {
        return None;
    };
    let (_, binding) = reason.split_once("planning context is required to apply decision ")?;
    let (version, target) = binding.trim_end_matches('.').split_once(" to ")?;
    let (id, version) = version.split_once(" v")?;
    uuid::Uuid::parse_str(id).ok()?;
    Some((id, version.parse().ok()?, target))
}

impl Store {
    fn review_legacy(
        &mut self,
        plan: &Plan,
        id: &str,
        version: u64,
        target: &str,
        owner_task: &str,
    ) -> Result<bool> {
        let _lock = self.mutation_lock()?;
        let Some(d) = self.find_decision(id)? else {
            return Ok(false);
        };
        if d.plan_id != plan.id || d.request.task_id != owner_task {
            return Ok(false);
        }
        if !d.publications.is_empty() {
            return Ok(d
                .publications
                .values()
                .any(|b| b.edit.task_id == target && b.retained_version == Some(version)));
        }
        let Some(r) = &d.resolution else {
            return Ok(false);
        };
        if d.status != "resolved"
            || d.version != version
            || r.advisory
            || !r.conditions.is_empty()
            || !matches!(r.effects.as_str(), "" | "auto")
        {
            return Ok(false);
        }
        let Some(option) = d
            .request
            .options
            .iter()
            .find(|o| Some(&o.id) == r.selected_option_id.as_ref())
        else {
            return Ok(false);
        };
        let ([source], [effect]) = (
            d.request.affected_paths.as_slice(),
            option.consequences.as_slice(),
        ) else {
            return Ok(false);
        };
        let Some((_, step)) = legacy_step(effect).filter(|(task, _)| *task == target) else {
            return Ok(false);
        };
        let edit = TargetEdit {
            source: source.clone(),
            task_id: target.into(),
            append_step: step.into(),
        };
        let mut preview = self.prepare_target(plan, &edit, &d.request)?;
        preview.retained_version = Some(version);
        let option = option.id.clone();
        let owner = self.plan(&plan.id)?;
        self.request_publication_review(d, owner, option, preview)?;
        Ok(true)
    }

    fn bind_retained_publications(
        &mut self,
        plan: &Plan,
        registry: &mut TaskRegistry,
    ) -> Result<()> {
        for task in &mut registry.tasks {
            if let Some((id, version, target)) = retained_request(task, plan) {
                let id = id.to_owned();
                match self.review_legacy(plan, &id, version, target, &task.id) {
                    Ok(true) => {
                        task.task_runtime
                            .extra
                            .remove("qualification_publication_error");
                        task.task_runtime
                            .extra
                            .entry("decision_wait".into())
                            .or_insert(json!(id));
                    }
                    Ok(false) => {}
                    Err(cause) => {
                        task.task_runtime.extra.insert(
                            "qualification_publication_error".into(),
                            json!(cause.to_string()),
                        );
                    }
                }
            }
        }
        Ok(())
    }

    pub(in crate::coordinator::decisions) fn recover_plan_publications(
        &mut self,
        plan: &Plan,
        registry: &mut TaskRegistry,
    ) -> Result<()> {
        self.bind_retained_publications(plan, registry)?;
        for d in self.decisions(&plan.id)? {
            if d.status == "awaiting_publication" {
                self.attempt_publication(&d.id)?;
            }
        }
        Ok(())
    }
}

/// A stopped coordinator and its supervisor replay the same native publication.
/// The queue cursor and worker assignment remain under their existing owners.
pub fn recover_target_publications(root: &Path) -> Result<BTreeMap<String, String>> {
    let mut notices = BTreeMap::new();
    if !policy(root)?.enabled {
        return Ok(notices);
    }
    let Some(mut store) = Store::inspect_registered(root)? else {
        return Ok(notices);
    };
    let paths = crate::ProjectPaths::from_root(root);
    let canonical = crate::load_canonical_config(&paths.config_path)?;
    let cfg = canonical.automation.coordinator.as_ref();
    let active = crate::prd_queue::current(root, cfg);
    let reference = crate::config::CoordinatorConfigResolved::resolve(cfg).reference_branch;
    let plans = store.plans()?;
    let old = super::registry(root)?;
    let active_plan = plans
        .iter()
        .find(|p| p.source == active.path && p.reference_branch == reference);
    let legacy =
        active_plan.is_some_and(|p| old.tasks.iter().any(|t| retained_request(t, p).is_some()));
    let pending = pending_ids(&store, &reference)?;
    if legacy || !pending.is_empty() {
        store = Store::open(root)?;
    }
    let mut next = old.clone();
    if let Some(plan) = active_plan.filter(|_| legacy) {
        store.bind_retained_publications(plan, &mut next)?;
        let mut args = Default::default();
        crate::service::coordinator_workflow::apply_storage_mode_args(
            &mut args,
            &Default::default(),
            cfg,
        );
        for (prev, updated) in old.tasks.iter().zip(&next.tasks).filter(|(p, n)| p != n) {
            crate::coordinator::state::replace_phase_task(&paths, &args, prev, updated)?;
        }
    }
    for id in pending {
        store.attempt_publication(&id)?;
    }
    let mut waits = std::collections::BTreeSet::new();
    for task in next.tasks.iter().filter(|t| t.state == "blocked") {
        let Some(id) = crate::coordinator::phase_diagnostics::blocked_decision_id(task) else {
            continue;
        };
        let Some(d) = store.find_decision(id)? else {
            continue;
        };
        if active_plan.is_some_and(|p| p.id == d.plan_id) && d.request.task_id == task.id {
            if let Some(notice) = d.publication_notice() {
                notices.insert(task.id.clone(), notice);
                waits.insert(id.to_owned());
            }
        }
    }
    if !waits.is_empty()
        && canonical
            .automation
            .supervisor
            .unwrap_or_default()
            .auto_restart
    {
        crate::prd_queue::recovery::arm_publication_wait(&paths, &active.path, &reference, waits)?;
    }
    Ok(notices)
}

fn pending_ids(store: &Store, reference: &str) -> Result<Vec<String>> {
    let mut stmt = sql(store.db.prepare(
        "SELECT r.id FROM requests r JOIN plans p ON p.id = r.plan_id
         WHERE json_extract(r.payload, '$.status') = 'awaiting_publication'
         AND json_extract(p.payload, '$.reference_branch') = ?1 ORDER BY r.rowid",
    ))?;
    let rows = sql(stmt.query_map([reference], |r| r.get(0)))?;
    rows.map(sql).collect()
}

pub(crate) fn replay_approved_publications(root: &Path, reference: &str) -> Result<()> {
    if !policy(root)?.enabled {
        return Ok(());
    }
    let Some(read) = Store::inspect_registered(root)? else {
        return Ok(());
    };
    let pending = pending_ids(&read, reference)?;
    if !pending.is_empty() {
        let mut store = Store::open(root)?;
        for id in pending {
            store.attempt_publication(&id)?;
        }
    }
    Ok(())
}
