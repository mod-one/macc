"""Observations CLI sur des dépôts jetables. Aucun appel à un fournisseur."""

import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile


A, B, C = "FIX-001", "FIX-002", "FIX-003"


def task(name, **extra):
    return dict(id=name, title="Work", priority="1", **extra)


class Repo:
    def __init__(self, base, name, tasks=None, options=""):
        self.root = base / name
        self.env = dict(PATH=os.environ["PATH"], HOME=str(base), GIT_CONFIG_NOSYSTEM="1")
        (self.root / ".macc").mkdir(parents=True)
        (self.root / ".macc/macc.yaml").write_text(
            "tools:\n  enabled: [codex]\nautomation:\n  coordinator:\n"
            "    reference_branch: main\n    storage_mode: sqlite\n"
            "    prd_files: [prd.json]\n" + options
        )
        tasks = tasks or [task(A), task(B, dependencies=[A])]
        (self.root / "prd.json").write_text(json.dumps({"tasks": tasks}))
        (self.root / ".gitignore").write_text(".macc/\n")
        self.git("init", "-qb", "main")
        self.git("config", "user.name", "Local test")
        self.git("config", "user.email", "test@example.invalid")
        self.git("add", ".")
        self.git("commit", "-qm", "base")

    def run(self, *args):
        return subprocess.run(
            args, cwd=self.root, env=self.env, timeout=60, text=True, capture_output=True
        )

    def git(self, *args):
        result = self.run("git", *args)
        result.check_returncode()
        return result.stdout.strip()

    def add(self, path, owner=A, verdict=None, message=None):
        (self.root / path).write_text(verdict or "data")
        self.git("add", path)
        body = message or f"feat: {owner} - delivery\n\n[macc:task {owner}]"
        if verdict:
            body += f"\n[macc:gate_verdict {verdict}]"
        self.git("commit", "-qm", body)

    def branch(self, path="dependent", owner=B, message=None):
        self.git("switch", "-qc", "release", "main")
        self.add(path, owner, message=message)
        self.git("switch", "-q", "main")

    def sync(self):
        result = self.run(MACC, "coordinator", "sync")
        db_path = self.root / ".macc/state/coordinator.sqlite"
        db = sqlite3.connect(db_path.as_uri() + "?mode=ro", uri=True)
        try:
            rows = db.execute("SELECT task_id, payload_json FROM tasks ORDER BY task_id")
            tasks = {key: json.loads(value) for key, value in rows}
        finally:
            db.close()
        print(json.dumps({
            "case": self.root.name, "exit": result.returncode,
            "tasks": {key: [t["state"], t.get("task_runtime", {}).get("gate_verdict")]
                      for key, t in tasks.items()},
            "main": self.git("ls-tree", "--name-only", "refs/heads/main").splitlines(),
            "error": result.stderr[-400:] if result.returncode else None,
        }))


def observe(base):
    gated = [task(A, gate={"required_verdict": "accepted"}), task(B, dependencies=[A])]
    for first, last in [("accepted", "rejected"), ("rejected", "accepted")]:
        for early_sync in (True, False):
            name = f"{first}-{last}-" + ("warm" if early_sync else "cold")
            repo = Repo(base, name, gated)
            repo.add("first", A, first)
            if early_sync:
                repo.sync()
            repo.add("second", A, last)
            repo.branch()
            repo.sync()

    for name, verdict in [("missing", None), ("invalid", "invalid")]:
        repo = Repo(base, "gate-" + name, gated)
        repo.add("first", A, "accepted")
        repo.add("second", A, verdict)
        repo.branch()
        repo.sync()

    for external in (False, True):
        for early_sync in (True, False):
            name = ("external" if external else "local") + ("-warm" if early_sync else "-cold")
            repo = Repo(base, name, [task(B, dependencies=[A])] if external else None)
            repo.add("feature")
            if early_sync:
                repo.sync()
            # Seule la branche du dépôt temporaire créé dans cette boucle est déplacée.
            repo.git("reset", "--hard", "HEAD^")
            repo.branch()
            repo.sync()

    for name, example in [("quote", f"[macc:task {A}]"), ("plain", A)]:
        repo = Repo(base, name)
        repo.branch("draft", A, f"Describe format\n\nExample only: use {example} in a future commit.")
        repo.sync()

    for on_main in (False, True):
        repo = Repo(base, "history-off" if on_main else "quote-off",
                    options="    sync_unmerged_branches: false\n")
        write = repo.add if on_main else repo.branch
        write("draft", A, message=f"Example\n\nUse [macc:task {A}] here")
        repo.sync()

    ambiguous = f"feat: {B} - description\n\n[macc:task {B}]\n[macc:task {A}]"
    repo = Repo(base, "contradiction-main")
    repo.add("feature", message=ambiguous)
    repo.branch()
    repo.sync()
    repo = Repo(base, "contradiction-branch")
    repo.branch("feature", message=ambiguous)
    repo.sync()

    scope = {"allowed_paths": ["src/foo/**"], "forbidden_paths": ["unrelated"]}
    repo = Repo(base, "scope", [task(A, change_scope=scope)])
    repo.branch("unrelated", A)
    repo.sync()

    repo = Repo(base, "transitive", [task(A), task(B, dependencies=[A]), task(C, dependencies=[B])])
    repo.add("feature")
    repo.add("dependent", B)
    repo.sync()
    repo.git("revert", "--no-edit", "HEAD^")
    repo.branch("next", C)
    repo.sync()

    repo = Repo(base, "selector", options=(
        "    max_parallel_per_tool: {codex: 0}\n    tool_priority: [codex]\n"
    ))
    repo.sync()
    args = ["--enabled-tools-json", '["codex"]', "--default-tool", "codex"]
    for limits in ([], ["--max-parallel-per-tool-json", '{"codex":0}']):
        result = repo.run(MACC, "coordinator", "select-ready-task", *args, *limits)
        print(json.dumps({"case": "selector", "args": args + limits,
                          "exit": result.returncode, "result": result.stdout.strip(),
                          "error": result.stderr.strip() if result.returncode else None}))


if __name__ == "__main__":
    MACC = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/macc").resolve(strict=True)
    with tempfile.TemporaryDirectory() as parent:
        observe(Path(parent).resolve())
