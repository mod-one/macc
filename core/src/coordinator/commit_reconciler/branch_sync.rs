//! Discovery is read-only. Publication requires an attributed range and a verified merge tree.
use super::*;
use crate::coordinator::{
    delivery_evidence, helpers::now_iso_coordinator, integration::IntegrationWorktree,
};
use crate::coordinator_storage::CoordinatorReader;

mod receipt;
pub(crate) use receipt::recover_pending;

struct Candidate {
    branch: String,
    base: String,
    head: String,
    commits: Vec<GitCommitInfo>,
    deliveries: BTreeMap<String, (String, String)>,
    ids: Vec<String>,
}

fn local_heads(root: &Path) -> Result<BTreeMap<String, String>> {
    let output = git::run_git_output_mapped(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:lstrip=2) %(objectname)",
            "refs/heads",
        ],
        "list local branches and revisions",
    )?;
    if !output.status.success() {
        return Err(MaccError::Validation(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    let refs = std::str::from_utf8(&output.stdout)
        .map_err(|_| MaccError::Validation("Cannot identify a non-UTF-8 branch".into()))?;
    refs.lines()
        .map(|line| {
            line.split_once(' ')
                .map(|(name, oid)| (name.to_owned(), oid.to_owned()))
                .ok_or_else(|| MaccError::Validation("Invalid branch listing".into()))
        })
        .collect()
}

impl Candidate {
    fn discover(root: &Path, branch: String, base: &str, head: String) -> Result<Option<Self>> {
        let commits = read_commit_range_at(root, Some(base), &head)?;
        let mut deliveries = BTreeMap::new();
        for commit in &commits {
            if let Some(id) = crate::commit_completion::task_id(&commit.full_message) {
                deliveries
                    .entry(id)
                    .or_insert_with(|| (commit.sha.clone(), commit.subject.clone()));
            }
        }
        if deliveries.is_empty() && !branch_is_macc_managed(&branch) {
            return Ok(None);
        }
        let ids = deliveries.keys().cloned().collect();
        Ok(Some(Self {
            branch,
            base: base.into(),
            head,
            commits,
            deliveries,
            ids,
        }))
    }

    fn result(&self, status: SyncBranchStatus, detail: Option<String>) -> SyncBranchResult {
        SyncBranchResult {
            branch: self.branch.clone(),
            discovered_task_ids: self.ids.clone(),
            merged_task_ids: if status == SyncBranchStatus::Merged {
                self.ids.clone()
            } else {
                Vec::new()
            },
            status,
            paths: Vec::new(),
            detail,
        }
    }

    fn refusal(
        &self,
        root: &Path,
        status: SyncBranchStatus,
        reason: impl std::fmt::Display,
    ) -> SyncBranchResult {
        // Use object IDs only, including for a branch moved since discovery.
        let current = git::resolve_ref(root, &format!("refs/heads/{}", self.branch));
        let head = current.as_deref().unwrap_or(&self.head);
        let range = format!("{}...{head}", self.base);
        let summary = git::run_git_output_mapped(
            root,
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--stat=100,70,12",
                &range,
                "--",
            ],
            "preview skipped sync changes",
        )
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .unwrap_or_default();
        let mut result = self.result(
            status,
            Some(format!("{reason}\n{summary}\nReview: git diff {range} --")),
        );
        result.paths = changed_paths(root, &range);
        result
    }

    fn verify_source(&self, root: &Path) -> Result<()> {
        let current = git::resolve_ref(root, &format!("refs/heads/{}", self.branch));
        if current.as_deref() != Some(&self.head) {
            return Err(MaccError::Validation(format!(
                "Branch {} moved since discovery (expected {}, found {})",
                self.branch,
                self.head,
                current.as_deref().unwrap_or("deleted")
            )));
        }
        Ok(())
    }

    fn verify_commits(&self, root: &Path, registry: &TaskRegistry) -> Result<()> {
        for commit in &self.commits {
            let raw = &commit.full_message;
            if crate::commit_completion::history::is_revert(raw) {
                return Err(MaccError::Validation(format!(
                    "Revert {} requires verification before automatic publication",
                    commit.sha
                )));
            }
            let completion = crate::commit_completion::task_id(raw);
            let mut tags = commit_message::task_trailers(raw);
            let Some(owner) = completion.as_deref().or_else(|| tags.next()) else {
                return Err(MaccError::Validation(format!(
                    "Commit {} has no delivery task",
                    commit.sha
                )));
            };
            let parsed = commit_message::parse(&commit.subject);
            if tags.any(|other| other != owner)
                || parsed.message.is_some_and(|msg| {
                    // Legacy "feat: work" subjects can accompany a real trailer.
                    // A structured delivery or a local task cannot be reassigned.
                    msg.task_id != owner
                        && (msg.title.is_some() || registry.find_task(&msg.task_id).is_some())
                })
            {
                return Err(MaccError::Validation(format!(
                    "Commit {} has conflicting task IDs",
                    commit.sha
                )));
            }
            // A tagged checkpoint must be an ancestor of its task's delivery.
            // A delivery on a sibling branch cannot cover it.
            if completion.is_none() {
                if let Some((delivery, _)) = self.deliveries.get(owner) {
                    if git::merge_base_is_ancestor(root, &commit.sha, delivery)? {
                        continue;
                    }
                }
                return Err(MaccError::Validation(format!(
                    "Unfinished commit {} for task {owner}",
                    commit.sha
                )));
            }
        }
        Ok(())
    }

    fn authorize(&self, root: &Path, registry: &TaskRegistry) -> Result<()> {
        if let Some(task) = registry.tasks.iter().find(|task| {
            !is_terminal_state(&task.state)
                && (task.branch() == Some(&self.branch)
                    || task.task_runtime.last_branch.as_deref() == Some(&self.branch)
                    || (self.deliveries.contains_key(&task.id)
                        && (requires_phase_validation(task)
                            || task.task_runtime.retries_count() > 0
                            || task.task_runtime.attempt.unwrap_or_default() > 0)))
        }) {
            return Err(MaccError::Validation(format!(
                "Task {} requires retained phase validation",
                task.id
            )));
        }
        for id in &self.ids {
            let task = registry
                .find_task(id)
                .ok_or_else(|| MaccError::Validation(format!("Unknown delivery task {id}")))?;
            if !is_unmerged_branch_sync_state(&task.state) || task.task_runtime.reviews_used() > 0 {
                return Err(MaccError::Validation(format!(
                    "Task {id} requires phase validation or is not eligible (state={})",
                    task.state
                )));
            }
        }
        delivery_evidence::check_publication(
            root,
            registry,
            &self.base,
            self.ids.iter().map(String::as_str),
            false,
        )
    }

    fn report(&self, registry: &TaskRegistry) -> ReconcileReport {
        ReconcileReport {
            reconciled: self
                .deliveries
                .iter()
                .map(|(id, (sha, subject))| ReconciledTask {
                    task_id: id.clone(),
                    previous_state: registry
                        .find_task(id)
                        .expect("authorized task")
                        .state
                        .clone(),
                    new_state: WorkflowState::Merged.as_str().into(),
                    matched_commit_sha: sha.clone(),
                    matched_commit_subject: subject.clone(),
                })
                .collect(),
            commits_scanned: self.commits.len(),
            completion_verdicts: reconcile(registry, &self.commits).completion_verdicts,
            ..Default::default()
        }
    }
}

fn changed_paths(root: &Path, range: &str) -> Vec<String> {
    git::run_git_output_mapped(
        root,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--name-only",
            "-z",
            range,
            "--",
        ],
        "list sync paths",
    )
    .ok()
    .filter(|out| out.status.success())
    .map(|out| {
        out.stdout
            .split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect()
    })
    .unwrap_or_default()
}

enum MergePreview<'a> {
    Clean(ApprovedMerge<'a>),
    Conflict(Vec<String>),
}

/// The base and the predicted result tree identify the entire diff, including
/// file modes, deletions, binary blobs and changes outside the working copy.
struct ApprovedMerge<'a> {
    candidate: &'a Candidate,
    tree: String,
}

impl<'a> ApprovedMerge<'a> {
    fn preview(root: &Path, candidate: &'a Candidate) -> Result<MergePreview<'a>> {
        let out = git::run_git_output_mapped(
            root,
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "-z",
                &candidate.base,
                &candidate.head,
            ],
            "preview sync integration tree",
        )?;
        // With -z Git emits the tree, conflicted paths, then an empty
        // field before any human-readable (possibly localized) messages.
        let mut fields = out.stdout.split(|b| *b == 0);
        let tree = fields.next().unwrap_or_default();
        if out.status.code() == Some(1) {
            let paths = fields
                .take_while(|p| !p.is_empty())
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect();
            return Ok(MergePreview::Conflict(paths));
        }
        if !out.status.success() || tree.is_empty() || !tree.iter().all(u8::is_ascii_hexdigit) {
            return Err(MaccError::Validation(format!(
                "Cannot prepare merge: {}",
                String::from_utf8_lossy(&out.stderr)
            )));
        }
        Ok(MergePreview::Clean(Self {
            candidate,
            tree: String::from_utf8_lossy(tree).into_owned(),
        }))
    }

    fn publish(
        &self,
        root: &Path,
        integration: &IntegrationWorktree,
        reference: &str,
        registry: &TaskRegistry,
        reader: Option<&CoordinatorReader>,
    ) -> Result<(String, Option<receipt::Receipt>)> {
        let candidate = self.candidate;
        if integration.base_sha() != candidate.base {
            return Err(MaccError::Validation(
                "Reference branch changed during sync".into(),
            ));
        }
        candidate.verify_source(root)?;
        let merge = git::run_git_output_mapped(
            integration.path(),
            &["merge", "--no-ff", "--no-edit", &candidate.head],
            "merge approved sync revision",
        )?;
        if !merge.status.success() {
            return Err(MaccError::Validation(format!(
                "Private merge failed: {}{}",
                String::from_utf8_lossy(&merge.stderr),
                String::from_utf8_lossy(&merge.stdout)
            )));
        }
        let _fence = delivery_evidence::publication_lock(root)?;
        let fresh = reader.map(CoordinatorReader::saved_registry).transpose()?;
        let current = fresh.as_ref().unwrap_or(registry);
        candidate.authorize(root, current)?;
        for id in &candidate.ids {
            if receipt::revision(current, id)? != receipt::revision(registry, id)? {
                return Err(MaccError::Validation(format!(
                    "Task {id} changed during sync"
                )));
            }
        }
        let mut staged = None;
        let outcome = integration.publish_checked(&candidate.branch, |sha| {
            let actual = git::run_git_output_mapped(
                root,
                &["show", "--no-patch", "--no-show-signature", "--format=%T %P", sha, "--"],
                "verify sync tree and parents",
            )?;
            let expected = format!("{} {} {}", self.tree, candidate.base, candidate.head);
            if !actual.status.success() || String::from_utf8_lossy(&actual.stdout).trim() != expected {
                return Err(MaccError::Validation(format!(
                    "Private merge differs from the authorized tree or parents. Inspect: git diff {} {sha} --",
                    self.tree
                )));
            }
            candidate.verify_source(root)?;
            if reader.is_some() {
                staged = Some(receipt::Receipt::prepare(root, reference, candidate, sha, current)?);
            }
            Ok(())
        })?;
        match outcome {
            crate::coordinator::integration::PublishOutcome::Published { new_sha } => {
                Ok((new_sha, staged))
            }
            other => {
                if staged.is_some() {
                    receipt::clear(root)?;
                }
                Err(MaccError::Validation(
                    other
                        .failure_detail()
                        .unwrap_or_else(|| "No new merge published".into()),
                ))
            }
        }
    }
}

pub fn sync_unmerged_branches(
    registry: &mut TaskRegistry,
    root: &Path,
    base_branch: &str,
) -> Result<Vec<SyncBranchResult>> {
    let tip = git::LocalBranchTip::resolve(root, base_branch)?;
    sync(registry, root, &tip, None)
}

pub(crate) fn sync_with_reader(
    root: &Path,
    tip: &git::LocalBranchTip,
    reader: &CoordinatorReader,
) -> Result<Vec<SyncBranchResult>> {
    sync(&mut reader.saved_registry()?, root, tip, Some(reader))
}

fn sync(
    registry: &mut TaskRegistry,
    root: &Path,
    tip: &git::LocalBranchTip,
    reader: Option<&CoordinatorReader>,
) -> Result<Vec<SyncBranchResult>> {
    let base_branch = tip.name.as_str();
    let mut branches = local_heads(root)?;
    if branches.remove(base_branch).as_ref() != Some(&tip.sha) {
        return Err(MaccError::Validation(format!(
            "Local branch 'refs/heads/{base_branch}' changed during sync. Retry coordinator sync."
        )));
    }
    let mut base = tip.clone();
    let mut results = Vec::new();
    for (branch, head) in branches {
        let Some(candidate) = Candidate::discover(root, branch, &base.sha, head)? else {
            continue;
        };
        if candidate.ids.is_empty() {
            let unfinished = crate::commit_completion::unfinished_task_ids(
                candidate
                    .commits
                    .iter()
                    .map(|commit| commit.full_message.as_str()),
            );
            if unfinished.is_empty() {
                results.push(candidate.result(
                    SyncBranchStatus::SkippedNoTaskTags,
                    Some("no delivery task in branch commits".into()),
                ));
            } else {
                results.push(candidate.refusal(
                    root,
                    SyncBranchStatus::SkippedTaskState,
                    format!("Unfinished work for {}", unfinished.join(", ")),
                ));
            }
            continue;
        }
        let problems = [
            candidate.verify_commits(root, registry),
            candidate.authorize(root, registry),
        ]
        .into_iter()
        .filter_map(Result::err)
        .map(|err| err.to_string())
        .collect::<Vec<_>>();
        if !problems.is_empty() {
            results.push(candidate.refusal(
                root,
                SyncBranchStatus::SkippedTaskState,
                problems.join("\n"),
            ));
            continue;
        }
        let approved = match ApprovedMerge::preview(root, &candidate) {
            Ok(MergePreview::Clean(plan)) => plan,
            Ok(MergePreview::Conflict(paths)) => {
                let mut conflict = candidate.result(
                    SyncBranchStatus::Conflict,
                    Some(format!(
                        "Merge conflict. Inspect git diff {}...{} --",
                        candidate.base, candidate.head
                    )),
                );
                conflict.paths = paths;
                results.push(conflict);
                continue;
            }
            Err(error) => {
                results.push(candidate.refusal(root, SyncBranchStatus::MergeFailed, error));
                continue;
            }
        };
        let integration = match IntegrationWorktree::acquire(root, base_branch) {
            Ok(integration) => integration,
            Err(error) => {
                let reason = if base.verify(root).is_err() {
                    SyncBranchStatus::BaseMoved
                } else {
                    SyncBranchStatus::MergeFailed
                };
                results.push(candidate.refusal(root, reason, error));
                break;
            }
        };
        let published = approved.publish(root, &integration, base_branch, registry, reader);
        if let Err(error) = integration.reset() {
            results.push(candidate.refusal(root, SyncBranchStatus::MergeFailed, error));
            break;
        }
        // Only our exact publication advances the expected base. A checkout
        // hook or another writer can move the ref even when Git exits zero.
        // Leave the receipt for recovery if we cannot confirm the new tip.
        if let Ok((sha, _)) = &published {
            base.sha.clone_from(sha);
        }
        if let Err(error) = base.verify(root) {
            results.push(candidate.refusal(root, SyncBranchStatus::BaseMoved, error));
            break;
        }
        match published {
            Ok((_, staged)) => {
                if let Some(receipt) = staged {
                    match receipt.finish(root, reader.expect("persistent publication"), &candidate)
                    {
                        Ok(updated) => *registry = updated,
                        Err(error) => {
                            results.push(candidate.refusal(
                                root,
                                SyncBranchStatus::MergeFailed,
                                error,
                            ));
                            break;
                        }
                    }
                } else {
                    let report = candidate.report(registry);
                    apply_reconcile_report(registry, &report, &now_iso_coordinator());
                }
                let mut result = candidate.result(SyncBranchStatus::Merged, None);
                result.paths = changed_paths(root, &format!("{}..{}", candidate.base, base.sha));
                results.push(result);
            }
            Err(error) => {
                // A failed Git invocation may have moved the ref before it
                // failed. Do not mask an ambiguous outcome as a skipped branch.
                results.push(candidate.refusal(root, SyncBranchStatus::MergeFailed, error));
                if reader.is_some() && receipt::pending(root)? {
                    break;
                }
            }
        }
    }
    Ok(results)
}
