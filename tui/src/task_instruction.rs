//! A change request is supervisor input, never evidence that a check passed.
use super::*;
use macc_core::coordinator::decisions as dm;
use macc_core::process_ownership::{ProcessHandle, ProcessKind};
use macc_core::service::process_ownership_gate::{gate_owner_action, ClientContext};
use std::{path::PathBuf, sync::mpsc};

#[cfg(test)]
mod tests;
mod view;

#[derive(Default)]
struct Editor {
    text: String,
    cursor: usize,
}
impl Editor {
    fn key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Char(c) => {
                self.text.insert(self.cursor, c);
                self.cursor += c.len_utf8();
            }
            KeyCode::Enter => self.key(KeyCode::Char('\n')),
            KeyCode::Left | KeyCode::Backspace => {
                if let Some((previous, _)) = self.text[..self.cursor].char_indices().next_back() {
                    if key == KeyCode::Backspace {
                        self.text.drain(previous..self.cursor);
                    }
                    self.cursor = previous;
                }
            }
            KeyCode::Right | KeyCode::Delete => {
                if let Some(c) = self.text[self.cursor..].chars().next() {
                    if key == KeyCode::Delete {
                        self.text.drain(self.cursor..self.cursor + c.len_utf8());
                    } else {
                        self.cursor += c.len_utf8();
                    }
                }
            }
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            _ => {}
        }
    }
}

#[derive(Default)]
struct Draft {
    scope: dm::InstructionScope,
    instruction: Editor,
    evidence: Editor,
    receipt: Option<String>,
    error: Option<String>,
}
struct Target {
    root: PathBuf,
    plan_id: String,
    graph_version: u64,
    task: String,
    reason: String,
    /// The selected task waits on a decision owned by another task.
    route: Option<dm::InstructionRoute>,
    /// The other possible recipient (task, blocker) when the route redirects.
    alternative: Option<(String, String)>,
}
impl Target {
    fn key(&self) -> String {
        format!("{}:{}:{}", self.root.display(), self.plan_id, self.task)
    }
}

#[derive(Default)]
pub(crate) struct Panel {
    pub open: bool,
    target: Option<Target>,
    drafts: BTreeMap<String, Draft>,
    field: usize,
    pending: Option<mpsc::Receiver<(String, Result<String, String>)>>,
}
impl Panel {
    pub fn paste(&mut self, text: &str) {
        if !self.editing() {
            return;
        }
        let draft = self
            .drafts
            .get_mut(&self.target.as_ref().unwrap().key())
            .unwrap();
        let editor = if self.field == 0 {
            &mut draft.instruction
        } else {
            &mut draft.evidence
        };
        editor.text.insert_str(editor.cursor, text);
        editor.cursor += text.len();
        draft.error = None;
    }
    fn draft(&self) -> Option<&Draft> {
        self.target.as_ref().and_then(|t| self.drafts.get(&t.key()))
    }
    pub fn editing(&self) -> bool {
        self.open
            && self.field < 2
            && self.pending.is_none()
            && self.draft().is_some_and(|d| d.receipt.is_none())
    }
    pub fn can_send(&self) -> bool {
        self.open
            && self.pending.is_none()
            && self
                .draft()
                .is_some_and(|d| d.receipt.is_none() && !d.instruction.text.trim().is_empty())
    }
    /// Fields and buttons: instruction, evidence, send, later, scope and,
    /// when the decision belongs to another task, the recipient switch.
    fn fields(&self) -> usize {
        if self
            .target
            .as_ref()
            .is_some_and(|t| t.alternative.is_some())
        {
            6
        } else {
            5
        }
    }
    fn switch_recipient(&mut self) {
        let Some(target) = self.target.as_mut() else {
            return;
        };
        let Some((task, reason)) = target.alternative.take() else {
            return;
        };
        let previous = (
            std::mem::replace(&mut target.task, task),
            std::mem::replace(&mut target.reason, reason),
        );
        target.alternative = Some(previous);
        let key = target.key();
        self.drafts.entry(key).or_default();
    }
    pub fn key(&mut self, key: KeyCode) -> bool {
        let fields = self.fields();
        match key {
            KeyCode::Esc => self.open = false,
            KeyCode::Tab => self.field = (self.field + 1) % fields,
            KeyCode::BackTab => self.field = (self.field + fields - 1) % fields,
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right
                if self.field == 5
                    && self.pending.is_none()
                    && self.draft().is_some_and(|d| d.receipt.is_none()) =>
            {
                self.switch_recipient();
            }
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right
                if self.field == 4
                    && self.pending.is_none()
                    && self.draft().is_some_and(|d| d.receipt.is_none()) =>
            {
                let draft = self
                    .drafts
                    .get_mut(&self.target.as_ref().unwrap().key())
                    .unwrap();
                draft.scope = if draft.scope == dm::InstructionScope::Task {
                    dm::InstructionScope::Project
                } else {
                    dm::InstructionScope::Task
                };
            }
            KeyCode::Enter
                if self.field == 2 && self.draft().is_some_and(|d| d.receipt.is_some()) =>
            {
                self.drafts
                    .insert(self.target.as_ref().unwrap().key(), Draft::default());
                self.field = 0;
            }
            KeyCode::Enter if self.field == 2 => return self.can_send(),
            KeyCode::Enter if self.field == 3 => self.open = false,
            _ if self.editing() => {
                let draft = self
                    .drafts
                    .get_mut(&self.target.as_ref().unwrap().key())
                    .unwrap();
                let editor = if self.field == 0 {
                    &mut draft.instruction
                } else {
                    &mut draft.evidence
                };
                editor.key(key);
                draft.error = None;
            }
            _ => {}
        }
        false
    }
    pub fn poll(&mut self) {
        let Some(rx) = &self.pending else { return };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => (
                self.target.as_ref().map(Target::key).unwrap_or_default(),
                Err(
                    "Recording interrupted. Inspect Inbox before retrying; your draft is kept."
                        .into(),
                ),
            ),
        };
        self.pending = None;
        if let Some(draft) = self.drafts.get_mut(&result.0) {
            match result.1 {
                Ok(receipt) => draft.receipt = Some(receipt),
                Err(error) => draft.error = Some(error),
            }
        }
    }
}

impl AppState {
    pub(crate) fn open_task_instruction(&mut self) {
        let result = (|| -> macc_core::Result<Target> {
            self.gate_project_mutation()?;
            let task = self
                .selected_live_task()
                .filter(|t| t.workflow_state == macc_core::coordinator::WorkflowState::Blocked)
                .ok_or_else(|| dm::error("Select a blocked task to request a change"))?;
            let root = self
                .project_paths
                .as_ref()
                .ok_or_else(|| dm::error("Open a MACC project first"))?
                .root
                .clone();
            if !dm::policy(&root)?.enabled {
                return Err(dm::error("Decision management is disabled. Review and enable it with `macc decisions config --enabled true`. No task was unblocked."));
            }
            let (_, plan) = dm::inspect_plan(&root)?;
            let registry = dm::registry_for_plan(&root, &plan)?;
            let blocker = |id: &str| {
                registry
                    .find_task(id)
                    .and_then(|t| t.task_runtime.last_error_message.clone())
                    .unwrap_or_default()
            };
            let reason = blocker(&task.task_id);
            // An instruction about another task's decision goes to that task
            // by default; the form says so and can switch back.
            let route = dm::instruction_route(&root, &task.task_id).ok().flatten();
            let (task_id, reason, alternative) = match &route {
                Some(r) if r.owner_blocked => (
                    r.owner_task.clone(),
                    blocker(&r.owner_task),
                    Some((task.task_id.clone(), reason)),
                ),
                _ => (task.task_id.clone(), reason, None),
            };
            Ok(Target {
                root,
                plan_id: plan.id,
                graph_version: plan.graph_version,
                task: task_id,
                reason,
                route,
                alternative,
            })
        })();
        match result {
            Ok(target) if self.task_instruction.pending.is_none() => {
                self.task_instruction
                    .drafts
                    .entry(target.key())
                    .or_default();
                self.task_instruction.target = Some(target);
                self.task_instruction.field = 0;
                self.task_instruction.open = true;
            }
            Ok(_) => self.task_instruction.open = true,
            Err(error) => self.set_status(
                UiStatusLevel::Warning,
                error.to_string(),
                Some(Duration::from_secs(8)),
            ),
        }
    }

    pub(crate) fn submit_task_instruction(&mut self) {
        if !self.task_instruction.can_send() {
            return;
        }
        let panel = &mut self.task_instruction;
        let target = panel.target.as_ref().unwrap();
        let key = target.key();
        let draft = panel.drafts.get_mut(&key).unwrap();
        draft.error = None;
        let instruction = draft.instruction.text.clone();
        let evidence = draft.evidence.text.clone();
        let scope = draft.scope;
        let root = target.root.clone();
        let task = target.task.clone();
        let plan_id = target.plan_id.clone();
        let version = target.graph_version;
        let client_id = self.client_context.client_id.clone();
        let (tx, rx) = mpsc::channel();
        panel.pending = Some(rx);
        std::thread::spawn(move || {
            let result = (|| -> macc_core::Result<String> {
                gate_owner_action(&ClientContext { client_id, project_root: root.clone() },
                    &ProcessHandle { kind: ProcessKind::Project, project_root: root.clone(), pid: None })?;
                let (_, plan) = dm::inspect_plan(&root)?;
                if plan.id != plan_id || plan.graph_version != version {
                    return Err(dm::error("The task plan changed. Close and reopen this form to review the current task before sending; your draft is kept."));
                }
                let store = dm::Store::open(&root)?;
                if store.plans()?.iter().any(|other| {
                    other.id != plan_id
                        && other.graph["tasks"].as_array().is_some_and(|tasks| {
                            tasks.iter().any(|entry| entry["id"].as_str() == Some(task.as_str()))
                        })
                }) {
                    return Err(dm::error("This task ID also exists in another PRD. Instructions currently support only unambiguous active-plan tasks. A retained-plan selector is not available; open the plan-scoped decision in Inbox instead. Your draft is kept."));
                }
                let receipt = dm::submit_instruction(&root, &task, &instruction, &evidence, scope)?;
                let decision = &receipt.decision;
                let notice = receipt.notice().map(|n| format!(" {n}")).unwrap_or_default();
                if decision.resolution.is_none() {
                    return Ok(format!("Instruction draft saved: {} v{}. Open Inbox to approve the exact response with the configured broker or an independent signature. No response was transmitted; the task remains blocked.{notice}", decision.id, decision.version));
                }
                Ok(format!("Instruction recorded for {task}: {} v{} ({}). No task was unblocked or verification declared successful. Track delivery, acknowledgement and applied effects in Inbox. If the supervisor is stopped, start it with `macc supervisor start`.{notice}", decision.id, decision.version, decision.status))
            })().map_err(|e| e.to_string());
            let _ = tx.send((key, result));
        });
    }
}
