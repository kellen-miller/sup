use super::{Dashboard, JobPane, OutputRecord};
use crate::config::Job;
use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Row, Table};
use std::collections::HashMap;
use std::time::Instant;

pub fn render(frame: &mut ratatui::Frame<'_>, dashboard: &mut Dashboard, jobs: &[Job]) {
    dashboard.expire_completed(Instant::now());
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    frame.render_widget(
        Block::default().style(Style::default().fg(tokyo_fg()).bg(tokyo_bg())),
        area,
    );
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .split(area);
    render_title(frame, vertical[0], dashboard, jobs, &dashboard.statuses);
    let job_count = jobs
        .len()
        .min(6)
        .min(vertical[1].height.saturating_sub(11) as usize);
    let job_rows = if job_count > 0 {
        job_count as u16 + 3
    } else {
        0
    };
    let middle = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(job_rows), Constraint::Min(0)])
        .split(vertical[1]);
    render_jobs(frame, middle[0], jobs, &dashboard.statuses, job_count);
    render_panes(frame, middle[1], dashboard, jobs);
    render_hint(frame, vertical[2], dashboard);
}

fn render_title(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    dashboard: &Dashboard,
    jobs: &[Job],
    statuses: &HashMap<String, String>,
) {
    let title = Paragraph::new(Line::from(vec![
        Span::styled(
            " SUP ",
            Style::default()
                .fg(tokyo_bg())
                .bg(tokyo_cyan())
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                " {} jobs · {} running · {} failed · {} events ",
                jobs.len(),
                statuses
                    .values()
                    .filter(|status| status.as_str() == "running")
                    .count(),
                statuses
                    .values()
                    .filter(|status| status.as_str() == "failed")
                    .count(),
                dashboard.records
            ),
            Style::default().fg(tokyo_blue()),
        ),
    ]));
    frame.render_widget(title, area);
}

fn render_jobs(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    jobs: &[Job],
    statuses: &HashMap<String, String>,
    job_count: usize,
) {
    if job_count == 0 {
        return;
    }
    let mut ordered: Vec<&Job> = jobs.iter().collect();
    ordered.sort_by_key(|job| match statuses.get(&job.name).map(String::as_str) {
        Some("running") => 0,
        Some("failed") => 1,
        _ => 2,
    });
    let rows = ordered.into_iter().take(job_count).map(|job| {
        let status = statuses
            .get(&job.name)
            .cloned()
            .unwrap_or_else(|| "queued".to_owned());
        let color = status_color(&status);
        Row::new(vec![job.label.clone(), job.name.clone(), status])
            .style(Style::default().fg(color))
    });
    let table = Table::new(
        rows,
        [
            Constraint::Percentage(42),
            Constraint::Percentage(36),
            Constraint::Percentage(22),
        ],
    )
    .header(
        Row::new(vec!["Job", "Name", "State"]).style(
            Style::default()
                .fg(tokyo_blue())
                .add_modifier(Modifier::BOLD),
        ),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(tokyo_panel())),
    );
    frame.render_widget(table, area);
}

fn render_panes(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    dashboard: &mut Dashboard,
    jobs: &[Job],
) {
    let active: Vec<&Job> = jobs
        .iter()
        .filter(|job| dashboard.panes.contains_key(&job.name))
        .collect();
    let (max_columns, max_rows) = if area.width < 36 || area.height < 8 {
        (1, 1)
    } else {
        ((area.width / 36) as usize, (area.height / 8) as usize)
    };
    dashboard.capacity = max_columns * max_rows;
    if active.is_empty() {
        dashboard.focus = None;
        dashboard.visible.clear();
        dashboard.page = 0;
        frame.render_widget(
            Paragraph::new(" Waiting for jobs · finished panes close automatically "),
            area,
        );
        return;
    }

    let focus_index = active
        .iter()
        .position(|job| Some(&job.name) == dashboard.focus.as_ref());
    let focus_index =
        focus_index.unwrap_or_else(|| (dashboard.page * dashboard.capacity).min(active.len() - 1));
    dashboard.focus = Some(active[focus_index].name.clone());
    dashboard.page = focus_index / dashboard.capacity;
    let visible: Vec<&Job> = active
        .into_iter()
        .skip(dashboard.page * dashboard.capacity)
        .take(dashboard.capacity)
        .collect();
    dashboard.visible = visible.iter().map(|job| job.name.clone()).collect();
    let columns = max_columns.min(visible.len());
    let rows = visible.len().div_ceil(columns);
    let row_areas = Layout::default()
        .direction(Direction::Vertical)
        .constraints(vec![Constraint::Fill(1); rows])
        .split(area);
    for (row, row_jobs) in visible.chunks(columns).enumerate() {
        let cells = Layout::default()
            .direction(Direction::Horizontal)
            .constraints(vec![Constraint::Fill(1); row_jobs.len()])
            .split(row_areas[row]);
        for (column, job) in row_jobs.iter().enumerate() {
            if let Some(pane) = dashboard.panes.get_mut(&job.name) {
                render_pane(
                    frame,
                    cells[column],
                    pane,
                    job,
                    dashboard.focus.as_ref() == Some(&job.name),
                );
            }
        }
    }
}

fn render_pane(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    pane: &mut JobPane,
    job: &Job,
    focused: bool,
) {
    let state = pane.completion.as_ref().map_or_else(
        || if pane.following { "live" } else { "paused" },
        |completion| completion.status.as_str(),
    );
    let marker = if focused { "* " } else { "" };
    let block = Block::default()
        .title(Span::styled(
            format!(" {marker}{} ({}) · {state} ", job.label, job.name),
            Style::default().fg(tokyo_fg()),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(if focused { tokyo_cyan() } else { tokyo_panel() }));
    let inner = block.inner(area);
    pane.height = inner.height as usize;
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let last = pane
        .anchor
        .unwrap_or_else(|| pane.records.len().saturating_sub(1));
    let start = last.saturating_add(1).saturating_sub(pane.height);
    let lines: Vec<Line<'_>> = pane
        .records
        .iter()
        .skip(start)
        .take(last.saturating_sub(start) + 1)
        .map(OutputRecord::line)
        .collect();
    let mut padded = vec![Line::default(); pane.height.saturating_sub(lines.len())];
    padded.extend(lines);
    frame.render_widget(Paragraph::new(padded).alignment(Alignment::Left), inner);
    if let Some(completion) = &pane.completion {
        let symbol = match completion.status.as_str() {
            "succeeded" => "✓ ",
            "failed" => "✗ ",
            _ => "",
        };
        frame.render_widget(Clear, inner);
        frame.render_widget(
            Block::default().style(Style::default().bg(tokyo_panel())),
            inner,
        );
        let badge = Rect::new(inner.x, inner.y + inner.height / 2, inner.width, 1);
        frame.render_widget(
            Paragraph::new(format!("{symbol}{}", completion.status))
                .alignment(Alignment::Center)
                .style(
                    Style::default()
                        .fg(status_color(&completion.status))
                        .bg(tokyo_panel())
                        .add_modifier(Modifier::BOLD),
                ),
            badge,
        );
    }
}

fn render_hint(frame: &mut ratatui::Frame<'_>, area: Rect, dashboard: &Dashboard) {
    let pages = dashboard
        .panes
        .len()
        .div_ceil(dashboard.capacity.max(1))
        .max(1);
    let hidden = dashboard
        .panes
        .len()
        .saturating_sub(dashboard.visible.len());
    let hint = format!(
        " {}/{} · {hidden} hidden  [] pages  Tab focus  ↑↓/Pg scroll  End follow  ^C cancel ",
        dashboard.page + 1,
        pages
    );
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().fg(tokyo_muted())),
        area,
    );
}

pub(super) fn render_password(
    frame: &mut ratatui::Frame<'_>,
    job: &str,
    prompt: &str,
    length: usize,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    if area.width < 8 || area.height < 4 {
        frame.render_widget(
            Paragraph::new(format!("{job} password: {}", "•".repeat(length)))
                .style(Style::default().fg(tokyo_fg()).bg(tokyo_panel())),
            area,
        );
        return;
    }
    let width = area.width.min(62).saturating_sub(2);
    let height = 5.min(area.height);
    let rect = Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    );
    let block = Block::default()
        .title(" Authentication ")
        .borders(Borders::ALL)
        .border_style(Style::default().fg(tokyo_purple()));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let content = vec![
        Line::from(format!("{job} · {prompt}")),
        Line::from(format!("{}  Enter submit · Esc cancel", "•".repeat(length))),
    ];
    frame.render_widget(Paragraph::new(content), inner);
}

pub(super) fn tokyo_bg() -> Color {
    Color::Rgb(26, 27, 38)
}

pub(super) fn status_color(status: &str) -> Color {
    match status {
        "running" => tokyo_cyan(),
        "failed" => tokyo_red(),
        "succeeded" => tokyo_green(),
        _ => tokyo_muted(),
    }
}

pub(super) fn tokyo_panel() -> Color {
    Color::Rgb(36, 40, 59)
}

pub(super) fn tokyo_blue() -> Color {
    Color::Rgb(122, 162, 247)
}

pub(super) fn tokyo_cyan() -> Color {
    Color::Rgb(125, 207, 255)
}

pub(super) fn tokyo_green() -> Color {
    Color::Rgb(158, 206, 106)
}

pub(super) fn tokyo_red() -> Color {
    Color::Rgb(247, 118, 142)
}

pub(super) fn tokyo_purple() -> Color {
    Color::Rgb(187, 154, 247)
}

pub(super) fn tokyo_fg() -> Color {
    Color::Rgb(192, 202, 245)
}

pub(super) fn tokyo_muted() -> Color {
    Color::Rgb(143, 151, 199)
}
