//! Ratatui + Crossterm TUI entry point, terminal lifecycle guard, panic hook,
//! `$EDITOR` suspend/resume orchestration, and detached native opener.

pub mod app;
pub mod editor;
pub mod help;
pub mod markdown;
pub mod sound;
pub mod state;
pub mod theme;
pub mod views;

use std::fs;
use std::io::{self, Stdout, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Once;
use std::time::Duration;

use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyEventKind,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tempfile::Builder as TempFileBuilder;

use crate::error::Result;
use crate::kb::vault::OpenTarget;
pub use app::{App, ExternalEditorRequest};

static PANIC_HOOK_ONCE: Once = Once::new();

/// Launch the interactive Two-Plane TUI on the notebook & KB vault at `home`.
pub fn run_tui(home: PathBuf, actor: Option<String>) -> Result<()> {
    // Open & validate notebook + vault before entering raw mode / alternate screen.
    let mut app = App::open(home, actor)?;
    app.enable_live_sound();

    install_panic_hook();

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(err) = execute!(stdout, EnterAlternateScreen, EnableMouseCapture) {
        let _ = disable_raw_mode();
        return Err(err.into());
    }

    let _guard = TerminalSessionGuard;

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let loop_res = run_event_loop(&mut terminal, &mut app);
    let _ = terminal.show_cursor();
    loop_res
}

fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    app: &mut App,
) -> Result<()> {
    while !app.should_quit() {
        terminal.draw(|frame| app.render(frame))?;

        if event::poll(Duration::from_millis(80))? {
            dispatch_crossterm_event(app, event::read()?);

            // Coalesce burst input events (fast scrolling / paste) before redrawing,
            // pausing immediately if an external editor or open request is queued.
            while !app.should_quit()
                && !app.has_pending_side_effect()
                && event::poll(Duration::ZERO)?
            {
                dispatch_crossterm_event(app, event::read()?);
            }
        }

        app.tick();

        if let Some(req) = app.take_pending_editor() {
            let content_after = suspend_and_run_editor(terminal, &req);
            app.finish_external_editor(req, content_after);
        }

        if let Some(target) = app.take_pending_open() {
            spawn_open_detached(&target);
        }
    }
    Ok(())
}

fn dispatch_crossterm_event(app: &mut App, ev: Event) {
    match ev {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            app.handle_key(key);
        }
        Event::Mouse(mouse) => {
            app.handle_mouse(mouse);
        }
        Event::Resize(_, _) => {}
        _ => {}
    }
}

fn install_panic_hook() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal_best_effort();
            prev(info);
        }));
    });
}

fn restore_terminal_best_effort() {
    let _ = disable_raw_mode();
    let mut out = io::stdout();
    let _ = execute!(out, LeaveAlternateScreen, DisableMouseCapture);
    let _ = out.flush();
}

struct TerminalSessionGuard;

impl Drop for TerminalSessionGuard {
    fn drop(&mut self) {
        restore_terminal_best_effort();
    }
}

fn suspend_and_run_editor(
    terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    req: &ExternalEditorRequest,
) -> Option<String> {
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    );
    let _ = terminal.show_cursor();
    let _ = terminal.backend_mut().flush();

    let result = match req {
        ExternalEditorRequest::TaskDescription {
            initial_content, ..
        } => edit_via_tempfile(initial_content),
        ExternalEditorRequest::KbMarkdown { abs_path, .. } => edit_file_in_place(abs_path),
    };

    let _ = enable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture
    );
    let _ = terminal.hide_cursor();
    let _ = terminal.clear();

    result
}

fn resolve_editor_command() -> (String, Vec<String>) {
    let raw = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });
    parse_editor_spec(raw.as_deref().unwrap_or("vi"))
}

fn parse_editor_spec(spec: &str) -> (String, Vec<String>) {
    let mut parts = spec.split_whitespace();
    let prog = parts
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("vi")
        .to_string();
    let args = parts.map(str::to_string).collect();
    (prog, args)
}

fn run_editor_on_path(path: &Path) -> bool {
    let (prog, args) = resolve_editor_command();
    Command::new(&prog)
        .args(&args)
        .arg(path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .is_ok_and(|st| st.success())
}

fn edit_via_tempfile(initial_content: &str) -> Option<String> {
    let mut tmp = TempFileBuilder::new()
        .prefix("bn-edit-")
        .suffix(".md")
        .tempfile()
        .ok()?;
    tmp.write_all(initial_content.as_bytes()).ok()?;
    tmp.flush().ok()?;
    let path = tmp.path().to_path_buf();
    if !run_editor_on_path(&path) {
        return None;
    }
    fs::read_to_string(&path).ok()
}

fn edit_file_in_place(abs_path: &Path) -> Option<String> {
    if let Some(parent) = abs_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if !run_editor_on_path(abs_path) {
        return None;
    }
    fs::read_to_string(abs_path).ok()
}

fn spawn_open_detached(target: &OpenTarget) {
    let arg_str: String = match target {
        OpenTarget::File(p) | OpenTarget::Markdown(p) => {
            let s = p.to_string_lossy().into_owned();
            if s.is_empty() || s.starts_with('-') {
                return;
            }
            s
        }
        OpenTarget::Url(u) => {
            let trimmed = u.trim();
            let low = trimmed.to_ascii_lowercase();
            if (!low.starts_with("http://") && !low.starts_with("https://"))
                || trimmed.starts_with('-')
            {
                return;
            }
            trimmed.to_string()
        }
    };

    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("open")
            .arg(&arg_str)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }

    #[cfg(target_os = "windows")]
    {
        if !arg_str.contains(['&', '|', '<', '>', '%', '^', '\n', '\r']) {
            let _ = Command::new("rundll32")
                .args(["url.dll,FileProtocolHandler", &arg_str])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = Command::new("xdg-open")
            .arg(&arg_str)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_editor_command_with_flags_and_empty_fallback() {
        let (p1, a1) = parse_editor_spec("nvim -u NONE");
        assert_eq!(p1, "nvim");
        assert_eq!(a1, vec!["-u", "NONE"]);

        let (p2, a2) = parse_editor_spec("   ");
        assert_eq!(p2, "vi");
        assert!(a2.is_empty());

        let (p3, a3) = parse_editor_spec("code --wait");
        assert_eq!(p3, "code");
        assert_eq!(a3, vec!["--wait"]);
    }
}
