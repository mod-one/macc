//! Retained-work confirmation with bounded, scrollable Git evidence.
mod response;
use crate::{state::AppState, ui};
use crossterm::event::KeyCode;
use ratatui::{
    widgets::{Clear, Paragraph, Wrap},
    Frame,
};
use std::cell::Cell;

pub(crate) struct CheckpointReview {
    pub id: String,
    pub sha: String,
    pub(crate) response: Option<crate::decision_center::ReviewTarget>,
    pending: Option<response::Preview>,
    body: String,
    diff: String,
    ready: bool,
    diff_only: bool,
    scroll: u16,
    max_scroll: Cell<u16>,
    page: Cell<u16>,
}

impl CheckpointReview {
    pub fn new(
        id: String,
        sha: String,
        message: String,
        preview: macc_core::Result<String>,
    ) -> Self {
        let ready = preview.is_ok();
        let diff = preview.unwrap_or_else(|error| format!(
            "Diff unavailable: {error}\nConfirmation disabled. Press Esc, then Resume to refresh the preview."
        ));
        Self {
            id,
            sha,
            response: None,
            pending: None,
            body: format!("{message}\n\n{diff}"),
            diff,
            ready,
            diff_only: false,
            scroll: 0,
            max_scroll: Cell::new(0),
            page: Cell::new(1),
        }
    }

    pub fn can_confirm(&self) -> bool {
        self.ready
    }

    pub fn bindings(&self) -> Vec<(crate::command_catalog::keys::Keys, &'static str)> {
        use crate::command_catalog::keys as k;
        let mut keys = vec![
            (k::ch('d'), "Diff / context"),
            (k::VERTICAL, "Scroll diff"),
            (k::PAGES, "Scroll diff page"),
            (k::HOME, "Start of diff"),
            (k::Keys(KeyCode::End, None), "End of diff"),
            (k::ENTER, "Later"),
            (k::ESC, "Later"),
        ];
        if self.ready {
            keys.insert(0, (k::ch('c'), "Keep changes and resume"));
        }
        keys
    }

    pub fn draw(&self, frame: &mut Frame) {
        let area = ui::centered_rect(90, 85, ui::content_area(frame.size()));
        let title = if self.pending.is_some() {
            "Loading retained diff… [Esc/Enter] Later"
        } else if self.ready {
            "Keep local work? [c] Keep and resume [Esc/Enter] Later"
        } else {
            "Keep local work? Diff unavailable [Esc/Enter] Later"
        };
        let block = ui::panel(title)
            .title_bottom("[d] Diff / context [Up/Down/PgUp/PgDn] Scroll [Home/End]");
        let inner = block.inner(area);
        let paragraph = Paragraph::new(
            if self.diff_only {
                &self.diff
            } else {
                &self.body
            }
            .as_str(),
        )
        .wrap(Wrap { trim: false });
        let max = paragraph
            .line_count(inner.width)
            .saturating_sub(inner.height as usize)
            .min(u16::MAX as usize) as u16;
        self.max_scroll.set(max);
        self.page.set(inner.height.max(1));
        frame.render_widget(Clear, area);
        frame.render_widget(
            paragraph.scroll((self.scroll.min(max), 0)).block(block),
            area,
        );
    }

    fn navigate(&mut self, key: KeyCode) {
        self.scroll = self.scroll.min(self.max_scroll.get());
        match key {
            KeyCode::Char('d') => {
                self.diff_only = !self.diff_only;
                self.scroll = 0;
            }
            KeyCode::Down => self.scroll = self.scroll.saturating_add(1),
            KeyCode::Up => self.scroll = self.scroll.saturating_sub(1),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_add(self.page.get()),
            KeyCode::PageUp => self.scroll = self.scroll.saturating_sub(self.page.get()),
            KeyCode::Home => self.scroll = 0,
            KeyCode::End => self.scroll = self.max_scroll.get(),
            _ => {}
        }
        self.scroll = self.scroll.min(self.max_scroll.get());
    }
}

pub(crate) fn key(state: &mut AppState, key: KeyCode) {
    match key {
        KeyCode::Char('c')
            if state
                .checkpoint_review
                .as_ref()
                .is_some_and(CheckpointReview::can_confirm) =>
        {
            state.confirm_checkpoint_resume();
        }
        KeyCode::Esc | KeyCode::Enter => state.checkpoint_review = None,
        _ => {
            if let Some(review) = state.checkpoint_review.as_mut() {
                review.navigate(key);
            }
        }
    }
}

#[cfg(test)]
mod tests;
