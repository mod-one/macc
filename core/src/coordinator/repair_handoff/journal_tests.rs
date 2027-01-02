#![cfg(test)]
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

const FILES: [(&str, usize); 4] = [
    ("rules.md", 1),
    ("ui.md", 1),
    ("mobile.md", 6),
    ("manifest.txt", 15),
];

fn document(name: &str, n: usize, side: &str) -> String {
    let mut body = String::new();
    for i in 0..n {
        body.push_str(&format!("{name} {i} {side}\n"));
        for k in 0..10 {
            body.push_str(&format!("stable {i} {k}\n"));
        }
    }
    body
}

struct Partial {
    calls: AtomicUsize,
    stop: bool,
    authority: &'static str,
}

#[async_trait::async_trait]
impl ConflictResolver for Partial {
    fn authority(&self) -> &str {
        self.authority
    }
    fn technical_attempts(&self) -> usize {
        if self.stop {
            1
        } else {
            3
        }
    }
    async fn resolve(&self, path: &Path, stage: &str, paths: &[String]) -> Result<()> {
        assert_eq!(stage, "handoff");
        let invocation = self.calls.fetch_add(1, Ordering::SeqCst);
        match invocation {
            0 => {
                assert_eq!(paths.len(), 4);
                let mut count = 0;
                for (file, n) in FILES {
                    let content = std::fs::read_to_string(path.join(file)).unwrap();
                    count += content.matches("<<<<<<< ").count();
                    let mut merged = document(file, n, "combined");
                    if file == "mobile.md" {
                        let end = content.find("stable 0 0").unwrap();
                        merged.replace_range(..merged.find("stable 0 0").unwrap(), &content[..end]);
                    }
                    std::fs::write(path.join(file), merged).unwrap();
                }
                assert_eq!(count, 23);
            }
            1 => {
                assert_eq!(paths, ["mobile.md"]);
                let data = std::fs::read_to_string(path.join("mobile.md")).unwrap();
                assert_eq!(data.matches("<<<<<<< ").count(), 1);
                assert!(data.contains("mobile.md 1 combined"));
                assert_eq!(
                    std::fs::read_to_string(path.join("manifest.txt")).unwrap(),
                    document("manifest.txt", 15, "combined")
                );
                std::fs::write(path.join("mobile.md"), document("mobile.md", 6, "combined"))
                    .unwrap();
            }
            _ => panic!("reopened a resolved conflict"),
        }
        Ok(())
    }
}

#[tokio::test]
async fn retained_23_blocks_resume_across_restart_and_only_apply_new_supervisor_delta() {
    for restart in [true, false] {
        let (tmp, task) = fixture();
        let root = tmp.path();
        let worker = Path::new(task.worktree_path().unwrap());
        for (f, n) in FILES {
            std::fs::write(root.join(f), document(f, n, "base")).unwrap();
        }
        git(root, &["add", "."]).unwrap();
        git(root, &["commit", "-qm", "common reference"]).unwrap();
        git(worker, &["merge", "--ff-only", "main"]).unwrap();
        for (f, n) in FILES {
            std::fs::write(worker.join(f), document(f, n, "worker")).unwrap();
            std::fs::write(root.join(f), document(f, n, "supervisor")).unwrap();
        }
        git(root, &["add", "."]).unwrap();
        let resolver = Partial {
            calls: AtomicUsize::new(0),
            stop: restart,
            authority: "approved",
        };
        if restart {
            let error = Overlay::preview(&task, root, Some(&resolver))
                .await
                .err()
                .unwrap()
                .to_string();
            assert!(
                error.contains("mobile.md:1 (1 unresolved)")
                    && error.contains("refs/macc/handoff/")
                    && !error.contains("rules.md"),
                "{error}"
            );
            // A new decision context cannot use the previous partial.
            let changed = Partial {
                calls: AtomicUsize::new(0),
                stop: true,
                authority: "different",
            };
            assert!(Overlay::preview(&task, root, Some(&changed)).await.is_err());
        }
        let first = Overlay::preview(&task, root, Some(&resolver))
            .await
            .unwrap();
        assert_eq!(resolver.calls.load(Ordering::SeqCst), 2);
        let same = Overlay::preview(&task, root, Some(&resolver))
            .await
            .unwrap();
        assert_eq!(first.tree(), same.tree());
        std::fs::write(
            root.join("mobile.md"),
            document("mobile.md", 6, "supervisor") + "more references\n",
        )
        .unwrap();
        git(root, &["add", "mobile.md"]).unwrap();
        let next = Overlay::preview(&task, root, Some(&resolver))
            .await
            .unwrap();
        assert_eq!(
            git(root, &["show", &format!("{}:mobile.md", next.tree())]).unwrap(),
            (document("mobile.md", 6, "combined") + "more references\n").trim_end()
        );
        assert_eq!(resolver.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            std::fs::read_to_string(worker.join("mobile.md")).unwrap(),
            document("mobile.md", 6, "worker")
        );
        assert!(git(worker, &["diff", "--cached", "--name-only"])
            .unwrap()
            .is_empty());
    }
}

struct DelayedResolution(AtomicUsize);

#[async_trait::async_trait]
impl ConflictResolver for DelayedResolution {
    fn authority(&self) -> &str {
        "approved assignment"
    }
    fn technical_attempts(&self) -> usize {
        10
    }
    async fn resolve(&self, path: &Path, stage: &str, paths: &[String]) -> Result<()> {
        assert_eq!(stage, "worker");
        let attempt = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        if attempt == 1 {
            assert_eq!(paths.len(), 2);
            std::fs::write(path.join("source.txt"), "preserved\n").unwrap();
        } else {
            assert_eq!(paths, ["prerequisite.txt"]);
            assert_eq!(
                std::fs::read_to_string(path.join("source.txt")).unwrap(),
                "preserved\n"
            );
            let file = path.join("prerequisite.txt");
            let text = std::fs::read_to_string(&file).unwrap();
            assert!(text.contains(">>>>>>> "));
            match attempt {
                2 => std::fs::write(file, "<<<<<<< damaged\n").unwrap(),
                3..=9 => (),
                10 => std::fs::write(file, "resolved\n").unwrap(),
                _ => panic!("a completed reference merge was repeated"),
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn advanced_reference_keeps_partial_through_malformed_and_idle_retries_to_the_cap() {
    let (tmp, task) = fixture();
    let root = tmp.path();
    let worker = Path::new(task.worktree_path().unwrap());
    for name in ["source.txt", "prerequisite.txt"] {
        std::fs::write(worker.join(name), "worker\n").unwrap();
        std::fs::write(root.join(name), "reference\n").unwrap();
    }
    git(root, &["commit", "-qam", "new reference"]).unwrap();
    let resolver = DelayedResolution(AtomicUsize::new(0));
    for edit in ["first", "second"] {
        std::fs::write(root.join("another.txt"), edit).unwrap();
        git(root, &["add", "another.txt"]).unwrap();
        let patch = Overlay::preview(&task, root, Some(&resolver))
            .await
            .unwrap();
        for (name, value) in [
            ("source.txt", "preserved"),
            ("prerequisite.txt", "resolved"),
            ("another.txt", edit),
        ] {
            assert_eq!(
                git(root, &["show", &format!("{}:{name}", patch.tree())]).unwrap(),
                value
            );
        }
        assert_eq!(resolver.0.load(Ordering::SeqCst), 10);
        assert_eq!(
            std::fs::read_to_string(worker.join("source.txt")).unwrap(),
            "worker\n"
        );
    }
}
