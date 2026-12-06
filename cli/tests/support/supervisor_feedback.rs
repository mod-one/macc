//! Verification feedback loop: a rejection is handed back to the repair agent.
use super::*;

fn settled(root: &Path, status: &str) -> Value {
    let result = std::panic::catch_unwind(|| {
        wait_for(|| {
            report(root).is_some_and(|v| {
                v["intervention"]["status"] == status
                    || matches!(
                        v["intervention"]["status"].as_str(),
                        Some("recovered" | "escalated" | "interrupted")
                    )
            })
        });
        let current = report(root).unwrap();
        assert_eq!(
            current["intervention"]["status"], status,
            "{}",
            current["intervention"]["detail"]
        );
        current
    });
    match result {
        Ok(current) => current,
        Err(error) => {
            eprintln!(
                "Expected supervisor status {status}; fixture {}",
                root.display()
            );
            for file in [
                ".macc/log/supervisor/latest.json",
                ".macc/calls.log",
                ".macc/log/coordinator/daemon-stderr.log",
                ".macc/log/coordinator/daemon-stdout.log",
            ] {
                diagnostic_tail(&root.join(file));
            }
            if let Some(current) = report(root) {
                if let Some(dir) = current["intervention"]["log_dir"].as_str() {
                    for file in [
                        "diagnosis-stderr.log",
                        "repair-stderr.log",
                        "verification-stderr.log",
                        "repair-round-2-stderr.log",
                        "verification-round-2-stderr.log",
                        "validation-0.log",
                        "baseline-0.log",
                        "tool-error.json",
                    ] {
                        diagnostic_tail(&Path::new(dir).join(file));
                    }
                }
            }
            std::panic::resume_unwind(error);
        }
    }
}

fn diagnostic_tail(path: &Path) {
    use std::io::{Read, Seek, SeekFrom};
    let tail = (|| -> std::io::Result<String> {
        let mut file = std::fs::File::open(path)?;
        let start = file.metadata()?.len().saturating_sub(4096);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.take(4096).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    })();
    match tail {
        Ok(text) => eprintln!("{} (last 4096 bytes):\n{text}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!("{}: {error}", path.display()),
    }
}
fn calls(root: &Path, phase: &str) -> usize {
    std::fs::read_to_string(root.join(".macc/calls.log"))
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == phase)
        .count()
}

#[test]
fn rejected_verification_is_fed_back_and_the_next_round_is_integrated() {
    let temp = fixture(false);
    let root = temp.path();
    // The first repair leaves the same named failure as the baseline. Opaque
    // failing shell output cannot establish that fact for native validation.
    let validation = "echo 'TAP version 13'; echo '1..1'; if test $(cat defect.txt) = fixed; then echo 'ok 1 - defect corrected'; else echo 'not ok 1 - defect corrected'; exit 1; fi";
    let config = root.join(".macc/macc.yaml");
    let text = std::fs::read_to_string(&config).unwrap();
    let old = "      - \"test $(cat defect.txt) = fixed\"\n";
    assert!(text.contains(old), "fixture validation command changed");
    std::fs::write(
        &config,
        text.replace(
            old,
            &format!("      - {}\n", serde_json::to_string(validation).unwrap()),
        ),
    )
    .unwrap();
    std::fs::write(root.join(".macc/fake-agent.sh"),r#"#!/bin/sh
set -eu
log="$(dirname "$0")/calls.log"
case "$1" in
 *"Diagnose first"*) printf '%s' '{"summary":"defect.txt is broken; repair it","repairable":true,"task_ids":["ROOT"]}' > .macc/supervisor-diagnosis.json ;;
 *"Independently verify"*) printf 'verification\n' >> "$log"
   if test "$(cat defect.txt)" = fixed; then
     printf '%s' '{"candidate_verdict":"verified","explanation":"defect corrected"}' > .macc/supervisor-verification.json
   else
     printf '%s' '{"candidate_verdict":"defective","explanation":"defect.txt is only partial; write fixed"}' > .macc/supervisor-verification.json
   fi ;;
 *"authorized MACC supervisor repair agent"*) printf 'repair\n' >> "$log"
   case "$1" in
    *"defect.txt is only partial; write fixed"*) test "$(cat defect.txt)" = partial; printf 'fixed\n' > defect.txt ;;
    *) printf 'partial\n' > defect.txt ;;
   esac ;;
 *) exit 9 ;;
esac
"#).unwrap();
    let supervisor = start(root);
    let r = settled(root, "recovered");
    assert_eq!(r["intervention"]["attempt"], 1);
    assert_eq!(r["intervention"]["repair_rounds"], 2);
    assert_eq!(calls(root, "repair"), 2);
    assert_eq!(calls(root, "verification"), 2);
    assert_eq!(
        std::fs::read_to_string(root.join("defect.txt")).unwrap(),
        "fixed\n"
    );
    let dir = Path::new(r["intervention"]["log_dir"].as_str().unwrap());
    assert!(
        std::fs::read_to_string(dir.join("repair-round-2-prompt.txt"))
            .unwrap()
            .contains("defect.txt is only partial; write fixed")
    );
    assert!(dir.join("verification-round-2-prompt.txt").exists());
    // The rejected round's logs are kept apart from the accepted round's.
    assert!(dir.join("round-1/validation-0.log").exists());
    assert!(dir.join("round-1/baseline-0.log").exists());
    assert!(dir.join("validation-0.log").exists());
    assert!(!dir.join("baseline-0.log").exists());
    let failing_report = "TAP version 13\n1..1\nnot ok 1 - defect corrected\n";
    assert_eq!(
        std::fs::read_to_string(dir.join("round-1/validation-0.log")).unwrap(),
        failing_report
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("round-1/baseline-0.log")).unwrap(),
        failing_report
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("validation-0.log")).unwrap(),
        "TAP version 13\n1..1\nok 1 - defect corrected\n"
    );
    drop(supervisor);
}

#[test]
fn verification_needing_a_human_decision_escalates_without_another_round() {
    let temp = fixture(false);
    let root = temp.path();
    std::fs::write(root.join(".macc/fake-agent.sh"),r#"#!/bin/sh
set -eu
log="$(dirname "$0")/calls.log"
case "$1" in
 *"Diagnose first"*) printf '%s' '{"summary":"defect.txt is broken; repair it","repairable":true,"task_ids":["ROOT"]}' > .macc/supervisor-diagnosis.json ;;
 *"Independently verify"*) printf '%s' '{"candidate_verdict":"needs_decision","explanation":"the repair reverses a deliberate access rule"}' > .macc/supervisor-verification.json ;;
 *"authorized MACC supervisor repair agent"*) printf 'repair\n' >> "$log"; printf 'fixed\n' > defect.txt ;;
 *) exit 9 ;;
esac
"#).unwrap();
    let supervisor = start(root);
    let r = settled(root, "escalated");
    wait_for(|| report(root).is_some_and(|v| v["intervention"]["next_action"].is_string()));
    let r2 = report(root).unwrap();
    assert_eq!(calls(root, "repair"), 1);
    assert_eq!(r["intervention"]["repair_rounds"], 1);
    assert!(r["intervention"]["detail"]
        .as_str()
        .unwrap()
        .contains("Repair needs a human decision: the repair reverses a deliberate access rule"));
    assert!(r2["intervention"]["next_action"]
        .as_str()
        .unwrap()
        .starts_with("Make the human decision named in the reason"));
    assert!(r["intervention"]["restart_pid"].is_null());
    assert_eq!(
        std::fs::read_to_string(root.join("defect.txt")).unwrap(),
        "broken\n"
    );
    drop(supervisor);
}

#[test]
fn a_single_round_budget_keeps_the_former_behaviour() {
    let temp = fixture(true);
    let root = temp.path();
    let config = root.join(".macc/macc.yaml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        text.replace(
            "    max_restart_attempts: 1\n",
            "    max_restart_attempts: 1\n    max_repair_rounds: 1\n",
        ),
    )
    .unwrap();
    let supervisor = start(root);
    let r = settled(root, "escalated");
    assert_eq!(r["intervention"]["repair_rounds"], 1);
    let dir = Path::new(r["intervention"]["log_dir"].as_str().unwrap());
    assert!(!dir.join("repair-round-2-prompt.txt").exists());
    assert!(r["intervention"]["detail"]
        .as_str()
        .unwrap()
        .contains("Repair verification rejected after 1 repair round(s)"));
    drop(supervisor);
}
