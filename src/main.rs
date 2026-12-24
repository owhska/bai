use std::{
    io::{self, Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        MouseButton, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use git2::{Repository, StatusOptions};
use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Borders, List, ListItem, Paragraph, Tabs, Wrap},
    Frame, Terminal,
};

// ── Core Types ────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveWindow {
    Chats, // Real interactive PTY panes
    Diff,  // GitHub/GitLab-style diff review
    Git,   // Status, Log, Commit
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffMode {
    Split,
    Unified,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HunkStatus {
    Pending,
    Accepted,
    Rejected,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionStatus {
    Running,
    Waiting,
    Idle,
}

struct Session {
    name: String,
    cwd: String,
    status: SessionStatus,
    changes: usize,
    panes: Vec<Pane>,
    active_pane: usize,
    split_dir: Direction,
}

impl Session {
    fn new(name: String, cwd: String) -> Self {
        let mut panes = Vec::new();
        if let Ok(p) = Pane::spawn("Pane 1: Shell".into(), &cwd, 24, 80) {
            panes.push(p);
        }
        Self {
            name,
            cwd,
            status: SessionStatus::Running,
            changes: 0,
            panes,
            active_pane: 0,
            split_dir: Direction::Horizontal,
        }
    }
}

struct Pane {
    title: String,
    parser: Arc<Mutex<vt100::Parser>>,
    exited: Arc<AtomicBool>,
    writer: Box<dyn Write + Send>,
    master: Box<dyn MasterPty + Send>,
    rows: u16,
    cols: u16,
}

impl Pane {
    fn spawn(title: String, cwd: &str, rows: u16, cols: u16) -> io::Result<Self> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;

        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let mut cmd = CommandBuilder::new(shell);
        if !cwd.is_empty() {
            cmd.cwd(cwd);
        }
        let _child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;

        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| io::Error::new(io::ErrorKind::Other, e.to_string()))?;

        let parser = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 1000)));
        let parser_clone = Arc::clone(&parser);
        let exited = Arc::new(AtomicBool::new(false));
        let exited_clone = Arc::clone(&exited);

        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut p) = parser_clone.lock() {
                            p.process(&buf[..n]);
                        }
                    }
                    Err(_) => break,
                }
            }
            exited_clone.store(true, Ordering::Relaxed);
        });

        Ok(Self {
            title,
            parser,
            exited,
            writer,
            master: pair.master,
            rows,
            cols,
        })
    }

    fn send_bytes(&mut self, bytes: &[u8]) {
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        let rows = rows.max(4);
        let cols = cols.max(10);
        if self.rows == rows && self.cols == cols {
            return;
        }
        self.rows = rows;
        self.cols = cols;
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        if let Ok(mut p) = self.parser.lock() {
            p.set_size(rows, cols);
        }
    }
}

struct DiffLine {
    old_no: Option<usize>,
    new_no: Option<usize>,
    kind: char, // ' ', '-', '+'
    text: String,
}

struct DiffHunk {
    header: String,
    lines: Vec<DiffLine>,
    status: HunkStatus,
}

struct DiffFile {
    path: String,
    kind: String,
    additions: usize,
    deletions: usize,
    hunks: Vec<DiffHunk>,
}

struct GitStatusEntry {
    path: String,
    badge: String,
    staged: bool,
}

struct GitCommitEntry {
    hash: String,
    summary: String,
    author: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionPromptMode {
    NewSession,
    OpenDir,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DragTarget {
    None,
    Sidebar,
    PaneSplit,
}

#[derive(Default, Clone)]
struct LayoutCache {
    sidebar_area: Rect,
    tabs_area: Rect,
    chats_area: Rect,
    pane_areas: Vec<Rect>,
    pane_split_x: u16,
    pane_split_y: u16,
    diff_file_areas: Vec<Rect>,
    diff_stage_btn: Rect,
}

struct App {
    sessions: Vec<Session>,
    active_session: usize,
    active_window: ActiveWindow,
    sidebar_open: bool,
    sidebar_width: u16,
    pane_split_pct: u16,
    // Diff state
    diff_mode: DiffMode,
    diff_files: Vec<DiffFile>,
    active_file: usize,
    active_hunk: usize,
    diff_scroll: u16,
    // Git tab state
    git_status: Vec<GitStatusEntry>,
    git_log: Vec<GitCommitEntry>,
    git_branch: String,
    git_selected: usize,
    commit_input: String,
    editing_commit: bool,
    git_feedback: String,
    // Session path prompt (Alt+c: new session, Alt+o: open folder)
    session_prompt: Option<(SessionPromptMode, String)>,
    // Mouse & layout
    drag_target: DragTarget,
    layout: LayoutCache,
    should_quit: bool,
}

impl App {
    fn new() -> Self {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| ".".to_string());
        let name = std::path::Path::new(&cwd)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "main".to_string());

        let mut app = Self {
            sessions: vec![Session::new(name, cwd)],
            active_session: 0,
            active_window: ActiveWindow::Chats,
            sidebar_open: true,
            sidebar_width: 24,
            pane_split_pct: 50,
            diff_mode: DiffMode::Unified,
            active_file: 0,
            active_hunk: 0,
            diff_scroll: 0,
            diff_files: vec![],
            git_status: vec![],
            git_log: vec![],
            git_branch: String::new(),
            git_selected: 0,
            commit_input: String::new(),
            editing_commit: false,
            git_feedback: String::new(),
            session_prompt: None,
            drag_target: DragTarget::None,
            layout: LayoutCache::default(),
            should_quit: false,
        };

        app.refresh_git();
        app
    }

    fn current_session(&self) -> &Session {
        &self.sessions[self.active_session]
    }

    fn current_session_mut(&mut self) -> &mut Session {
        &mut self.sessions[self.active_session]
    }

    fn create_session_at(&mut self, raw_path: &str) {
        let cwd = resolve_dir(raw_path, &self.current_session().cwd);
        let name = std::path::Path::new(&cwd)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("session-{}", self.sessions.len() + 1));
        let session = Session::new(name, cwd);
        self.sessions.push(session);
        self.active_session = self.sessions.len() - 1;
        self.refresh_git();
    }

    fn open_dir_in_session(&mut self, raw_path: &str) {
        let cwd = resolve_dir(raw_path, &self.current_session().cwd);
        let name = std::path::Path::new(&cwd)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "session".into());
        let s = self.current_session_mut();
        s.name = name;
        s.cwd = cwd.clone();
        s.panes.clear();
        if let Ok(p) = Pane::spawn("Pane 1: Shell".into(), &cwd, 24, 80) {
            s.panes.push(p);
        }
        s.active_pane = 0;
        self.refresh_git();
    }

    fn close_session(&mut self) {
        if self.sessions.len() > 1 {
            self.sessions.remove(self.active_session);
            if self.active_session >= self.sessions.len() {
                self.active_session = self.sessions.len() - 1;
            }
            self.refresh_git();
        }
    }

    fn spawn_new_pane_dir(&mut self, dir: Direction) {
        let s = self.current_session_mut();
        s.split_dir = dir;
        let idx = s.panes.len() + 1;
        if let Ok(p) = Pane::spawn(format!("Pane {idx}: Shell"), &s.cwd, 24, 80) {
            s.panes.push(p);
            s.active_pane = s.panes.len() - 1;
        }
    }

    fn spawn_new_pane(&mut self) {
        let dir = self.current_session().split_dir;
        self.spawn_new_pane_dir(dir);
    }

    fn close_active_pane(&mut self) {
        let s = self.current_session_mut();
        if s.panes.len() > 1 {
            s.panes.remove(s.active_pane);
            if s.active_pane >= s.panes.len() {
                s.active_pane = s.panes.len() - 1;
            }
        }
    }

    fn refresh_git(&mut self) {
        self.git_status.clear();
        self.git_log.clear();
        self.diff_files.clear();
        self.git_branch.clear();

        let cwd = self.current_session().cwd.clone();
        let Ok(repo) = Repository::discover(&cwd) else {
            self.git_feedback = "Nenhum repositório git encontrado.".into();
            return;
        };

        self.git_branch = repo
            .head()
            .ok()
            .and_then(|h| h.shorthand().map(|s| s.to_string()))
            .unwrap_or_else(|| "HEAD".into());

        let mut opts = StatusOptions::new();
        opts.include_untracked(true);
        if let Ok(statuses) = repo.statuses(Some(&mut opts)) {
            for entry in statuses.iter() {
                let st = entry.status();
                let path = entry.path().unwrap_or("?").to_string();
                let staged = st.is_index_new() || st.is_index_modified() || st.is_index_deleted();
                let badge = if st.is_wt_new() {
                    "??"
                } else if st.is_index_modified() || st.is_wt_modified() {
                    "M"
                } else if st.is_index_deleted() || st.is_wt_deleted() {
                    "D"
                } else if st.is_index_new() {
                    "A"
                } else {
                    "·"
                };
                self.git_status.push(GitStatusEntry {
                    path,
                    badge: badge.into(),
                    staged,
                });
            }
        }
        if self.git_selected >= self.git_status.len() {
            self.git_selected = self.git_status.len().saturating_sub(1);
        }

        // Load real working-tree diffs via git2 (capped for instant performance)
        let mut diff_opts = git2::DiffOptions::new();
        diff_opts
            .include_untracked(true)
            .show_untracked_content(true)
            .context_lines(10_000)
            .max_size(1024 * 1024);
        const MAX_DIFF_FILES: usize = 60;
        const MAX_HUNK_LINES: usize = 4_000;
        let head_tree = repo.head().ok().and_then(|h| h.peel_to_tree().ok());
        if let Ok(diff) = repo.diff_tree_to_workdir_with_index(head_tree.as_ref(), Some(&mut diff_opts)) {
            let files: std::cell::RefCell<Vec<DiffFile>> = std::cell::RefCell::new(Vec::new());
            let _ = diff.foreach(
                &mut |delta, _| {
                    if files.borrow().len() >= MAX_DIFF_FILES {
                        return false;
                    }
                    let path = delta
                        .new_file()
                        .path()
                        .or_else(|| delta.old_file().path())
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|| "unknown".into());
                    // Never diff build artifacts or .git internals
                    if path.starts_with("target/") || path.starts_with("node_modules/") {
                        return true;
                    }
                    let kind = match delta.status() {
                        git2::Delta::Added => "A",
                        git2::Delta::Deleted => "D",
                        _ => "M",
                    };
                    files.borrow_mut().push(DiffFile {
                        path,
                        kind: kind.into(),
                        additions: 0,
                        deletions: 0,
                        hunks: vec![],
                    });
                    true
                },
                None,
                Some(&mut |_delta, hunk| {
                    if let Some(file) = files.borrow_mut().last_mut() {
                        let header = String::from_utf8_lossy(hunk.header())
                            .trim_end()
                            .to_string();
                        file.hunks.push(DiffHunk {
                            header,
                            lines: vec![],
                            status: HunkStatus::Pending,
                        });
                    }
                    true
                }),
                Some(&mut |_delta, _hunk, line| {
                    if let Some(file) = files.borrow_mut().last_mut() {
                        if let Some(hunk) = file.hunks.last_mut() {
                            if hunk.lines.len() >= MAX_HUNK_LINES {
                                return true;
                            }
                            let origin = line.origin();
                            if origin == '+' {
                                file.additions += 1;
                            } else if origin == '-' {
                                file.deletions += 1;
                            }
                            if origin == '+' || origin == '-' || origin == ' ' {
                                let text = String::from_utf8_lossy(line.content())
                                    .trim_end_matches(&['\r', '\n'][..])
                                    .to_string();
                                hunk.lines.push(DiffLine {
                                    old_no: line.old_lineno().map(|n| n as usize),
                                    new_no: line.new_lineno().map(|n| n as usize),
                                    kind: origin,
                                    text,
                                });
                            }
                        }
                    }
                    true
                }),
            );
            self.diff_files = files.into_inner();
            if self.active_file >= self.diff_files.len() {
                self.active_file = 0;
                self.active_hunk = 0;
            }
        }

        if let Ok(mut revwalk) = repo.revwalk() {
            let _ = revwalk.push_head();
            for oid in revwalk.take(15).flatten() {
                if let Ok(commit) = repo.find_commit(oid) {
                    let hash = oid.to_string().chars().take(7).collect();
                    let summary = commit.summary().unwrap_or("").to_string();
                    let author = commit.author().name().unwrap_or("").to_string();
                    self.git_log.push(GitCommitEntry {
                        hash,
                        summary,
                        author,
                    });
                }
            }
        }

        self.sessions[self.active_session].changes = self.git_status.len();
        self.git_feedback = format!(
            "branch: {} │ {} alteração(ões) │ {} commit(s)",
            self.git_branch,
            self.git_status.len(),
            self.git_log.len()
        );
    }

    fn toggle_diff_mode(&mut self) {
        self.diff_mode = match self.diff_mode {
            DiffMode::Split => DiffMode::Unified,
            DiffMode::Unified => DiffMode::Split,
        };
    }

    fn set_current_hunk_status(&mut self, status: HunkStatus) {
        if let Some(file) = self.diff_files.get_mut(self.active_file) {
            if let Some(hunk) = file.hunks.get_mut(self.active_hunk) {
                hunk.status = status;
            }
        }
    }

    fn stage_selected_git_file(&mut self) {
        let Some(item) = self.git_status.get(self.git_selected) else {
            return;
        };
        let path = item.path.clone();
        let was_staged = item.staged;
        let cwd = self.current_session().cwd.clone();
        if let Ok(repo) = Repository::discover(&cwd) {
            if was_staged {
                if let Ok(head) = repo.head().and_then(|h| h.peel_to_commit()) {
                    let _ = repo.reset_default(Some(head.as_object()), [&path]);
                    self.git_feedback = format!("Unstaged: {path}");
                }
            } else if let Ok(mut index) = repo.index() {
                let _ = index.add_path(std::path::Path::new(&path));
                let _ = index.write();
                self.git_feedback = format!("Staged: {path}");
            }
        }
        self.refresh_git();
    }

    fn toggle_stage_diff_file(&mut self) {
        let Some(df) = self.diff_files.get(self.active_file) else {
            return;
        };
        let path = df.path.clone();
        let was_staged = self
            .git_status
            .iter()
            .find(|s| s.path == path)
            .map(|s| s.staged)
            .unwrap_or(false);
        let cwd = self.current_session().cwd.clone();
        if let Ok(repo) = Repository::discover(&cwd) {
            if was_staged {
                if let Ok(head) = repo.head().and_then(|h| h.peel_to_commit()) {
                    let _ = repo.reset_default(Some(head.as_object()), [&path]);
                    self.git_feedback = format!("Unstaged: {path}");
                }
            } else if let Ok(mut index) = repo.index() {
                let _ = index.add_path(std::path::Path::new(&path));
                let _ = index.write();
                self.git_feedback = format!("Staged: {path}");
            }
        }
        self.refresh_git();
    }

    fn stage_all(&mut self) {
        let cwd = self.current_session().cwd.clone();
        if let Ok(repo) = Repository::discover(&cwd) {
            if let Ok(mut index) = repo.index() {
                let _ = index.add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None);
                let _ = index.write();
                self.git_feedback = "Todos os arquivos adicionados ao stage.".into();
            }
        }
        self.refresh_git();
    }

    fn unstage_all(&mut self) {
        let cwd = self.current_session().cwd.clone();
        if let Ok(repo) = Repository::discover(&cwd) {
            if let Ok(head) = repo.head().and_then(|h| h.peel_to_commit()) {
                let _ = repo.reset(head.as_object(), git2::ResetType::Mixed, None);
                self.git_feedback = "Todos os arquivos removidos do stage.".into();
            }
        }
        self.refresh_git();
    }

    fn discard_selected_git_file(&mut self) {
        let Some(item) = self.git_status.get(self.git_selected) else {
            return;
        };
        let path = item.path.clone();
        let cwd = self.current_session().cwd.clone();
        if let Ok(repo) = Repository::discover(&cwd) {
            let mut cb = git2::build::CheckoutBuilder::new();
            cb.path(&path).force();
            if repo.checkout_index(None, Some(&mut cb)).is_ok() {
                self.git_feedback = format!("Descartado: {path}");
            }
        }
        self.refresh_git();
    }

    fn commit_staged(&mut self) {
        let msg = self.commit_input.trim().to_string();
        if msg.is_empty() {
            self.git_feedback = "Mensagem de commit vazia.".into();
            return;
        }
        if let Ok(repo) = Repository::discover(".") {
            if let (Ok(mut index), Ok(sig)) = (repo.index(), repo.signature()) {
                if let Ok(tree_id) = index.write_tree() {
                    if let Ok(tree) = repo.find_tree(tree_id) {
                        let parent = repo.head().ok().and_then(|h| h.peel_to_commit().ok());
                        let parents: Vec<&git2::Commit> = parent.iter().collect();
                        match repo.commit(Some("HEAD"), &sig, &sig, &msg, &tree, &parents) {
                            Ok(oid) => {
                                self.git_feedback =
                                    format!("Commit criado: {}", &oid.to_string()[..7]);
                                self.commit_input.clear();
                                self.editing_commit = false;
                            }
                            Err(e) => self.git_feedback = format!("Erro: {e}"),
                        }
                    }
                }
            }
        }
        self.refresh_git();
    }
}

// ── Main Loop ─────────────────────────────────────────────────────────────────

fn main() -> io::Result<()> {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        default_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new();
    let res = run_app(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    if let Err(err) = res {
        eprintln!("Error: {err:?}");
    }
    Ok(())
}

fn prune_exited(app: &mut App) {
    let mut session_changed = false;
    for s in &mut app.sessions {
        let before = s.panes.len();
        s.panes.retain(|p| !p.exited.load(Ordering::Relaxed));
        if s.panes.len() != before && s.active_pane >= s.panes.len() {
            s.active_pane = s.panes.len().saturating_sub(1);
        }
    }
    let sessions_before = app.sessions.len();
    app.sessions.retain(|s| !s.panes.is_empty());
    if app.sessions.is_empty() {
        app.should_quit = true;
        return;
    }
    if app.sessions.len() != sessions_before {
        session_changed = true;
        if app.active_session >= app.sessions.len() {
            app.active_session = app.sessions.len() - 1;
        }
    }
    if session_changed {
        app.refresh_git();
    }
}

fn run_app(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> io::Result<()> {
    while !app.should_quit {
        prune_exited(app);
        if app.should_quit {
            break;
        }
        terminal.draw(|f| ui(f, app))?;

        if event::poll(Duration::from_millis(16))? {
            loop {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => handle_key(app, key),
                    Event::Mouse(mouse) => handle_mouse(app, mouse),
                    _ => {}
                }
                if !event::poll(Duration::from_millis(0))? {
                    break;
                }
            }
        }
    }
    Ok(())
}

fn handle_key(app: &mut App, key: crossterm::event::KeyEvent) {
    // Handle inline session/project path prompt
    if let Some((mode, mut buf)) = app.session_prompt.take() {
        match key.code {
            KeyCode::Esc => {
                // Cancel prompt
            }
            KeyCode::Enter => {
                match mode {
                    SessionPromptMode::NewSession => app.create_session_at(&buf),
                    SessionPromptMode::OpenDir => app.open_dir_in_session(&buf),
                }
            }
            KeyCode::Backspace => {
                buf.pop();
                app.session_prompt = Some((mode, buf));
            }
            KeyCode::Char(c) => {
                buf.push(c);
                app.session_prompt = Some((mode, buf));
            }
            _ => {
                app.session_prompt = Some((mode, buf));
            }
        }
        return;
    }

    // Conflict-free function keys (work cleanly inside Kitty / any terminal)
    match key.code {
        KeyCode::F(1) => {
            app.active_window = ActiveWindow::Chats;
            return;
        }
        KeyCode::F(2) => {
            app.active_window = ActiveWindow::Diff;
            app.refresh_git();
            return;
        }
        KeyCode::F(3) => {
            app.active_window = ActiveWindow::Git;
            app.refresh_git();
            return;
        }
        KeyCode::F(4) => {
            app.sidebar_open = !app.sidebar_open;
            return;
        }
        KeyCode::F(5) => {
            app.refresh_git();
            return;
        }
        _ => {}
    }

    // Global direct shortcuts using Alt (so normal typing works inside PTY panes!)
    if key.modifiers.contains(KeyModifiers::ALT) {
        match key.code {
            KeyCode::Char('q') => app.should_quit = true,
            KeyCode::Char('1') => app.active_window = ActiveWindow::Chats,
            KeyCode::Char('2') => {
                app.active_window = ActiveWindow::Diff;
                app.refresh_git();
            }
            KeyCode::Char('3') => {
                app.active_window = ActiveWindow::Git;
                app.refresh_git();
            }
            KeyCode::Char('s') => app.sidebar_open = !app.sidebar_open,
            KeyCode::Char('v') => app.toggle_diff_mode(),
            KeyCode::Char('c') => {
                let cwd = app.current_session().cwd.clone();
                app.session_prompt = Some((SessionPromptMode::NewSession, cwd));
            }
            KeyCode::Char('o') => {
                let cwd = app.current_session().cwd.clone();
                app.session_prompt = Some((SessionPromptMode::OpenDir, cwd));
            }
            KeyCode::Char('d') => app.close_session(),
            KeyCode::Char('n') => app.spawn_new_pane(),
            KeyCode::Char('\\') | KeyCode::Char('|') => {
                app.spawn_new_pane_dir(Direction::Horizontal)
            }
            KeyCode::Char('-') | KeyCode::Char('h') => {
                app.spawn_new_pane_dir(Direction::Vertical)
            }
            KeyCode::Char('x') => app.close_active_pane(),
            KeyCode::Tab => {
                let s = app.current_session_mut();
                if !s.panes.is_empty() {
                    s.active_pane = (s.active_pane + 1) % s.panes.len();
                }
            }
            _ => {}
        }
        return;
    }

    match app.active_window {
        ActiveWindow::Chats => {
            let s = app.current_session_mut();
            if let Some(pane) = s.panes.get_mut(s.active_pane) {
                if let Some(bytes) = key_to_pty_bytes(key) {
                    pane.send_bytes(&bytes);
                }
            }
        }
        ActiveWindow::Diff => match key.code {
            KeyCode::Char('q') => app.should_quit = true,
            KeyCode::Char('s') => app.sidebar_open = !app.sidebar_open,
            KeyCode::Char('v') => app.toggle_diff_mode(),
            KeyCode::Char('j') | KeyCode::Down => {
                app.diff_scroll = app.diff_scroll.saturating_add(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                app.diff_scroll = app.diff_scroll.saturating_sub(1);
            }
            KeyCode::Char('n') => {
                if app.active_file + 1 < app.diff_files.len() {
                    app.active_file += 1;
                    app.active_hunk = 0;
                    app.diff_scroll = 0;
                }
            }
            KeyCode::Char('p') => {
                if app.active_file > 0 {
                    app.active_file -= 1;
                    app.active_hunk = 0;
                    app.diff_scroll = 0;
                }
            }
            KeyCode::Char('a') => app.set_current_hunk_status(HunkStatus::Accepted),
            KeyCode::Char(' ') => app.toggle_stage_diff_file(),
            KeyCode::Char('r') => app.refresh_git(),
            KeyCode::Char('x') => app.set_current_hunk_status(HunkStatus::Rejected),
            _ => {}
        },
        ActiveWindow::Git => {
            if app.editing_commit {
                match key.code {
                    KeyCode::Esc => app.editing_commit = false,
                    KeyCode::Enter => app.commit_staged(),
                    KeyCode::Backspace => {
                        app.commit_input.pop();
                    }
                    KeyCode::Char(c) => app.commit_input.push(c),
                    _ => {}
                }
                return;
            }
            match key.code {
                KeyCode::Char('q') => app.should_quit = true,
                KeyCode::Char('j') | KeyCode::Down => {
                    if app.git_selected + 1 < app.git_status.len() {
                        app.git_selected += 1;
                    }
                }
                KeyCode::Char('k') | KeyCode::Up => {
                    if app.git_selected > 0 {
                        app.git_selected -= 1;
                    }
                }
                KeyCode::Char(' ') => app.stage_selected_git_file(),
                KeyCode::Char('a') => app.stage_all(),
                KeyCode::Char('u') => app.unstage_all(),
                KeyCode::Char('x') => app.discard_selected_git_file(),
                KeyCode::Char('c') => app.editing_commit = true,
                KeyCode::Char('r') => app.refresh_git(),
                _ => {}
            }
        }
    }
}

fn key_to_pty_bytes(key: crossterm::event::KeyEvent) -> Option<Vec<u8>> {
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        if let KeyCode::Char(c) = key.code {
            let b = (c.to_ascii_lowercase() as u8).saturating_sub(b'a' - 1);
            return Some(vec![b]);
        }
    }
    match key.code {
        KeyCode::Char(c) => Some(c.to_string().into_bytes()),
        KeyCode::Enter => Some(vec![b'\r']),
        KeyCode::Backspace => Some(vec![0x7f]),
        KeyCode::Tab => Some(vec![b'\t']),
        KeyCode::Esc => Some(vec![0x1b]),
        KeyCode::Up => Some(b"\x1b[A".to_vec()),
        KeyCode::Down => Some(b"\x1b[B".to_vec()),
        KeyCode::Right => Some(b"\x1b[C".to_vec()),
        KeyCode::Left => Some(b"\x1b[D".to_vec()),
        _ => None,
    }
}

fn handle_mouse(app: &mut App, mouse: crossterm::event::MouseEvent) {
    let col = mouse.column;
    let row = mouse.row;

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            // Border drag: sidebar right edge
            if app.sidebar_open
                && col.abs_diff(app.layout.sidebar_area.right().saturating_sub(1)) <= 1
            {
                app.drag_target = DragTarget::Sidebar;
                return;
            }
            // Border drag: pane split (horizontal or vertical)
            if app.active_window == ActiveWindow::Chats && app.current_session().panes.len() > 1 {
                let dir = app.current_session().split_dir;
                let on_split = if dir == Direction::Horizontal {
                    col.abs_diff(app.layout.pane_split_x) <= 1
                } else {
                    row.abs_diff(app.layout.pane_split_y) <= 1
                };
                if on_split {
                    app.drag_target = DragTarget::PaneSplit;
                    return;
                }
            }
            // Click sidebar session
            if app.sidebar_open && inside(app.layout.sidebar_area, col, row) {
                let idx = (row.saturating_sub(app.layout.sidebar_area.y + 1)) as usize;
                if idx < app.sessions.len() {
                    app.active_session = idx;
                    app.refresh_git();
                }
                return;
            }
            // Click top tabs ("  1: Chats  │  2: Diff  │  3: Git  ")
            if inside(app.layout.tabs_area, col, row) {
                let rel_x = col.saturating_sub(app.layout.tabs_area.x);
                if rel_x < 16 {
                    app.active_window = ActiveWindow::Chats;
                } else if rel_x < 30 {
                    app.active_window = ActiveWindow::Diff;
                    app.refresh_git();
                } else if rel_x < 44 {
                    app.active_window = ActiveWindow::Git;
                    app.refresh_git();
                }
                return;
            }
            // Click to focus PTY pane
            if app.active_window == ActiveWindow::Chats {
                for (i, area) in app.layout.pane_areas.iter().enumerate() {
                    if inside(*area, col, row) {
                        app.current_session_mut().active_pane = i;
                        return;
                    }
                }
            }
            // Click diff stage/unstage button or file list
            if app.active_window == ActiveWindow::Diff {
                if inside(app.layout.diff_stage_btn, col, row) {
                    app.toggle_stage_diff_file();
                    return;
                }
                for (i, area) in app.layout.diff_file_areas.iter().enumerate() {
                    if inside(*area, col, row) {
                        app.active_file = i;
                        app.active_hunk = 0;
                        app.diff_scroll = 0;
                        return;
                    }
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => match app.drag_target {
            DragTarget::Sidebar => {
                app.sidebar_width = col.clamp(14, 48);
            }
            DragTarget::PaneSplit => {
                let area = app.layout.chats_area;
                let dir = app.current_session().split_dir;
                if dir == Direction::Horizontal {
                    let rel = col.saturating_sub(area.x);
                    app.pane_split_pct =
                        ((rel as u32 * 100) / area.width.max(1) as u32).clamp(20, 80) as u16;
                } else {
                    let rel = row.saturating_sub(area.y);
                    app.pane_split_pct =
                        ((rel as u32 * 100) / area.height.max(1) as u32).clamp(20, 80) as u16;
                }
            }
            DragTarget::None => {}
        },
        MouseEventKind::Up(MouseButton::Left) => {
            app.drag_target = DragTarget::None;
        }
        MouseEventKind::ScrollDown if app.active_window == ActiveWindow::Diff => {
            app.diff_scroll = app.diff_scroll.saturating_add(3);
        }
        MouseEventKind::ScrollUp if app.active_window == ActiveWindow::Diff => {
            app.diff_scroll = app.diff_scroll.saturating_sub(3);
        }
        _ => {}
    }
}

fn inside(r: Rect, col: u16, row: u16) -> bool {
    col >= r.x && col < r.x + r.width && row >= r.y && row < r.y + r.height
}

// ── UI Rendering ──────────────────────────────────────────────────────────────

fn ui(f: &mut Frame, app: &mut App) {
    // Deepest base canvas so gaps between panels show real depth
    f.render_widget(
        Block::default().style(Style::default().bg(Color::Rgb(22, 23, 26))),
        f.area(),
    );
    let root = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(f.area());

    let body = if app.sidebar_open {
        Layout::default()
            .direction(Direction::Horizontal)
            .spacing(1)
            .horizontal_margin(1)
            .constraints([Constraint::Length(app.sidebar_width), Constraint::Min(0)])
            .split(root[0])
    } else {
        Layout::default()
            .direction(Direction::Horizontal)
            .horizontal_margin(1)
            .constraints([Constraint::Length(0), Constraint::Min(0)])
            .split(root[0])
    };

    app.layout.sidebar_area = body[0];
    if app.sidebar_open {
        render_sidebar(f, body[0], app);
    }
    render_main(f, body[1], app);
    render_footer(f, root[1], app);
}

fn vt_color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

fn render_sidebar(f: &mut Frame, area: Rect, app: &App) {
    let items: Vec<ListItem> = app
        .sessions
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let (icon, color) = match s.status {
                SessionStatus::Running => ("●", Color::Rgb(106, 171, 115)),
                SessionStatus::Waiting => ("◆", Color::Rgb(207, 142, 109)),
                SessionStatus::Idle => ("○", Color::Rgb(111, 115, 122)),
            };
            let active = i == app.active_session;
            let bar = if active { "▍ " } else { "  " };
            let badge = if s.changes > 0 {
                format!(" +{}", s.changes)
            } else {
                String::new()
            };
            let bg = if active {
                Color::Rgb(46, 67, 110)
            } else {
                Color::Reset
            };
            let name_style = if active {
                Style::default()
                    .fg(Color::Rgb(223, 225, 229))
                    .bg(bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Rgb(188, 190, 196)).bg(bg)
            };
            ListItem::new(Line::from(vec![
                Span::styled(bar, Style::default().fg(Color::Rgb(53, 116, 240)).bg(bg)),
                Span::styled(format!("{icon} "), Style::default().fg(color).bg(bg)),
                Span::styled(s.name.as_str(), name_style),
                Span::styled(badge, Style::default().fg(Color::Rgb(104, 151, 187)).bg(bg)),
            ]))
        })
        .collect();

    let list = List::new(items).block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .style(Style::default().bg(Color::Rgb(35, 37, 41)))
            .border_style(Style::default().fg(Color::Rgb(50, 52, 57)))
            .title(Span::styled(
                " Projects ",
                Style::default()
                    .fg(Color::Rgb(188, 190, 196))
                    .add_modifier(Modifier::BOLD),
            )),
    );
    f.render_widget(list, area);
}

fn render_main(f: &mut Frame, area: Rect, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .spacing(1)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(area);

    app.layout.tabs_area = chunks[0];

    let tab_titles = vec!["  1: Chats  ", "  2: Diff  ", "  3: Git  "];
    let selected = match app.active_window {
        ActiveWindow::Chats => 0,
        ActiveWindow::Diff => 1,
        ActiveWindow::Git => 2,
    };
    let mode_label = match app.diff_mode {
        DiffMode::Split => "Split",
        DiffMode::Unified => "Unified",
    };
    let tabs = Tabs::new(tab_titles)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .style(Style::default().bg(Color::Rgb(35, 37, 41)))
                .border_style(Style::default().fg(Color::Rgb(50, 52, 57)))
                .title(Span::styled(
                    format!(" {} │ Diff: {} ", app.sessions[app.active_session].name, mode_label),
                    Style::default().fg(Color::Rgb(188, 190, 196)),
                )),
        )
        .select(selected)
        .highlight_style(
            Style::default()
                .fg(Color::Rgb(223, 225, 229))
                .bg(Color::Rgb(46, 67, 110))
                .add_modifier(Modifier::BOLD),
        );
    f.render_widget(tabs, chunks[0]);

    match app.active_window {
        ActiveWindow::Chats => render_chats(f, chunks[1], app),
        ActiveWindow::Diff => render_diff(f, chunks[1], app),
        ActiveWindow::Git => render_git(f, chunks[1], app),
    }
}

fn render_chats(f: &mut Frame, area: Rect, app: &mut App) {
    app.layout.chats_area = area;
    app.layout.pane_areas.clear();
    let pane_split_pct = app.pane_split_pct;
    let session = &mut app.sessions[app.active_session];
    if session.panes.is_empty() {
        return;
    }

    let areas: Vec<Rect> = if session.panes.len() == 1 {
        vec![area]
    } else {
        let primary_dir = session.split_dir;
        let secondary_dir = if primary_dir == Direction::Horizontal {
            Direction::Vertical
        } else {
            Direction::Horizontal
        };
        let split = Layout::default()
            .direction(primary_dir)
            .spacing(1)
            .constraints([
                Constraint::Percentage(pane_split_pct),
                Constraint::Percentage(100 - pane_split_pct),
            ])
            .split(area);
        if primary_dir == Direction::Horizontal {
            app.layout.pane_split_x = split[0].right();
        } else {
            app.layout.pane_split_y = split[0].bottom();
        }
        let mut out = vec![split[0]];
        let rest = session.panes.len() - 1;
        let rest_constraints: Vec<Constraint> =
            (0..rest).map(|_| Constraint::Ratio(1, rest as u32)).collect();
        let rest_areas = Layout::default()
            .direction(secondary_dir)
            .spacing(1)
            .constraints(rest_constraints)
            .split(split[1]);
        out.extend(rest_areas.iter().copied());
        out
    };

    let active_pane = session.active_pane;
    for (i, pane) in session.panes.iter_mut().enumerate() {
        let pane_area = areas[i];
        app.layout.pane_areas.push(pane_area);
        let is_active = i == active_pane;
        let border_style = if is_active {
            Style::default().fg(Color::Rgb(53, 116, 240))
        } else {
            Style::default().fg(Color::Rgb(50, 52, 57))
        };
        let pane_bg = if is_active {
            Color::Rgb(43, 45, 48)
        } else {
            Color::Rgb(30, 31, 34)
        };
        let title_style = if is_active {
            Style::default()
                .fg(Color::Rgb(223, 225, 229))
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Rgb(111, 115, 122))
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .style(Style::default().bg(pane_bg))
            .border_style(border_style)
            .title(Span::styled(format!(" {} ", pane.title), title_style));
        let inner = block.inner(pane_area);
        f.render_widget(block, pane_area);

        pane.resize(inner.height, inner.width);

        let mut cursor_pos: Option<(u16, u16)> = None;
        let lines: Vec<Line> = if let Ok(p) = pane.parser.lock() {
            let screen = p.screen();
            if is_active && !screen.hide_cursor() {
                let (cr, cc) = screen.cursor_position();
                if cr < inner.height && cc < inner.width {
                    cursor_pos = Some((inner.x + cc, inner.y + cr));
                }
            }
            (0..inner.height)
                .map(|r| {
                    let mut spans: Vec<Span> = Vec::with_capacity(inner.width as usize);
                    for c in 0..inner.width {
                        if let Some(cell) = screen.cell(r, c) {
                            let ch = cell.contents();
                            let s = if ch.is_empty() { " ".to_string() } else { ch };
                            let mut style = Style::default()
                                .fg(vt_color(cell.fgcolor()))
                                .bg(vt_color(cell.bgcolor()));
                            if cell.bold() {
                                style = style.add_modifier(Modifier::BOLD);
                            }
                            if cell.italic() {
                                style = style.add_modifier(Modifier::ITALIC);
                            }
                            if cell.underline() {
                                style = style.add_modifier(Modifier::UNDERLINED);
                            }
                            if cell.inverse() {
                                style = style.add_modifier(Modifier::REVERSED);
                            }
                            spans.push(Span::styled(s, style));
                        }
                    }
                    Line::from(spans)
                })
                .collect()
        } else {
            vec![]
        };

        f.render_widget(Paragraph::new(lines), inner);
        if let Some((cx, cy)) = cursor_pos {
            f.set_cursor_position((cx, cy));
        }
    }
}

fn render_diff(f: &mut Frame, area: Rect, app: &mut App) {
    if app.diff_files.is_empty() {
        let msg = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "  Nenhuma alteração pendente no working tree (git diff vazio).",
                Style::default().fg(Color::Green),
            )),
            Line::from(Span::styled(
                "  Altere algum arquivo no projeto e pressione [Alt+3] → [r] para atualizar.",
                Style::default().fg(Color::DarkGray),
            )),
        ])
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .style(Style::default().bg(Color::Rgb(24, 25, 28)))
                .border_style(Style::default().fg(Color::Rgb(50, 52, 57)))
                .title(" Diff (git2 real) "),
        );
        f.render_widget(msg, area);
        return;
    }

    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .spacing(1)
        .constraints([Constraint::Length(28), Constraint::Min(0)])
        .split(area);

    // File list (GitHub PR sidebar feel)
    app.layout.diff_file_areas.clear();
    let list_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(Style::default().bg(Color::Rgb(35, 37, 41)))
        .border_style(Style::default().fg(Color::Rgb(50, 52, 57)))
        .title(Span::styled(
            " Changed Files ",
            Style::default()
                .fg(Color::Rgb(188, 190, 196))
                .add_modifier(Modifier::BOLD),
        ));
    let list_inner = list_block.inner(cols[0]);
    f.render_widget(list_block, cols[0]);

    for (i, df) in app.diff_files.iter().enumerate() {
        if i as u16 >= list_inner.height {
            break;
        }
        let row_rect = Rect::new(list_inner.x, list_inner.y + i as u16, list_inner.width, 1);
        app.layout.diff_file_areas.push(row_rect);
        let style = if i == app.active_file {
            Style::default()
                .bg(Color::Rgb(33, 44, 62))
                .fg(Color::White)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let kind_color = match df.kind.as_str() {
            "A" => Color::Green,
            "D" => Color::Red,
            _ => Color::Yellow,
        };
        let line = Line::from(vec![
            Span::styled(format!(" {} ", df.kind), Style::default().fg(kind_color)),
            Span::styled(df.path.as_str(), style),
            Span::styled(format!(" +{}", df.additions), Style::default().fg(Color::Green)),
            Span::styled(format!(" -{}", df.deletions), Style::default().fg(Color::Red)),
        ]);
        f.render_widget(Paragraph::new(line).style(style), row_rect);
    }

    // Diff card (GitHub/GitLab style header + stats bar + dual gutters)
    let file = &app.diff_files[app.active_file];
    if file.hunks.is_empty() {
        return;
    }
    let hunk = &file.hunks[app.active_hunk.min(file.hunks.len() - 1)];

    let card_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(0)])
        .split(cols[1]);

    let status_badge = match hunk.status {
        HunkStatus::Pending => Span::styled(" ● Pending ", Style::default().fg(Color::Yellow)),
        HunkStatus::Accepted => Span::styled(" ✓ Accepted ", Style::default().fg(Color::Green)),
        HunkStatus::Rejected => Span::styled(" ✗ Rejected ", Style::default().fg(Color::Red)),
    };

    let stats_bar = Line::from(vec![
        Span::styled(
            format!(" {} ", file.path),
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!("+{} ", file.additions), Style::default().fg(Color::Green)),
        Span::styled(format!("-{} ", file.deletions), Style::default().fg(Color::Red)),
        Span::styled("■■■", Style::default().fg(Color::Green)),
        Span::styled("■", Style::default().fg(Color::Red)),
        Span::styled("□  │ ", Style::default().fg(Color::DarkGray)),
        Span::raw(format!(
            "Hunk {}/{} ",
            app.active_hunk + 1,
            file.hunks.len()
        )),
        status_badge,
    ]);

    let is_staged = app
        .git_status
        .iter()
        .find(|s| s.path == file.path)
        .map(|s| s.staged)
        .unwrap_or(false);
    let btn_text = if is_staged { "Unstage" } else { "+ Stage" };
    let btn_color = if is_staged {
        Color::Rgb(207, 142, 109)
    } else {
        Color::Rgb(106, 171, 115)
    };
    let btn_style = Style::default()
        .fg(btn_color)
        .add_modifier(Modifier::BOLD);

    let header_cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(14)])
        .split(card_chunks[0]);

    f.render_widget(
        Paragraph::new(stats_bar).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(Color::Rgb(74, 62, 54))),
        ),
        header_cols[0],
    );

    app.layout.diff_stage_btn = header_cols[1];
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(btn_text, btn_style)))
            .alignment(ratatui::layout::Alignment::Center)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(btn_color)),
            ),
        header_cols[1],
    );

    match app.diff_mode {
        DiffMode::Split => render_diff_split(f, card_chunks[1], hunk, app.diff_scroll),
        DiffMode::Unified => render_diff_unified(f, card_chunks[1], hunk, app.diff_scroll),
    }
}

fn pad_to_width(s: &str, width: usize) -> String {
    let len = s.chars().count();
    if len >= width {
        s.chars().take(width).collect()
    } else {
        format!("{s}{}", " ".repeat(width - len))
    }
}

fn render_diff_split(f: &mut Frame, area: Rect, hunk: &DiffHunk, scroll: u16) {
    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(Style::default().bg(Color::Rgb(24, 25, 28)))
        .border_style(Style::default().fg(Color::Rgb(57, 59, 64)))
        .title(Span::styled(
            " Split View [v] ",
            Style::default().fg(Color::Rgb(188, 190, 196)),
        ));
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let halves = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(50),
            Constraint::Length(1),
            Constraint::Percentage(50),
        ])
        .split(inner);

    let left_w = halves[0].width as usize;
    let right_w = halves[2].width as usize;
    let header_style = Style::default()
        .fg(Color::Rgb(104, 151, 187))
        .bg(Color::Rgb(37, 50, 77))
        .add_modifier(Modifier::BOLD);
    let gutter_style = Style::default().fg(Color::Rgb(92, 103, 128));
    let ctx_style = Style::default().fg(Color::Rgb(192, 202, 245));
    let del_bg = Color::Rgb(72, 41, 43);
    let add_bg = Color::Rgb(41, 68, 54);
    let empty_bg = Color::Rgb(30, 31, 34);

    let mut left = vec![Line::from(Span::styled(
        pad_to_width(&format!(" {}", hunk.header), left_w),
        header_style,
    ))];
    let mut mid = vec![Line::from(Span::styled("│", header_style))];
    let mut right = vec![Line::from(Span::styled(
        pad_to_width(" ", right_w),
        header_style,
    ))];

    let mut i = 0;
    while i < hunk.lines.len() {
        let dl = &hunk.lines[i];
        if dl.kind == ' ' {
            let lno = dl.old_no.map(|n| format!("{n:>4} ")).unwrap_or_else(|| "     ".into());
            let rno = dl.new_no.map(|n| format!("{n:>4} ")).unwrap_or_else(|| "     ".into());
            left.push(Line::from(vec![
                Span::styled(lno, gutter_style),
                Span::styled(pad_to_width(&format!("  {}", dl.text), left_w.saturating_sub(5)), ctx_style),
            ]));
            mid.push(Line::from(Span::styled("│", Style::default().fg(Color::Rgb(48, 54, 61)))));
            right.push(Line::from(vec![
                Span::styled(rno, gutter_style),
                Span::styled(pad_to_width(&format!("  {}", dl.text), right_w.saturating_sub(5)), ctx_style),
            ]));
            i += 1;
        } else {
            // Pair consecutive '-' and '+' lines side-by-side (GitHub/GitLab style)
            let mut dels = Vec::new();
            let mut adds = Vec::new();
            while i < hunk.lines.len() && hunk.lines[i].kind == '-' {
                dels.push(&hunk.lines[i]);
                i += 1;
            }
            while i < hunk.lines.len() && hunk.lines[i].kind == '+' {
                adds.push(&hunk.lines[i]);
                i += 1;
            }
            let pairs = dels.len().max(adds.len());
            for p in 0..pairs {
                if let Some(d) = dels.get(p) {
                    let lno = d.old_no.map(|n| format!("{n:>4} ")).unwrap_or_else(|| "     ".into());
                    left.push(Line::from(vec![
                        Span::styled(lno, Style::default().fg(Color::Rgb(247, 118, 142)).bg(del_bg)),
                        Span::styled(
                            pad_to_width(&format!("- {}", d.text), left_w.saturating_sub(5)),
                            Style::default().fg(Color::Rgb(255, 198, 204)).bg(del_bg),
                        ),
                    ]));
                } else {
                    left.push(Line::from(Span::styled(
                        pad_to_width("", left_w),
                        Style::default().bg(empty_bg),
                    )));
                }
                mid.push(Line::from(Span::styled("│", Style::default().fg(Color::Rgb(48, 54, 61)))));
                if let Some(a) = adds.get(p) {
                    let rno = a.new_no.map(|n| format!("{n:>4} ")).unwrap_or_else(|| "     ".into());
                    right.push(Line::from(vec![
                        Span::styled(rno, Style::default().fg(Color::Rgb(158, 206, 106)).bg(add_bg)),
                        Span::styled(
                            pad_to_width(&format!("+ {}", a.text), right_w.saturating_sub(5)),
                            Style::default().fg(Color::Rgb(186, 242, 206)).bg(add_bg),
                        ),
                    ]));
                } else {
                    right.push(Line::from(Span::styled(
                        pad_to_width("", right_w),
                        Style::default().bg(empty_bg),
                    )));
                }
            }
        }
    }

    f.render_widget(Paragraph::new(left).scroll((scroll, 0)), halves[0]);
    f.render_widget(Paragraph::new(mid).scroll((scroll, 0)), halves[1]);
    f.render_widget(Paragraph::new(right).scroll((scroll, 0)), halves[2]);
}

fn is_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "let"
            | "mut"
            | "pub"
            | "struct"
            | "enum"
            | "impl"
            | "match"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "use"
            | "mod"
            | "const"
            | "type"
            | "where"
            | "async"
            | "await"
            | "self"
            | "Self"
            | "true"
            | "false"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "function"
            | "var"
            | "class"
            | "def"
            | "import"
            | "from"
            | "export"
            | "default"
            | "new"
            | "in"
            | "as"
            | "ref"
            | "move"
            | "static"
            | "unsafe"
            | "trait"
            | "dyn"
    )
}

fn highlight_code_spans(text: &str, base_fg: Color, bg: Color) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let trimmed = text.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('#') {
        spans.push(Span::styled(
            text.to_string(),
            Style::default()
                .fg(Color::Rgb(118, 128, 140))
                .bg(bg)
                .add_modifier(Modifier::ITALIC),
        ));
        return spans;
    }

    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        // Inline // comment
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            let rest: String = chars[i..].iter().collect();
            spans.push(Span::styled(
                rest,
                Style::default()
                    .fg(Color::Rgb(118, 128, 140))
                    .bg(bg)
                    .add_modifier(Modifier::ITALIC),
            ));
            break;
        }
        // String literal
        if ch == '"' || ch == '\'' {
            let quote = ch;
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' && i + 1 < chars.len() {
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let s: String = chars[start..i].iter().collect();
            spans.push(Span::styled(
                s,
                Style::default().fg(Color::Rgb(138, 206, 134)).bg(bg),
            ));
            continue;
        }
        // Identifier / keyword
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let fg = if is_keyword(&word) {
                Color::Rgb(207, 142, 109) // warm keyword orange (IntelliJ / GitLab)
            } else if word.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
                Color::Rgb(190, 150, 235) // type purple (GitLab)
            } else if i < chars.len() && chars[i] == '(' {
                Color::Rgb(110, 178, 240) // function blue
            } else {
                base_fg
            };
            spans.push(Span::styled(word, Style::default().fg(fg).bg(bg)));
            continue;
        }
        // Number
        if ch.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_') {
                i += 1;
            }
            let num: String = chars[start..i].iter().collect();
            spans.push(Span::styled(
                num,
                Style::default().fg(Color::Rgb(104, 198, 198)).bg(bg),
            ));
            continue;
        }
        // Punctuation / whitespace
        let mut s = String::new();
        s.push(ch);
        i += 1;
        spans.push(Span::styled(s, Style::default().fg(base_fg).bg(bg)));
    }
    spans
}

fn render_diff_unified(f: &mut Frame, area: Rect, hunk: &DiffHunk, scroll: u16) {
    let total = hunk.lines.len();
    let inner_h = area.height.saturating_sub(2) as usize;
    let max_scroll = total.saturating_sub(inner_h.max(1));
    let start = (scroll as usize).min(max_scroll);
    let end = (start + inner_h).min(total);

    let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .style(Style::default().bg(Color::Rgb(24, 25, 28)))
        .border_style(Style::default().fg(Color::Rgb(70, 62, 92)))
        .title(Span::styled(
            format!(" Unified View [v] · {}-{}/{} ", start + 1, end, total),
            Style::default().fg(Color::Rgb(190, 150, 235)),
        ));
    let inner = outer.inner(area);
    f.render_widget(outer, area);

    let w = inner.width as usize;
    let mut lines = Vec::with_capacity(inner_h);

    for dl in hunk.lines.iter().skip(start).take(inner_h) {
        let line_no = if dl.kind == '-' {
            dl.old_no
        } else {
            dl.new_no.or(dl.old_no)
        }
        .map(|n| format!("{n:>4}"))
        .unwrap_or_else(|| "    ".into());
        let (fg, bg, gutter_bg, sign_fg) = match dl.kind {
            '-' => (
                Color::Rgb(255, 204, 208),
                Color::Rgb(68, 34, 38),
                Color::Rgb(54, 26, 30),
                Color::Rgb(236, 89, 102),
            ),
            '+' => (
                Color::Rgb(200, 240, 212),
                Color::Rgb(30, 62, 46),
                Color::Rgb(24, 48, 36),
                Color::Rgb(82, 184, 122),
            ),
            _ => (
                Color::Rgb(198, 202, 210),
                Color::Rgb(24, 25, 28),
                Color::Rgb(32, 33, 38),
                Color::Rgb(115, 118, 130),
            ),
        };
        let gutter = format!(" {line_no} │ ");
        let body_text = pad_to_width(
            &format!("{} {}", dl.kind, dl.text),
            w.saturating_sub(gutter.chars().count()),
        );
        let mut row_spans = vec![Span::styled(gutter, Style::default().fg(sign_fg).bg(gutter_bg))];
        row_spans.extend(highlight_code_spans(&body_text, fg, bg));
        lines.push(Line::from(row_spans));
    }

    f.render_widget(Paragraph::new(lines), inner);
}

fn render_git(f: &mut Frame, area: Rect, app: &App) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
        .split(area);

    let left_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(5)])
        .split(cols[0]);

    let status_items: Vec<ListItem> = if app.git_status.is_empty() {
        vec![ListItem::new("Working tree clean")]
    } else {
        app.git_status
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let style = if i == app.git_selected {
                    Style::default()
                        .bg(Color::Rgb(33, 44, 62))
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                };
                let staged_tag = if s.staged { "[S] " } else { "[ ] " };
                ListItem::new(Line::from(vec![
                    Span::styled(staged_tag, Style::default().fg(Color::Green)),
                    Span::styled(format!("{} ", s.badge), Style::default().fg(Color::Yellow)),
                    Span::styled(s.path.as_str(), style),
                ]))
            })
            .collect()
    };

    f.render_widget(
        List::new(status_items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .style(Style::default().bg(Color::Rgb(35, 37, 41)))
                .border_style(Style::default().fg(Color::Rgb(50, 52, 57)))
                .title(format!(
                    " Status ({}) [Space:stage/unstage | a:all | u:unstage | x:discard] ",
                    if app.git_branch.is_empty() {
                        "-"
                    } else {
                        &app.git_branch
                    }
                )),
        ),
        left_rows[0],
    );

    let commit_title = if app.editing_commit {
        " Commit (digitando — Enter envia, Esc cancela) "
    } else {
        " Commit [c: escrever mensagem] "
    };
    let commit_box = Paragraph::new(vec![
        Line::from(app.commit_input.as_str()),
        Line::from(""),
        Line::from(Span::styled(
            app.git_feedback.as_str(),
            Style::default().fg(Color::Cyan),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .style(Style::default().bg(Color::Rgb(35, 37, 41)))
            .border_style(Style::default().fg(Color::Rgb(50, 52, 57)))
            .title(commit_title),
    )
    .wrap(Wrap { trim: true });
    f.render_widget(commit_box, left_rows[1]);

    let log_items: Vec<ListItem> = if app.git_log.is_empty() {
        vec![ListItem::new("Sem commits ainda.")]
    } else {
        app.git_log
            .iter()
            .map(|c| {
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{} ", c.hash), Style::default().fg(Color::Yellow)),
                    Span::styled(c.summary.as_str(), Style::default().fg(Color::White)),
                    Span::styled(
                        format!(" ({})", c.author),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]))
            })
            .collect()
    };

    f.render_widget(
        List::new(log_items).block(
            Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .style(Style::default().bg(Color::Rgb(35, 37, 41)))
                .border_style(Style::default().fg(Color::Rgb(50, 52, 57)))
                .title(" Log "),
        ),
        cols[1],
    );
}

fn resolve_dir(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            format!("{home}/{rest}")
        } else {
            trimmed.to_string()
        }
    } else if trimmed == "~" {
        std::env::var("HOME").unwrap_or_else(|_| trimmed.to_string())
    } else {
        trimmed.to_string()
    };
    let path = std::path::Path::new(&expanded);
    if path.is_dir() {
        path.canonicalize()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or(expanded)
    } else {
        fallback.to_string()
    }
}

fn keycap_spans(pairs: &[(&str, &str)]) -> Line<'static> {
    let key_style = Style::default()
        .fg(Color::Rgb(223, 225, 229))
        .bg(Color::Rgb(57, 59, 64))
        .add_modifier(Modifier::BOLD);
    let label_style = Style::default()
        .fg(Color::Rgb(157, 160, 168))
        .bg(Color::Rgb(35, 37, 41));
    let sep_style = Style::default().bg(Color::Rgb(35, 37, 41));
    let mut spans = vec![Span::styled(" ", sep_style)];
    for (k, v) in pairs {
        spans.push(Span::styled(format!(" {k} "), key_style));
        spans.push(Span::styled(format!(" {v}  "), label_style));
    }
    Line::from(spans)
}

fn render_footer(f: &mut Frame, area: Rect, app: &App) {
    if let Some((mode, buf)) = &app.session_prompt {
        let label = match mode {
            SessionPromptMode::NewSession => " Nova sessão (caminho do projeto): ",
            SessionPromptMode::OpenDir => " Abrir projeto nesta sessão (caminho): ",
        };
        let prompt = format!("{label}{buf}█  [Enter: OK | Esc: cancelar]");
        f.render_widget(
            Paragraph::new(prompt).style(
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Rgb(250, 210, 120)),
            ),
            area,
        );
        return;
    }

    let line = match app.active_window {
        ActiveWindow::Chats => keycap_spans(&[
            ("F1-F3", "Abas"),
            ("F4", "Sidebar"),
            ("Alt+\\", "Split V"),
            ("Alt+-", "Split H"),
            ("Alt+n", "Novo"),
            ("Alt+x", "Fechar"),
            ("Alt+c", "Sessão"),
            ("Alt+q", "Sair"),
        ]),
        ActiveWindow::Diff => keycap_spans(&[
            ("F1-F3", "Abas"),
            ("Space", "Stage/Unstage"),
            ("v", "Split/Unified"),
            ("j/k", "Scroll"),
            ("n/p", "Arquivos"),
            ("a", "Accept"),
            ("x", "Reject"),
            ("r", "Refresh"),
        ]),
        ActiveWindow::Git => keycap_spans(&[
            ("F1-F3", "Abas"),
            ("j/k", "Nav"),
            ("Space", "Stage"),
            ("a", "All"),
            ("u", "Unstage"),
            ("x", "Discard"),
            ("c", "Commit"),
            ("r", "Refresh"),
        ]),
    };
    f.render_widget(
        Paragraph::new(line).style(Style::default().bg(Color::Rgb(35, 37, 41))),
        area,
    );
}
