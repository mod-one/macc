use macc_core::{config::CoordinatorConfig, prd_queue, MaccError, ProjectPaths, Result};

/// Explain the reset and ask for an explicit "y". Never auto-confirms: without
/// an interactive terminal the caller must pass `--confirm`.
fn confirm_reset(root: &std::path::Path) -> Result<bool> {
    use std::io::IsTerminal;
    let stdin = std::io::stdin();
    ask_reset(root, stdin.is_terminal(), &mut stdin.lock())
}

fn ask_reset(
    root: &std::path::Path,
    interactive: bool,
    input: &mut dyn std::io::BufRead,
) -> Result<bool> {
    use std::io::Write;
    let progress = prd_queue::load(root)?;
    println!("This resets the PRD queue progress:");
    println!(
        "  - the cursor returns to the first PRD (currently {}/{} completed, status: {})",
        progress.completed_count(),
        progress.entries.len(),
        if progress.status.is_empty() {
            "not started"
        } else {
            &progress.status
        }
    );
    println!("  - the current PRD fingerprints are recorded as the reviewed new baseline");
    println!(
        "  - delivered tasks and their state are NOT undone; the queue file list is unchanged"
    );
    if !interactive {
        return Err(MaccError::Validation(
            "Confirmation required: run `macc coordinator prds reset --confirm` in non-interactive mode".into(),
        ));
    }
    print!("Reset PRD queue progress? [y/N]: ");
    std::io::stdout().flush().map_err(|e| MaccError::Io {
        path: "stdout".into(),
        action: "flush prompt".into(),
        source: e,
    })?;
    let mut answer = String::new();
    input.read_line(&mut answer).map_err(|e| MaccError::Io {
        path: "stdin".into(),
        action: "read confirmation".into(),
        source: e,
    })?;
    Ok(matches!(answer.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// Compare only queue settings so independent edits to the YAML survive.
fn save_files(paths: &ProjectPaths, opened: &CoordinatorConfig, files: Vec<String>) -> Result<()> {
    macc_core::config::transaction::update(paths, None, |config| {
        let current = config
            .automation
            .coordinator
            .get_or_insert_with(Default::default);
        if !paths.config_path.is_file()
            || current.prd_file != opened.prd_file
            || current.prd_files != opened.prd_files
        {
            return Err(MaccError::Validation(
                "PRD queue configuration changed since it was opened. Reopen the queue and retry."
                    .into(),
            ));
        }
        current.set_prd_queue(files);
        Ok(())
    })?;
    Ok(())
}

pub fn handle(paths: &ProjectPaths, args: &[String]) -> Result<()> {
    let action = args.first().map(String::as_str).unwrap_or("list");
    if matches!(action, "help" | "--help") {
        println!("macc coordinator prds [list|check|status|edit|add PATH|remove POSITION|move FROM TO|reset [--confirm]]\nPositions start at 1. Directories import immediate JSON files in lexical order. edit opens the visual terminal editor. reset resets progress only; it does not undo delivered tasks. Without --confirm it explains the action and asks for y; non-interactive use requires --confirm.");
        return Ok(());
    }
    let coordinator = macc_core::load_canonical_config(&paths.config_path)?
        .automation
        .coordinator
        .unwrap_or_default();
    let mut files = coordinator.configured_prds().to_vec();
    if action == "status" {
        let progress = prd_queue::load(&paths.root)?;
        if args.get(1).is_some_and(|arg| arg == "--json") {
            println!(
                "{}",
                serde_json::to_string_pretty(&progress)
                    .map_err(|e| MaccError::Validation(e.to_string()))?
            );
        } else {
            println!(
                "PRD queue: {} | {}/{} completed",
                if progress.status.is_empty() {
                    "not started"
                } else {
                    &progress.status
                },
                progress.completed_count(),
                progress.entries.len()
            );
            if let Some(entry) = progress.entries.get(progress.next) {
                println!("Current: {}", entry.path);
            }
            for (entry, ids) in progress.retained_prds() {
                println!("Waiting: {} ({})", entry.path, ids.join(", "));
            }
            if progress.status == "blocked" {
                if let Some(target) = progress.next_after_wait(&paths.root, &coordinator)? {
                    println!(
                        "Eligible work in {}. Run `macc coordinator resume` to continue.",
                        target.path
                    );
                }
            }
            if let Some(reason) = &progress.reason {
                println!("Last stop: {reason}");
            }
            println!("Inspect: macc coordinator prds check");
        }
        return Ok(());
    }
    if action == "list" || action == "check" {
        if files.is_empty() {
            println!("No queue configured; legacy default: prd.json");
        }
        for (i, file) in files.iter().enumerate() {
            println!("{:>3}. {}", i + 1, file);
        }
        if action == "check" {
            let entries = prd_queue::validate(&paths.root, &files)?;
            println!(
                "Validated {} PRDs, {} tasks",
                entries.len(),
                entries.iter().map(|e| e.task_ids.len()).sum::<usize>()
            );
            let review = prd_queue::review::inspect(&paths.root, &coordinator)?;
            if !review.changes.is_empty() {
                for change in &review.changes {
                    println!("  {change}");
                }
                println!("{}", review.explanation);
            }
        }
        return Ok(());
    }
    let _lock = macc_core::fs_lock::AdvisoryLock::acquire(
        &paths.root.join(".macc/state/prd-queue.lock"),
        std::time::Duration::ZERO,
        "PRD queue edit",
    )?;
    let parameter = |index: usize| {
        args.get(index).ok_or_else(|| {
            MaccError::Validation("Missing argument; use coordinator prds help".into())
        })
    };
    let position = |index: usize| -> Result<usize> {
        parameter(index)?
            .parse::<usize>()
            .ok()
            .filter(|n| *n > 0 && *n <= files.len())
            .map(|n| n - 1)
            .ok_or_else(|| {
                MaccError::Validation("Position out of range (positions start at 1)".into())
            })
    };
    match action {
        "add" => {
            let report = prd_queue::import(&paths.root, parameter(1)?, &files)?;
            eprintln!("{}", report.message());
            if report.added == 0 {
                return Ok(());
            }
            files = report.files;
        }
        "remove" => {
            let index = position(1)?;
            files.remove(index);
        }
        "move" => {
            let from = position(1)?;
            let to = position(2)?;
            let file = files.remove(from);
            files.insert(to, file);
        }
        "edit" => match macc_tui::prd_queue::edit(paths.root.clone(), files.clone())
            .map_err(|e| MaccError::Validation(e.to_string()))?
        {
            Some(edited) => files = edited,
            None => return Ok(()),
        },
        "reset" => {
            let confirmed =
                args.get(1).map(String::as_str) == Some("--confirm") || confirm_reset(&paths.root)?;
            if !confirmed {
                println!("Reset cancelled; queue progress unchanged.");
                return Ok(());
            }
            prd_queue::transition::reset_locked(&paths.root, &coordinator)?;
            println!("Queue progress reset; existing task delivery state is preserved.");
            return Ok(());
        }
        _ => {
            return Err(MaccError::Validation(
                "Unknown action; use coordinator prds help".into(),
            ))
        }
    }
    let empty = files.is_empty();
    save_files(paths, &coordinator, files)?;
    if empty {
        println!("PRD queue cleared. The coordinator falls back to prd.json.");
        return Ok(());
    }
    println!("PRD queue saved. Run coordinator prds check before launching. Existing progress is preserved.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_save_preserves_independent_edits_and_rejects_stale_queue_fields() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(root.path());
        std::fs::create_dir_all(&paths.macc_dir).unwrap();
        let write_config = |queue: &str, parallel: usize| {
            std::fs::write(&paths.config_path, format!(
                "tools:\n  enabled: []\nautomation:\n  coordinator:\n    max_parallel: {parallel}\n{queue}\n"
            )).unwrap();
        };
        let initial = "    prd_file: legacy.json\n    prd_files: [a.json, b.json]";
        write_config(initial, 2);
        let read = || {
            macc_core::load_canonical_config(&paths.config_path)
                .unwrap()
                .automation
                .coordinator
                .unwrap()
        };
        let opened = read();
        write_config(initial, 7);
        let edited = vec!["b.json".to_owned(), "a.json".to_owned()];
        save_files(&paths, &opened, edited.clone()).unwrap();
        let saved = read();
        assert_eq!(saved.max_parallel, Some(7));
        assert_eq!(saved.prd_files, edited);
        assert_eq!(saved.prd_file, opened.prd_file);

        for changed in [
            "    prd_file: legacy.json\n    prd_files: [b.json, a.json]",
            "    prd_file: other.json\n    prd_files: [a.json, b.json]",
        ] {
            write_config(changed, 7);
            let before = std::fs::read(&paths.config_path).unwrap();
            let err = save_files(&paths, &opened, vec!["c.json".into()]).unwrap_err();
            assert!(err.to_string().contains("PRD queue configuration changed"));
            assert_eq!(std::fs::read(&paths.config_path).unwrap(), before);
        }
    }

    #[test]
    fn prd_queue_reset_confirmation_reaches_command_handler() {
        use clap::Parser;
        let cli = crate::Cli::try_parse_from(["macc", "coordinator", "prds", "reset", "--confirm"])
            .unwrap();
        match cli.command {
            Some(crate::Commands::Coordinator(crate::CoordinatorArgs {
                command_name,
                extra_args,
                ..
            })) => {
                assert_eq!(command_name, "prds");
                assert_eq!(extra_args, vec!["reset", "--confirm"]);
            }
            _ => panic!("expected coordinator command"),
        }
    }

    #[test]
    fn commands_persist_order_remove_entries_and_reset_only_progress() {
        let root = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::from_root(root.path());
        std::fs::create_dir_all(&paths.macc_dir).unwrap();
        macc_core::save_canonical_config(&paths, &macc_core::config::CanonicalConfig::default())
            .unwrap();
        std::fs::write(root.path().join("a.json"), r#"{"tasks":[{"id":"A"}]}"#).unwrap();
        std::fs::write(root.path().join("b.json"), r#"{"tasks":[{"id":"B"}]}"#).unwrap();
        let command = |args: &[&str]| {
            handle(
                &paths,
                &args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>(),
            )
        };
        std::fs::write(root.path().join("empty.json"), r#"{"tasks":[]}"#).unwrap();
        std::fs::write(root.path().join("malformed.json"), "not JSON").unwrap();
        command(&["add", "."]).unwrap();
        command(&["move", "2", "1"]).unwrap();
        let read_files = || {
            macc_core::load_canonical_config(&paths.config_path)
                .unwrap()
                .automation
                .coordinator
                .unwrap()
                .prd_files
        };
        assert_eq!(read_files(), vec!["b.json", "a.json"]);
        command(&["check"]).unwrap();
        assert!(command(&["move", "0", "1"]).is_err());
        command(&["remove", "1"]).unwrap();
        assert_eq!(read_files(), vec!["a.json"]);
        assert!(root.path().join("b.json").exists());
        prd_queue::save(
            root.path(),
            &prd_queue::Progress {
                entries: prd_queue::validate(root.path(), &read_files()).unwrap(),
                next: 1,
                status: "completed".into(),
                reason: None,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(ask_reset(root.path(), false, &mut std::io::empty()).is_err());
        assert!(!ask_reset(root.path(), true, &mut "n\n".as_bytes()).unwrap());
        assert!(!ask_reset(root.path(), true, &mut "".as_bytes()).unwrap());
        assert_eq!(prd_queue::load(root.path()).unwrap().next, 1);
        assert!(ask_reset(root.path(), true, &mut "y\n".as_bytes()).unwrap());
        assert_eq!(prd_queue::load(root.path()).unwrap().next, 1);
        let before = std::fs::read(&paths.config_path).unwrap();
        command(&["add", "empty.json"]).unwrap();
        assert_eq!(before, std::fs::read(&paths.config_path).unwrap());
        assert_eq!(prd_queue::load(root.path()).unwrap().next, 1);
        assert!(root.path().join("empty.json").exists());
        command(&["reset", "--confirm"]).unwrap();
        assert_eq!(prd_queue::load(root.path()).unwrap().next, 0);
        assert_eq!(read_files(), vec!["a.json"]);
    }
}
