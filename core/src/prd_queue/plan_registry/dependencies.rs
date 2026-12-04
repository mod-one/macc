use super::*;
use std::collections::BTreeSet;

/// Identity-only input to graph validation, never proof of task completion.
pub(crate) fn validation_dependencies(root: &Path) -> Result<BTreeSet<String>> {
    let config = configuration(root)?;
    let cfg = config.automation.coordinator.as_ref();
    let resolved = CoordinatorConfigResolved::resolve(cfg);
    let sources = cfg
        .map(|c| c.prd_files.clone())
        .filter(|files| !files.is_empty())
        .unwrap_or_else(|| vec![resolved.prd_file.unwrap_or_else(|| "prd.json".into())]);
    let mut known = BTreeSet::new();
    for source in sources {
        // A broken source is diagnosed by queue registration. It contributes no
        // identities and must not prevent unrelated valid plans being reviewed.
        let Ok(bytes) = source_path(root, &source).and_then(|path| super::super::read(&path))
        else {
            continue;
        };
        let Ok(graph) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        for field in ["tasks", "tasks_done"] {
            known.extend(
                graph[field]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|task| task["id"].as_str().map(str::to_owned)),
            );
        }
    }
    Ok(known)
}
