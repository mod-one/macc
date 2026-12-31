use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use macc_core::MaccError;
use serde::Serialize;

#[derive(Debug, Serialize)]
struct ApiErrorEnvelope {
    error: ApiErrorBody,
}

#[derive(Debug, Serialize)]
struct ApiErrorBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    preparation: Option<Box<macc_core::service::preparation::Report>>,
    code: String,
    category: String,
    message: String,
    retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    recommended_action: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<String>,
}

pub(super) const WEB_ERR_VALIDATION: &str = "MACC-WEB-1000";
pub(super) const WEB_ERR_CONFIRMATION_REQUIRED: &str = "MACC-WEB-1001";
const WEB_ERR_SECRET_DETECTED: &str = "MACC-WEB-1002";
const WEB_ERR_CONFIG: &str = "MACC-WEB-1003";
const WEB_ERR_CATALOG: &str = "MACC-WEB-1004";
pub(super) const WEB_ERR_REGISTRY_VALIDATION: &str = "MACC-WEB-1005";
const WEB_ERR_TOOLSPEC: &str = "MACC-WEB-1006";
pub(super) const WEB_ERR_LOG_VALIDATION: &str = "MACC-WEB-1007";
const WEB_ERR_AUTH_SCOPE: &str = "MACC-WEB-3000";
const WEB_ERR_NOT_PROCESS_OWNER: &str = "not_process_owner";
pub(super) const WEB_ERR_REGISTRY_CONFLICT: &str = "MACC-WEB-3001";
pub(super) const WEB_ERR_WORKTREE_CONFLICT: &str = "MACC-WEB-3002";
const WEB_ERR_PROJECT_ROOT_NOT_FOUND: &str = "MACC-WEB-2000";
const WEB_ERR_HOME_NOT_FOUND: &str = "MACC-WEB-2001";
pub(super) const WEB_ERR_REGISTRY_TASK_NOT_FOUND: &str = "MACC-WEB-2002";
pub(super) const WEB_ERR_BACKUP_NOT_FOUND: &str = "MACC-WEB-2003";
pub(super) const WEB_ERR_WORKTREE_NOT_FOUND: &str = "MACC-WEB-2004";
pub(super) const WEB_ERR_LOG_NOT_FOUND: &str = "MACC-WEB-2005";
pub(super) const WEB_ERR_TERMINAL_NOT_FOUND: &str = "MACC-WEB-2006";
const WEB_ERR_IO: &str = "MACC-WEB-4000";
const WEB_ERR_FETCH: &str = "MACC-WEB-4001";
pub(super) const WEB_ERR_COORDINATOR: &str = "MACC-WEB-5000";
pub(super) const WEB_ERR_STORAGE: &str = "MACC-WEB-5001";
const WEB_ERR_GIT: &str = "MACC-WEB-5002";
pub(super) const WEB_ERR_TERMINAL_CONFLICT: &str = "MACC-WEB-3003";

#[derive(Debug)]
pub(super) struct ApiError {
    status: StatusCode,
    body: Box<ApiErrorEnvelope>,
}

impl ApiError {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        status: StatusCode,
        code: &str,
        category: &str,
        message: String,
        retryable: bool,
        recommended_action: Option<String>,
        context: Option<serde_json::Value>,
        cause: Option<String>,
    ) -> Self {
        Self {
            status,
            body: Box::new(ApiErrorEnvelope {
                error: ApiErrorBody {
                    preparation: None,
                    code: code.to_string(),
                    category: category.to_string(),
                    message,
                    retryable,
                    recommended_action,
                    context,
                    cause,
                },
            }),
        }
    }

    pub(super) fn validation(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            WEB_ERR_REGISTRY_VALIDATION,
            "Validation",
            message.into(),
            false,
            Some("Check the requested registry action payload".to_string()),
            None,
            None,
        )
    }

    pub(super) fn log_validation(
        message: impl Into<String>,
        context: Option<serde_json::Value>,
    ) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            WEB_ERR_LOG_VALIDATION,
            "Validation",
            message.into(),
            false,
            Some(
                "Request a relative path under .macc/log/coordinator or .macc/log/performer"
                    .to_string(),
            ),
            context,
            None,
        )
    }

    pub(super) fn confirmation_required(
        message: impl Into<String>,
        context: Option<serde_json::Value>,
    ) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            WEB_ERR_CONFIRMATION_REQUIRED,
            "Validation",
            message.into(),
            false,
            Some(
                "Repeat the request with confirmed=true after explicit operator confirmation"
                    .to_string(),
            ),
            context,
            None,
        )
    }

    pub(super) fn not_found(
        message: impl Into<String>,
        context: Option<serde_json::Value>,
    ) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            WEB_ERR_REGISTRY_TASK_NOT_FOUND,
            "NotFound",
            message.into(),
            false,
            Some("Verify the task ID exists in the coordinator registry".to_string()),
            context,
            None,
        )
    }

    pub(super) fn backup_not_found(
        message: impl Into<String>,
        context: Option<serde_json::Value>,
    ) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            WEB_ERR_BACKUP_NOT_FOUND,
            "NotFound",
            message.into(),
            false,
            Some("Verify the backup ID exists under .macc/backups and retry".to_string()),
            context,
            None,
        )
    }

    pub(super) fn log_not_found(
        message: impl Into<String>,
        context: Option<serde_json::Value>,
    ) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            WEB_ERR_LOG_NOT_FOUND,
            "NotFound",
            message.into(),
            false,
            Some("Verify the requested log file exists under .macc/log and retry".to_string()),
            context,
            None,
        )
    }

    pub(super) fn worktree_not_found(
        message: impl Into<String>,
        context: Option<serde_json::Value>,
    ) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            WEB_ERR_WORKTREE_NOT_FOUND,
            "NotFound",
            message.into(),
            false,
            Some("Verify the worktree ID exists and retry".to_string()),
            context,
            None,
        )
    }

    pub(super) fn terminal_not_found(
        message: impl Into<String>,
        context: Option<serde_json::Value>,
    ) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            WEB_ERR_TERMINAL_NOT_FOUND,
            "NotFound",
            message.into(),
            false,
            Some("Create a new terminal session and retry".to_string()),
            context,
            None,
        )
    }

    pub(super) fn conflict(message: impl Into<String>, context: Option<serde_json::Value>) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            WEB_ERR_REGISTRY_CONFLICT,
            "Conflict",
            message.into(),
            false,
            Some("Move the task into an operator-manageable state, then retry".to_string()),
            context,
            None,
        )
    }

    pub(super) fn worktree_conflict(
        message: impl Into<String>,
        context: Option<serde_json::Value>,
    ) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            WEB_ERR_WORKTREE_CONFLICT,
            "Conflict",
            message.into(),
            false,
            Some("Resolve the worktree state or repeat the request with force".to_string()),
            context,
            None,
        )
    }

    pub(super) fn terminal_conflict(
        message: impl Into<String>,
        context: Option<serde_json::Value>,
    ) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            WEB_ERR_TERMINAL_CONFLICT,
            "Conflict",
            message.into(),
            false,
            Some("Wait for the existing terminal session to exit, then retry".to_string()),
            context,
            None,
        )
    }
}

impl From<MaccError> for ApiError {
    fn from(err: MaccError) -> Self {
        match err {
            MaccError::ApplyPreparation { report, source } => {
                let mut response = Self::from(*source);
                response.body.error.preparation = Some(report);
                response
            }
            MaccError::CheckpointSuperseded {
                ref id,
                ref current_id,
            } => ApiError::new(
                StatusCode::CONFLICT,
                "checkpoint_superseded",
                "Conflict",
                err.to_string(),
                true,
                Some("Inspect the current checkpoint before retrying.".into()),
                Some(serde_json::json!({"checkpoint":id, "current_checkpoint":current_id})),
                None,
            ),
            MaccError::CheckpointWorktreeReview {
                ref id, ref sha, ..
            } => ApiError::new(
                StatusCode::CONFLICT,
                "checkpoint_worktree_review",
                "Conflict",
                err.to_string(),
                false,
                Some("Review the retained changes with macc coordinator resume.".into()),
                Some(serde_json::json!({"checkpoint":id, "expected_sha256":sha})),
                None,
            ),
            MaccError::PrdPlanDrift { plan_id, message } => ApiError::new(
                StatusCode::CONFLICT,
                "prd_plan_drift",
                "Conflict",
                message,
                false,
                Some("Run macc coordinator sync in a terminal to review the edits".into()),
                Some(serde_json::json!({"plan_id":plan_id})),
                None,
            ),
            MaccError::ConfigRevisionConflict => ApiError::new(
                StatusCode::CONFLICT,
                "config_revision_conflict",
                "Conflict",
                err.to_string(),
                false,
                Some("Load the latest configuration and review your edits before saving".into()),
                None,
                None,
            ),
            MaccError::Validation(message)
                if message.starts_with(macc_core::prd_queue::reporting::RESOURCE_WAIT) =>
            {
                ApiError::new(
                    StatusCode::CONFLICT,
                    macc_core::prd_queue::reporting::RESOURCE_WAIT,
                    "Conflict",
                    message,
                    true,
                    Some("Retry when the resource is available.".into()),
                    None,
                    None,
                )
            }
            MaccError::Validation(message) => ApiError::new(
                StatusCode::BAD_REQUEST,
                WEB_ERR_VALIDATION,
                "Validation",
                message,
                false,
                Some("Check input data for correctness".to_string()),
                None,
                None,
            ),
            MaccError::NotProcessOwner {
                handle,
                current_owner,
            } => ApiError::new(
                StatusCode::FORBIDDEN,
                WEB_ERR_NOT_PROCESS_OWNER,
                "Auth",
                "Client is not the owner of this process.".to_string(),
                false,
                Some("Request process takeover, then retry the modifying action".to_string()),
                Some(serde_json::json!({
                    "process_kind": format!("{:?}", handle.kind),
                    "project_root": handle.project_root,
                    "pid": handle.pid,
                    "current_owner": current_owner,
                })),
                None,
            ),
            MaccError::ToolSpec {
                path,
                line,
                column,
                message,
            } => ApiError::new(
                StatusCode::BAD_REQUEST,
                WEB_ERR_TOOLSPEC,
                "Validation",
                message,
                false,
                Some("Fix the tool specification format".to_string()),
                Some(serde_json::json!({
                    "path": path,
                    "line": line,
                    "column": column,
                })),
                None,
            ),
            MaccError::UserScopeNotAllowed(message) => ApiError::new(
                StatusCode::FORBIDDEN,
                WEB_ERR_AUTH_SCOPE,
                "Auth",
                message,
                false,
                Some("Ensure correct authentication scope".to_string()),
                None,
                None,
            ),
            MaccError::ProjectRootNotFound { start_dir } => ApiError::new(
                StatusCode::NOT_FOUND,
                WEB_ERR_PROJECT_ROOT_NOT_FOUND,
                "NotFound",
                "Project root not found.".to_string(),
                false,
                Some("Run the command from within a valid project directory".to_string()),
                Some(serde_json::json!({ "start_dir": start_dir })),
                None,
            ),
            MaccError::HomeDirNotFound => ApiError::new(
                StatusCode::NOT_FOUND,
                WEB_ERR_HOME_NOT_FOUND,
                "NotFound",
                "User home directory not found.".to_string(),
                false,
                Some("Ensure HOME environment variable is set".to_string()),
                None,
                None,
            ),
            MaccError::SecretDetected { path, details } => ApiError::new(
                StatusCode::BAD_REQUEST,
                WEB_ERR_SECRET_DETECTED,
                "Validation",
                "Secret detected in output.".to_string(),
                false,
                Some("Remove the detected secret from the file or output".to_string()),
                Some(serde_json::json!({ "path": path, "details": details })),
                None,
            ),
            MaccError::Config { path, source } => ApiError::new(
                StatusCode::BAD_REQUEST,
                WEB_ERR_CONFIG,
                "Validation",
                format!("Configuration error in {}: {}", path, source),
                false,
                Some("Fix the syntax or content of the configuration file".to_string()),
                Some(serde_json::json!({ "path": path })),
                Some(source.to_string()),
            ),
            MaccError::Io {
                path,
                action,
                source,
            } => ApiError::new(
                StatusCode::BAD_GATEWAY,
                WEB_ERR_IO,
                "Dependency",
                format!("I/O error during {}.", action),
                true,
                Some("Check file permissions and disk space, then retry".to_string()),
                Some(serde_json::json!({ "path": path, "action": action })),
                Some(source.to_string()),
            ),
            MaccError::SyncPublication(report) => ApiError::new(
                StatusCode::CONFLICT,
                "sync_publication_failed",
                "Conflict",
                report.to_string(),
                false,
                None,
                Some(serde_json::json!({"sync_report":report})),
                None,
            ),
            MaccError::ScopedPrd(incident) => ApiError::new(
                StatusCode::CONFLICT,
                WEB_ERR_COORDINATOR,
                "Conflict",
                incident.to_string(),
                false,
                Some("Inspect the preserved scoped PRD and native worker recovery status".into()),
                Some(serde_json::json!({"code":"E901","incident":incident})),
                None,
            ),
            MaccError::Coordinator { code, message } => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                WEB_ERR_COORDINATOR,
                "Internal",
                message,
                true,
                Some("Retry the operation. If it persists, check coordinator logs".to_string()),
                Some(serde_json::json!({ "code": code })),
                None,
            ),
            MaccError::Storage { backend, message } => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                WEB_ERR_STORAGE,
                "Internal",
                message,
                true,
                Some("Check storage backend availability and retry".to_string()),
                Some(serde_json::json!({ "backend": backend })),
                None,
            ),
            MaccError::Git { operation, message } => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                WEB_ERR_GIT,
                "Internal",
                message,
                false,
                Some("Check git repository state manually".to_string()),
                Some(serde_json::json!({ "operation": operation })),
                None,
            ),
            MaccError::Fetch { url, message } => ApiError::new(
                StatusCode::BAD_GATEWAY,
                WEB_ERR_FETCH,
                "Dependency",
                message,
                true,
                Some("Check network connection and retry".to_string()),
                Some(serde_json::json!({ "url": url })),
                None,
            ),
            MaccError::Catalog { operation, message } => ApiError::new(
                StatusCode::BAD_REQUEST,
                WEB_ERR_CATALOG,
                "Validation",
                message,
                false,
                Some("Check catalog operation payload".to_string()),
                Some(serde_json::json!({ "operation": operation })),
                None,
            ),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(self.body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use macc_core::process_ownership::{ProcessHandle, ProcessKind};
    use macc_core::MaccError;
    use std::path::PathBuf;

    #[test]
    fn superseded_preview_and_resource_wait_are_retryable() {
        let err: ApiError = MaccError::CheckpointSuperseded {
            id: "prior".into(),
            current_id: "new".into(),
        }
        .into();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert!(err.body.error.retryable);
        assert_eq!(err.body.error.context.unwrap()["current_checkpoint"], "new");
        let wait: ApiError = MaccError::Validation(format!(
            "{} Task A is waiting for checkpoint access.",
            macc_core::prd_queue::reporting::RESOURCE_WAIT
        ))
        .into();
        assert_eq!(wait.status, StatusCode::CONFLICT);
        assert!(wait.body.error.retryable);
    }

    #[test]
    fn sync_conflict_preserves_the_partial_report_and_cli_message() {
        let report = serde_json::from_value::<macc_core::coordinator::commit_reconciler::SyncReport>(serde_json::json!({
            "reference_branch":"main", "outcome":"partial",
            "branches":[
                {"branch":"a","status":"merged","paths":["a"],"discovered_task_ids":["A"],"merged_task_ids":["A"]},
                {"branch":"b","status":"conflict","paths":["review  final.txt"],"discovered_task_ids":["B"],"merged_task_ids":[]}
            ]
        })).unwrap();
        let message = report.to_string();
        let error = ApiError::from(MaccError::SyncPublication(Box::new(report)));
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert_eq!(error.body.error.message, message);
        let context = error.body.error.context.unwrap();
        assert_eq!(context["sync_report"]["outcome"], "partial");
        assert_eq!(
            context["sync_report"]["branches"][1]["paths"][0],
            "review  final.txt"
        );
    }

    #[test]
    fn api_error_mapping_validation() {
        let err: ApiError = MaccError::Validation("bad input".to_string()).into();
        assert_eq!(err.body.error.code, "MACC-WEB-1000");
        assert_eq!(err.body.error.category, "Validation");
        assert_eq!(err.body.error.retryable, false);
        assert!(err.body.error.recommended_action.is_some());
    }

    #[test]
    fn api_error_mapping_not_found() {
        let err: ApiError = MaccError::ProjectRootNotFound {
            start_dir: "/tmp".to_string(),
        }
        .into();
        assert_eq!(err.body.error.code, "MACC-WEB-2000");
        assert_eq!(err.body.error.category, "NotFound");
        assert_eq!(err.body.error.retryable, false);
        assert!(err.body.error.recommended_action.is_some());
    }

    #[test]
    fn api_error_mapping_conflict_auth() {
        let err: ApiError = MaccError::UserScopeNotAllowed("no".to_string()).into();
        assert_eq!(err.body.error.code, "MACC-WEB-3000");
        assert_eq!(err.body.error.category, "Auth");
        assert_eq!(err.body.error.retryable, false);
        assert!(err.body.error.recommended_action.is_some());
    }

    #[test]
    fn api_error_mapping_dependency() {
        let err: ApiError = MaccError::Io {
            path: "f".to_string(),
            action: "read".to_string(),
            source: std::io::Error::from(std::io::ErrorKind::NotFound).into(),
        }
        .into();
        assert_eq!(err.body.error.code, "MACC-WEB-4000");
        assert_eq!(err.body.error.category, "Dependency");
        assert_eq!(err.body.error.retryable, true);
        assert!(err.body.error.recommended_action.is_some());
    }

    #[test]
    fn api_error_mapping_internal() {
        let err: ApiError = MaccError::Coordinator {
            code: "C",
            message: "M".to_string(),
        }
        .into();
        assert_eq!(err.body.error.code, "MACC-WEB-5000");
        assert_eq!(err.body.error.category, "Internal");
        assert_eq!(err.body.error.retryable, true);
        assert!(err.body.error.recommended_action.is_some());
    }

    #[test]
    fn api_error_mapping_not_process_owner() {
        let handle = ProcessHandle {
            kind: ProcessKind::Coordinator,
            project_root: PathBuf::from("/tmp/test-proj"),
            pid: Some(1234),
        };
        let err: ApiError = MaccError::NotProcessOwner {
            handle,
            current_owner: Some("other-client".to_string()),
        }
        .into();
        assert_eq!(err.status, axum::http::StatusCode::FORBIDDEN);
        assert_eq!(err.body.error.code, "not_process_owner");
        assert_eq!(err.body.error.category, "Auth");
        assert_eq!(err.body.error.retryable, false);
        assert!(err.body.error.recommended_action.is_some());
        let ctx = err.body.error.context.as_ref().expect("context present");
        assert_eq!(ctx["current_owner"], "other-client");
    }
}
