//! Persistent [`TuiSession`] supporting both live Crossterm TTYs (surviving
//! `Rgr::Host.reboot!` without flickering) and headless [`TestBackend`] testing.

use std::fmt;
use std::io::{Stdout, stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    supports_keyboard_enhancement,
};
use futures_util::StreamExt;
use ratatui::Terminal;
use ratatui::backend::{CrosstermBackend, TestBackend};
use rgr_rt::{EventLoop, HostEvent, TaskId, TuiInput, shared_tokio};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use unicode_width::UnicodeWidthStr;

use crate::render::render_node;
use crate::tree::UiNode;

static KEYBOARD_ENHANCED: AtomicBool = AtomicBool::new(false);

enum TerminalBackend {
    Live(Terminal<CrosstermBackend<Stdout>>),
    Headless(Terminal<TestBackend>),
    Closed,
}

struct SessionInner {
    terminal: StdMutex<TerminalBackend>,
    event_rx: Arc<AsyncMutex<mpsc::UnboundedReceiver<TuiInput>>>,
    is_live: bool,
    restored: AtomicBool,
}

/// Sender used in headless tests to inject synthetic [`TuiInput`] events.
#[derive(Debug, Clone)]
pub struct HeadlessInput {
    tx: mpsc::UnboundedSender<TuiInput>,
}

impl HeadlessInput {
    /// Push a synthetic terminal event into the headless TUI session.
    #[must_use]
    pub fn send(&self, input: TuiInput) -> bool {
        self.tx.send(input).is_ok()
    }
}

/// Persistent TUI terminal session owned outside the TUI VM reboot loop.
///
/// Cloning [`TuiSession`] shares the same underlying terminal and input queue,
/// so rebooting the TUI mruby VM never leaves alternate screen or drops input.
#[derive(Clone)]
pub struct TuiSession {
    inner: Arc<SessionInner>,
}

impl fmt::Debug for TuiSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TuiSession")
            .field("is_live", &self.inner.is_live)
            .field("size", &self.size())
            .finish_non_exhaustive()
    }
}

impl TuiSession {
    /// Enter raw mode + alternate screen + bracketed paste on the real TTY,
    /// installing a panic hook that always restores the terminal.
    ///
    /// # Errors
    /// Returns an error string if enabling raw mode or initializing `ratatui` fails.
    pub fn enter_live() -> Result<Self, String> {
        enable_raw_mode().map_err(|e| format!("failed to enable raw mode: {e}"))?;
        let mut out = stdout();
        if let Err(e) = execute!(
            out,
            EnterAlternateScreen,
            EnableBracketedPaste,
            EnableMouseCapture
        ) {
            let _ = disable_raw_mode();
            return Err(format!("failed to enter alternate screen: {e}"));
        }

        if matches!(supports_keyboard_enhancement(), Ok(true))
            && execute!(
                out,
                PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
            )
            .is_ok()
        {
            KEYBOARD_ENHANCED.store(true, Ordering::Release);
        }

        install_panic_restore_hook();

        let backend = CrosstermBackend::new(out);
        let terminal = Terminal::new(backend).map_err(|e| {
            restore_live_terminal();
            format!("failed to initialize ratatui terminal: {e}")
        })?;

        let (tx, rx) = mpsc::unbounded_channel();
        shared_tokio().spawn(async move {
            let mut stream = EventStream::new();
            while let Some(Ok(ev)) = stream.next().await {
                if let Some(input) = convert_crossterm_event(ev)
                    && tx.send(input).is_err()
                {
                    break;
                }
            }
        });

        Ok(Self {
            inner: Arc::new(SessionInner {
                terminal: StdMutex::new(TerminalBackend::Live(terminal)),
                event_rx: Arc::new(AsyncMutex::new(rx)),
                is_live: true,
                restored: AtomicBool::new(false),
            }),
        })
    }

    /// Create an in-memory headless TUI session backed by `ratatui::backend::TestBackend`.
    ///
    /// # Panics
    /// Panics if `TestBackend` terminal creation fails (infallible in practice).
    #[must_use]
    pub fn headless(cols: u16, rows: u16) -> (Self, HeadlessInput) {
        let backend = TestBackend::new(cols, rows);
        let terminal = Terminal::new(backend).expect("create headless TestBackend terminal");
        let (tx, rx) = mpsc::unbounded_channel();

        let session = Self {
            inner: Arc::new(SessionInner {
                terminal: StdMutex::new(TerminalBackend::Headless(terminal)),
                event_rx: Arc::new(AsyncMutex::new(rx)),
                is_live: false,
                restored: AtomicBool::new(false),
            }),
        };

        (session, HeadlessInput { tx })
    }

    /// Render a declarative [`UiNode`] tree onto the active terminal.
    ///
    /// # Errors
    /// Returns an error string if the terminal is closed or drawing fails.
    ///
    /// # Panics
    /// Panics if the terminal mutex is poisoned.
    pub fn render(&self, node: &UiNode) -> Result<(), String> {
        let mut guard = self
            .inner
            .terminal
            .lock()
            .expect("tui terminal lock poisoned");
        match &mut *guard {
            TerminalBackend::Live(term) => term
                .draw(|frame| render_node(frame, frame.area(), node))
                .map(|_| ())
                .map_err(|e| format!("TUI draw error: {e}")),
            TerminalBackend::Headless(term) => term
                .draw(|frame| render_node(frame, frame.area(), node))
                .map(|_| ())
                .map_err(|e| format!("headless TUI draw error: {e}")),
            TerminalBackend::Closed => Err("TUI session is closed".to_owned()),
        }
    }

    /// Return the current terminal `(cols, rows)` dimensions.
    ///
    /// # Panics
    /// Panics if the terminal mutex is poisoned.
    #[must_use]
    pub fn size(&self) -> (u16, u16) {
        let guard = self
            .inner
            .terminal
            .lock()
            .expect("tui terminal lock poisoned");
        match &*guard {
            TerminalBackend::Live(term) => term.size().map_or((80, 24), |s| (s.width, s.height)),
            TerminalBackend::Headless(term) => term.size().map_or((0, 0), |s| (s.width, s.height)),
            TerminalBackend::Closed => (0, 0),
        }
    }

    /// Read the rendered buffer lines from a headless [`TestBackend`] session.
    ///
    /// Returns an empty `Vec` on a live or closed session.
    ///
    /// # Panics
    /// Panics if the terminal mutex is poisoned.
    #[must_use]
    pub fn headless_buffer_lines(&self) -> Vec<String> {
        let guard = self
            .inner
            .terminal
            .lock()
            .expect("tui terminal lock poisoned");
        let TerminalBackend::Headless(term) = &*guard else {
            return Vec::new();
        };
        let buf = term.backend().buffer();
        let area = buf.area;
        let mut lines = Vec::with_capacity(usize::from(area.height));
        for y in 0..area.height {
            let mut row = String::with_capacity(usize::from(area.width));
            let mut x = 0u16;
            while x < area.width {
                if let Some(cell) = buf.cell((x, y)) {
                    let sym = cell.symbol();
                    row.push_str(sym);
                    let w = u16::try_from(sym.width().max(1)).unwrap_or(1);
                    x = x.saturating_add(w);
                } else {
                    x = x.saturating_add(1);
                }
            }
            lines.push(row.trim_end().to_owned());
        }
        lines
    }

    /// Start pumping terminal input events into `event_loop` (hot-reboot safe).
    #[must_use]
    pub fn start_event_reader(&self, event_loop: &Arc<EventLoop>) -> TaskId {
        let rx_mutex = Arc::clone(&self.inner.event_rx);
        event_loop.spawn_cancellable(move |handle, mut cancel| async move {
            let tid = handle.task_id();
            let mut rx = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                guard = rx_mutex.lock() => guard,
            };

            loop {
                let maybe_ev = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    ev = rx.recv() => ev,
                };

                if let Some(input) = maybe_ev {
                    if !handle.emit(HostEvent::TuiEvent {
                        task_id: tid,
                        input,
                    }) {
                        return;
                    }
                } else {
                    handle.finish_with(HostEvent::TuiClosed { task_id: tid });
                    return;
                }
            }
        })
    }

    /// Restore the live terminal immediately (idempotent).
    ///
    /// # Panics
    /// Panics if the terminal mutex is poisoned.
    pub fn close(&self) {
        let mut guard = self
            .inner
            .terminal
            .lock()
            .expect("tui terminal lock poisoned");
        *guard = TerminalBackend::Closed;
        drop(guard);

        if self.inner.is_live && !self.inner.restored.swap(true, Ordering::AcqRel) {
            restore_live_terminal();
        }
    }
}

impl Drop for SessionInner {
    fn drop(&mut self) {
        if self.is_live && !self.restored.swap(true, Ordering::AcqRel) {
            restore_live_terminal();
        }
    }
}

fn restore_live_terminal() {
    let mut out = stdout();
    if KEYBOARD_ENHANCED.swap(false, Ordering::AcqRel) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = disable_raw_mode();
    let _ = execute!(
        out,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
}

fn install_panic_restore_hook() {
    static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
    if !HOOK_INSTALLED.swap(true, Ordering::AcqRel) {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_live_terminal();
            prev(info);
        }));
    }
}

fn convert_crossterm_event(ev: Event) -> Option<TuiInput> {
    match ev {
        Event::Key(key) if key.kind == KeyEventKind::Press => {
            let code = key_code_to_string(key.code)?;
            let mut modifiers = Vec::new();
            if key.modifiers.contains(KeyModifiers::CONTROL) {
                modifiers.push("ctrl");
            }
            if key.modifiers.contains(KeyModifiers::ALT) {
                modifiers.push("alt");
            }
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                modifiers.push("shift");
            }
            if key.modifiers.contains(KeyModifiers::SUPER) {
                modifiers.push("super");
            }
            Some(TuiInput::Key { code, modifiers })
        }
        Event::Paste(text) => Some(TuiInput::Paste(text)),
        Event::Resize(cols, rows) => Some(TuiInput::Resize { cols, rows }),
        Event::Mouse(mouse) => {
            let kind = match mouse.kind {
                MouseEventKind::ScrollUp => "scroll_up",
                MouseEventKind::ScrollDown => "scroll_down",
                MouseEventKind::Down(_) => "down",
                MouseEventKind::Up(_) => "up",
                MouseEventKind::Drag(_) => "drag",
                _ => return None,
            };
            Some(TuiInput::Mouse {
                kind: kind.to_owned(),
                col: mouse.column,
                row: mouse.row,
            })
        }
        _ => None,
    }
}

fn key_code_to_string(code: KeyCode) -> Option<String> {
    let s = match code {
        KeyCode::Char(c) => return Some(c.to_string()),
        KeyCode::Enter => "enter",
        KeyCode::Esc => "esc",
        KeyCode::Backspace => "backspace",
        KeyCode::Tab => "tab",
        KeyCode::BackTab => "backtab",
        KeyCode::Delete => "delete",
        KeyCode::Insert => "insert",
        KeyCode::Home => "home",
        KeyCode::End => "end",
        KeyCode::PageUp => "page_up",
        KeyCode::PageDown => "page_down",
        KeyCode::Up => "up",
        KeyCode::Down => "down",
        KeyCode::Left => "left",
        KeyCode::Right => "right",
        KeyCode::F(n) => return Some(format!("f{n}")),
        _ => return None,
    };
    Some(s.to_owned())
}
