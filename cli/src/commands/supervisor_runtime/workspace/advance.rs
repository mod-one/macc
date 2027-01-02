//! Replay an owned, unfinished repair on a fast-forwarded reference.
//! Publication receipts and approved commits are handled by Candidate instead.
use super::super::{report::Progress, tool::Agent};
use super::{baseline, config_copy, git, io, restore_repair, write_json, Target, OWNER};
use macc_core::{
    coordinator::repair_handoff::{Advance, ConflictResolver},
    MaccError, Result,
};
use serde_json::json;
use std::path::Path;

pub(crate) struct Resolver<'a> {
    agent: &'a Agent,
    dir: &'a Path,
    round: u32,
    pub(crate) contract: String,
    pub(in super::super) replay_context: Option<(&'a Path, &'a super::super::report::Intervention)>,
    technical_limit: usize,
}

impl<'a> Resolver<'a> {
    pub(crate) fn new(agent: &'a Agent, progress: &Progress<'a>, round: u32) -> Option<Self> {
        let config = progress.config;
        (config.repair_enabled
            && (config.ai_verification_enabled
                || (config.tests_enabled && !config.validation_commands.is_empty())))
        .then_some(Self {
            agent,
            dir: progress.dir,
            round,
            contract: String::new(),
            replay_context: None,
            technical_limit: config.max_repair_rounds.clamp(2, 10) as usize,
        })
    }
}

#[async_trait::async_trait]
impl ConflictResolver for Resolver<'_> {
    fn authority(&self) -> &str {
        &self.contract
    }

    fn stage_authority(&self) -> Result<String> {
        // Replay can precede diagnosis. Load authority only if Git actually
        // needs a resolver, without requiring a model or plan for clean replay.
        if let Some((root, report)) = self.replay_context {
            let roots = super::super::repair::Diagnosis {
                task_ids: report.incident.tasks.iter().map(|t| t.id.clone()).collect(),
                ..Default::default()
            };
            return super::super::repair::contract::authority(
                root,
                report,
                report.diagnosis.as_ref().unwrap_or(&roots),
            );
        }
        Ok(self.contract.clone())
    }

    fn technical_attempts(&self) -> usize {
        self.technical_limit
    }

    async fn resolve(&self, checkout: &Path, stage: &str, conflicts: &[String]) -> Result<()> {
        self.resolve_remaining(checkout, stage, conflicts, 1).await
    }

    async fn resolve_remaining(
        &self,
        checkout: &Path,
        stage: &str,
        conflicts: &[String],
        attempt: usize,
    ) -> Result<()> {
        let contract = self.stage_authority()?;
        let prompt=format!("Resolve only the merge conflicts in this disposable checkout. Stage {stage}. Technical attempt {attempt} of {}. Recheck each unresolved choice against the specific governing passages. Left is retained work including earlier resolutions. Right is the incoming repair or reference. Preserve already resolved passages. Edit only the remaining marked blocks in these paths: {}. Read the authorized references in this checkout, including the mockup when the PRD identifies it as authoritative. Use applicable recorded decisions and PRD criteria to resolve competing claims. Never treat a proposed test as authority. Preserve security, privacy and existing regression requirements. Leave genuinely ambiguous blocks marked and explain each path, line and missing rule. Do not commit, edit Git metadata, access other checkouts or claim acceptance. MACC validates the combined result separately. Scoped PRD and decisions: {contract}",self.technical_limit,json!(conflicts));
        let suffix = if attempt == 1 {
            String::new()
        } else {
            format!("-retry-{attempt}")
        };
        self.agent
            .run(
                checkout,
                &prompt,
                self.dir,
                &format!("reconcile-{stage}-{}{suffix}", self.round),
            )
            .await
    }
}

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Change {
    Administrative,
    Application,
    Acceptance,
}

const ADMINISTRATIVE: &[&str] = &[
    "max_repair_rounds",
    "max_restart_attempts",
    "watchdog_interval_seconds",
    "log_analysis_window_seconds",
    "intervention_timeout_seconds",
];

fn business_config(root: &Path, rev: &str) -> Option<serde_yaml::Value> {
    let raw = git(root, &["show", &format!("{rev}:{}", config_copy::CONFIG)]).ok()?;
    let mut value: serde_yaml::Value = serde_yaml::from_str(&raw).ok()?;
    let settings = value
        .get_mut("automation")?
        .get_mut("supervisor")?
        .as_mapping_mut()?;
    for &key in ADMINISTRATIVE {
        settings.remove(serde_yaml::Value::from(key));
    }
    Some(value)
}

fn classify(root: &Path, old: &str, new: &str) -> Result<Change> {
    let changes = git(
        root,
        &["diff", "--name-only", "--no-renames", "-z", old, new, "--"],
    )?;
    let mut kind = Change::Administrative;
    for name in changes.split_terminator('\0') {
        if name == config_copy::CONFIG
            && business_config(root, old)
                .zip(business_config(root, new))
                .is_some_and(|(a, b)| a == b)
        {
            continue;
        }
        let lower = name.to_ascii_lowercase();
        if lower.starts_with(".macc/")
            || lower.starts_with("docs/")
            || lower.starts_with(".github/")
            || lower.split('/').any(|p| {
                p.starts_with("prd")
                    || p.ends_with(".prd.json")
                    || p.starts_with("test")
                    || p.contains(".test.")
                    || p.contains(".spec.")
                    || p == "agents.md"
            })
        {
            return Ok(Change::Acceptance);
        }
        kind = Change::Application;
    }
    Ok(kind)
}

/// Compare only the evidence needed to reuse a diagnosis. The original
/// context still drives the scheduler, receipt invalidation and retry budget.
pub(crate) fn same_evidence(
    root: &Path,
    previous: &serde_json::Value,
    current: &serde_json::Value,
) -> bool {
    let normalize = |context: &serde_json::Value| {
        let mut v = context.clone();
        if let Some(settings) = v.get_mut("supervisor").and_then(|s| s.as_object_mut()) {
            for &key in ADMINISTRATIVE {
                settings.remove(key);
            }
        }
        v
    };
    let mut before = normalize(previous);
    let after = normalize(current);
    if before == after {
        return true;
    }
    let (Some(a), Some(b)) = (
        previous["reference"]["tip"].as_str(),
        current["reference"]["tip"].as_str(),
    ) else {
        return false;
    };
    if a == b
        || ![a, b]
            .iter()
            .all(|v| matches!(v.len(), 40 | 64) && v.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return false;
    }
    before["reference"]["tip"] = json!(b);
    if previous["head"] == a && current["head"] == b {
        before["head"] = json!(b);
    }
    before == after && matches!(classify(root, a, b), Ok(Change::Administrative))
}

pub(crate) async fn replay(
    root: &Path,
    incident: &str,
    target: &Target,
    dir: &Path,
    resolver: Option<&dyn ConflictResolver>,
) -> Result<Option<Change>> {
    // The intervention replays any interrupted checkout under the watchdog
    // before comparing the retained repair against its new base.
    let pool = root.join(".macc/worktree");
    if !pool.exists() {
        return Ok(None);
    }
    for entry in std::fs::read_dir(&pool).map_err(|e| io(&pool, e))? {
        let slot = entry.map_err(|e| io(&pool, e))?.path();
        if !slot
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.starts_with("supervisor-"))
        {
            continue;
        }
        let Some(marker) = std::fs::read(slot.join(OWNER))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        else {
            continue;
        };
        if marker["incident_id"] != incident || marker["base"] == target.base {
            continue;
        }
        let mut owner = baseline::owner(root, &slot, incident)?;
        restore_repair(root, &slot, incident)?;
        let old = owner["base"].as_str().unwrap_or_default();
        let reference = target.branch.as_deref().ok_or_else(|| {
            MaccError::Validation("Reconciliation requires a named reference".into())
        })?;
        if owner["branch"] != reference || git(root, &["merge-base", old, &target.base])? != old {
            return Err(MaccError::Validation("Reconciliation deferred: reference switched or history rewritten. Inspect the retained repair and reference ancestry.".into()));
        }
        let head = git(&slot, &["rev-parse", "HEAD"])?;
        if head != old && git(&slot, &["merge-base", old, &head])? != old {
            return Err(MaccError::Validation("Reconciliation deferred: supervisor history no longer descends from the incident base.".into()));
        }
        let kind = classify(root, old, &target.base)?;
        let log = dir.join("reconciliation.json");
        let mut record =
            json!({"from":old,"to":target.base,"kind":kind,"worktree":slot,"status":"planning"});
        write_json(&log, &record)?;
        if config_copy::customized(&slot)
            || (!git(
                &slot,
                &["diff", "--cached", "--name-only", "--", config_copy::CONFIG],
            )?
            .is_empty()
                && !git(&slot, &["diff", "--name-only", "--", config_copy::CONFIG])?.is_empty())
        {
            return Err(MaccError::Validation("Reconciliation deferred: customized supervisor configuration. Inspect both staged and local .macc/macc.yaml.".into()));
        }
        let generated = config_copy::matches_receipt(&slot)
            && !git(&slot, &["ls-files", "--", config_copy::CONFIG])?.is_empty();
        let plan = Advance::supervisor(&slot, &target.base, generated, resolver).await?;
        record["backup"] = json!(plan.backup());
        record["status"] = json!("prepared");
        write_json(&log, &record)?;
        if baseline::owner(root, &slot, incident)? != owner {
            return Err(MaccError::Validation(
                "Supervisor owner changed during reconciliation".into(),
            ));
        }
        plan.apply_supervisor(&slot, reference)?;
        owner["base"] = json!(target.base);
        owner["repair_branch"] = json!(git(&slot, &["branch", "--show-current"])?);
        write_json(&slot.join(OWNER), &owner)?;
        config_copy::refresh_receipt(&slot)?;
        record["status"] = json!("replayed");
        write_json(&log, &record)?;
        return Ok(Some(kind));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn staged_and_local_versions_survive_replay_and_are_recoverable() {
        let temp = super::super::tests::fixture();
        let root = temp.path();
        let initial = super::super::target(root, None).unwrap();
        let slot = super::super::prepare(root, "a", &initial, false).unwrap();
        fs::write(slot.join("source.txt"), "staged").unwrap();
        git(&slot, &["add", "source.txt"]).unwrap();
        fs::write(slot.join("source.txt"), "local").unwrap();
        fs::write(slot.join("proof.txt"), "new").unwrap();
        fs::write(root.join("prd_38.json"), "{}").unwrap();
        git(root, &["add", "prd_38.json"]).unwrap();
        git(root, &["commit", "-qm", "update PRD"]).unwrap();
        let new = super::super::target(root, None).unwrap();
        let dir = root.join(".macc/log/replay");
        assert_eq!(
            replay(root, "a", &new, &dir, None).await.unwrap(),
            Some(Change::Acceptance)
        );
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("reconciliation.json")).unwrap()).unwrap();
        let backup = record["backup"].as_str().unwrap();
        assert_eq!(
            git(&slot, &["rev-parse", &format!("{backup}-head")]).unwrap(),
            initial.base
        );
        assert_eq!(
            git(&slot, &["show", &format!("{backup}-index:source.txt")]).unwrap(),
            "staged"
        );
        assert_eq!(
            git(&slot, &["show", &format!("{backup}:proof.txt")]).unwrap(),
            "new"
        );
        assert_eq!(git(&slot, &["show", ":source.txt"]).unwrap(), "staged");
        assert_eq!(fs::read(slot.join("source.txt")).unwrap(), b"local");
        assert_eq!(git(&slot, &["rev-parse", "HEAD"]).unwrap(), new.base);
        assert_eq!(replay(root, "a", &new, &dir, None).await.unwrap(), None);
    }

    #[test]
    fn change_to_validation_is_never_an_administrative_update() {
        let tmp = super::super::tests::fixture();
        let root = tmp.path();
        fs::create_dir_all(root.join(".macc")).unwrap();
        let set = |rounds, tests| {
            fs::write(root.join(config_copy::CONFIG),format!("automation:\n  supervisor:\n    max_repair_rounds: {rounds}\n    tests_enabled: {tests}\n")).unwrap();
            git(root, &["add", "-f", config_copy::CONFIG]).unwrap();
            git(root, &["commit", "-qm", "config"]).unwrap();
            git(root, &["rev-parse", "HEAD"]).unwrap()
        };
        let base = set(3, true);
        assert_eq!(
            classify(root, &base, &set(10, true)).unwrap(),
            Change::Administrative
        );
        assert_eq!(
            classify(root, &base, &set(11, false)).unwrap(),
            Change::Acceptance
        );
    }
}
