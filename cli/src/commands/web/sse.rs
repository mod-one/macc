use super::errors::ApiError;
use super::WebState;
use async_stream::stream;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, Sse};
use macc_core::coordinator::COORDINATOR_EVENT_SCHEMA_VERSION;
use macc_core::coordinator_storage::{CoordinatorStoragePaths, SqliteStorage};
use macc_core::engine::CoordinatorEvent;
use macc_core::process_ownership::{ClientIdentity, ClientKind, ProcessHandle};
use serde::Deserialize;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SSE_POLL_INTERVAL: Duration = Duration::from_millis(250);
/// Events sent on connect when the client resumes nothing.
const SSE_INITIAL_BACKLOG: usize = 500;
/// Most events read per poll; a backlog drains over the next polls.
const SSE_POLL_BATCH: usize = 1000;
const SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
const WEB_CLIENT_HEADER: &str = "X-Macc-Client-Id";

#[derive(Debug, Default, Deserialize)]
pub(super) struct EventsQuery {
    #[serde(default)]
    pub(super) last_event_id: Option<String>,
    #[serde(default)]
    pub(super) client_id: Option<String>,
}

pub(super) async fn events_handler(
    State(state): State<WebState>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> std::result::Result<
    Sse<impl tokio_stream::Stream<Item = std::result::Result<Event, Infallible>>>,
    ApiError,
> {
    let last_event_id = resume_id(&query, &headers);
    let (initial_events, cursor) = initial_coordinator_events(&state, last_event_id)
        .await
        .map_err(ApiError::from)?;
    let viewer_guards =
        register_web_viewers(&state, web_client_id(&query, &headers)).map_err(|err| *err)?;

    Ok(Sse::new(coordinator_event_stream(
        state,
        initial_events,
        cursor,
        viewer_guards,
        SSE_POLL_INTERVAL,
        SSE_HEARTBEAT_INTERVAL,
    )))
}

pub(super) fn coordinator_event_stream(
    state: WebState,
    initial_events: std::collections::VecDeque<CoordinatorEvent>,
    mut cursor: i64,
    viewer_guards: Vec<macc_core::service::process_ownership::ProcessViewerGuard>,
    poll_interval: Duration,
    heartbeat_interval: Duration,
) -> impl tokio_stream::Stream<Item = std::result::Result<Event, Infallible>> {
    stream! {
        let _viewer_guards = viewer_guards;
        let mut pending_events = initial_events;
        let mut last_ownership_token =
            macc_core::process_ownership::ownership_change_token(&state.paths.root);
        let mut poll_tick = tokio::time::interval(poll_interval);
        let mut heartbeat_tick = tokio::time::interval(heartbeat_interval);
        poll_tick.tick().await;
        heartbeat_tick.tick().await;

        loop {
            while let Some(event) = pending_events.pop_front() {
                cursor = event.ingest_cursor().unwrap_or(cursor + 1);
                yield Ok(build_coordinator_sse_event(&event));
            }

            tokio::select! {
                _ = poll_tick.tick() => {
                    match coordinator_events_after(&state, cursor).await {
                        Ok(events) => {
                            pending_events = events;
                        }
                        Err(err) => {
                            tracing::warn!("failed to refresh coordinator SSE events: {}", err);
                        }
                    }
                    let current_token =
                        macc_core::process_ownership::ownership_change_token(&state.paths.root);
                    if current_token != last_ownership_token {
                        last_ownership_token = current_token;
                        let has_ownership_event = pending_events
                            .iter()
                            .any(|e| e.phase.as_deref() == Some("ownership"));
                        if !has_ownership_event {
                            // Synthetic notifications share the last delivered database cursor.
                            yield Ok(build_ownership_changed_sse_event(cursor));
                        }
                    }
                }
                _ = heartbeat_tick.tick() => {
                    yield Ok(build_heartbeat_sse_event(cursor));
                }
            }
        }
    }
}

pub(super) fn web_client_id(query: &EventsQuery, headers: &HeaderMap) -> Option<String> {
    query.client_id.clone().or_else(|| {
        headers
            .get(WEB_CLIENT_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    })
}

pub(super) fn register_web_viewers(
    state: &WebState,
    client_id: Option<String>,
) -> Result<Vec<macc_core::service::process_ownership::ProcessViewerGuard>, Box<ApiError>> {
    let Some(client_id) = client_id else {
        return Ok(Vec::new());
    };
    let records = state
        .engine
        .process_list_running(&state.paths.root)
        .map_err(|err| Box::new(ApiError::from(err)))?;
    let mut viewer_guards = Vec::with_capacity(records.len());

    for record in records {
        let now = chrono::Utc::now().to_rfc3339();
        let identity = ClientIdentity {
            client_id: client_id.clone(),
            kind: ClientKind::Web,
            connected_at: now.clone(),
            last_heartbeat: now,
        };
        let handle = ProcessHandle {
            kind: record.process.kind,
            project_root: record.process.project_root,
            pid: record.process.pid,
        };
        let guard = state
            .engine
            .process_register_viewer(&state.paths.root, handle, identity)
            .map_err(|err| Box::new(ApiError::from(err)))?;
        viewer_guards.push(guard);
    }

    Ok(viewer_guards)
}

pub(super) fn resume_id(query: &EventsQuery, headers: &HeaderMap) -> Option<String> {
    // A native EventSource reconnect can carry a newer position than its URL.
    headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .or_else(|| query.last_event_id.clone())
}

fn storage_with_events(
    paths: &macc_core::ProjectPaths,
) -> macc_core::Result<Option<SqliteStorage>> {
    let storage_paths = CoordinatorStoragePaths::from_project_paths(paths);
    if !storage_paths.sqlite_path.exists() {
        return Ok(None);
    }
    let sqlite = SqliteStorage::new(storage_paths);
    // Never switch cursor domains on a transient database error.
    Ok((sqlite.latest_event_cursor()? > 0 || sqlite.has_snapshot_data()?).then_some(sqlite))
}

fn cursor_id(cursor: i64) -> String {
    format!("cursor-v2-{cursor}")
}

fn parse_cursor(id: &str) -> Option<i64> {
    id.strip_prefix("cursor-v2-")?
        .parse()
        .ok()
        .filter(|n| *n >= 0)
}

/// Legacy producer IDs still identify an exact row. Old numeric, heartbeat,
/// pruned or unknown IDs cannot safely identify a prefix of the log. Replay
/// retained evidence from zero, in pages, instead of skipping to the tail.
pub(super) async fn initial_coordinator_events(
    state: &WebState,
    last_event_id: Option<String>,
) -> macc_core::Result<(VecDeque<CoordinatorEvent>, i64)> {
    let state = state.clone();
    blocking(move || match storage_with_events(&state.paths)? {
        Some(sqlite) => {
            let (records, cursor) = if let Some(id) = last_event_id.as_deref() {
                let cursor = match parse_cursor(id) {
                    Some(n) if n <= sqlite.latest_event_cursor()? => n,
                    Some(_) => 0,
                    None => sqlite.event_cursor(id)?.unwrap_or(0),
                };
                (sqlite.load_events_after(cursor, SSE_POLL_BATCH)?, cursor)
            } else {
                (sqlite.load_recent_events(SSE_INITIAL_BACKLOG)?, 0)
            };
            Ok((
                records
                    .into_iter()
                    .map(CoordinatorEvent::from_record)
                    .collect(),
                cursor,
            ))
        }
        None => {
            let events = state.engine.get_coordinator_events(&state.paths)?;
            let cursor = last_event_id
                .as_deref()
                .and_then(|id| {
                    parse_cursor(id)
                        .filter(|n| *n <= events.len() as i64)
                        .or_else(|| {
                            events
                                .iter()
                                .position(|event| event.event_id.as_deref() == Some(id))
                                .map(|i| i as i64 + 1)
                        })
                })
                .unwrap_or(0);
            Ok((events.into_iter().skip(cursor as usize).collect(), cursor))
        }
    })
    .await
}

/// The append-only JSON fallback uses file order, never producer sequence.
pub(super) async fn coordinator_events_after(
    state: &WebState,
    cursor: i64,
) -> macc_core::Result<VecDeque<CoordinatorEvent>> {
    let state = state.clone();
    blocking(move || match storage_with_events(&state.paths)? {
        Some(sqlite) => Ok(sqlite
            .load_events_after(cursor, SSE_POLL_BATCH)?
            .into_iter()
            .map(CoordinatorEvent::from_record)
            .collect()),
        None => Ok(state
            .engine
            .get_coordinator_events(&state.paths)?
            .into_iter()
            .skip(cursor as usize)
            .take(SSE_POLL_BATCH)
            .collect()),
    })
    .await
}

/// Storage reads block: keep them off the async workers.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> macc_core::Result<T> + Send + 'static,
) -> macc_core::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|err| {
            Err(macc_core::MaccError::Validation(format!(
                "event read task failed: {err}"
            )))
        })
}

pub(super) fn build_coordinator_sse_event(event: &CoordinatorEvent) -> Event {
    Event::default()
        .id(event
            .ingest_cursor()
            .map(cursor_id)
            .or_else(|| event.event_id.clone())
            .unwrap_or_default())
        .event("coordinator_event")
        .json_data(event.raw.clone())
        .expect("serialize coordinator event payload")
}

pub(super) fn build_ownership_changed_sse_event(seq: i64) -> Event {
    let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let event_id = format!(
        "evt-ownership_changed---{}-{}",
        seq,
        unix_timestamp_millis()
    );
    let payload = serde_json::json!({
        "schema_version": COORDINATOR_EVENT_SCHEMA_VERSION,
        "event_id": event_id,
        "seq": seq,
        "ingest_cursor": seq,
        "ts": ts,
        "source": "coordinator:native",
        "task_id": "-",
        "type": "ownership_changed",
        "phase": "ownership",
        "status": "info",
        "severity": "info"
    });

    Event::default()
        .id(cursor_id(seq))
        .event("coordinator_event")
        .json_data(payload)
        .expect("serialize ownership changed event payload")
}

pub(super) fn build_heartbeat_sse_event(cursor: i64) -> Event {
    let ts = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let heartbeat_id = format!("hb-{}-{}", cursor, unix_timestamp_millis());
    let payload = serde_json::json!({
        "schema_version": COORDINATOR_EVENT_SCHEMA_VERSION,
        "event_id": heartbeat_id,
        "seq": cursor,
        "ingest_cursor": cursor,
        "ts": ts,
        "source": "coordinator",
        "type": "heartbeat",
        "status": "ok"
    });

    Event::default()
        .id(cursor_id(cursor))
        .event("heartbeat")
        .json_data(payload)
        .expect("serialize heartbeat payload")
}

fn unix_timestamp_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}
