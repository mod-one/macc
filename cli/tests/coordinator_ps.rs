//! Exercise the real ps command against independent registry and kernel observations.
#![cfg(target_os = "linux")]
use macc_core::{
    coordinator::state::coordinator_state_registry_save,
    process_ownership::launched_group::{LaunchedGroup, Scope},
};
use serde_json::json;
use std::{
    fs,
    os::unix::process::CommandExt,
    process::{Child, Command},
};

struct Worker(Child);

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn ps_distinguishes_claim_session_and_verified_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join(".macc")).unwrap();
    fs::write(root.join(".macc/macc.yaml"), "tools:\n  enabled: []\n").unwrap();
    let generation = uuid::Uuid::new_v4();
    let scope = Scope::PerformerGroup;
    let spawn = |pgid| {
        Worker(
            Command::new("sleep")
                .arg("120")
                .process_group(pgid)
                .env(scope.env(), generation.to_string())
                .spawn()
                .unwrap(),
        )
    };
    let leader = spawn(0);
    let pid = leader.0.id() as i32;
    let group = LaunchedGroup::from_child(pid, generation, scope);
    let child = spawn(pid);
    let mut exited = spawn(pid);
    exited.0.kill().unwrap();
    exited.0.wait().unwrap();
    let mut replaced = group.clone();
    replaced.leader_identity = Some("previous process".into());
    let task = |id: &str, worker: &Worker, registration: &LaunchedGroup| {
        json!({
            "id":id, "state":"in_progress",
            "task_runtime":{"pid":worker.0.id(), "status":"running", "claim_id":format!("C-{id}"),
              "active_session_id":format!("SESSION-{id}"), "performer_group":registration}
        })
    };
    let registry = json!({"tasks":[
        task("leader",&leader,&group),
        task("child",&child,&group),
        task("exited",&exited,&group),
        task("reused",&leader,&replaced),
        {"id":"legacy","state":"in_progress","task_runtime":{"pid":child.0.id(),"active_session_id":"SESSION"}}
    ]});
    coordinator_state_registry_save(root, &Default::default(), &registry).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_macc"))
        .current_dir(root)
        .args(["coordinator", "ps"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(
        text.contains("CLAIM ID") && text.contains("SESSION ID"),
        "{text}"
    );
    let row = |id: &str| {
        text.lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>())
            .find(|fields| fields.first() == Some(&id))
            .unwrap_or_else(|| panic!("{text}"))
    };
    for (id, worker) in [("leader", &leader), ("child", &child)] {
        let fields = row(id);
        // SAFETY: this queries the live process owned by the fixture.
        let pgid = unsafe { libc::getpgid(worker.0.id() as i32) };
        assert_eq!(pgid, pid);
        assert_eq!(fields[1], format!("C-{id}"));
        assert_eq!(fields[2], format!("SESSION-{id}"));
        assert_eq!(fields[4], worker.0.id().to_string());
        assert_eq!(fields[5], pgid.to_string());
        assert_eq!(fields[6], "alive");
    }
    assert_eq!(&row("legacy")[1..3], ["-", "SESSION"]);
    assert_eq!(row("legacy")[5], pid.to_string());
    assert_eq!(&row("exited")[5..7], ["-", "dead"]);
    assert_eq!(&row("reused")[5..7], ["-", "unknown"]);
}
