//! Full performer → shared runner → session service → Git, without model calls.
use super::*;
use std::os::unix::fs::PermissionsExt;

fn run_case(fail_mode: &str) -> (tempfile::TempDir, std::process::Output, Vec<Value>) {
    let (temp, lib) = setup();
    let root = temp.path();
    let mut prd =
        json!({"tasks":[{"id":"A","title":"Keep work","acceptance_criteria":["Keep work"]}]});
    if matches!(fail_mode, "scoped_assignment" | "standalone_batch") {
        prd["tasks"].as_array_mut().unwrap().insert(
            0,
            json!({"id":"B","title":"Second task", "acceptance_criteria":["Store work"]}),
        );
    }
    if fail_mode == "missing_android_receipt" {
        prd["android_validation"] = json!(true);
        prd["tasks"][0]["device_phase"] = json!({"mode":"session","platform":"android"});
    }
    let original_prd = prd.to_string();
    std::fs::write(root.join("worktree.prd.json"), &original_prd).unwrap();
    std::fs::write(
        root.join(".macc/worktree.json"),
        json!({"id":"worker-test","slug":"worker-test","tool":"future-ai","branch":"main","base":"main"}).to_string(),
    )
    .unwrap();
    let wrapper = root.join(".macc/runner.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/bash\nTOOL_ID=future-ai\nTOOL_LOG_PREFIX=test\nsource '{}' \"$@\"\n",
            lib.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = root.join(".macc/tool.json");
    let mut spec: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    spec["performer"]["runner"] = json!(wrapper);
    // Equivalent declared stream contract to the multi-turn production adapter.
    spec["performer"]["usage"] = json!({"schema":"future-stream-v2","required_for_checkpoint":true,"append_args":["--verbose"],"replace_values":{"--output-format":"stream-json"},"event_match":{"/type":"result"},"text_match":{"/type":"result"},"text":["/result"],"text_arrays":[{"event_match":{"/type":"assistant"},"path":"/message/content","item_match":{"/type":"text"},"text":["/text"]}],"session_id":"/session_id","fields":{"input_uncached":"/usage/input","output":"/usage/output"}});
    for mode in ["create", "resume"] {
        spec["performer"]["session"][mode]["args"] = json!([
            root.join("fake-ai.sh"),
            mode,
            "{session_id}",
            "--output-format",
            "text"
        ]);
    }
    std::fs::write(path, spec.to_string()).unwrap();
    std::fs::write(root.join("fake-ai.sh"),r#"#!/bin/bash
set -eu
printf '%s\t%s\n' "$1" "$2" >> "$CALL_LOG"
[[ "$3" == --output-format && "$4" == stream-json && "$5" == --verbose ]] || exit 42
if [[ "$FAIL_MODE" == transient && ! -f .macc/first-failure ]]; then
  touch .macc/first-failure
  echo 'Error: temporary transport failure' >&2
  exit 23
fi
printf 'retained work\n' >> implementation.txt
ack="$(printf '%s\n' "${@: -1}" | sed -n '/^MACC_CHECKPOINT_ACK: /p')"
if [[ "$FAIL_MODE" != missing_ack ]]; then
  jq -nc --arg ack "$ack" '{type:"assistant",message:{content:[{type:"thinking",thinking:"private-unprojected"},{type:"text",text:$ack}]}}'
else
  # A tool echo of the prompt must not satisfy assistant acknowledgement.
  jq -nc --arg ack "$ack" '{type:"user",message:{content:[{type:"text",text:$ack}]}}'
fi
jq -nc --arg sid "$2" '{type:"result",session_id:$sid,result:"MACC_TASK_RESULT: success_with_changes",usage:{input:17,output:3}}'
"#).unwrap();
    let decision_context = if fail_mode.starts_with("decisions") {
        use macc_core::coordinator::decisions as dm;
        let paths = macc_core::ProjectPaths::from_root(root);
        let mut cfg = macc_core::load_canonical_config(&paths.config_path).unwrap();
        let c = cfg
            .automation
            .coordinator
            .get_or_insert_with(Default::default);
        c.prd_file = Some("worktree.prd.json".into());
        c.reference_branch = Some("main".into());
        let policy = dm::Policy {
            enabled: true,
            ..Default::default()
        };
        c.decisions = Some(policy.clone());
        macc_core::save_canonical_config(&paths, &cfg).unwrap();
        let (mut store, plan) = dm::active_plan(root).unwrap();
        let request:dm::Request=serde_json::from_value(json!({"idempotency_key":"operator-direction","task_id":"A","question":"Which contract?","recommendation":"Preserve contract bytes","investigated":["Read consumer contracts"],"impact":{"evidence":["Operator clarification"]}})).unwrap();
        let d = store
            .submit(&plan, request, "operator", "human", &policy)
            .unwrap();
        store.answer_structured(&d.id,d.version,"Preserve the existing public contract. This exact wording must reach the provider.",None,"operator",false,&policy).unwrap();
        let plan = store.plan(&plan.id).unwrap();
        Some(
            store
                .issue(&plan, "A", "decision-lifecycle-test", "dev", root, &policy)
                .unwrap()
                .0,
        )
    } else {
        None
    };
    if decision_context.is_some() {
        let path = root.join("fake-ai.sh");
        let mut script = std::fs::read_to_string(&path).unwrap();
        script=script.replace("printf 'retained work", "[[ \"${@: -1}\" == *'This exact wording must reach the provider.'* ]] || exit 43\nprintf 'retained work");
        script=script.replace("jq -nc --arg sid", "if [[ \"$FAIL_MODE\" != decisions_missing_ack ]]; then\n  decision_ack=\"$(printf '%s\\n' \"${@: -1}\" | sed -n '/^MACC_DECISION_ACK: /p')\"\n  jq -nc --arg ack \"$decision_ack\" '{type:\"assistant\",message:{content:[{type:\"text\",text:$ack}]}}'\nfi\njq -nc --arg sid");
        if fail_mode == "decisions_intervention" {
            script = script.replace("jq -nc --arg sid", r#"cat > .macc/manual-request.json <<'JSON'
{"idempotency_key":"usb-device","task_id":"A","kind":"intervention","question":"Connect the USB device and return its status","recommendation":"Wait for the observed result","investigated":["Worker has no physical access"],"impact":{"evidence":["USB hardware unavailable to worker"]},"intervention":{"action":"Connect and unlock the device","inaccessible_reason":"No physical access from this worker","expected_result":"Paste the actual device status","verification":"Run the local device listing"}}
JSON
"$MACC_DECISION_CLI" decisions request --file .macc/manual-request.json > .macc/manual-request-result.json
jq -nc --arg sid"#);
            script = script.replace("MACC_TASK_RESULT: success_with_changes", "MACC_TASK_RESULT: precondition_unmet\\nMACC_TASK_RESULT_EXP: Awaiting actual USB connection and user result");
        }
        std::fs::write(path, script).unwrap();
    }
    let mut performer = Command::new("bash");
    if fail_mode == "scoped_assignment" {
        performer.env("MACC_CLAIM_ID", "test-claim");
    }
    if let Some(context) = &decision_context {
        performer
            .env("MACC_DECISION_ROOT", root)
            .env("MACC_DECISION_PLAN", &context.plan_id)
            .env("MACC_DECISION_ATTEMPT", &context.attempt_id)
            .env("MACC_DECISION_PHASE", "dev")
            .env(
                "MACC_DECISION_CONTEXT_FILE",
                root.join(".macc/runtime/decisions/decision-lifecycle-test/dev.json"),
            )
            .env("MACC_DECISION_CLI", env!("CARGO_BIN_EXE_macc"));
    }
    let out = performer
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("../automat/performer.sh"))
        .arg("--repo")
        .arg(root)
        .arg("--worktree")
        .arg(root)
        .args(["--task-id", "A", "--tool", "future-ai", "--registry"])
        .arg(root.join("registry.json"))
        .arg("--prd")
        .arg(root.join("worktree.prd.json"))
        .env("COORD_EVENTS_FILE", root.join(".macc/events.jsonl"))
        .env("MACC_SESSION_SERVICE_BIN", env!("CARGO_BIN_EXE_macc"))
        .env("MACC_INTERNAL_INVOCATION", "1")
        .env("MACC_SESSION_ROLE", "performer")
        .env("MACC_MODEL_TIER", "")
        .env("PERFORMER_SPINNER", "false")
        .env("CALL_LOG", root.join("calls.tsv"))
        .env("FAIL_MODE", fail_mode)
        .current_dir(root)
        .output()
        .unwrap();
    if !out.status.success() {
        if let Ok(log) = std::fs::read_to_string(root.join(".macc/log/performer/A.md")) {
            eprintln!("PERFORMER LOG ({fail_mode}): {log}");
        }
    }
    let events = std::fs::read_to_string(root.join(".macc/events.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        std::fs::read_to_string(root.join("worktree.prd.json")).unwrap(),
        original_prd
    );
    (temp, out, events)
}
#[test]
fn streamed_initial_ack_allows_actual_performer_commit_in_passive_capture_mode() {
    let (temp, out, events) = run_case("scoped_assignment");
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let root = temp.path();
    let commit = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "-1", "--format=%s%n%b"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&commit.stdout).contains("[macc:task A]"));
    assert_eq!(
        events
            .iter()
            .filter(|e| e["type"] == "phase_result" && e["status"] == "done")
            .count(),
        1
    );
    let committed = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["show", "HEAD:implementation.txt"])
        .output()
        .unwrap();
    assert_eq!(committed.stdout, b"retained work\n");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("command not found"));
    assert!(events
        .iter()
        .any(|e| e["type"] == "phase_result" && e["status"] == "done"));
    let usage = value(cli(root, &["usage"], None));
    assert_eq!(usage["records"][0]["incremental"]["input_uncached"], 17);
}
#[test]
fn standalone_performer_delivers_each_task_without_rewriting_the_prd() {
    let (temp, out, events) = run_case("standalone_batch");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let completed: Vec<_> = events
        .iter()
        .filter(|event| event["type"] == "phase_result" && event["status"] == "done")
        .map(|event| event["task_id"].as_str().unwrap())
        .collect();
    assert_eq!(completed, ["B", "A"]);
    let commits = Command::new("git")
        .current_dir(temp.path())
        .args(["log", "-2", "--format=%b"])
        .output()
        .unwrap();
    let trailers = String::from_utf8(commits.stdout).unwrap();
    assert!(trailers.contains("[macc:task A]") && trailers.contains("[macc:task B]"));
}
#[test]
fn transient_retry_is_progress_until_the_final_attempt_completes() {
    let (temp, out, events) = run_case("transient");
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(temp.path().join("calls.tsv"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    assert!(!events
        .iter()
        .any(|e| e["type"] == "phase_result" && e["status"] == "failed"));
    assert!(events
        .iter()
        .any(|e| e["type"] == "progress" && e["payload"]["exit_status"] == 23));
}
#[test]
fn checkpoint_protocol_failure_is_terminal_preserves_work_and_never_retries_or_commits() {
    let (temp, out, events) = run_case("missing_ack");
    assert!(!out.status.success());
    let root = temp.path();
    assert_eq!(
        std::fs::read_to_string(root.join("calls.tsv"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert!(root.join("implementation.txt").exists());
    let commit = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["log", "-1", "--format=%s"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&commit.stdout).trim(), "initial");
    let failure = events
        .iter()
        .find(|e| e["type"] == "phase_result" && e["status"] == "failed")
        .unwrap();
    assert_eq!(failure["payload"]["error_code"], "E103");
    assert!(failure["payload"]["result_exp"]
        .as_str()
        .unwrap()
        .contains("Missing expected acknowledgement in assistant output for this invocation: MACC_CHECKPOINT_ACK:"));
}
#[test]
fn decision_feedback_reaches_the_real_performer_and_receipt_records_assistant_ack() {
    let (temp, out, events) = run_case("decisions");
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(events
        .iter()
        .any(|e| e["type"] == "phase_result" && e["status"] == "done"));
    let store = macc_core::coordinator::decisions::Store::open(temp.path()).unwrap();
    let plan = store.plans().unwrap().pop().unwrap();
    let history = store.context_history(&plan.id, "A").unwrap();
    assert_eq!(history[0]["receipt"]["acknowledged"], true);
    assert!(history[0]["rendered"]
        .as_str()
        .unwrap()
        .contains("This exact wording must reach the provider."));
}
#[test]
fn missing_decision_ack_preserves_performer_work_and_prevents_commit() {
    let (temp, out, events) = run_case("decisions_missing_ack");
    assert!(!out.status.success());
    assert!(temp.path().join("implementation.txt").exists());
    let commit = Command::new("git")
        .arg("-C")
        .arg(temp.path())
        .args(["log", "-1", "--format=%s"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&commit.stdout).trim(), "initial");
    assert!(events
        .iter()
        .any(|e| e["type"] == "phase_result" && e["status"] == "failed"));
    assert_eq!(
        std::fs::read_to_string(temp.path().join("calls.tsv"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn real_performer_can_request_user_hardware_intervention_without_losing_work() {
    use macc_core::coordinator::decisions as dm;
    let (temp, _out, events) = run_case("decisions_intervention");
    assert!(temp.path().join("implementation.txt").exists());
    let mut store = dm::Store::open(temp.path()).unwrap();
    let plan = store.plans().unwrap().pop().unwrap();
    let d = store
        .decisions(&plan.id)
        .unwrap()
        .into_iter()
        .find(|d| d.request.kind == "intervention")
        .expect("Actual performer CLI must record its intervention");
    assert_eq!(d.status, "pending_human");
    assert!(d.resolution.is_none());
    assert!(
        events
            .iter()
            .any(|e| e["type"] == "phase_result"
                && e["payload"]["result_kind"] == "precondition_unmet"),
        "{events:?}"
    );
    let head = Command::new("git")
        .arg("-C")
        .arg(temp.path())
        .args(["log", "-1", "--format=%s"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "initial");
    let p = dm::policy(temp.path()).unwrap();
    let answer = dm::AnswerInput {
        response_mode: Some(dm::AnswerMode::Structured),
        text: "Actual hardware observation".into(),
        fields: std::collections::BTreeMap::from([
            (dm::RESPONSE_MODE.into(), "completed".into()),
            ("performed".into(), "yes".into()),
            ("result".into(), "Device USB-42 ready".into()),
        ]),
        ..Default::default()
    };
    store
        .answer_details(&d.id, d.version, &answer, "Operator", &p)
        .unwrap();
    let current = store.plan(&plan.id).unwrap();
    assert!(store
        .context(&current, "A", "after-hardware", "dev", &p)
        .unwrap()
        .render()
        .contains("Device USB-42 ready"));
    store.verify().unwrap();
}

#[test]
fn android_session_cannot_commit_success_without_a_candidate_replay() {
    let (temp, out, events) = run_case("missing_android_receipt");
    assert!(!out.status.success());
    let failure = events
        .iter()
        .find(|e| e["type"] == "phase_result" && e["status"] == "failed")
        .unwrap();
    let payload = &failure["payload"];
    assert_eq!(payload["origin"], "device_validation");
    assert_eq!(payload["result_kind"], "error_with_changes");
    assert!(
        payload["result_exp"]
            .as_str()
            .unwrap()
            .contains("Missing build receipt"),
        "{payload}"
    );
    assert!(temp.path().join("implementation.txt").exists());
    let commit = Command::new("git")
        .current_dir(temp.path())
        .args(["log", "-1", "--format=%s"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&commit.stdout).trim(), "initial");
}
