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
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind,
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
pub use app::{App, ExternalEditorRequest, ExternalEditorResult};

static PANIC_HOOK_ONCE: Once = Once::new();

/// Launch the interactive Two-Plane TUI on the notebook & KB vault at `home`.
pub fn run_tui(home: PathBuf, actor: Option<String>) -> Result<()> {
    // Open & validate notebook + vault before entering raw mode / alternate screen.
    let mut app = App::open(home, actor)?;
    app.enable_live_sound();

    install_panic_hook();

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(err) = execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    ) {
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
            let outcome = suspend_and_run_editor(terminal, &req);
            app.finish_external_editor(req, outcome);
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
        Event::Paste(text) => {
            app.handle_paste(&text);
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
    let _ = execute!(
        out,
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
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
) -> ExternalEditorResult {
    let _ = disable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        DisableBracketedPaste
    );
    let _ = terminal.show_cursor();
    let _ = terminal.backend_mut().flush();

    let result = match req {
        ExternalEditorRequest::TaskDescription {
            initial_content, ..
        } => edit_via_kept_tempfile(initial_content),
        ExternalEditorRequest::KbMarkdown { original_raw, .. } => {
            edit_via_kept_tempfile(original_raw)
        }
    };

    let _ = enable_raw_mode();
    let _ = execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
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

/// Quote-aware command splitter for `$VISUAL` / `$EDITOR` (supports single quotes,
/// double quotes, and backslash escapes, e.g. `"/Applications/My Editor/bin/ed" --wait`).
fn parse_editor_spec(spec: &str) -> (String, Vec<String>) {
    let mut tokens: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = spec.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                cur.push(ch);
            }
        } else if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            cur.push(chars.next().unwrap());
                        } else {
                            cur.push('\\');
                        }
                    } else {
                        cur.push('\\');
                    }
                }
                _ => cur.push(ch),
            }
        } else {
            match ch {
                c if c.is_whitespace() => {
                    if in_token {
                        tokens.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                '\'' => {
                    in_single = true;
                    in_token = true;
                }
                '"' => {
                    in_double = true;
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                _ => {
                    in_token = true;
                    cur.push(ch);
                }
            }
        }
    }
    if in_token {
        tokens.push(cur);
    }

    let mut iter = tokens.into_iter();
    let prog = iter
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "vi".to_string());
    let args = iter.collect();
    (prog, args)
}

fn run_editor_on_path(path: &Path) -> std::result::Result<bool, String> {
    let (prog, args) = resolve_editor_command();
    Command::new(&prog)
        .args(&args)
        .arg(path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .map(|st| st.success())
        .map_err(|e| format!("Could not launch editor `{prog}`: {e}"))
}

fn edit_via_kept_tempfile(initial_content: &str) -> ExternalEditorResult {
    let mut tmp = match TempFileBuilder::new()
        .prefix("bn-edit-")
        .suffix(".md")
        .tempfile()
    {
        Ok(t) => t,
        Err(e) => return ExternalEditorResult::Failed(format!("Could not create temp file: {e}")),
    };
    if let Err(e) = tmp.write_all(initial_content.as_bytes()).and_then(|()| tmp.flush()) {
        return ExternalEditorResult::Failed(format!("Could not write temp file: {e}"));
    }
    let (file, path) = match tmp.keep() {
        Ok(pair) => pair,
        Err(e) => return ExternalEditorResult::Failed(format!("Could not keep temp file: {e}")),
    };
    // Close handle before spawning external editor so editors using atomic rename succeed cleanly.
    drop(file);

    match run_editor_on_path(&path) {
        Ok(true) => match fs::read_to_string(&path) {
            Ok(content) => ExternalEditorResult::Edited {
                content,
                temp_path: Some(path),
            },
            Err(e) => ExternalEditorResult::Failed(format!(
                "Could not read edited draft at {}: {e}",
                path.display()
            )),
        },
        Ok(false) => {
            let _ = fs::remove_file(&path);
            ExternalEditorResult::Cancelled
        }
        Err(msg) => {
            let _ = fs::remove_file(&path);
            ExternalEditorResult::Failed(msg)
        }
    }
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
    fn parses_editor_command_with_flags_quotes_and_empty_fallback() {
        let (p1, a1) = parse_editor_spec("nvim -u NONE");
        assert_eq!(p1, "nvim");
        assert_eq!(a1, vec!["-u", "NONE"]);

        let (p2, a2) = parse_editor_spec("   ");
        assert_eq!(p2, "vi");
        assert!(a2.is_empty());

        let (p3, a3) = parse_editor_spec("code --wait");
        assert_eq!(p3, "code");
        assert_eq!(a3, vec!["--wait"]);

        let (p4, a4) = parse_editor_spec(
            "\"/Applications/Sublime Text.app/Contents/SharedSupport/bin/subl\" -w --arg='hello world'",
        );
        assert_eq!(
            p4,
            "/Applications/Sublime Text.app/Contents/SharedSupport/bin/subl"
        );
        assert_eq!(a4, vec!["-w", "--arg=hello world"]);

        let (p5, a5) = parse_editor_spec("/usr/local/bin/my\\ editor -f");
        assert_eq!(p5, "/usr/local/bin/my editor");
        assert_eq!(a5, vec!["-f"]);
    }
}
