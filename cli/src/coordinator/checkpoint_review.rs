//! Interactive retained-work inspection; applying the original digest stays with the caller.
use macc_core::{MaccError, Result};
use std::{
    io::{self, BufRead, Write},
    path::Path,
};

pub(super) fn confirm(root: &Path, id: &str, sha: &str, message: &str) -> Result<bool> {
    let diff = macc_core::session_store::checkpoints::review::diff(root, id, sha)?;
    prompt(
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
        message,
        &diff,
    )
    .map_err(|e| MaccError::Validation(e.to_string()))
}

fn prompt(
    input: &mut impl BufRead,
    output: &mut impl Write,
    message: &str,
    diff: &str,
) -> io::Result<bool> {
    writeln!(output, "{message}\n\n{diff}")?;
    loop {
        writeln!(
            output,
            "[d] Show diff again   [c] Keep changes and resume   [Enter] Later"
        )?;
        output.flush()?;
        let mut answer = String::new();
        input.read_line(&mut answer)?;
        match answer.trim() {
            "d" => writeln!(output, "{diff}")?,
            "c" => return Ok(true),
            _ => return Ok(false),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_is_shown_before_confirmation_and_d_repeats_it() {
        let mut output = Vec::new();
        assert!(prompt(
            &mut &b"d\nc\n"[..],
            &mut output,
            "Review retained work",
            "-old\n+new\nUntracked paths: notes.txt"
        )
        .unwrap());
        let output = String::from_utf8(output).unwrap();
        assert_eq!(output.matches("-old\n+new").count(), 2);
        assert!(output.find("+new").unwrap() < output.find("[c]").unwrap());
        assert!(output.contains("notes.txt"));
    }

    #[test]
    fn enter_and_eof_defer_without_confirmation() {
        for answer in ["\n", "", "d\n\n"] {
            assert!(!prompt(
                &mut answer.as_bytes(),
                &mut Vec::new(),
                "Review",
                "+retained"
            )
            .unwrap());
        }
    }
}
