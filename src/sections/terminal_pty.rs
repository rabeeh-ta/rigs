//! One shell: a local PTY running `ssh -tt` over the session's shared
//! ControlMaster socket, parsed by alacritty_terminal's `Term`.

use crate::ssh::Session;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Term};
use alacritty_terminal::tty::{self, Options, Shell as TtyShell};
use alacritty_terminal::vte::ansi::{CursorShape, CursorStyle};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A terminal event, tagged with the tab and spawn generation it came from.
pub type Tagged = (u64, u64, Event);

/// Forwards terminal events to the view through a channel.
///
/// The `Term` outlives reconnects, so its listener reports the tab's current
/// generation; a PTY's event loop and watcher report the one they were spawned
/// with, so late events from a replaced PTY are ignored.
#[derive(Clone)]
pub struct Listener {
    pub tab: u64,
    pub current: Arc<AtomicU64>,
    pub fixed: Option<u64>,
    pub tx: async_channel::Sender<Tagged>,
}

impl Listener {
    fn pinned(&self) -> Listener {
        Listener { fixed: Some(self.current.load(Ordering::Relaxed)), ..self.clone() }
    }
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let generation = self.fixed.unwrap_or_else(|| self.current.load(Ordering::Relaxed));
        let _ = self.tx.try_send((self.tab, generation, event));
    }
}

pub type SharedTerm = Arc<FairMutex<Term<Listener>>>;

/// Rows and columns for `Term::new` / `Term::resize`.
#[derive(Clone, Copy)]
pub struct GridSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

pub fn config(scrollback: usize) -> Config {
    Config {
        scrolling_history: scrollback.clamp(100, 200_000),
        default_cursor_style: CursorStyle { shape: CursorShape::Beam, blinking: true },
        ..Config::default()
    }
}

pub fn new_term(listener: Listener, cols: u16, rows: u16, scrollback: usize) -> SharedTerm {
    let size = GridSize { cols: cols.max(2) as usize, rows: rows.max(1) as usize };
    Arc::new(FairMutex::new(Term::new(config(scrollback), &size, listener)))
}

pub fn window_size(cols: u16, rows: u16, cell_w: f32, cell_h: f32) -> WindowSize {
    WindowSize { num_cols: cols.max(2), num_lines: rows.max(1), cell_width: cell_w.max(1.) as u16, cell_height: cell_h.max(1.) as u16 }
}

/// A live PTY. Dropping it shuts the event loop down, which hangs up `ssh`.
pub struct Pty {
    tx: EventLoopSender,
}

impl Pty {
    /// Starts `ssh -tt` on the shared connection, writing into `term`.
    pub fn spawn(session: &Session, term: SharedTerm, listener: Listener, size: WindowSize) -> anyhow::Result<Pty> {
        let mut args = vec!["-tt".to_owned()];
        args.extend(session.client_args());
        let mut env = HashMap::new();
        env.insert("TERM".to_owned(), "xterm-256color".to_owned());
        env.insert("COLORTERM".to_owned(), "truecolor".to_owned());
        // ssh forwards LANG/LC_* (SendEnv); apps opened from Finder have none.
        if std::env::var("LANG").map(|l| l.is_empty()).unwrap_or(true) {
            env.insert("LANG".to_owned(), "en_US.UTF-8".to_owned());
        }
        let options = Options { shell: Some(TtyShell::new("ssh".to_owned(), args)), working_directory: dirs::home_dir(), drain_on_exit: true, env };
        let listener = listener.pinned();
        let pty = tty::new(&options, size, listener.tab)?;
        let event_loop = EventLoop::new(term, listener.clone(), pty, true, false)?;
        let tx = event_loop.channel();
        let handle = event_loop.spawn();
        // The loop can end on a read error without sending Exit; report it either way.
        std::thread::Builder::new()
            .name("rigs-pty-watch".into())
            .spawn(move || {
                let _ = handle.join();
                listener.send_event(Event::Exit);
            })
            .ok();
        Ok(Pty { tx })
    }

    pub fn write(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let bytes = bytes.into();
        if !bytes.is_empty() {
            let _ = self.tx.send(Msg::Input(bytes));
        }
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Shutdown);
    }
}

impl Pty {
    /// The loop's input channel, for resizing from the paint pass.
    pub fn sender(&self) -> EventLoopSender {
        self.tx.clone()
    }
}
