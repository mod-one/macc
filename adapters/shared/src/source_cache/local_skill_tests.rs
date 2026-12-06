//! Exercise the same inventory through materialization, preview, installation and the lock receipt.
use crate::fetch::materialize_fetch_unit;
use macc_core::{
    catalog::{Source, SourceKind},
    resolve::{FetchUnit, Selection, SelectionKind},
    skills_catalog::{lifecycle, SkillsLockFile},
    ProjectPaths,
};
use std::{collections::BTreeMap, fs, path::Path, process::Command};

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[cfg(unix)]
fn ignored_files_do_not_change_review_or_lock_in_reused_worktree() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-qb", "main"]);
    let skill = repo.join("design");
    fs::create_dir_all(skill.join("assets")).unwrap();
    fs::write(skill.join("SKILL.md"), "skill").unwrap();
    fs::write(skill.join("assets/tracked.txt"), "committed").unwrap();
    git(&repo, &["add", "design"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "capture",
        ],
    );
    let worker = tmp.path().join("worker-01");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-qb",
            "worker",
            worker.to_str().unwrap(),
            "main",
        ],
    );
    let skill = worker.join("design");
    fs::write(skill.join("assets/.gitignore"), "*.txt\n.inspect/\n").unwrap();
    fs::write(skill.join("assets/tracked.txt"), "working tree").unwrap();
    fs::write(skill.join("assets/new.md"), "draft").unwrap();
    let paths = ProjectPaths::from_root(&worker);
    let load = || {
        materialize_fetch_unit(
            &paths,
            FetchUnit {
                source: Source {
                    kind: SourceKind::Local,
                    url: ".".into(),
                    reference: String::new(),
                    checksum: None,
                    subpaths: vec![],
                },
                selections: vec![Selection {
                    id: "design".into(),
                    kind: SelectionKind::Skill,
                    subpath: "design".into(),
                    tools: vec!["fixture".into()],
                }],
            },
            true,
            true,
        )
    };
    let roots = BTreeMap::from([("fixture".into(), ".fixture/skills".into())]);
    let first = lifecycle::installation_plan(&paths, &[load().unwrap()], &roots).unwrap();
    let generated = skill.join("assets/.inspect/node_modules/.bin");
    fs::create_dir_all(&generated).unwrap();
    std::os::unix::fs::symlink("../playwright/cli.js", generated.join("playwright")).unwrap();
    fs::write(skill.join("assets/ignored.txt"), "ignored").unwrap();
    let units = [load().unwrap()];
    let second = lifecycle::installation_plan(&paths, &units, &roots).unwrap();
    assert_eq!(first, second);
    lifecycle::apply_installation(&paths, &second, &units, &roots).unwrap();
    let lock = SkillsLockFile::load(&paths.skills_lock_path()).unwrap();
    let entry = lock.find("design", "fixture").unwrap();
    let targets: Vec<_> = entry
        .installed
        .targets
        .iter()
        .map(|t| t.src.as_str())
        .collect();
    assert_eq!(
        targets,
        [
            "design/SKILL.md",
            "design/assets/.gitignore",
            "design/assets/new.md",
            "design/assets/tracked.txt"
        ]
    );
    assert_eq!(
        fs::read_to_string(worker.join(".fixture/skills/design/assets/tracked.txt")).unwrap(),
        "working tree"
    );
    assert!(generated.join("playwright").is_symlink());
    assert!(!worker
        .join(".fixture/skills/design/assets/.inspect")
        .exists());
    std::os::unix::fs::symlink("SKILL.md", skill.join("included-link")).unwrap();
    let error = load().unwrap_err().to_string();
    assert!(
        error.contains("Skill 'design'")
            && error.contains("Symlinks are not supported: included-link"),
        "{error}"
    );
}
