// The TUI revalidates the saved checkpoint and digest before confirmation.
export function RetainedReviewPath() {
  return (
    <p>
      Run <code>macc tui</code> in this project. Open <strong>[I] Inbox → [4] Reviews</strong>,
      select the matching plan, task and response, then press <kbd>Enter</kbd>.
      Inspect the diff and verify the checkpoint and SHA-256 before confirming.
    </p>
  );
}
