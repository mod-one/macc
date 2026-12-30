use crate::commands::{AppContext, Command};
use macc_core::ops_motif::{
    failure::{apply_failure_action, FailureAction},
    get_failure_summary,
};
use macc_core::Result;

pub struct FailureCommand {
    _app: AppContext,
    subcommand: FailureCommands,
}

#[derive(clap::Subcommand, Clone, Debug)]
pub enum FailureCommands {
    /// List failed coordinator tasks
    List,
    /// Show detailed failure report for a task
    Show {
        /// ID of the failed task
        task_id: String,
    },
    /// Re-run task with the same or modified tools
    Retry {
        /// ID of the task to retry
        task_id: String,
        /// Optional tool override for the retry
        #[arg(long)]
        tool: Option<String>,
    },
    /// Hold failed work for manual review and preserve branches/artifacts
    Salvage {
        /// ID of the task to salvage
        task_id: String,
    },
    /// Record the operator review and release only the matching salvage hold
    Release {
        task_id: String,
        /// Hold ID from macc failure show
        #[arg(long)]
        hold: String,
        /// Findings from the manual inspection
        #[arg(long)]
        evidence: String,
    },
    /// Restore the failed worker from the latest Git backup bound to this task and claim
    Restore {
        /// ID of the task to restore
        task_id: String,
    },
    /// View generated diffs/patches for the task
    InspectDiff {
        /// ID of the task to inspect
        task_id: String,
    },
    /// Abandon a blocked task and clear its assignment after two confirmations
    Abandon {
        /// ID of the task to abandon
        task_id: String,
    },
}

impl FailureCommand {
    pub fn new(app: AppContext, subcommand: FailureCommands) -> Self {
        Self {
            _app: app,
            subcommand,
        }
    }
}

impl Command for FailureCommand {
    fn run(&self) -> Result<()> {
        let paths = self._app.project_paths()?;
        let config = self._app.canonical_config()?;

        match &self.subcommand {
            FailureCommands::List => {
                println!("Scanning coordinator state for failed tasks...");
                let registry = macc_core::ops_motif::load_task_registry(&paths, &config)?;
                let failed_tasks: Vec<_> = registry
                    .tasks
                    .iter()
                    .filter(|t| t.state == "blocked" || t.task_runtime.last_error_code.is_some())
                    .collect();
                if failed_tasks.is_empty() {
                    println!("No active failed tasks found in task_registry.");
                } else {
                    println!(
                        "{:<12} {:<30} {:<10} {:<15}",
                        "TASK ID", "TITLE", "ERROR", "RECOMMENDED"
                    );
                    println!("{:-<12} {:-<30} {:-<10} {:-<15}", "", "", "", "");
                    for task in failed_tasks {
                        let title = task.title.as_deref().unwrap_or("No Title");
                        let err_code = task
                            .task_runtime
                            .last_error_code
                            .as_deref()
                            .unwrap_or("E901");
                        let state = if task.manual_review_held() {
                            "manual_review"
                        } else {
                            &task.state
                        };
                        println!(
                            "{:<12} {:<30} {:<10} {:<15}",
                            task.id, title, err_code, state
                        );
                    }
                }
            }
            FailureCommands::Show { task_id } => {
                let summary = get_failure_summary(&paths, &config, task_id)?;
                println!("====================================================");
                println!("TASK FAILURE CARD: {}", summary.task_id);
                println!("====================================================");
                println!("Normalized Cause : {:?}", summary.normalized_cause);
                println!("Error Code       : {}", summary.error_code);
                println!(
                    "Retryable        : {}",
                    if summary.retryable { "YES" } else { "NO" }
                );
                println!("Last Safe State  : {}", summary.last_safe_state);
                println!(
                    "Worktree Path    : {}",
                    summary.affected_worktree.as_deref().unwrap_or("None")
                );
                println!("Recommended      : {}", summary.recommended_action);
                println!("----------------------------------------------------");
                println!("Guarded Actions  : {:?}", summary.guarded_actions);
                println!("====================================================");
            }
            FailureCommands::Retry { task_id, tool } => {
                change_failure(
                    &paths,
                    task_id,
                    FailureAction::Retry {
                        tool: tool.as_deref(),
                    },
                )?;
            }
            FailureCommands::Salvage { task_id } => {
                change_failure(&paths, task_id, FailureAction::Salvage)?;
            }
            FailureCommands::Release {
                task_id,
                hold,
                evidence,
            } => {
                change_failure(&paths, task_id, FailureAction::Release { hold, evidence })?;
            }
            FailureCommands::Restore { task_id } => {
                use crate::services::interaction::CliInteraction;
                use macc_core::service::interaction::InteractionHandler;

                crate::commands::gate_cli_mutation(&paths.root)?;
                let restored = macc_core::coordinator::repair_handoff::restore::restore_task(
                    &paths,
                    task_id,
                    |preview| {
                        println!("{preview}");
                        if !CliInteraction
                            .confirm_yes_no("Restore this worker's files and index [y/N]? ")?
                        {
                            return Ok(false);
                        }
                        let yes = CliInteraction.confirm_yes_no(
                            "Confirm replacement of the displayed changes [y/N]? ",
                        )?;
                        if yes {
                            crate::commands::gate_cli_mutation(&paths.root)?;
                        }
                        Ok(yes)
                    },
                )?;
                if let Some(undo) = restored {
                    println!("Restored worker files and index for {task_id}. Previous work preserved at {undo} and {undo}-index.");
                    macc_core::ops_motif::log_ops_action(&paths, "restore", task_id)?;
                } else {
                    println!("Restore cancelled.");
                }
            }
            FailureCommands::InspectDiff { task_id } => {
                let registry = macc_core::ops_motif::load_task_registry(&paths, &config)?;
                let task = registry.find_task(task_id).ok_or_else(|| {
                    macc_core::MaccError::Validation(format!("Task not found: {}", task_id))
                })?;

                let wt_dir = task
                    .worktree
                    .as_ref()
                    .and_then(|w| w.worktree_path.as_ref())
                    .map(|p| paths.root.join(p))
                    .unwrap_or_else(|| paths.root.clone());

                println!(
                    "Reading diffs for task {} in {}...",
                    task_id,
                    wt_dir.display()
                );

                let git_args = vec!["diff", "HEAD"];
                match macc_core::git::run_git_output_mapped(&wt_dir, &git_args, "inspect diff") {
                    Ok(out) => {
                        let stdout = String::from_utf8_lossy(&out.stdout);
                        if stdout.trim().is_empty() {
                            println!("No local changes found in worktree.");
                        } else {
                            println!("{}", stdout);
                        }
                    }
                    Err(e) => {
                        println!("Failed to read git diff: {}", e);
                    }
                }
            }
            FailureCommands::Abandon { task_id } => {
                change_failure(&paths, task_id, FailureAction::Abandon)?;
            }
        }
        Ok(())
    }
}

fn change_failure(
    paths: &macc_core::ProjectPaths,
    id: &str,
    action: FailureAction<'_>,
) -> Result<()> {
    crate::commands::gate_cli_mutation(&paths.root)?;
    let changed = apply_failure_action(paths, id, action, |prompt| {
        if !crate::confirm_yes_no(prompt)? {
            return Ok(false);
        }
        crate::commands::gate_cli_mutation(&paths.root)?;
        Ok(true)
    })?;
    if !changed {
        println!("Cancelled {} for task {id}.", action.name());
        return Ok(());
    }
    match action {
        FailureAction::Retry { .. } => {
            println!("Retry scheduled for task {id}. Resume the coordinator to continue.")
        }
        FailureAction::Salvage => {
            println!("Work preserved for task {id}. Held for manual review. See `macc failure show {id}`.")
        }
        FailureAction::Release {..} => println!("Review recorded for task {id}. Hold released. The original failure remains blocked for normal recovery."),
        FailureAction::Abandon => println!("Task {id} marked as abandoned."),
    }
    Ok(())
}
