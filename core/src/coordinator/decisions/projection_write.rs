//! Evidence for native PRD writes. Importing or acknowledging a file that
//! already agrees with a plan does not establish that MACC wrote its bytes.
use super::{graph::projection_path, store::*, *};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::Path;

pub(super) fn pending_intent(db: &Connection, id: i64) -> crate::Result<Option<Value>> {
    sql(db.query_row(
        "SELECT coalesce(json_extract(payload,'$.write_intent'),'null') FROM outbox WHERE id=?1 AND applied=0",
        [id], |r| r.get::<_, String>(0),
    ).optional())?.map(|text| decode(&text)).transpose()
}

// Bind the exception to the unmodified index entry (mode and blob). A later
// checkout of a different version of this same PRD must get its own review.
fn index_entry(root: &Path, path: &str) -> Option<String> {
    let output = crate::git::run_git_output_mapped(
        root,
        &[
            "--literal-pathspecs",
            "ls-files",
            "--stage",
            "-z",
            "--",
            path,
        ],
        "inspect projected PRD index entry",
    )
    .ok()?;
    if !output.status.success() {
        return None;
    }
    if output.stdout.is_empty() {
        return Some(String::new());
    }
    let record = std::str::from_utf8(&output.stdout)
        .ok()?
        .strip_suffix('\0')?;
    let (entry, name) = record.split_once('\t')?;
    (Path::new(name) == Path::new(path) && entry.ends_with(" 0")).then(|| entry.to_owned())
}

pub(super) fn intent(
    db: &Connection,
    root: &Path,
    plan: &Plan,
    previous: Option<&[u8]>,
    bytes: &[u8],
) -> crate::Result<Value> {
    let directory = root.canonicalize().map_err(|e| error(e.to_string()))?;
    let index = index_entry(root, &plan.source);
    let created = match previous {
        None => true,
        Some(before) if index.as_deref() == Some("") => {
            // Carry ownership across revisions only while the previous bytes
            // still match a file that MACC originally created in this checkout.
            sql(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM events WHERE plan_id=?1 AND kind='graph.projection.rebuilt'
                    AND json_extract(payload,'$.write.root')=?2 AND json_extract(payload,'$.write.created')=1
                    AND json_extract(payload,'$.write.index')='' AND json_extract(payload,'$.write.sha256')=?3)",
                rusqlite::params![plan.id, directory.to_str(), evidence_digest(before)], |r| r.get(0),
            ))?
        }
        Some(_) => false,
    };
    Ok(json!({
        "root": directory, "source": plan.source, "reference": plan.reference_branch,
        "version": plan.graph_version, "sha256": evidence_digest(bytes),
        "index": index, "created": created
    }))
}

impl Store {
    pub(crate) fn matches_projected_prd(
        &self,
        plan: &Plan,
        untracked: bool,
    ) -> crate::Result<bool> {
        if plan.projected_version != plan.graph_version {
            return Ok(false);
        }
        let receipt: Option<String> = sql(self.db.query_row(
            "SELECT payload FROM events WHERE plan_id=?1 AND kind='graph.projection.rebuilt' AND json_extract(payload,'$.version')=?2 ORDER BY (json_type(payload,'$.write')='object') DESC, seq DESC LIMIT 1",
            rusqlite::params![plan.id, plan.graph_version], |row| row.get(0),
        ).optional())?;
        let Some(receipt) = receipt else {
            return Ok(false);
        };
        let receipt: Value = decode(&receipt)?;
        let path = projection_path(&self.root, &plan.source)?;
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| error(e.to_string()))?;
        if !metadata.is_file() {
            return Ok(false);
        }
        let Some(index) = index_entry(&self.root, &plan.source) else {
            return Ok(false);
        };
        if untracked != index.is_empty() {
            return Ok(false);
        }
        // Native atomic writes produce regular non-executable files. A separate
        // chmod or an index mode transition is an operator change.
        if !untracked && !index.starts_with("100644 ") {
            return Ok(false);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 != 0 {
                return Ok(false);
            }
        }
        let bytes = std::fs::read(path).map_err(|e| error(e.to_string()))?;
        if bytes != serde_json::to_vec_pretty(&plan.graph).map_err(|e| error(e.to_string()))? {
            return Ok(false);
        }
        if let Some(write) = receipt.get("write") {
            return Ok(
                write["root"].as_str().map(Path::new) == Some(self.root.as_path())
                    && write["source"] == plan.source
                    && write["reference"] == plan.reference_branch
                    && write["version"] == plan.graph_version
                    && write["sha256"] == evidence_digest(&bytes)
                    && write["index"].as_str() == Some(index.as_str())
                    && (!untracked || write["created"] == true),
            );
        }
        // Older versions only recorded the projected version. Accept their
        // deterministic output only for an applied supervisor replan whose
        // exact patch and previous Git graph can both be corroborated.
        if untracked
            || plan.graph_version < 2
            || crate::persistent::primary_root(&self.root)? != self.root
        {
            return Ok(false);
        }
        self.matches_legacy_replan(plan)
    }

    fn matches_legacy_replan(&self, plan: &Plan) -> crate::Result<bool> {
        let events = self.events(&plan.id)?;
        let graph_event = |version| {
            events.iter().rev().find(|e| {
                let p = &e["payload"];
                (e["kind"] == "plan.imported" && p["graph_version"] == version)
                    || (e["kind"] == "graph.patch.committed" && p["version"] == version)
            })
        };
        let (Some(previous), Some(current)) = (
            graph_event(plan.graph_version - 1),
            graph_event(plan.graph_version),
        ) else {
            return Ok(false);
        };
        let patch = &current["payload"]["patch"];
        if patch.is_null()
            || !events.iter().any(|e| {
                e["kind"] == "supervisor.response"
                    && e["payload"]["status"] == "applied"
                    && e["payload"]["proposal"]["patch"] == *patch
            })
        {
            return Ok(false);
        }
        let blob = crate::git::run_git_output_mapped(
            &self.root,
            &["show", &format!("HEAD:{}", plan.source)],
            "inspect prior projected PRD",
        )?;
        Ok(blob.status.success()
            && serde_json::from_slice::<Value>(&blob.stdout)
                .is_ok_and(|base| base == previous["payload"]["graph"] && base != plan.graph))
    }
}
