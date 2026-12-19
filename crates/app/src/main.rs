mod app;
mod clipboard;
mod input;
mod terminal;

use std::collections::BTreeMap;
use std::future::pending;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::Context;
use clap::Parser;
use crossterm::event::EventStream;
use futures_util::StreamExt;
use kurode_config::{Config, LanguagesConfig};
use kurode_extension::ExtensionRegistry;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::app::{App, AppChannels};
use crate::terminal::TerminalGuard;

const FRAME_INTERVAL: Duration = Duration::from_millis(16);

static PROCESS_START: OnceLock<Instant> = OnceLock::new();

fn process_start() -> Instant {
    *PROCESS_START.get_or_init(Instant::now)
}

fn record_startup_mark() {
    if let Some(path) = std::env::var_os("KURODE_STARTUP_MARK") {
        let elapsed_ms = process_start().elapsed().as_secs_f64() * 1000.0;
        let _ = std::fs::write(path, format!("{elapsed_ms:.3}\n"));
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "kurode",
    version,
    about = "A zero-VRAM TUI IDE for the AI CLI era"
)]
struct Cli {
    /// Workspace directory or file to open (defaults to the current directory)
    #[arg(value_name = "PATH", default_value = ".")]
    path: PathBuf,
}

fn main() {
    let _ = process_start();
    // The panic hook must be installed before argument parsing, runtime setup,
    // or terminal initialization so any panic can restore the host terminal.
    terminal::install_panic_hook();
    if let Err(error) = run() {
        terminal::restore_terminal();
        eprintln!("kurode: {error:#}");
        std::process::exit(1);
    }
}

fn run() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to create Tokio runtime")?;
    runtime.block_on(run_async(cli))
}

async fn run_async(cli: Cli) -> anyhow::Result<()> {
    let (workspace_root, initial_file) = resolve_launch_path(&cli.path)?;

    let config_dir = kurode_config::config_dir();
    let mut extensions = ExtensionRegistry::new();
    let mut warnings = Vec::new();
    for (label, source) in [
        ("kurode-ext-cpp", kurode_ext_cpp::MANIFEST_SOURCE),
        ("kurode-ext-cmake", kurode_ext_cmake::MANIFEST_SOURCE),
    ] {
        if let Err(error) = extensions.register_source(source) {
            warnings.push(format!("extension {label}: {error}"));
        }
    }
    let base_languages = match extensions.languages_config() {
        Ok(languages) => languages,
        Err(error) => {
            warnings.push(format!("extensions: {error}"));
            LanguagesConfig::builtin()
        }
    };
    let (config, languages, themes, config_warnings) =
        match kurode_config::load_from_dir_with_base(&config_dir, base_languages.clone()) {
            Ok(loaded) => (
                loaded.config,
                loaded.languages,
                loaded.themes,
                loaded.warnings,
            ),
            Err(error) => {
                let warning = format!("config: {error}");
                (
                    Config::default(),
                    base_languages,
                    BTreeMap::new(),
                    vec![warning],
                )
            }
        };
    warnings.extend(config_warnings);

    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (review_tx, mut review_rx) = tokio::sync::mpsc::unbounded_channel();
    let (search_tx, mut search_rx) =
        tokio::sync::mpsc::unbounded_channel::<kurode_search::SearchEvent>();
    let (syntax_tx, mut syntax_rx) =
        tokio::sync::mpsc::unbounded_channel::<kurode_syntax::SyntaxParseResult>();
    let (lsp_tx, mut lsp_rx) = tokio::sync::mpsc::unbounded_channel::<kurode_lsp::LspEvent>();
    let (scm_tx, mut scm_rx) = tokio::sync::mpsc::unbounded_channel::<crate::app::ScmEvent>();
    let _guard = TerminalGuard::enter().context("failed to initialize terminal")?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend).context("failed to create terminal backend")?;
    let size = terminal.size().context("failed to read terminal size")?;
    let viewport = (size.width.max(1), size.height.max(1));

    let channels = AppChannels {
        events: events_tx,
        review: review_tx,
        search: search_tx,
        syntax: syntax_tx,
        lsp: lsp_tx,
        scm: scm_tx,
    };
    let mut app = App::new(
        workspace_root,
        config,
        languages,
        themes,
        config_dir,
        channels,
        viewport,
        warnings,
    )?;
    if let Some(file) = initial_file {
        app.open_file(file);
    }

    let result = run_event_loop(
        &mut terminal,
        &mut app,
        &mut events_rx,
        &mut review_rx,
        &mut search_rx,
        &mut syntax_rx,
        &mut lsp_rx,
        &mut scm_rx,
    )
    .await;
    // Drain queued terminal sequences (for example OSC 52 clipboard writes)
    // before leaving the alternate screen. `App::render` flushes them after a
    // frame; failures are ignored because we are already exiting.
    let _ = app.render(&mut terminal);
    app.shutdown_services();
    result?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
    events_rx: &mut UnboundedReceiver<kurode_term::TerminalEvent>,
    review_rx: &mut UnboundedReceiver<kurode_review::ReviewEvent>,
    search_rx: &mut UnboundedReceiver<kurode_search::SearchEvent>,
    syntax_rx: &mut UnboundedReceiver<kurode_syntax::SyntaxParseResult>,
    lsp_rx: &mut UnboundedReceiver<kurode_lsp::LspEvent>,
    scm_rx: &mut UnboundedReceiver<crate::app::ScmEvent>,
) -> anyhow::Result<()> {
    let mut events = EventStream::new();
    let mut dirty = true;
    let mut next_frame_at: Option<Instant> = None;
    let mut last_draw: Option<Instant> = None;
    let mut pending_default_terminal = true;
    let mut startup_mark_recorded = false;

    loop {
        if dirty && next_frame_at.is_none() {
            let earliest = last_draw
                .map(|last| last + FRAME_INTERVAL)
                .unwrap_or_else(Instant::now);
            next_frame_at = Some(earliest);
        }
        let frame_at = next_frame_at;
        let resize_at = app.pending_resize_at();
        let lsp_sync_at = app.pending_lsp_sync_at();
        let toast_at = app.toast_deadline();
        let activity_at = app.activity_deadline();

        tokio::select! {
            maybe_event = events.next() => {
                match maybe_event {
                    Some(Ok(event)) => {
                        if app.handle_crossterm_event(event) {
                            dirty = true;
                        }
                    }
                    Some(Err(error)) => return Err(error).context("terminal event stream failed"),
                    None => {
                        app.request_quit();
                        dirty = true;
                    }
                }
            }
            Some(event) = events_rx.recv() => {
                app.handle_terminal_event(event);
                dirty = true;
            }
            Some(event) = review_rx.recv() => {
                app.handle_review_event(event);
                dirty = true;
            }
            Some(event) = search_rx.recv() => {
                app.handle_search_event(event);
                dirty = true;
            }
            Some(event) = syntax_rx.recv() => {
                app.handle_syntax_event(event);
                dirty = true;
            }
            Some(event) = lsp_rx.recv() => {
                app.handle_lsp_event(event);
                dirty = true;
            }
            Some(event) = scm_rx.recv() => {
                app.handle_scm_event(event);
                dirty = true;
            }
            _ = wait_until(activity_at) => {
                if activity_at.is_some() {
                    app.poll_terminal_activity();
                    dirty = true;
                }
            }
            _ = wait_until(frame_at) => {
                if frame_at.is_some() {
                    app.render(terminal).context("failed to render frame")?;
                    if !startup_mark_recorded {
                        startup_mark_recorded = true;
                        record_startup_mark();
                    }
                    last_draw = Some(Instant::now());
                    next_frame_at = None;
                    dirty = false;
                    // The default shell/PTY spawn can take tens of milliseconds
                    // (especially through ConPTY on Windows). Defer it until
                    // after the first frame so the UI appears immediately.
                    if pending_default_terminal {
                        pending_default_terminal = false;
                        app.start_default_terminal();
                        dirty = true;
                    }
                }
            }
            _ = wait_until(resize_at) => {
                if resize_at.is_some() {
                    app.flush_pending_resize();
                    dirty = true;
                }
            }
            _ = wait_until(lsp_sync_at) => {
                if lsp_sync_at.is_some() {
                    app.flush_due_lsp_changes();
                }
            }
            _ = wait_until(toast_at) => {
                if toast_at.is_some() {
                    app.expire_toast();
                    dirty = true;
                }
            }
        }

        if app.should_quit() {
            break;
        }
    }
    Ok(())
}

async fn wait_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
        None => pending::<()>().await,
    }
}

fn resolve_launch_path(path: &Path) -> anyhow::Result<(PathBuf, Option<PathBuf>)> {
    let cwd = std::env::current_dir().context("failed to read current directory")?;
    let requested = if path.is_absolute() {
        path.to_path_buf()
    } else if path == Path::new(".") {
        cwd
    } else {
        cwd.join(path)
    };
    let metadata = std::fs::metadata(&requested)
        .with_context(|| format!("path does not exist: {}", requested.display()))?;
    if metadata.is_dir() {
        Ok((requested, None))
    } else {
        let parent = requested
            .parent()
            .ok_or_else(|| {
                anyhow::anyhow!("file has no parent directory: {}", requested.display())
            })?
            .to_path_buf();
        Ok((parent, Some(requested)))
    }
}
