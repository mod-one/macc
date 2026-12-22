//! Read-only checks before a claim. Never install, log in or change Apply progress.
use super::{
    command_check::{execute, FailureKind},
    tools,
};
use crate::{
    tool::{preparation::ModelCatalog, ToolPerformerSpec},
    MaccError, ProjectPaths, Result,
};

#[derive(Debug, PartialEq, Eq)]
pub enum Verification {
    NoProbe,
    Account,
    AccountAndModel,
}

pub fn verify(
    paths: &ProjectPaths,
    id: &str,
    performer: &ToolPerformerSpec,
    model: &str,
) -> Result<Verification> {
    let Some(spec) = &performer.preparation else {
        return Ok(Verification::NoProbe);
    };
    if !(1..=120).contains(&spec.timeout_seconds) {
        return Err(MaccError::Validation(format!(
            "{id} invalid verification timeout"
        )));
    }
    let dir = tempfile::tempdir().map_err(|e| MaccError::Validation(e.to_string()))?;
    let path = dir.path().join("verification");
    execute(paths, &spec.verify, spec.timeout_seconds, path.clone())
        .map_err(|failure| failure.classify(spec))
        .and_then(|_| tools::validate_output(&path, id, spec))
        .map_err(|failure| {
            if failure.kind == FailureKind::Authentication {
                let setup = spec
                    .setup
                    .as_ref()
                    .map(|s| format!("Run `{} {}`.", s.command, s.args.join(" ")))
                    .unwrap_or_else(|| format!("Sign in again with {id}."));
                MaccError::Coordinator {
                    code: "E201",
                    message: format!("{id} authentication failed or expired. {setup}"),
                }
            } else {
                MaccError::Validation(format!(
                    "{id} readiness {:?} — {}",
                    failure.kind, failure.reason
                ))
            }
        })?;
    let Some(format) = spec.model_catalog else {
        return Ok(Verification::Account);
    };
    let output = std::fs::read_to_string(path).map_err(|e| MaccError::Validation(e.to_string()))?;
    let found = match format {
        ModelCatalog::IdAndLabel => output
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                line.split_once('\t').or_else(|| line.split_once("  "))
            })
            .any(|(key, label)| {
                // Ignore progress and diagnostic lines in combined command output.
                key.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./".contains(c))
                    && !label.trim().is_empty()
                    && (model == key || model == label.trim())
            }),
    };
    if !found {
        return Err(MaccError::Coordinator {
            code: "E203",
            message: format!(
                "{id} model '{model}' is unavailable. Check `{} {}` and select an available model.",
                spec.verify.command,
                spec.verify.args.join(" ")
            ),
        });
    }
    Ok(Verification::AccountAndModel)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;

    fn probe(script: &str, extra: serde_json::Value, model: &str) -> Result<Verification> {
        let dir = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(dir.path());
        let mut prep = json!({"verify":{"command":"sh","args":["-c",script]}});
        prep.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let spec = serde_json::from_value(
            json!({"command":"unused","runner":"unused","preparation":prep}),
        )
        .unwrap();
        let result = verify(&paths, "fixture", &spec, model);
        assert!(!paths.macc_dir.exists());
        result
    }

    #[test]
    fn expired_even_while_logged_in() {
        let check = json!({"expected_json":{"/loggedIn":true},"expires_at_pointer":"/expires","setup":{"command":"login","args":["again"]}});
        let error = probe(
            r#"echo '{"loggedIn":true,"expires":"2001-01-01T00:00:00Z","email":"private"}'"#,
            check.clone(),
            "",
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("login again") && !error.contains("private"),
            "{error}"
        );
        assert_eq!(
            probe(r#"echo '{"loggedIn":true,"expires":null}'"#, check, "").unwrap(),
            Verification::Account
        );
    }

    #[test]
    fn runtime_catalog_accepts_exact_id_or_label_only() {
        let check = |model| {
            probe(
                "echo 'Fetching available models...' >&2; printf 'model-a\\tModel A (Low)\\n'",
                json!({"model_catalog":"id_and_label"}),
                model,
            )
        };
        for name in ["model-a", "Model A (Low)"] {
            assert_eq!(check(name).unwrap(), Verification::AccountAndModel);
        }
        for name in ["model", "Model A", "Model A (High)", "", "Fetching"] {
            assert!(check(name).is_err());
        }
    }
}
