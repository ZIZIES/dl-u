//! drawing only, no state changes besides list scroll offsets.
//! uses the terminal's own 16 colors so it matches ur theme.

use crate::app::{App, Ask, Focus, Job, Load, Popup, Status, can_append};
use crate::catalog::{Check, Item};
use crate::download::Done;
use crate::resolve::for_this_box;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, List, ListItem, Paragraph, Wrap},
};
use std::sync::atomic::Ordering::Relaxed;

const ACCENT: Color = Color::Magenta;

pub fn size(n: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let (mut v, mut u) = (n as f64, 0);
    while v >= 1024.0 && u < U.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{n}B") } else { format!("{v:.1}{}", U[u]) }
}

fn eta(secs: f64) -> String {
    let s = secs as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
    }
}

fn block(title: String, on: bool) -> Block<'static> {
    let c = if on { ACCENT } else { Color::DarkGray };
    let t = Line::from(format!(" {title} "));
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(c))
        .title(if on { t.fg(ACCENT).bold() } else { t })
}

fn hl(on: bool) -> Style {
    let s = Style::new().add_modifier(Modifier::BOLD);
    if on { s.fg(ACCENT).add_modifier(Modifier::REVERSED) } else { s }
}

/// title plus the active filter, with a cursor while typing
fn titled(name: &str, filter: &str, typing: bool) -> String {
    match (filter.is_empty(), typing) {
        (true, false) => name.to_string(),
        (_, true) => format!("{name} /{filter}_"),
        _ => format!("{name} /{filter}"),
    }
}

pub fn draw(f: &mut Frame, a: &mut App) {
    let q = if a.jobs.is_empty() { 0 } else { (a.jobs.len() as u16).min(6) + 2 };
    let [head, mid, queue, foot] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(5),
        Constraint::Length(q),
        Constraint::Length(1),
    ])
    .areas(f.area());

    let left = Line::from(vec![" dl-u ".fg(ACCENT).bold(), "-> ".dark_gray(), a.dir.display().to_string().into()]);
    f.render_widget(left, head);

    let [cats, entries, files] =
        Layout::horizontal([Constraint::Length(14), Constraint::Percentage(42), Constraint::Min(20)]).areas(mid);
    draw_cats(f, a, cats);
    draw_entries(f, a, entries);
    draw_files(f, a, files);
    if q > 0 {
        draw_queue(f, a, queue);
    }

    let keys = match a.focus {
        _ if a.filtering => "type to filter  enter keep  esc clear",
        Focus::Queue => "x cancel  r retry  tab next pane  q quit",
        _ => "enter get  / filter  a add repo  o save dir  tab next pane  ? help  q quit",
    };
    let foot_line = if a.note.is_empty() { keys.dark_gray() } else { a.note.as_str().yellow() };
    f.render_widget(Line::from(vec![" ".into(), foot_line]), foot);
    draw_popup(f, a);
}

fn draw_cats(f: &mut Frame, a: &mut App, r: Rect) {
    let on = a.focus == Focus::Cats;
    let l = List::new(a.cats.iter().map(|c| c.name)).block(block("get".into(), on)).highlight_style(hl(on));
    f.render_stateful_widget(l, r, &mut a.cat);
}

fn draw_entries(f: &mut Frame, a: &mut App, r: Rect) {
    let on = a.focus == Focus::Entries;
    let ci = a.cat_idx();
    let vis = a.visible_entries();
    let cat = &a.cats[ci];
    let w = vis.iter().map(|i| cat.entries[*i].name.chars().count()).max().unwrap_or(0).min(24);
    let rows: Vec<ListItem> = vis
        .iter()
        .map(|i| {
            let e = &cat.entries[*i];
            Line::from(vec![format!("{:w$}  ", e.name).into(), e.desc.as_str().dark_gray()]).into()
        })
        .collect();
    let mut b = block(titled(cat.name, &a.entries.filter, a.filtering && on), on);
    match &a.lists[ci] {
        Some(Load::Loading) => b = b.title_bottom(" loading more... ".yellow()),
        Some(Load::Failed(e)) => b = b.title_bottom(format!(" {e} (r = retry) ").red()),
        _ => b = b.title_bottom(Line::from(format!(" {} ", vis.len())).right_aligned()),
    }
    f.render_stateful_widget(List::new(rows).block(b).highlight_style(hl(on)), r, &mut a.entries.state);
}

fn file_row(i: &Item) -> ListItem<'_> {
    let sum = if i.sum == Check::None { "no sum ".yellow() } else { "sha256 ".green() };
    let sz = format!("{:>7} ", i.size.map(size).unwrap_or_default());
    let name = if for_this_box(&i.name) { i.name.as_str().into() } else { i.name.as_str().dark_gray() };
    Line::from(vec![sum, sz.dark_gray(), name]).into()
}

fn draw_files(f: &mut Frame, a: &mut App, r: Rect) {
    let on = a.focus == Focus::Files;
    let vis = a.visible_files();
    let name = a.open.as_deref().and_then(|k| k.split_once('/')).map_or("files", |(_, n)| n);
    let b = block(titled(name, &a.filepane.filter, a.filtering && on), on);
    let msg = match a.open.as_ref().and_then(|k| a.files.get(k)) {
        Some(Load::Ready(v)) => {
            let rows: Vec<ListItem> = vis.iter().map(|i| file_row(&v[*i])).collect();
            let l = List::new(rows).block(b).highlight_style(hl(on));
            return f.render_stateful_widget(l, r, &mut a.filepane.state);
        }
        Some(Load::Loading) => "looking...".yellow(),
        Some(Load::Failed(e)) => format!("{e}\n\nr = retry").red(),
        None => "enter on something to see its files".dark_gray(),
    };
    f.render_widget(Paragraph::new(msg.content.into_owned()).style(msg.style).wrap(Wrap { trim: true }).block(b), r);
}

fn job_row(j: &Job, width: usize) -> ListItem<'_> {
    let done = j.prog.done.load(Relaxed);
    let total = j.prog.total.load(Relaxed);
    let name = Span::raw(format!("{:42.42} ", j.item.name));
    let rest: Vec<Span> = match &j.status {
        Status::Queued => vec!["queued".dark_gray()],
        Status::Failed(e) => vec!["failed ".red().bold(), e.as_str().red()],
        Status::Done(Done::Cancelled) => vec!["cancelled, r to resume".dark_gray()],
        Status::Done(d) => {
            let t = match d {
                Done::Verified => "done, sha256 ok".green(),
                Done::AlreadyHad => "already had it, sha256 ok".green(),
                _ => "done, no checksum to verify".yellow(),
            };
            vec![t, format!("  {}", size(done)).dark_gray()]
        }
        Status::Running if j.prog.hashing.load(Relaxed) => {
            vec![format!("checking what's on disk  {}/{}", size(done), size(total)).cyan()]
        }
        Status::Running if total == 0 => vec![format!("{}  {}/s", size(done), size(j.speed as u64)).into()],
        Status::Running => {
            let frac = (done as f64 / total as f64).min(1.0);
            let w = width.saturating_sub(43 + 42).clamp(5, 60);
            let fill = (frac * w as f64) as usize;
            let left = if j.speed > 1.0 { eta(total.saturating_sub(done) as f64 / j.speed) } else { "-".into() };
            vec![
                "━".repeat(fill).fg(ACCENT),
                "━".repeat(w - fill).dark_gray(),
                format!(" {:3.0}%  {}/{}  {}/s  {left}", frac * 100.0, size(done), size(total), size(j.speed as u64)).into(),
            ]
        }
    };
    let mut line = vec![name];
    line.extend(rest);
    Line::from(line).into()
}

fn draw_queue(f: &mut Frame, a: &mut App, r: Rect) {
    let on = a.focus == Focus::Queue;
    let b = block(format!("downloads {}/{}", a.active(), a.jobs.len()), on);
    let w = r.width.saturating_sub(2) as usize;
    let l = List::new(a.jobs.iter().map(|j| job_row(j, w)).collect::<Vec<_>>()).block(b);
    let l = if on { l.highlight_style(Style::new().bold().fg(ACCENT)) } else { l };
    f.render_stateful_widget(l, r, &mut a.queue);
}

fn draw_popup(f: &mut Frame, a: &App) {
    let (title, body) = match &a.popup {
        Popup::None => return,
        Popup::Input(Ask::Repo, s) => ("github repo", format!("{s}_\n\nowner/repo or a url")),
        Popup::Input(Ask::Dir, s) => ("save to", format!("{s}_\n\nnow: {}\nhas to exist already, ~ works", a.dir.display())),
        Popup::Exists(i) => {
            let app = if can_append(i) { "a  append to it\n" } else { "" };
            ("already there", format!("{} exists in {}\n\n{app}o  overwrite\nesc  nvm", i.name, a.dir.display()))
        }
        Popup::Quit => (
            "quit?",
            "downloads still going. stuff with a sha256 resumes next time u queue it\n\ny  quit\nesc  nvm".into(),
        ),
        Popup::Help => (
            "keys",
            "hjkl / arrows  move\nenter          open / download\ntab            next pane\n\
             /              filter\na              add github repo\no              change save dir\n\
             r              retry / refresh\nx              cancel (downloads pane)\n\
             g G ^d ^u      jump\nq              quit\n\ndim files aren't for this cpu/os"
                .into(),
        ),
    };
    let w = 64.min(f.area().width);
    // rough wrap estimate, long paths only cost a blank line
    let h: usize = body.lines().map(|l| l.chars().count() / (w.saturating_sub(4).max(1) as usize) + 1).sum();
    let r = f.area().centered(Constraint::Length(w), Constraint::Length(h as u16 + 2));
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }).block(block(title.into(), true)), r);
}
