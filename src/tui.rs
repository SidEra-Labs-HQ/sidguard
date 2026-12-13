//! The review screen: what the session changed, and one key to apply or discard it all.

use crate::diff::Review;
use crate::render;
use crate::session::Session;
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Padding, Paragraph, Wrap,
};
use ratatui::Frame;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Apply,
    Discard,
    Later,
}

struct Item {
    label: String,
    detail: String,
}

const ACCENT: Color = Color::Rgb(96, 165, 250);

fn items(s: &Session, r: &Review) -> Vec<Item> {
    let mut v = vec![Item {
        label: "Overview".into(),
        detail: render::overview(r),
    }];
    if !r.files.is_empty() {
        v.push(Item {
            label: format!("Files  {}", r.files.len()),
            detail: render::files_pane(&s.root, r, true),
        });
    }
    for db in &r.databases {
        v.push(Item {
            label: format!(
                "{}  {}",
                db.name,
                if db.is_empty() {
                    "–".into()
                } else {
                    db.tables.len().to_string() + " tbl"
                }
            ),
            detail: render::db_pane(db),
        });
    }
    if r.has_outside() {
        let n = r.held_count();
        v.push(Item {
            label: if n > 0 {
                format!("Outside  {n} held")
            } else {
                "Outside calls".into()
            },
            detail: render::outside_pane(r),
        });
    }
    let ev = s.events();
    v.push(Item {
        label: format!("Timeline  {}", ev.len()),
        detail: render::timeline(&ev),
    });
    v
}

fn styled(text: &str) -> Vec<Line<'static>> {
    text.lines()
        .map(|l| {
            let t = l.trim_start();
            let style = if l.starts_with("+++") || l.starts_with("---") {
                Style::default().add_modifier(Modifier::BOLD)
            } else if l.starts_with('+') || t.starts_with("+ ") || t.starts_with("created ") {
                Style::default().fg(Color::Green)
            } else if l.starts_with('-')
                || t.starts_with("- ")
                || t.starts_with("dropped ")
                || t.starts_with('✗')
                || t.starts_with("DELETE")
                || t.starts_with("DROP")
                || t.starts_with("TRUNCATE")
            {
                Style::default().fg(Color::Red)
            } else if l.starts_with("@@") || t.starts_with("~ ") || t.starts_with("changed ") {
                Style::default().fg(Color::Yellow)
            } else if l.starts_with("Database")
                || l.starts_with("Files")
                || l.starts_with("This session")
                || l.starts_with("note:")
                || l.starts_with("Outside")
            {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Line::from(Span::styled(l.to_string(), style))
        })
        .collect()
}

/// A one-line summary that fits the header, e.g. "3 files · shop: 65 rows, 1 schema change".
fn compact(r: &Review) -> String {
    let mut p = vec![];
    if !r.files.is_empty() {
        p.push(format!(
            "{} file{}",
            r.files.len(),
            if r.files.len() == 1 { "" } else { "s" }
        ));
    }
    for db in &r.databases {
        let (i, u, d) = db.rows();
        let mut bits = vec![];
        if i + u + d > 0 {
            bits.push(format!("{} rows", i + u + d));
        }
        if !db.schema.is_empty() {
            bits.push(format!("{} schema", db.schema.len()));
        }
        if bits.is_empty() {
            bits.push("no changes".into());
        }
        p.push(format!("{}: {}", db.name, bits.join(" + ")));
    }
    if !r.commits.is_empty() {
        p.push(format!("{} commits", r.commits.len()));
    }
    if r.held_count() > 0 {
        p.push(format!("{} held calls", r.held_count()));
    }
    if let Some(sp) = r.spend.as_ref().filter(|s| s.calls > 0) {
        p.push(format!("AI {}", crate::spend::usd(sp.usd)));
    }
    if p.is_empty() {
        "nothing changed".into()
    } else {
        format!("would change  {}", p.join("   ·   "))
    }
}

/// Show the review. With `read_only`, the session was already decided and only viewing is offered.
pub fn review(s: &Session, r: &Review, read_only: bool) -> Result<Decision> {
    let items = items(s, r);
    let mut terminal = ratatui::init();
    let mut state = ListState::default().with_selected(Some(0));
    let mut scroll: u16 = 0;
    let mut confirm: Option<Decision> = None;
    let result = loop {
        let sel = state.selected().unwrap_or(0);
        terminal.draw(|f| draw(f, r, &items, &mut state, scroll, confirm, read_only))?;
        let Event::Key(k) = event::read()? else {
            continue;
        };
        if k.kind != KeyEventKind::Press {
            continue;
        }
        if let Some(c) = confirm {
            match k.code {
                KeyCode::Char('y') | KeyCode::Enter => break c,
                _ => confirm = None,
            }
            continue;
        }
        match k.code {
            KeyCode::Char('q') | KeyCode::Esc => break Decision::Later,
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                break Decision::Later
            }
            KeyCode::Char('a') if !read_only => confirm = Some(Decision::Apply),
            KeyCode::Char('d') if !read_only => confirm = Some(Decision::Discard),
            KeyCode::Up | KeyCode::Char('k') => {
                state.select(Some(sel.saturating_sub(1)));
                scroll = 0;
            }
            KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => {
                state.select(Some((sel + 1).min(items.len() - 1)));
                scroll = 0;
            }
            KeyCode::PageDown | KeyCode::Char(' ') => scroll = scroll.saturating_add(15),
            KeyCode::PageUp => scroll = scroll.saturating_sub(15),
            KeyCode::Char('J') => scroll = scroll.saturating_add(1),
            KeyCode::Char('K') => scroll = scroll.saturating_sub(1),
            KeyCode::Home => scroll = 0,
            _ => {}
        }
    };
    ratatui::restore();
    Ok(result)
}

fn draw(
    f: &mut Frame,
    r: &Review,
    items: &[Item],
    state: &mut ListState,
    scroll: u16,
    confirm: Option<Decision>,
    read_only: bool,
) {
    let [head, body, foot] = Layout::vertical([
        Constraint::Length(4),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let title = Line::from(vec![
        Span::styled(" Sid", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled("Guard ", Style::default().fg(Color::Gray)),
        Span::raw(" session "),
        Span::styled(r.id.clone(), Style::default().fg(ACCENT)),
        Span::raw(format!("  ·  {}  ·  ", r.status)),
        Span::styled(r.command.join(" "), Style::default().fg(Color::Gray)),
    ]);
    let summary = Line::from(Span::styled(
        format!(" {}", compact(r)),
        Style::default().add_modifier(Modifier::BOLD),
    ));
    f.render_widget(
        Paragraph::new(vec![title, summary]).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::DarkGray)),
        ),
        head,
    );

    let [left, right] =
        Layout::horizontal([Constraint::Length(24), Constraint::Min(20)]).areas(body);
    let list = List::new(items.iter().map(|i| ListItem::new(format!(" {}", i.label))))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(" Changes ")
                .border_style(Style::default().fg(Color::DarkGray))
                .padding(Padding::vertical(1)),
        )
        .highlight_style(
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        );
    f.render_stateful_widget(list, left, state);

    let sel = state.selected().unwrap_or(0);
    let detail = Paragraph::new(styled(&items[sel].detail))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .title(format!(
                    " {} ",
                    items[sel].label.split("  ").next().unwrap_or("")
                ))
                .border_style(Style::default().fg(Color::DarkGray))
                .padding(Padding::new(2, 2, 1, 0)),
        )
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));
    f.render_widget(detail, right);

    let keys = if read_only {
        " ↑↓ section   PgUp/PgDn scroll   q close   (this session was already decided)".to_string()
    } else {
        " ↑↓ section   PgUp/PgDn scroll   a apply all   d discard all   q decide later".to_string()
    };
    f.render_widget(
        Paragraph::new(keys).style(Style::default().fg(Color::Gray)),
        foot,
    );

    if let Some(c) = confirm {
        let (msg, color) = match c {
            Decision::Apply => (
                "Apply everything this session changed?  y / n",
                Color::Green,
            ),
            _ => (
                "Discard everything? Files are put back and drafts dropped.  y / n",
                Color::Red,
            ),
        };
        let w = (msg.chars().count() as u16 + 6).min(f.area().width);
        let area = Rect {
            x: f.area().width.saturating_sub(w) / 2,
            y: f.area().height / 2 - 2,
            width: w,
            height: 3,
        };
        f.render_widget(Clear, area);
        f.render_widget(
            Paragraph::new(format!(" {msg}")).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(color)),
            ),
            area,
        );
    }
}

/// Draw the review screen off-screen and return it as HTML, for documentation screenshots.
pub fn render_html(
    s: &Session,
    r: &Review,
    pane: usize,
    confirm: bool,
    w: u16,
    h: u16,
) -> Result<String> {
    use ratatui::backend::TestBackend;
    let items = items(s, r);
    let mut state = ListState::default().with_selected(Some(pane.min(items.len() - 1)));
    let mut term = ratatui::Terminal::new(TestBackend::new(w, h))?;
    let c = confirm.then_some(Decision::Discard);
    term.draw(|f| draw(f, r, &items, &mut state, 0, c, false))?;
    let buf = term.backend().buffer().clone();
    let css = |c: Color, default: &str| -> String {
        match c {
            Color::Reset => default.into(),
            Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            Color::Black => "#0b0f17".into(),
            Color::Red => "#f87171".into(),
            Color::Green => "#4ade80".into(),
            Color::Yellow => "#facc15".into(),
            Color::Gray => "#9ca3af".into(),
            Color::DarkGray => "#4b5563".into(),
            Color::White => "#f3f4f6".into(),
            _ => default.into(),
        }
    };
    let mut html = String::from("<pre class=\"term\">");
    for y in 0..h {
        for x in 0..w {
            let cell = &buf[(x, y)];
            let fg = css(cell.fg, "#e5e7eb");
            let bg = css(cell.bg, "transparent");
            let bold = if cell.modifier.contains(Modifier::BOLD) {
                "font-weight:600;"
            } else {
                ""
            };
            let sym = cell
                .symbol()
                .replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;");
            html.push_str(&format!(
                "<span style=\"color:{fg};background:{bg};{bold}\">{sym}</span>"
            ));
        }
        html.push('\n');
    }
    html.push_str("</pre>");
    Ok(html)
}
