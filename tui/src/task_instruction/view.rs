use super::*;

impl Panel {
    pub fn draw(&self, f: &mut Frame) {
        if !self.open {
            return;
        }
        let Some(target) = &self.target else { return };
        let Some(draft) = self.draft() else { return };
        let area = ui::centered_rect(86, 85, ui::content_area(f.size()));
        f.render_widget(Clear, area);
        let title = format!("Request a change - {}", target.task);
        let block = panel(&title);
        let inner = block.inner(area);
        f.render_widget(block, area);
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(9),
                Constraint::Min(4),
                Constraint::Length(5),
                Constraint::Length(4),
                Constraint::Length(2),
            ])
            .split(inner);
        let routing = match (&target.route, &target.alternative) {
            (Some(route), Some((selected, _))) if route.owner_task == target.task => format!(
                "\n{} Sending to {}; switch with [Send to].",
                route.notice(selected),
                target.task
            ),
            (Some(route), Some(_)) => format!(
                "\nSending to {} as selected; {} owns decision {}.",
                target.task, route.owner_task, route.decision_id
            ),
            (Some(route), None) => format!("\n{}", route.notice(&target.task)),
            _ => String::new(),
        };
        f.render_widget(Paragraph::new(format!(
            "Send your exact instruction to the supervisor. This does not claim that a prerequisite is satisfied, approve a change, or restart the task.\n{}\nScope: {}. Project scope examines all queued PRDs now and future PRDs until revoked; no other project is affected.{routing}\nCurrent blocker: {}", dm::INSTRUCTION_CAPABILITIES, draft.scope.as_str(), target.reason
        )).wrap(Wrap { trim: false }), rows[0]);
        editor(
            f,
            &draft.instruction,
            "Instruction to supervisor",
            self.field == 0 && self.editing(),
            rows[1],
        );
        editor(
            f,
            &draft.evidence,
            "Evidence / observation (optional, not a passed check)",
            self.field == 1 && self.editing(),
            rows[2],
        );
        let (message, color) = if let Some(error) = &draft.error {
            (error.as_str(), theme().bad)
        } else if let Some(receipt) = &draft.receipt {
            (receipt.as_str(), theme().good)
        } else if self.pending.is_some() {
            (
                "Recording instruction... Your draft is kept.",
                theme().muted,
            )
        } else {
            ("Expected effect: recorded, then awaiting supervisor. Delivery, acknowledgement and applied effects are separate steps. No verification result is inferred.", theme().muted)
        };
        f.render_widget(
            Paragraph::new(message)
                .style(Style::default().fg(color))
                .wrap(Wrap { trim: false }),
            rows[3],
        );
        f.render_widget(
            Paragraph::new(vec![
                Line::from(vec![
                    Span::styled(
                        if draft.receipt.is_some() {
                            "[New instruction]"
                        } else {
                            "[Send instruction]"
                        },
                        button(self.field == 2),
                    ),
                    Span::raw("  "),
                    Span::styled("[Later]", button(self.field == 3)),
                    Span::raw("  "),
                    Span::styled(
                        format!("[Scope: {}]", draft.scope.as_str()),
                        button(self.field == 4),
                    ),
                    Span::raw("  "),
                    Span::styled(
                        match &target.alternative {
                            Some((other, _)) => {
                                format!("[Send to: {} · switch to {other}]", target.task)
                            }
                            None => String::new(),
                        },
                        button(self.field == 5),
                    ),
                ]),
                Line::from(
                    "Ctrl+S Send | Tab Fields/buttons | Enter New line | Esc Later (draft kept)",
                ),
            ]),
            rows[4],
        );
    }
}
fn button(selected: bool) -> Style {
    let style = Style::default().fg(theme().accent);
    if selected {
        style.add_modifier(Modifier::REVERSED)
    } else {
        style
    }
}
fn editor(f: &mut Frame, editor: &Editor, title: &str, active: bool, area: Rect) {
    let block = panel(title).border_style(Style::default().fg(if active {
        theme().accent
    } else {
        theme().muted
    }));
    let inner = block.inner(area);
    let mut offset = 0;
    let lines: Vec<Line> = editor
        .text
        .split('\n')
        .map(|line| {
            let start = offset;
            offset += line.len() + 1;
            if active && editor.cursor >= start && editor.cursor <= start + line.len() {
                let column = editor.cursor - start;
                let end = column
                    + line[column..]
                        .chars()
                        .next()
                        .map(char::len_utf8)
                        .unwrap_or(0);
                Line::from(vec![
                    Span::raw(&line[..column]),
                    Span::styled(
                        if end == column {
                            " "
                        } else {
                            &line[column..end]
                        },
                        Style::default().add_modifier(Modifier::REVERSED),
                    ),
                    Span::raw(&line[end..]),
                ])
            } else {
                Line::from(line)
            }
        })
        .collect();
    let cursor_rows = Paragraph::new(&editor.text[..editor.cursor])
        .wrap(Wrap { trim: false })
        .line_count(inner.width.max(1));
    let scroll = cursor_rows
        .saturating_sub(inner.height.max(1) as usize)
        .min(u16::MAX as usize) as u16;
    f.render_widget(
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0)),
        area,
    );
}
