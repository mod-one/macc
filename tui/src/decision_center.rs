//! Nonblocking decision inbox; drafts are keyed by immutable request version.
mod actions;
mod drafts;
use drafts::Drafts;
mod custom_response;
mod delivery;
#[cfg(all(test, unix))]
mod review_tests;
mod reviews;
pub(crate) use reviews::{open_selected, ReviewTarget};
#[cfg(test)]
mod form_tests;
mod interaction;
mod proposal_approval;
#[cfg(test)]
mod proposal_tests;
mod response_form;
mod view;
use crossterm::event::KeyCode;
use macc_core::{
    coordinator::decisions as dm,
    process_ownership::{ProcessHandle, ProcessKind},
    service::process_ownership_gate::{gate_owner_action, ClientContext},
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::mpsc,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DecisionCommand {
    NextDecision,
    ToggleAdvisory,
    Inspect,
    Submit,
    Feedback,
    TogglePatch,
    Challenge,
}

#[derive(Default, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Draft {
    instruction_scope: dm::InstructionScope,
    response_mode: Option<dm::AnswerMode>,
    artifacts: Vec<dm::ArtifactRef>,
    effects: dm::AnswerEffects,
    fields: BTreeMap<String, String>,
    cursors: BTreeMap<String, usize>,
    apply_patch: bool,
    supervisor_proposal_binding: Option<String>,
    outcome: dm::AnswerOutcome,
    text: String,
    option: usize,
    advisory: bool,
}
#[derive(Default)]
pub struct Center {
    actions: actions::Panel,
    root: Option<PathBuf>,
    snapshot: Option<Value>,
    inspected_contexts: Option<Value>,
    rx: Option<mpsc::Receiver<Result<Value, String>>>,
    last: Option<Instant>,
    pub open: bool,
    manual: bool,
    current: Option<dm::Decision>,
    drafts: Drafts<Draft>,
    deferred: BTreeSet<String>,
    scroll: u16,
    message: String,
    notice_success: bool,
    reported_draft_warning: Option<String>,
    feedback: bool,
    submitting: bool,
    answer_in_flight: Option<(String, u64)>,
    auto_after: Option<Instant>,
    focus: usize,
    expanded: bool,
    advanced_fields: bool,
    quick_menu: bool,
    menu_index: usize,
    reviewing_patch: bool,
    reviewing_supervisor_proposal: bool,
    replacing_response: Option<String>,
    patch_accept: bool,
}
pub enum Action {
    SetArtifact(dm::ArtifactRef),
    ArtifactAdd {
        path: PathBuf,
        label: String,
        media_type: String,
    },
    Operator {
        intent: dm::OperatorIntent,
        proof: Option<dm::Attestation>,
        challenge: bool,
    },
    Approval {
        ticket: String,
        apply: bool,
    },
    Probe {
        operation: String,
        version: u64,
    },
    SetEffects(dm::AnswerEffects),
    Answer {
        instruction_scope: dm::InstructionScope,
        response_mode: dm::AnswerMode,
        artifacts: Vec<dm::ArtifactRef>,
        id: String,
        version: u64,
        text: String,
        option: Option<String>,
        advisory: bool,
        fields: BTreeMap<String, String>,
        apply_patch: bool,
        outcome: dm::AnswerOutcome,
        effects: dm::AnswerEffects,
    },
    Challenge {
        id: String,
        version: u64,
        input: dm::AnswerInput,
    },
    Policy(dm::Policy),
    Feedback(String),
    InspectContext(String),
}
impl Center {
    fn key(d: &dm::Decision) -> String {
        format!("{}@{}", d.id, d.version)
    }
    fn list(&self) -> Vec<dm::Decision> {
        self.snapshot
            .as_ref()
            .and_then(|s| s.get("decisions"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }
    pub fn policy(&self) -> dm::Policy {
        self.snapshot
            .as_ref()
            .and_then(|s| s.get("policy"))
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }
    pub(crate) fn draft_warnings(&self) -> impl Iterator<Item = &str> {
        [
            self.drafts.warning.as_deref(),
            self.actions.drafts.warning.as_deref(),
        ]
        .into_iter()
        .flatten()
    }
    pub(crate) fn new_draft_warning(&mut self) -> Option<String> {
        let warnings = self.draft_warnings().collect::<Vec<_>>().join("\n");
        let current = (!warnings.is_empty()).then_some(warnings);
        if self.reported_draft_warning == current {
            return None;
        }
        self.reported_draft_warning = current.clone();
        current
    }
    fn save_drafts(&mut self) {
        if let Some(root) = &self.root {
            self.drafts.save(root);
            self.actions.drafts.save(root);
        }
    }
    pub fn tick(&mut self, root: Option<PathBuf>, busy: bool) {
        if self.root != root {
            *self = Self::default();
            self.root = root.clone();
            if let Some(root) = &root {
                let cache = root.join(".macc/cache");
                self.drafts = Drafts::load(cache.join("decision-drafts.json"));
                self.actions.drafts = Drafts::load(cache.join("decision-action-drafts.json"));
            }
        }
        if let Some(rx) = &self.rx {
            if let Ok(result) = rx.try_recv() {
                self.rx = None;
                let sent_answer = self.answer_in_flight.take();
                match result {
                    Ok(value) => {
                        self.notice_success = self.submitting;
                        if let Some(contexts) = value.get("inspected_contexts") {
                            self.inspected_contexts = Some(contexts.clone());
                        }
                        let notice = value
                            .get("operator_notice")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let selected = value
                            .get("selected_decision_id")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let recorded_by_action = selected.as_ref().is_some_and(|id| {
                            sent_answer.as_ref().is_some_and(|(target, _)| id == target)
                        });
                        self.snapshot = Some(value);
                        for decision in self.list() {
                            if decision.resolution.is_none() {
                                if let Some(text) = &decision.request.response_draft {
                                    self.drafts.entry(Self::key(&decision)).or_insert_with(|| {
                                        Draft {
                                            text: text.clone(),
                                            response_mode: Some(dm::AnswerMode::Custom),
                                            instruction_scope: decision
                                                .request
                                                .response_draft_scope,
                                            ..Default::default()
                                        }
                                    });
                                }
                            }
                        }
                        if let Some(id) = selected {
                            self.current = self.list().into_iter().find(|d| d.id == id);
                        }
                        if self.submitting {
                            if let Some(current) = &self.current {
                                if let Some(fresh) =
                                    self.list().into_iter().find(|d| d.id == current.id)
                                {
                                    self.current = Some(fresh);
                                }
                            }
                            self.message=notice.unwrap_or_else(||"Decision recorded. Context delivery and compliance are tracked independently.".into());
                            if recorded_by_action
                                && sent_answer.as_ref().is_some_and(|(id, version)| {
                                    self.list().iter().any(|d| {
                                        d.id == *id
                                            && d.version > *version
                                            && d.resolution.as_ref().is_some_and(|r| {
                                                r.answered_version == Some(*version)
                                            })
                                            && d.status != "pending_human"
                                            && d.resolution.is_some()
                                    })
                                })
                            {
                                self.open = false;
                                self.quick_menu = false;
                                self.actions.open = false;
                                self.auto_after = Some(Instant::now() + Duration::from_secs(1));
                                self.message = "Response recorded. Delivery and verification are tracked separately.".into();
                            }
                        }
                    }
                    Err(error) => {
                        self.notice_success = false;
                        self.message = error;
                    }
                }
                self.submitting = false;
            }
        }
        if self.rx.is_none()
            && self
                .last
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(3))
        {
            if let Some(root) = root {
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(dm::poll_snapshot(&root).map_err(|e| e.to_string()));
                });
                self.rx = Some(rx);
                self.last = Some(Instant::now());
            }
        }
        if self.policy().human_question_min_risk == dm::Consultation::NeverAsk {
            let committed = self
                .current
                .as_ref()
                .and_then(|old| self.list().into_iter().find(|d| d.id == old.id))
                .is_some_and(|fresh| fresh.status != "pending_human");
            if self.open && !self.manual && committed {
                self.open = false;
            }
            return;
        }
        if !self.open && !busy && self.auto_after.is_none_or(|until| Instant::now() >= until) {
            if let Some(next) = self
                .list()
                .into_iter()
                .find(|d| d.status == "pending_human" && !self.deferred.contains(&Self::key(d)))
            {
                self.current = Some(next);
                self.message.clear();
                self.open = true;
                self.manual = false;
                self.scroll = 0;
                self.focus = 0;
            }
        }
    }
    pub fn prepare_gate(&mut self, decision: &crate::approval::Decision) {
        self.manual = true;
        self.open = true;
        if let Some(snapshot) = self.snapshot.as_ref() {
            self.actions.prepare_gate(decision, snapshot);
        }
        self.message="Review the approver identity and role. Tab to Send, then Enter, requests independent approval; it does not invent a vote.".into();
    }
    pub fn show(&mut self) {
        self.replacing_response = None;
        self.reviewing_patch = false;
        self.reviewing_supervisor_proposal = false;
        self.current = self
            .list()
            .into_iter()
            .find(|d| Self::inbox_pending(&d.status))
            .or_else(|| self.list().pop());
        self.open = true;
        self.manual = true;
        self.scroll = 0;
        self.focus = 0;
    }
    fn can_respond(&self, decision: &dm::Decision) -> bool {
        decision.accepts_human_response()
            && (decision.resolution.is_none()
                || self.replacing_response.as_deref() == Some(Self::key(decision).as_str()))
            && (self.manual || self.policy().human_question_min_risk != dm::Consultation::NeverAsk)
    }
    fn can_replace_response(&self, decision: &dm::Decision) -> bool {
        self.manual && decision.resolution.is_some() && decision.accepts_human_response()
    }
    fn replace_response(&mut self) {
        let Some(decision) = self
            .current
            .as_ref()
            .filter(|d| self.can_replace_response(d))
        else {
            return;
        };
        let resolution = decision.resolution.as_ref().unwrap();
        let key = Self::key(decision);
        self.drafts.entry(key.clone()).or_insert_with(|| Draft {
            instruction_scope: resolution.instruction_scope,
            response_mode: Some(dm::AnswerMode::Custom),
            text: resolution.text.clone(),
            artifacts: resolution.artifacts.clone(),
            effects: serde_json::from_value(json!(if resolution.effects.is_empty() {
                "auto"
            } else {
                &resolution.effects
            }))
            .unwrap_or_default(),
            ..Default::default()
        });
        self.replacing_response = Some(key);
        self.message = "Editing a new response version. Previous text remains in history. Nothing is sent until Send.".into();
        self.focus_control(interaction::Control::Note);
        self.save_drafts();
    }
    fn inbox_pending(status: &str) -> bool {
        matches!(
            status,
            "pending_human" | "blocked_external" | "awaiting_publication"
        )
    }
    fn inbox_entries(&self, history: bool) -> impl Iterator<Item = &Value> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot["decisions"].as_array())
            .into_iter()
            .flatten()
            .filter(move |decision| {
                // Stalled intermediate decisions are surfaced as pending: no
                // native step will move them on without the operator.
                let stalled =
                    dm::watchdog::stall_reason_json(decision, chrono::Utc::now()).is_some();
                decision["status"]
                    .as_str()
                    .is_some_and(|status| (Self::inbox_pending(status) || stalled) != history)
            })
    }
    pub(crate) fn inbox_rows(&self, history: bool) -> Vec<dm::Decision> {
        self.inbox_entries(history)
            .filter_map(|decision| serde_json::from_value(decision.clone()).ok())
            .collect()
    }
    pub(crate) fn show_exact(&mut self, decision: dm::Decision) {
        self.show();
        self.current = Some(decision);
    }
    pub(crate) fn pending_task_index(&self, tasks: &[String]) -> Option<usize> {
        self.inbox_entries(false).position(|d| {
            d["request"]["task_id"]
                .as_str()
                .is_some_and(|id| tasks.iter().any(|task| task == id))
        })
    }
    pub fn pending(&self) -> usize {
        self.inbox_entries(false).count()
    }
    fn navigation_key(&mut self, key: KeyCode) -> Option<Action> {
        self.save_drafts();
        if key == KeyCode::Home {
            self.actions.show();
            self.manual = true;
            return None;
        }
        if self.actions.open {
            if key == KeyCode::PageUp {
                self.scroll = self.scroll.saturating_sub(8);
                return None;
            }
            if key == KeyCode::PageDown {
                self.scroll = self.scroll.saturating_add(8);
                return None;
            }
            let snapshot = self.snapshot.clone().unwrap_or_default();
            let result = self.actions.keyboard(key, self.current.as_ref(), &snapshot);
            if let Some(Action::SetArtifact(reference)) = &result {
                if let Some(d) = &self.current {
                    let draft = self.drafts.entry(Self::key(d)).or_default();
                    if !draft.artifacts.contains(reference) {
                        draft.artifacts.push(reference.clone());
                    }
                }
                self.actions.open = false;
                self.save_drafts();
                return None;
            }
            if let Some(Action::SetEffects(effects)) = result {
                if let Some(d) = &self.current {
                    let draft = self.drafts.entry(Self::key(d)).or_default();
                    draft.effects = effects;
                    draft.apply_patch = false;
                }
                self.actions.open = false;
                self.save_drafts();
                return None;
            }
            self.save_drafts();
            return result;
        }
        if key == KeyCode::Esc {
            if let Some(d) = &self.current {
                self.deferred.insert(Self::key(d));
            }
            self.open = false;
            return None;
        }
        match key {
            KeyCode::PageUp => {
                self.scroll = self.scroll.saturating_sub(8);
                return None;
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_add(8);
                return None;
            }
            _ => {}
        }
        None
    }
    fn form_command(&mut self, command: DecisionCommand) -> Option<Action> {
        self.save_drafts();
        if command == DecisionCommand::Inspect {
            if let Some(d) = &self.current {
                return Some(Action::InspectContext(d.request.task_id.clone()));
            }
            return None;
        }
        if command == DecisionCommand::NextDecision {
            self.inspected_contexts = None;
            let list = self.list();
            if !list.is_empty() {
                let i = self
                    .current
                    .as_ref()
                    .and_then(|c| list.iter().position(|d| d.id == c.id))
                    .map(|i| (i + 1) % list.len())
                    .unwrap_or(0);
                self.current = Some(list[i].clone());
                self.feedback = false;
            }
            return None;
        }
        if command == DecisionCommand::Feedback {
            self.feedback = true;
            self.message =
                "New project direction: type your text, then Tab to Send and Enter to record it"
                    .into();
            return None;
        }
        let name = if self.feedback {
            "feedback".into()
        } else {
            self.current.as_ref().map(Self::key).unwrap_or_default()
        };
        if !self.feedback && !self.current.as_ref().is_some_and(|d| self.can_respond(d)) {
            return None;
        }
        if !self.feedback && self.is_supervisor_proposal_request() {
            if command == DecisionCommand::TogglePatch {
                self.review_supervisor_proposal();
                return None;
            }
            if matches!(
                command,
                DecisionCommand::Submit | DecisionCommand::Challenge
            ) && !self.supervisor_approval_ready()
            {
                self.message = "Review and accept the complete current proposal before sending approval or preparing its signature. Your draft is kept.".into();
                self.focus_control(interaction::Control::Proposal);
                return None;
            }
        }
        let draft = self.drafts.entry(name).or_default();
        if self.feedback {
            if command == DecisionCommand::Submit {
                return Some(Action::Feedback(draft.text.clone()));
            }
            return None;
        }
        let Some(current) = &self.current else {
            return None;
        };
        if matches!(
            command,
            DecisionCommand::Submit | DecisionCommand::Challenge
        ) && draft.answer_mode() == dm::AnswerMode::Custom
        {
            let attestation = draft.fields.remove("__attestation");
            draft.make_custom();
            if let Some(value) = attestation {
                draft.fields.insert("__attestation".into(), value);
            }
        }
        if command == DecisionCommand::Challenge {
            let mut fields = draft.fields.clone();
            fields.remove("__attestation");
            let conditions = match condition_fields(&fields) {
                Ok(v) => v,
                Err(error) => {
                    self.message = error;
                    return None;
                }
            };
            fields.retain(|key, _| !key.starts_with("__condition_"));
            return Some(Action::Challenge {
                id: current.id.clone(),
                version: current.version,
                input: dm::AnswerInput {
                    instruction_scope: draft.effective_instruction_scope(),
                    response_mode: Some(draft.answer_mode()),
                    conditions,
                    artifacts: draft.artifacts.clone(),
                    effects: draft.effects,
                    patch: None,
                    text: response_text(&current.request, draft),
                    option: current
                        .request
                        .options
                        .get(draft.option.wrapping_sub(1))
                        .map(|o| o.id.clone()),
                    advisory: draft.advisory,
                    apply_patch: draft.apply_patch,
                    outcome: draft.outcome,
                    fields,
                    attestation: None,
                },
            });
        }
        if command == DecisionCommand::TogglePatch {
            let selected = draft
                .option
                .checked_sub(1)
                .and_then(|i| current.request.options.get(i))
                .map(|o| o.id.as_str());
            if current.request.patch_for(selected).is_some() && !draft.advisory {
                draft.response_mode = Some(dm::AnswerMode::Structured);
                draft.apply_patch = !draft.apply_patch;
                draft.effects = dm::AnswerEffects::Auto;
            }
            return None;
        }
        match command {
            DecisionCommand::ToggleAdvisory => draft.advisory = !draft.advisory,
            DecisionCommand::Submit => {
                let option = draft
                    .option
                    .checked_sub(1)
                    .and_then(|i| current.request.options.get(i));
                let text = response_text(&current.request, draft);
                if text.trim().is_empty() {
                    self.message = "Choose an option with Tab or enter an answer".into();
                    return None;
                }
                return Some(Action::Answer {
                    instruction_scope: draft.effective_instruction_scope(),
                    response_mode: draft.answer_mode(),
                    artifacts: draft.artifacts.clone(),
                    id: current.id.clone(),
                    version: current.version,
                    text,
                    option: option.map(|o| o.id.clone()),
                    advisory: draft.advisory,
                    fields: draft.fields.clone(),
                    apply_patch: draft.apply_patch,
                    outcome: draft.outcome,
                    effects: draft.effects,
                });
            }
            _ => {}
        }
        None
    }
    pub fn submit(&mut self, root: PathBuf, client_id: String, action: Action) {
        self.save_drafts();
        if self.submitting {
            self.message = "An action is already being recorded. Your draft is kept.".into();
            return;
        }
        self.answer_in_flight = match &action {
            Action::Answer { id, version, .. } => Some((id.clone(), *version)),
            Action::Approval { apply: true, .. } => {
                self.current.as_ref().map(|d| (d.id.clone(), d.version))
            }
            _ => None,
        };
        // Replace an obsolete read-only poll instead of losing the user's Send.
        // The native mutation still checks the exact request version and authority.
        self.rx = None;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        self.submitting = !matches!(action, Action::InspectContext(_));
        self.message = "Recording… your draft is preserved".into();
        std::thread::spawn(move || {
            let result = (|| -> macc_core::Result<Value> {
                if let Action::InspectContext(task) = &action {
                    let (store, plan) = dm::inspect_plan(&root)?;
                    let mut snapshot = dm::snapshot(&root)?;
                    snapshot["inspected_contexts"] = json!(store.context_history(&plan.id, task)?);
                    return Ok(snapshot);
                }
                gate_owner_action(
                    &ClientContext {
                        client_id,
                        project_root: root.clone(),
                    },
                    &ProcessHandle {
                        kind: ProcessKind::Project,
                        project_root: root.clone(),
                        pid: None,
                    },
                )?;
                let actor = macc_core::service::coordinator_workflow::operator_identity(&root);
                if actor.is_empty() {
                    return Err(dm::error(
                        "Configure Git user.name/user.email for local attribution",
                    ));
                }
                if let Action::Policy(p) = action {
                    return run_operator(
                        &root,
                        dm::OperatorIntent::Configure { policy: p },
                        None,
                        false,
                        &actor,
                    );
                }
                let p = dm::policy(&root)?;
                let (mut store, plan) = dm::inspect_plan(&root)?;
                match action {
                    Action::SetArtifact(_) => unreachable!(),
                    Action::ArtifactAdd {
                        path,
                        label,
                        media_type,
                    } => {
                        if std::fs::metadata(&path)
                            .map_err(|e| dm::error(e.to_string()))?
                            .len()
                            > p.max_request_bytes as u64
                        {
                            return Err(dm::error("Evidence exceeds configured byte budget"));
                        }
                        let bytes = std::fs::read(&path).map_err(|e| dm::error(e.to_string()))?;
                        let data = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
                        let a = store.add_artifact(&plan.id, &label, &media_type, &data, &actor)?;
                        let mut snapshot = dm::snapshot(&root)?;
                        snapshot["operator_notice"]=json!(format!("Evidence {} retained as {}. Home > Attach retained evidence adds it to the unsent response.",a.label,a.digest));
                        return Ok(snapshot);
                    }
                    Action::Answer {
                        instruction_scope,
                        response_mode,
                        artifacts,
                        id,
                        version,
                        text,
                        option,
                        advisory,
                        mut fields,
                        apply_patch,
                        outcome,
                        effects,
                    } => {
                        let conditions = condition_fields(&fields).map_err(dm::error)?;
                        fields.retain(|key, _| !key.starts_with("__condition_"));
                        let attestation = fields
                            .remove("__attestation")
                            .filter(|s| !s.trim().is_empty())
                            .map(|s| serde_json::from_str(&s).map_err(|e| dm::error(e.to_string())))
                            .transpose()?;
                        return run_operator(
                            &root,
                            dm::OperatorIntent::Answer {
                                id,
                                version,
                                input: dm::AnswerInput {
                                    instruction_scope,
                                    response_mode: Some(response_mode),
                                    conditions,
                                    artifacts,
                                    effects,
                                    patch: None,
                                    attestation: attestation.clone(),
                                    text,
                                    option,
                                    advisory,
                                    fields,
                                    apply_patch,
                                    outcome,
                                },
                            },
                            attestation,
                            false,
                            &actor,
                        );
                    }
                    Action::Challenge { id, version, input } => {
                        let (owner, plan) = macc_core::prd_queue::decision_plan(&root, &id)?;
                        let d = owner.decision_in_scope(&plan, &id)?;
                        if d.version != version {
                            return Err(dm::error(
                                "Request changed; refresh before preparing a challenge",
                            ));
                        }
                        let file = root
                            .join(".macc/runtime/decisions/challenges")
                            .join(format!("{id}-{version}.json"));
                        macc_core::atomic_write(
                            &macc_core::ProjectPaths::from_root(&root),
                            &file,
                            &serde_json::to_vec_pretty(&dm::answer_challenge(&d, &input, &p))
                                .map_err(|e| dm::error(e.to_string()))?,
                        )?;
                        let mut snapshot = dm::snapshot(&root)?;
                        snapshot["inspected_contexts"] = json!({"approver_challenge_file":file,"challenge":dm::answer_challenge(&d,&input,&p)});
                        return Ok(snapshot);
                    }
                    Action::Feedback(text) => {
                        return run_operator(
                            &root,
                            dm::OperatorIntent::Feedback {
                                plan_id: plan.id.clone(),
                                task: "*".into(),
                                text,
                                advisory: false,
                            },
                            None,
                            false,
                            &actor,
                        )
                    }
                    Action::Operator {
                        intent,
                        proof,
                        challenge,
                    } => return run_operator(&root, intent, proof, challenge, &actor),
                    Action::Approval { ticket, apply } => {
                        let result = if apply {
                            store.apply_approval(&ticket, &actor)?
                        } else {
                            store.poll_approval(&ticket, &actor)?
                        };
                        let mut snapshot = dm::snapshot(&root)?;
                        snapshot["operator_notice"] = json!(result.message);
                        if let Some(value) = result.result {
                            if value.get("request").is_some() {
                                snapshot["selected_decision_id"] = value["id"].clone();
                            }
                        }
                        return Ok(snapshot);
                    }
                    Action::Probe { operation, version } => {
                        store.probe_operation(&plan.id, &operation, version)?;
                    }
                    Action::Policy(_) | Action::InspectContext(_) | Action::SetEffects(_) => {
                        unreachable!()
                    }
                }
                dm::snapshot(&root)
            })();
            let _ = tx.send(result.map_err(|e| e.to_string()));
        });
    }
}
impl Drop for Center {
    fn drop(&mut self) {
        self.save_drafts();
        for warning in self.draft_warnings() {
            eprintln!("{warning}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn center(mode: &str) -> Center {
        let d:dm::Decision=serde_json::from_value(json!({"id":"q","plan_id":"p","version":1,"status":"pending_human","effective_risk":"high","request":{"idempotency_key":"q","task_id":"A","question":"Which contract?","context":"Two consumers","recommendation":"Preserve the contract","investigated":["Read call sites"],"options":[{"id":"keep","label":"Keep","consequences":[]}],"recommended_option_id":"keep"},"resolution":null,"created_at":"2026-10-29T00:00:00Z","subject_digest":"digest"})).unwrap();
        let mut c = Center::default();
        c.snapshot =
            Some(json!({"policy":{"enabled":true,"human_question_min_risk":mode},"decisions":[d]}));
        c.show();
        c
    }
    #[test]
    fn enter_adds_newline_and_only_send_submits() {
        let mut c = center("high");
        assert!(c.key_event(KeyCode::Char('é')).is_none());
        assert!(c.key_event(KeyCode::Enter).is_none());
        assert_eq!(c.drafts["q@1"].text, "é\n");
        let Some(Action::Answer { text, .. }) = c.attempt_send(false) else {
            panic!("explicit Send must submit")
        };
        assert_eq!(text, "é\n");
    }
    #[test]
    fn escape_defers_and_keeps_draft() {
        let mut c = center("high");
        c.key_event(KeyCode::Char('x'));
        assert!(c.key_event(KeyCode::Esc).is_none());
        assert!(!c.open);
        assert!(c.deferred.contains("q@1"));
        assert_eq!(c.drafts["q@1"].text, "x");
    }
    #[test]
    fn physical_intervention_preserves_actual_result_and_offers_investigation() {
        let mut c = center("high");
        c.current.as_mut().unwrap().request.kind = "intervention".into();
        c.current.as_mut().unwrap().request.options.clear();
        c.set_response_mode(dm::InterventionResponse::Completed);
        let draft = c.drafts.entry("q@1".into()).or_default();
        draft.fields.insert("performed".into(), "yes".into());
        draft
            .fields
            .insert("result".into(), "Device USB-42\nready".into());
        match c.attempt_send(false).unwrap() {
            Action::Answer { text, fields, .. } => {
                assert_eq!(text, "Device USB-42\nready");
                assert_eq!(fields["performed"], "yes");
                assert_eq!(fields["result"], text);
            }
            _ => panic!("Expected explicit manual result"),
        }
        c.quick_menu = true;
        c.menu_index = 3;
        c.key_event(KeyCode::Enter);
        match c.attempt_send(false).unwrap() {
            Action::Answer {
                outcome,
                apply_patch,
                ..
            } => {
                assert_eq!(outcome, dm::AnswerOutcome::Investigate);
                assert!(!apply_patch);
            }
            _ => panic!("Expected explicit further investigation"),
        }
    }
    #[test]
    fn conditions_require_independently_checkable_evidence() {
        let mut fields = BTreeMap::from([(
            "__condition_description".into(),
            "Deliver verification".into(),
        )]);
        assert!(condition_fields(&fields).is_err());
        fields.insert("__condition_task".into(), "VERIFY-42".into());
        let conditions = condition_fields(&fields).unwrap();
        assert_eq!(conditions[0].task_id.as_deref(), Some("VERIFY-42"));
        assert_eq!(conditions[0].description, "Deliver verification");
    }
    #[test]
    fn full_autonomy_history_never_accepts_an_answer() {
        let mut c = center("never_ask");
        c.current.as_mut().unwrap().status = "resolved".into();
        assert!(c.key_event(KeyCode::Char('x')).is_none());
        assert!(c.attempt_send(false).is_none());
        assert!(c.drafts.get("q@1").is_none_or(|d| d.text.is_empty()));
    }
    #[test]
    fn dialog_renders_without_panicking_at_small_and_large_sizes() {
        for (w, h) in [(20, 6), (40, 12), (80, 24), (180, 50)] {
            let backend = ratatui::backend::TestBackend::new(w, h);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            let c = center("high");
            terminal.draw(|frame| c.draw(frame)).unwrap();
        }
    }
}

#[cfg(test)]
mod structured_tests {
    use super::*;
    fn center() -> Center {
        let d:dm::Decision=serde_json::from_value(json!({"id":"fields","plan_id":"p","version":1,"status":"pending_human","effective_risk":"high","request":{"idempotency_key":"f","task_id":"A","question":"Required evidence?","recommendation":"Keep compatibility","investigated":["Read sources"],"response_fields":[{"id":"reason","label":"Rationale","required":true,"multiline":true,"choices":[]}]},"resolution":null,"created_at":"2026-10-30T00:00:00Z","subject_digest":"s"})).unwrap();
        let mut c = Center::default();
        c.snapshot = Some(
            json!({"enabled":true,"policy":dm::Policy{enabled:true,..Default::default()},"decisions":[d]}),
        );
        c.show();
        c
    }
    #[test]
    fn structured_field_editing_keeps_answer_text_and_never_submits_on_newline() {
        let mut c = center();
        for ch in "Answer".chars() {
            c.key_event(KeyCode::Char(ch));
        }
        c.advanced_fields = true;
        c.drafts.entry("fields@1".into()).or_default().response_mode =
            Some(dm::AnswerMode::Structured);
        c.focus_control(interaction::Control::Field(0));
        for ch in "Evidence".chars() {
            c.key_event(KeyCode::Char(ch));
        }
        assert!(c.key_event(KeyCode::Enter).is_none());
        match c.attempt_send(false).unwrap() {
            Action::Answer {
                text,
                fields,
                apply_patch,
                ..
            } => {
                assert_eq!(text, "Answer");
                assert_eq!(fields["reason"], "Evidence\n");
                assert!(!apply_patch);
            }
            _ => panic!("expected explicit answer"),
        }
    }
    #[test]
    fn resize_and_scrolling_preserve_multiline_structured_draft() {
        let mut c = center();
        c.key_event(KeyCode::Char('é'));
        c.advanced_fields = true;
        c.drafts.entry("fields@1".into()).or_default().response_mode =
            Some(dm::AnswerMode::Structured);
        c.focus_control(interaction::Control::Field(0));
        c.key_event(KeyCode::Char('à'));
        c.key_event(KeyCode::PageDown);
        for (width, height) in [(24, 9), (40, 14), (100, 30)] {
            let backend = ratatui::backend::TestBackend::new(width, height);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal.draw(|f| c.draw(f)).unwrap();
        }
        match c.attempt_send(false).unwrap() {
            Action::Answer { text, fields, .. } => {
                assert_eq!(text, "é");
                assert_eq!(fields["reason"], "à");
            }
            _ => panic!("draft changed"),
        }
    }
}

fn run_operator(
    root: &std::path::Path,
    intent: dm::OperatorIntent,
    proof: Option<dm::Attestation>,
    challenge: bool,
    actor: &str,
) -> macc_core::Result<Value> {
    let mut store = dm::Store::open(root)?;
    let p = dm::policy(root)?;
    if challenge {
        let value = store.operator_challenge(&intent)?;
        let file = root
            .join(".macc/runtime/decisions/challenges")
            .join(format!(
                "{}.json",
                dm::digest(&intent).trim_start_matches("sha256:")
            ));
        macc_core::atomic_write(
            &macc_core::ProjectPaths::from_root(root),
            &file,
            &serde_json::to_vec_pretty(&value).map_err(|e| dm::error(e.to_string()))?,
        )?;
        let mut snapshot = dm::snapshot(root)?;
        snapshot["inspected_contexts"] = json!({"approver_challenge_file":file,"challenge":value});
        snapshot["operator_notice"] =
            json!("Exact action challenge prepared; no action was applied");
        return Ok(snapshot);
    }
    if p.trust_mode == "secure_approval" && proof.is_none() && dm::broker_available(&p) {
        let ticket = store.begin_approval(intent, actor)?;
        let mut snapshot = dm::snapshot(root)?;
        snapshot["operator_notice"]=json!(format!("Independent approval {}: {}. More actions > Independent approval requests opens its page/status. Your draft remains unsent.",ticket.status,ticket.message));
        return Ok(snapshot);
    }
    let result = store.apply_operator(&intent, proof.as_ref(), actor)?;
    let mut snapshot = dm::snapshot(root)?;
    snapshot["operator_notice"] =
        json!("Response recorded. Delivery, acknowledgement and effects are tracked separately in the inbox.");
    if result.get("request").is_some() {
        snapshot["selected_decision_id"] = result["id"].clone();
    }
    Ok(snapshot)
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    #[test]
    fn withdrawal_requires_activating_send_and_retains_multiline_reason() {
        let mut c = super::tests::center("high");
        c.key_event(KeyCode::Home);
        assert!(c.key_event(KeyCode::Tab).is_none());
        c.key_event(KeyCode::Down);
        c.key_event(KeyCode::Enter);
        for ch in "Obsolete".chars() {
            assert!(c.key_event(KeyCode::Char(ch)).is_none());
        }
        assert!(c.key_event(KeyCode::Enter).is_none());
        c.key_event(KeyCode::Tab);
        let Some(Action::Operator {
            intent:
                dm::OperatorIntent::Withdraw {
                    id,
                    version,
                    reason,
                },
            ..
        }) = c.key_event(KeyCode::Enter)
        else {
            panic!("expected explicit versioned withdrawal")
        };
        assert_eq!(id, "q");
        assert_eq!(version, 1);
        assert_eq!(reason, "Obsolete\n");
    }
    #[test]
    fn terminal_fallback_keeps_explicit_send_and_escape_visible_after_resize() {
        let mut c = super::tests::center("high");
        c.key_event(KeyCode::Char('é'));
        c.key_event(KeyCode::Enter);
        for (width, height) in [(20, 6), (28, 8), (80, 24)] {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| c.draw(f)).unwrap();
            let rendered = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(rendered.contains("Enter"), "{width}x{height}: {rendered}");
            assert!(rendered.contains("Esc"));
        }
        assert_eq!(c.drafts["q@1"].text, "é\n");
    }
    #[test]
    fn alternative_patch_acceptance_and_replanning_are_discoverable_separate_actions() {
        let mut c = super::tests::center("high");
        let d = c.current.as_mut().unwrap();
        d.request.options.push(serde_json::from_value(json!({"id":"b","label":"Alternative B","proposed_patch":{"plan_id":"p","base_graph_version":1,"idempotency_key":"b","reason":"Alternative","operations":[{"op":"add_task","task":{"id":"B"}}]}})).unwrap());
        c.drafts.entry("q@1".into()).or_default().response_mode = Some(dm::AnswerMode::Structured);
        c.focus_control(interaction::Control::Option);
        c.key_event(KeyCode::Right);
        c.key_event(KeyCode::Right);
        c.reviewing_patch = true;
        c.patch_accept = true;
        c.key_event(KeyCode::Enter);
        let Some(Action::Answer {
            option,
            apply_patch,
            ..
        }) = c.attempt_send(false)
        else {
            panic!("missing answer")
        };
        assert_eq!(option.as_deref(), Some("b"));
        assert!(apply_patch);
    }
}

fn interaction_fields(kind: &str) -> Vec<dm::ResponseField> {
    let mut fields = Vec::new();
    if kind == "intervention" {
        fields.push(dm::ResponseField {
            id: "performed".into(),
            label: "I performed the requested action".into(),
            required: true,
            multiline: false,
            choices: vec!["yes".into(), "no".into()],
        });
        fields.push(dm::ResponseField {
            id: "result".into(),
            label: "Actual observed result / output".into(),
            required: true,
            multiline: true,
            choices: vec![],
        });
    }
    for (id, label) in [
        ("description", "Approval condition (optional)"),
        ("task", "Condition verification task ID"),
        ("path", "Condition evidence path"),
        ("digest", "Expected evidence SHA-256"),
    ] {
        fields.push(dm::ResponseField {
            id: format!("__condition_{id}"),
            label: label.into(),
            required: false,
            multiline: true,
            choices: vec![],
        });
    }
    fields
}
fn condition_fields(
    fields: &BTreeMap<String, String>,
) -> Result<Vec<dm::ApprovalCondition>, String> {
    let get = |key: &str| {
        fields
            .get(&format!("__condition_{key}"))
            .filter(|s| !s.trim().is_empty())
            .cloned()
    };
    let Some(description) = get("description") else {
        return Ok(Vec::new());
    };
    let task_id = get("task");
    let source_path = get("path");
    let source_digest = get("digest");
    if task_id.is_none() && source_path.is_none() {
        return Err(
            "An approval condition needs a verification task or exact evidence path/hash".into(),
        );
    }
    Ok(vec![dm::ApprovalCondition {
        id: "operator-condition".into(),
        description,
        task_id,
        source_path,
        source_digest,
    }])
}

// Render only explicitly entered values; no model invocation or inferred action.
fn response_text(request: &dm::Request, draft: &Draft) -> String {
    if !draft.text.trim().is_empty() {
        return draft.text.clone();
    }
    if draft.answer_mode() == dm::AnswerMode::Custom {
        return String::new();
    }
    if request.kind == "intervention" {
        let mode = dm::intervention_response(
            request,
            draft
                .option
                .checked_sub(1)
                .and_then(|i| request.options.get(i))
                .map(|o| o.id.as_str()),
            &draft.fields,
        )
        .unwrap_or(dm::InterventionResponse::Custom);
        return if mode == dm::InterventionResponse::Completed {
            draft.fields.get("result").cloned().unwrap_or_default()
        } else if mode == dm::InterventionResponse::Custom {
            draft
                .option
                .checked_sub(1)
                .and_then(|i| request.options.get(i))
                .map(|option| option.label.clone())
                .unwrap_or_default()
        } else {
            mode.label().into()
        };
    }
    if let Some(option) = draft
        .option
        .checked_sub(1)
        .and_then(|i| request.options.get(i))
    {
        return option.label.clone();
    }
    if matches!(request.kind.as_str(), "approval" | "authorization") {
        return String::new();
    }
    let chosen = request
        .response_fields
        .iter()
        .filter_map(|f| {
            draft
                .fields
                .get(&f.id)
                .filter(|v| !f.choices.is_empty() && f.choices.contains(v))
                .map(|v| (f.label.as_str(), v.as_str()))
        })
        .collect::<Vec<_>>();
    if chosen.len() == 1 {
        chosen[0].1.into()
    } else {
        chosen
            .iter()
            .map(|(label, value)| format!("{label}: {value}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}
fn compact_question(text: &str) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.chars().count() <= 200 {
        return normalized;
    }
    let prefix = normalized.chars().take(197).collect::<String>();
    format!(
        "{}…",
        prefix
            .rsplit_once(' ')
            .map(|(head, _)| head)
            .unwrap_or(&prefix)
    )
}
