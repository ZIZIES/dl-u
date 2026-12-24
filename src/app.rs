//! all ui state. one thread owns this struct; workers talk to it through
//! `Msg`s on an mpsc channel, so there are no locks anywhere.

use crate::catalog::{self, Category, Entry, Item, Kind, Loader, Source};
use crate::download::{self, Done, Mode, Progress};
use crate::resolve;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::widgets::ListState;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering::Relaxed, mpsc},
    thread,
    time::Instant,
};

const MAX_ACTIVE: usize = 3;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Focus {
    Cats,
    Entries,
    Files,
    Queue,
}

pub enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

pub enum Status {
    Queued,
    Running,
    Done(Done),
    Failed(String),
}

pub struct Job {
    pub item: Item,
    pub dir: PathBuf,
    pub mode: Mode,
    pub prog: Arc<Progress>,
    pub status: Status,
    /// bytes/sec, smoothed
    pub speed: f64,
    last: (Instant, u64),
}

pub enum Popup {
    None,
    /// text prompt: what it's for, current input
    Input(Ask, String),
    /// text file already exists
    Exists(Item),
    Quit,
    Help,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Ask {
    Repo,
    Dir,
}

pub enum Msg {
    List(usize, Result<Vec<Entry>, String>),
    Files(String, Result<Vec<Item>, String>),
    Job(usize, Result<Done, String>),
}

#[derive(Default)]
pub struct Pane {
    pub state: ListState,
    pub filter: String,
}

pub struct App {
    pub cats: Vec<Category>,
    /// parallel to `cats`; None = has no loader or hasn't been opened yet
    pub lists: Vec<Option<Load<()>>>,
    pub files: HashMap<String, Load<Vec<Item>>>,
    /// key into `files` shown on the right
    pub open: Option<String>,
    pub jobs: Vec<Job>,
    pub focus: Focus,
    pub cat: ListState,
    pub entries: Pane,
    pub filepane: Pane,
    pub queue: ListState,
    pub filtering: bool,
    pub popup: Popup,
    pub dir: PathBuf,
    pub note: String,
    pub quit: bool,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
}

/// indices of names matching `f`: substring hits first, then subsequence
pub fn matches<'a>(names: impl Iterator<Item = &'a str>, f: &str) -> Vec<usize> {
    let f = f.to_lowercase();
    let (mut sub, mut seq) = (vec![], vec![]);
    for (i, n) in names.enumerate() {
        let n = n.to_lowercase();
        if n.contains(&f) {
            sub.push(i);
        } else {
            let mut it = n.chars();
            if f.chars().all(|c| it.any(|x| x == c)) {
                seq.push(i);
            }
        }
    }
    sub.extend(seq);
    sub
}

fn step(s: &mut ListState, len: usize, by: isize) {
    let i = match (len, s.selected()) {
        (0, _) => None,
        (_, None) => Some(0),
        (_, Some(i)) => Some(i.saturating_add_signed(by).min(len - 1)),
    };
    s.select(i);
}

impl App {
    pub fn new(dir: PathBuf) -> Self {
        let cats = catalog::build();
        let (tx, rx) = mpsc::channel();
        let mut a = App {
            lists: cats.iter().map(|_| None).collect(),
            cats,
            files: HashMap::new(),
            open: None,
            jobs: vec![],
            focus: Focus::Cats,
            cat: ListState::default().with_selected(Some(0)),
            entries: Pane::default(),
            filepane: Pane::default(),
            queue: ListState::default(),
            filtering: false,
            popup: Popup::None,
            dir,
            note: String::new(),
            quit: false,
            tx,
            rx,
        };
        a.entries.state.select(Some(0));
        a
    }

    pub fn cat_idx(&self) -> usize {
        self.cat.selected().unwrap_or(0)
    }

    pub fn visible_entries(&self) -> Vec<usize> {
        let c = &self.cats[self.cat_idx()];
        matches(c.entries.iter().map(|e| e.name.as_str()), &self.entries.filter)
    }

    pub fn open_files(&self) -> Option<&Load<Vec<Item>>> {
        self.files.get(self.open.as_ref()?)
    }

    pub fn visible_files(&self) -> Vec<usize> {
        match self.open_files() {
            Some(Load::Ready(v)) => matches(v.iter().map(|i| i.name.as_str()), &self.filepane.filter),
            _ => vec![],
        }
    }

    fn entry(&self) -> Option<&Entry> {
        let i = *self.visible_entries().get(self.entries.state.selected()?)?;
        self.cats[self.cat_idx()].entries.get(i)
    }

    pub fn active(&self) -> usize {
        self.jobs.iter().filter(|j| matches!(j.status, Status::Running)).count()
    }

    fn unfinished(&self) -> usize {
        self.jobs.iter().filter(|j| matches!(j.status, Status::Running | Status::Queued)).count()
    }

    // ---- workers ----

    /// kick off the category's list fetch the first time it's looked at
    fn load_list(&mut self) {
        let i = self.cat_idx();
        if let (Some(l), None) = (self.cats[i].loader, &self.lists[i]) {
            self.lists[i] = Some(Load::Loading);
            let tx = self.tx.clone();
            thread::spawn(move || {
                let _ = tx.send(Msg::List(i, resolve::list(l).map_err(|e| format!("{e:#}"))));
            });
        }
    }

    fn resolve(&mut self, key: String, src: Source) {
        self.filepane = Pane::default();
        self.filepane.state.select(Some(0));
        self.open = Some(key.clone());
        self.focus = Focus::Files;
        if matches!(self.files.get(&key), Some(Load::Loading | Load::Ready(_))) {
            return;
        }
        self.files.insert(key.clone(), Load::Loading);
        let tx = self.tx.clone();
        thread::spawn(move || {
            let _ = tx.send(Msg::Files(key, resolve::items(&src).map_err(|e| format!("{e:#}"))));
        });
    }

    fn enqueue(&mut self, item: Item, mode: Mode) {
        let same = |j: &Job| {
            j.dir == self.dir
                && j.item.name == item.name
                && matches!(j.status, Status::Queued | Status::Running)
        };
        if self.jobs.iter().any(same) {
            self.note = format!("{} is already in the queue", item.name);
            return;
        }
        self.note = format!("queued {}", item.name);
        self.jobs.push(Job {
            item,
            dir: self.dir.clone(),
            mode,
            prog: Arc::default(),
            status: Status::Queued,
            speed: 0.0,
            last: (Instant::now(), 0),
        });
        self.queue.select(Some(self.jobs.len() - 1));
    }

    /// big files go straight in, text files ask first if they'd hit something
    fn want(&mut self, item: Item) {
        if item.kind != Kind::File && self.dir.join(&item.name).exists() {
            self.popup = Popup::Exists(item);
        } else {
            self.enqueue(item, Mode::Create);
        }
    }

    /// drain messages, start queued jobs, update speeds. called every frame
    pub fn tick(&mut self) {
        self.load_list();
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::List(i, Ok(v)) => {
                    self.cats[i].entries.extend(v);
                    self.lists[i] = Some(Load::Ready(()));
                }
                Msg::List(i, Err(e)) => self.lists[i] = Some(Load::Failed(e)),
                Msg::Files(k, r) => {
                    self.files.insert(k, r.map_or_else(Load::Failed, Load::Ready));
                }
                Msg::Job(i, r) => {
                    let j = &mut self.jobs[i];
                    j.speed = 0.0;
                    j.status = match r {
                        Ok(d) => {
                            self.note = match d {
                                Done::Cancelled => format!("cancelled {}", j.item.name),
                                _ => format!("got {}", j.dir.join(&j.item.name).display()),
                            };
                            Status::Done(d)
                        }
                        Err(e) => {
                            self.note = format!("{}: {e}", j.item.name);
                            Status::Failed(e)
                        }
                    };
                }
            }
        }
        let mut free = MAX_ACTIVE.saturating_sub(self.active());
        for (i, j) in self.jobs.iter_mut().enumerate() {
            match j.status {
                Status::Queued if free > 0 => {
                    free -= 1;
                    j.status = Status::Running;
                    j.last = (Instant::now(), 0);
                    let (item, dir, mode) = (j.item.clone(), j.dir.clone(), j.mode);
                    let (prog, tx) = (j.prog.clone(), self.tx.clone());
                    thread::spawn(move || {
                        let r = download::run(&item, &dir, mode, &prog);
                        let _ = tx.send(Msg::Job(i, r.map_err(|e| format!("{e:#}"))));
                    });
                }
                Status::Running => {
                    let dt = j.last.0.elapsed().as_secs_f64();
                    if dt >= 0.5 {
                        let now = j.prog.done.load(Relaxed);
                        let inst = now.saturating_sub(j.last.1) as f64 / dt;
                        j.speed = if j.speed == 0.0 { inst } else { j.speed * 0.7 + inst * 0.3 };
                        j.last = (Instant::now(), now);
                    }
                }
                _ => {}
            }
        }
    }

    // ---- keys ----

    pub fn key(&mut self, k: KeyEvent) {
        if k.modifiers.contains(KeyModifiers::CONTROL) {
            match k.code {
                KeyCode::Char('c') => self.try_quit(),
                KeyCode::Char('u') if matches!(self.popup, Popup::Input(..)) => {
                    if let Popup::Input(_, s) = &mut self.popup {
                        s.clear();
                    }
                }
                _ if self.filtering || !matches!(self.popup, Popup::None) => {}
                KeyCode::Char('d') => self.nav(10),
                KeyCode::Char('u') => self.nav(-10),
                _ => {}
            }
            return;
        }
        if !matches!(self.popup, Popup::None) {
            return self.popup_key(k.code);
        }
        if self.filtering {
            return self.filter_key(k.code);
        }
        match k.code {
            KeyCode::Char('q') => self.try_quit(),
            KeyCode::Char('?') => self.popup = Popup::Help,
            KeyCode::Char('j') | KeyCode::Down => self.nav(1),
            KeyCode::Char('k') | KeyCode::Up => self.nav(-1),
            KeyCode::PageDown => self.nav(10),
            KeyCode::PageUp => self.nav(-10),
            KeyCode::Char('g') | KeyCode::Home => self.nav(isize::MIN / 2),
            KeyCode::Char('G') | KeyCode::End => self.nav(isize::MAX / 2),
            KeyCode::Tab => self.cycle(1),
            KeyCode::BackTab => self.cycle(3),
            KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => self.enter(),
            KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => self.back(),
            KeyCode::Char('/') => match self.focus {
                Focus::Files => self.filtering = true,
                Focus::Cats | Focus::Entries => {
                    self.focus = Focus::Entries;
                    self.filtering = true;
                }
                Focus::Queue => {}
            },
            KeyCode::Char('o') => self.popup = Popup::Input(Ask::Dir, String::new()),
            KeyCode::Char('a') => self.popup = Popup::Input(Ask::Repo, String::new()),
            KeyCode::Char('x') if self.focus == Focus::Queue => self.cancel(),
            KeyCode::Char('r') => self.retry(),
            _ => {}
        }
    }

    fn cycle(&mut self, by: usize) {
        const ORDER: [Focus; 4] = [Focus::Cats, Focus::Entries, Focus::Files, Focus::Queue];
        let mut i = ORDER.iter().position(|f| *f == self.focus).unwrap_or(0);
        loop {
            i = (i + by) % 4;
            let empty = match ORDER[i] {
                Focus::Files => self.open.is_none(),
                Focus::Queue => self.jobs.is_empty(),
                _ => false,
            };
            if !empty {
                self.focus = ORDER[i];
                return;
            }
        }
    }

    fn nav(&mut self, by: isize) {
        match self.focus {
            Focus::Cats => {
                let old = self.cat_idx();
                step(&mut self.cat, self.cats.len(), by);
                if self.cat_idx() != old {
                    self.entries = Pane::default();
                    self.entries.state.select(Some(0));
                    self.open = None;
                }
            }
            Focus::Entries => {
                let n = self.visible_entries().len();
                step(&mut self.entries.state, n, by);
            }
            Focus::Files => {
                let n = self.visible_files().len();
                step(&mut self.filepane.state, n, by);
            }
            Focus::Queue => step(&mut self.queue, self.jobs.len(), by),
        }
    }

    fn enter(&mut self) {
        match self.focus {
            Focus::Cats => self.focus = Focus::Entries,
            Focus::Entries => {
                let Some(e) = self.entry().cloned() else { return };
                match e.src {
                    Source::Direct(i) => self.want(i),
                    Source::Prompt => self.popup = Popup::Input(Ask::Repo, String::new()),
                    src => self.resolve(format!("{}/{}", self.cat_idx(), e.name), src),
                }
            }
            Focus::Files => {
                let pick = self.filepane.state.selected().and_then(|s| self.visible_files().get(s).copied());
                if let (Some(i), Some(Load::Ready(v))) = (pick, self.open_files()) {
                    let item = v[i].clone();
                    self.want(item);
                }
            }
            Focus::Queue => {}
        }
    }

    /// first esc clears the filter, the next one goes a pane left
    fn back(&mut self) {
        let pane = match self.focus {
            Focus::Entries => &mut self.entries,
            Focus::Files => &mut self.filepane,
            Focus::Cats => return,
            Focus::Queue => {
                self.focus = Focus::Entries;
                return;
            }
        };
        if !pane.filter.is_empty() {
            pane.filter.clear();
            pane.state.select(Some(0));
        } else {
            self.focus = if self.focus == Focus::Files { Focus::Entries } else { Focus::Cats };
        }
    }

    fn filter_key(&mut self, k: KeyCode) {
        let pane = if self.focus == Focus::Files { &mut self.filepane } else { &mut self.entries };
        match k {
            KeyCode::Char(c) => pane.filter.push(c),
            KeyCode::Backspace => {
                pane.filter.pop();
            }
            KeyCode::Esc => {
                pane.filter.clear();
                self.filtering = false;
            }
            KeyCode::Enter => {
                self.filtering = false;
                return;
            }
            KeyCode::Down => return self.nav(1),
            KeyCode::Up => return self.nav(-1),
            _ => return,
        }
        pane.state.select(Some(0));
    }

    fn popup_key(&mut self, k: KeyCode) {
        match (std::mem::replace(&mut self.popup, Popup::None), k) {
            (_, KeyCode::Esc) => {}
            (Popup::Input(ask, s), KeyCode::Enter) => self.submit(ask, s),
            (Popup::Input(ask, mut s), k) => {
                match k {
                    KeyCode::Char(c) => s.push(c),
                    KeyCode::Backspace => {
                        s.pop();
                    }
                    _ => {}
                }
                self.popup = Popup::Input(ask, s);
            }
            (Popup::Exists(i), KeyCode::Char('o')) => self.enqueue(i, Mode::Overwrite),
            (Popup::Exists(i), KeyCode::Char('a')) if can_append(&i) => self.enqueue(i, Mode::Append),
            (Popup::Exists(i), _) => self.popup = Popup::Exists(i),
            (Popup::Quit, KeyCode::Char('y') | KeyCode::Enter) => self.quit = true,
            _ => {}
        }
    }

    fn submit(&mut self, ask: Ask, s: String) {
        if s.trim().is_empty() {
            return;
        }
        match ask {
            Ask::Dir => {
                let p = expand(&s, &self.dir);
                if p.is_dir() {
                    self.note = format!("saving to {}", p.display());
                    self.dir = p;
                } else {
                    self.note = format!("{} isn't a directory", p.display());
                }
            }
            Ask::Repo => {
                let Some(repo) = catalog::parse_repo(&s) else {
                    self.note = format!("{s:?} isn't owner/repo");
                    return;
                };
                let Some(ci) = self.cats.iter().position(|c| c.name == "github") else { return };
                let list = &mut self.cats[ci].entries;
                let at = list.iter().position(|e| e.name.eq_ignore_ascii_case(&repo));
                let at = at.unwrap_or_else(|| {
                    if let Err(e) = catalog::save_repo(&repo) {
                        self.note = format!("couldn't save repo list: {e}");
                    }
                    list.push(catalog::gh_entry(&repo));
                    list.len() - 1
                });
                let name = list[at].name.clone();
                self.cat.select(Some(ci));
                self.entries = Pane::default();
                self.entries.state.select(Some(at));
                self.resolve(format!("{ci}/{name}"), Source::Github(repo));
            }
        }
    }

    fn cancel(&mut self) {
        if let Some(j) = self.queue.selected().and_then(|i| self.jobs.get_mut(i)) {
            match j.status {
                Status::Queued => j.status = Status::Done(Done::Cancelled),
                Status::Running => j.prog.cancel.store(true, Relaxed),
                _ => {}
            }
        }
    }

    /// queue: rerun a dead job. elsewhere: refetch whatever failed to load
    fn retry(&mut self) {
        match self.focus {
            Focus::Queue => {
                // same row, fresh counters. tick() starts it like any queued job
                if let Some(j) = self.queue.selected().and_then(|i| self.jobs.get_mut(i))
                    && matches!(j.status, Status::Failed(_) | Status::Done(Done::Cancelled))
                {
                    j.prog = Arc::default();
                    j.status = Status::Queued;
                }
            }
            Focus::Files | Focus::Entries if self.open.is_some() => {
                if let Some(k) = self.open.clone()
                    && let Some(src) = self.entry().map(|e| e.src.clone())
                    && self.entry().is_some_and(|e| k.ends_with(&format!("/{}", e.name)))
                {
                    if !matches!(self.files.get(&k), Some(Load::Loading)) {
                        self.files.remove(&k);
                    }
                    self.resolve(k, src);
                }
            }
            _ => {
                let i = self.cat_idx();
                if matches!(self.lists[i], Some(Load::Failed(_))) {
                    self.lists[i] = None;
                }
            }
        }
    }

    fn try_quit(&mut self) {
        if self.unfinished() > 0 && !matches!(self.popup, Popup::Quit) {
            self.popup = Popup::Quit;
        } else {
            self.quit = true;
        }
    }
}

pub fn can_append(i: &Item) -> bool {
    matches!(i.name.as_str(), ".gitignore" | ".gitattributes")
}

/// `~`, `~/x`, and paths relative to the current target dir
fn expand(s: &str, base: &Path) -> PathBuf {
    let s = s.trim();
    let home = std::env::home_dir();
    match (s.strip_prefix('~'), home) {
        (Some(""), Some(h)) => h,
        (Some(r), Some(h)) if r.starts_with('/') => h.join(r.trim_start_matches('/')),
        _ => base.join(s),
    }
}

/// `--check`: resolve every source and HEAD its top file, report what's broken
pub fn check() -> bool {
    let cats = catalog::build();
    let mut work: Vec<(String, Result<Source, Loader>)> = vec![];
    for c in &cats {
        work.extend(c.loader.map(|l| (format!("{} list", c.name), Err(l))));
        for e in &c.entries {
            if !matches!(e.src, Source::Prompt) {
                work.push((format!("{}/{}", c.name, e.name), Ok(e.src.clone())));
            }
        }
    }
    let rows: Vec<(String, Result<String, String>)> = thread::scope(|s| {
        // chunks keep it to 8 sockets at a time
        let n = work.len().div_ceil(8).max(1);
        let hs: Vec<_> = work
            .chunks(n)
            .map(|c| {
                s.spawn(move || {
                    let one = |w: &Result<Source, Loader>| match w {
                        Ok(src) => resolve::items(src).and_then(|v| {
                            crate::net::head(&v[0].url)?;
                            Ok(format!("{:3} files, {}", v.len(), v[0].name))
                        }),
                        Err(l) => resolve::list(*l).map(|v| format!("{:3} entries", v.len())),
                    };
                    c.iter().map(|(n, w)| (n.clone(), one(w).map_err(|e| format!("{e:#}")))).collect::<Vec<_>>()
                })
            })
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });
    let mut ok = rows.len() == work.len();
    for (n, r) in rows {
        match r {
            Ok(s) => println!("ok    {n:24} {s}"),
            Err(e) => {
                ok = false;
                println!("FAIL  {n:24} {e}");
            }
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_order() {
        let n = ["Rails", "Rust", "C++", "ruby-stuff"];
        assert_eq!(matches(n.into_iter(), "rust"), [1, 3]);
        assert_eq!(matches(n.into_iter(), ""), [0, 1, 2, 3]);
        assert_eq!(matches(n.into_iter(), "zz"), [0usize; 0]);
    }

    #[test]
    fn repo_parsing() {
        let p = catalog::parse_repo;
        assert_eq!(p("a/b").as_deref(), Some("a/b"));
        assert_eq!(p(" https://github.com/a/b.git ").as_deref(), Some("a/b"));
        assert_eq!(p("github.com/a/b/releases/tag/v1").as_deref(), Some("a/b"));
        for bad in ["a", "", "a/..", "a/b c", "/b"] {
            assert_eq!(p(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn dir_expansion() {
        let b = Path::new("/base");
        assert_eq!(expand("/x", b), Path::new("/x"));
        assert_eq!(expand("sub", b), Path::new("/base/sub"));
        assert_eq!(expand("~/x", b), std::env::home_dir().unwrap().join("x"));
    }
}
