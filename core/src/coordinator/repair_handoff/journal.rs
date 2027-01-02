//! Durable inputs for the next preview, never a validation or publication receipt.
//! The first parent is the exact supervisor patch. The second keeps the earlier
//! combined tree reachable. The pointer changes only after the new objects exist.
use super::*;
use sha2::{Digest, Sha256};

pub(super) struct Journal {
    key: String,
    tip: Option<String>,
    patch: String,
}

fn lookup(path: &Path, name: &str) -> Result<Option<String>> {
    let value = git(path, &["for-each-ref", "--format=%(objectname)", name])?;
    if value.is_empty() {
        return Ok(None);
    }
    if !matches!(value.len(), 40 | 64) || !value.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(MaccError::Validation("Ambiguous handoff reference".into()));
    }
    Ok(Some(value))
}

impl Journal {
    /// Reference, history and index merges have different inputs, even when
    /// the same conflicted path occurs in all three. Only reuse exact pairs.
    pub fn stage(
        path: &Path,
        left: &str,
        right: &str,
        backup: &str,
        stage: &str,
        authority: &str,
    ) -> Result<Self> {
        let inputs = serde_json::json!([
            path,
            git(path, &["branch", "--show-current"])?,
            left,
            right,
            backup,
            stage,
            authority
        ]);
        let key = format!(
            "refs/macc/handoff/stages/{:x}",
            Sha256::digest(inputs.to_string())
        );
        Ok(Self {
            tip: lookup(path, &format!("{key}/combined"))?,
            key,
            patch: right.to_owned(),
        })
    }

    pub fn completed(&self, path: &Path) -> Result<Option<String>> {
        let Some(tip) = &self.tip else {
            return Ok(None);
        };
        if git(path, &["rev-parse", &format!("{tip}^1")])? != self.patch {
            return Err(MaccError::Validation("Handoff stage input changed".into()));
        }
        git(path, &["rev-parse", &format!("{tip}^{{tree}}")]).map(Some)
    }

    pub fn open(
        path: &Path,
        task: &Task,
        supervisor: &Path,
        advance: &Advance,
        patch: &str,
        authority: &str,
    ) -> Result<Self> {
        let inputs = serde_json::json!([
            super::super::control::task_revision(task)?,
            advance.backup(),
            advance.head,
            advance.branch,
            advance.merged,
            advance.target,
            advance.next_index,
            supervisor,
            git(supervisor, &["branch", "--show-current"])?,
            authority
        ]);
        let key = format!("refs/macc/handoff/{:x}", Sha256::digest(inputs.to_string()));
        let tip = lookup(path, &format!("{key}/combined"))?;
        Ok(Self {
            key,
            tip,
            patch: patch.to_owned(),
        })
    }

    pub fn partial_ref(&self) -> String {
        format!(
            "{}/pending/{}-{}",
            self.key,
            self.tip.as_deref().unwrap_or("initial"),
            self.patch
        )
    }

    pub fn partial(&self, path: &Path) -> Result<Option<String>> {
        lookup(path, &self.partial_ref())
    }

    pub fn record(
        &self,
        path: &Path,
        tree: &str,
        pending: bool,
        previous: Option<&str>,
    ) -> Result<String> {
        let (name, old) = if pending {
            (self.partial_ref(), previous)
        } else {
            (format!("{}/combined", self.key), self.tip.as_deref())
        };
        let mut args = vec!["commit-tree", tree, "-p", &self.patch];
        if let Some(parent) = old {
            args.extend(["-p", parent]);
        }
        args.extend(["-m", "wip: retained handoff preview (requires validation)"]);
        let commit = git(path, &args)?;
        let zero = "0".repeat(commit.len());
        git(path, &["update-ref", &name, &commit, old.unwrap_or(&zero)])?;
        Ok(commit)
    }

    pub async fn reconcile(
        &self,
        path: &Path,
        snapshot: &str,
        backup: &str,
        resolver: &dyn ConflictResolver,
    ) -> Result<String> {
        let (left, right) = match &self.tip {
            None => (snapshot.to_owned(), self.patch.clone()),
            Some(tip) => {
                let prior = git(path, &["rev-parse", &format!("{tip}^1")])?;
                if prior == self.patch {
                    return git(path, &["rev-parse", &format!("{tip}^{{tree}}")]);
                }
                // Synthetic ancestry makes Git compare both sides with the old
                // supervisor patch, not the original project base.
                let tree = git(path, &["rev-parse", &format!("{}^{{tree}}", self.patch)])?;
                let delta =
                    merge::commit(path, &tree, &prior, "wip: incremental supervisor repair")?;
                (tip.clone(), delta)
            }
        };
        let result = merge::combine_inner(
            path,
            &left,
            &right,
            backup,
            "handoff",
            Some(resolver),
            Some(self),
        )
        .await?;
        self.record(path, &result, false, None)?;
        Ok(result)
    }
}
