"""Observations CLI dans des dépôts jetables. Aucun appel de fournisseur."""
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path

MACC = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/macc").resolve(strict=True)
A, B = "FIX-001", "FIX-002"


def task(name, **kwargs):
    return dict(id=name, title="Work", priority="1", **kwargs)


class Repo:
    def __init__(self, base, name, mode="sqlite", tasks=None, options=""):
        self.root = base / name
        (self.root / ".macc").mkdir(parents=True)
        self.env = dict(PATH=os.environ["PATH"], HOME=str(base), GIT_CONFIG_NOSYSTEM="1")
        (self.root / ".macc/macc.yaml").write_text(
            "tools:\n  enabled: [codex]\nautomation:\n  coordinator:\n"
            f"    reference_branch: main\n    storage_mode: {mode}\n"
            "    prd_files: [prd.json]\n" + options
        )
        self.prd = self.root / "prd.json"
        self.prd.write_text(json.dumps({"tasks": tasks or [task(A), task(B)]}))
        (self.root / ".gitignore").write_text(".macc/\n")
        self.git("init", "-q", "-b", "main")
        self.git("config", "user.name", "Test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("add", ".")
        self.git("commit", "-qm", "base")

    def run(self, *args, check=True):
        return subprocess.run(args, cwd=self.root, env=self.env, check=check,
                              capture_output=True, text=True, timeout=60)

    def git(self, *args):
        return self.run("git", *args).stdout.strip()

    def commit(self, path, identifier=None, text="data"):
        (self.root / path).write_text(text)
        self.git("add", path)
        message = (f"feat: {identifier} - delivery\n\n[macc:task {identifier}]"
                   if identifier else "unfinished experiment")
        self.git("commit", "-qm", message)

    def block(self, identifier=A):
        self.run(MACC, "coordinator", "block-task", "--task", identifier,
                 "--reason", "test", "--clears-when", "Release approved")

    def rows(self):
        db = self.root / ".macc/state/coordinator.sqlite"
        if not db.exists():
            return {}
        con = sqlite3.connect(f"{db.as_uri()}?mode=ro", uri=True)
        try:
            return {key: json.loads(data) for key, data in
                    con.execute("select task_id, payload_json from tasks order by task_id")}
        finally:
            con.close()

    def sync(self):
        self.git("switch", "-q", "main")
        result = self.run(MACC, "coordinator", "sync", check=False)
        files = self.git("ls-tree", "--name-only", "HEAD").splitlines()
        states = {k: v["state"] for k, v in self.rows().items()}
        print(self.root.name, "exit", result.returncode, "SQLite", states, "HEAD", files)
        if result.returncode:
            print(result.stderr.strip())
        for log in (self.root / ".macc/log/coordinator").glob("sync-*.md"):
            for line in log.read_text().splitlines():
                if "merge_failed" in line:
                    print(line)


def concurrent_block(base):
    repo = Repo(base, "concurrent")
    repo.sync()
    repo.git("switch", "-qc", "release")
    repo.commit("delivery", A)
    repo.git("switch", "-q", "main")
    # Rendez-vous dans le dépôt jetable, après la fusion privée et avant publication.
    hook = repo.root / ".git/hooks/post-merge"
    hook.write_text("""#!/bin/sh
touch "$BARRIER/ready"
for i in $(seq 200); do
    test -f "$BARRIER/continue" && exit 0
    sleep .1
done
""")
    hook.chmod(0o755)
    barrier = repo.root / ".macc"
    with subprocess.Popen([MACC, "coordinator", "sync"], cwd=repo.root,
                          env=dict(repo.env, BARRIER=str(barrier))) as sync:
        try:
            deadline = time.monotonic() + 30
            while not (barrier / "ready").exists():
                if sync.poll() is not None or time.monotonic() >= deadline:
                    print("concurrent: no merge observed")
                    return
                time.sleep(0.05)
            repo.block(B)
            print("concurrent during merge", repo.rows()[B]["state"])
        finally:
            (barrier / "continue").touch()
        print("concurrent exit", sync.wait(timeout=60), "after sync", repo.rows()[B]["state"])


def previous_phase_pulse(base, pid):
    # Simulation SQLite dans le seul dépôt jetable. Le PID appartient au processus témoin.
    repo = Repo(base, "heartbeat")
    repo.sync()
    row = repo.rows()[A]
    now = datetime.now(timezone.utc)
    row["state"] = "in_progress"
    row["task_runtime"] = dict(current_phase="fix", claim_id="C", run_id="R",
                               phase_started_at=now.isoformat(), last_heartbeat=now.isoformat(),
                               status="running", active_session_id="SESSION", pid=pid)
    con = sqlite3.connect(repo.root / ".macc/state/coordinator.sqlite")
    try:
        con.execute("UPDATE tasks SET payload_json=?, state='in_progress' WHERE task_id=?",
                    (json.dumps(row), A))
        con.commit()
        print("Expected claim C, PID", pid, "PGID", os.getpgid(pid))
        print(repo.run(MACC, "coordinator", "ps").stdout)
        old = int(now.timestamp() * 1000) - 900_000
        con.execute("INSERT INTO worker_heartbeats"
                    "(task_id,claim_id,run_id,phase,attempt,started_ms,observed_ms)"
                    " VALUES (?,'C','R','dev','1',?,?)", (A, old, old))
        con.commit()
        print(repo.run(MACC, "coordinator", "ps").stdout)
    finally:
        con.close()


def observe(base):
    gate = dict(kind="human_approval", subject_task=A,
                required_approvers=[{"role": "OWNER"}], quorum="all")
    repo = Repo(base, "approval", tasks=[task(A), task("APPROVAL", dependencies=[A], gate=gate),
                                         task(B, dependencies=["APPROVAL"])])
    repo.commit("subject", A)
    repo.sync()
    repo.git("switch", "-qc", "release")
    repo.commit("dependent", B)
    repo.sync()

    repo = Repo(base, "mixed")
    repo.sync()
    repo.block()
    repo.git("switch", "-qc", "feature")
    repo.commit("blocked", A)
    repo.commit("delivery", B)
    repo.commit("experiment")
    repo.sync()

    for mode in ("sqlite", "dual-write", "json"):
        repo = Repo(base, mode, mode)
        repo.sync()
        if mode == "json":
            path = repo.root / ".macc/automation/task/task_registry.json"
            print("JSON", json.loads(path.read_text())["tasks"] if path.exists() else "absent")
        else:
            repo.block()
            print(mode, "before sync", repo.rows()[A]["state"])
            repo.sync()

    repo = Repo(base, "tag", options="    sync_unmerged_branches: false\n")
    repo.git("switch", "-qc", "other")
    repo.commit("absent", A)
    repo.git("tag", "main")
    repo.git("switch", "-q", "main")
    repo.git("branch", "-D", "other")
    repo.sync()

    repo = Repo(base, "revert")
    repo.commit("delivery", A)
    repo.git("revert", "--no-edit", "HEAD")
    repo.sync()

    repo = Repo(base, "multiple")
    for branch, identifier in (("a", A), ("b", B)):
        repo.git("switch", "-qc", branch, "main")
        repo.commit(branch, identifier)
    repo.sync()

    repo = Repo(base, "conflict")
    repo.git("switch", "-qc", "feature")
    repo.commit("file", A)
    repo.git("switch", "-q", "main")
    repo.commit("file", text="different")
    repo.sync()

    fields = dict(acceptance_criteria=["must pass"], change_scope={"write": ["src/foo/**"]},
                  steps=["step"], tests=["test example"], description="previous")
    repo = Repo(base, "contract", tasks=[task(A, **fields)])
    repo.sync()
    repo.prd.write_text(json.dumps({"tasks": [task(A)]}))
    repo.git("commit", "-qam", "spec")
    repo.sync()
    print("Remaining fields", sorted(fields.keys() & repo.rows()[A].keys()))
    concurrent_block(base)
    with subprocess.Popen(["sleep", "180"]) as child:
        try:
            previous_phase_pulse(base, child.pid)
        finally:
            child.terminate()


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="macc-audit-") as directory:
        observe(Path(directory))
