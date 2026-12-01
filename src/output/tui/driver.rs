use super::render;
use super::state::TuiState;
use super::window::{Scroll, Sheet, paint};
use crate::core::worktree::sync_dag::{DagEvent, TaskMessage, TaskStatus};
use crate::git::cancel::CancelFlag;
use crate::output::deferred_warn::{self, LiveRegionGuard};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    Terminal, TerminalOptions, Viewport,
    backend::{Backend, ClearType, CrosstermBackend},
    layout::Size,
};
use std::io::{self, BufWriter, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A screen the inline TUI driver can run: a self-contained model that knows
/// how to lay itself out and how to fold producer events into its state.
///
/// The driver owns everything terminal-shaped — the inline region, tick
/// cadence, Ctrl-C/raw-mode interplay, and the print on exit — precisely
/// because those details are subtle and must not fork per consumer.
/// Screens stay pure state + layout. [`TuiState`] (worktree operations and
/// `daft list`) is the original implementor; the catalog table
/// (`daft repo list --columns +size`) is the second.
pub trait LiveScreen {
    /// Event type produced by this screen's collector.
    type Event;

    /// Lay the whole screen out for a terminal `width` columns wide. With
    /// `final_frame` this is what the run prints on its way out, so nothing
    /// in it may still look in progress.
    fn sheet(&self, width: u16, final_frame: bool) -> Sheet;

    /// Fold one collector event into the screen state.
    fn apply_event(&mut self, event: &Self::Event);

    /// True when the screen has reached a terminal state and the render loop
    /// should exit after one final draw.
    fn is_complete(&self) -> bool;

    /// Transition into the cancelled terminal state (Ctrl-C or external
    /// cancel signal). Must leave `is_complete()` true.
    fn mark_cancelled(&mut self);

    /// Whether the run ended via `mark_cancelled`.
    fn is_cancelled(&self) -> bool;

    /// Whether `event` still counts once the run is cancelled: the report of
    /// a step that did finish. Whatever else a producer says by then is the
    /// cancel talking, not the outcome of the rows it names.
    fn counts_after_cancel(_event: &Self::Event) -> bool {
        false
    }

    /// Advance animations. Called at the driver's tick rate with the elapsed
    /// time since the render loop started.
    fn on_tick(&mut self, render_start_elapsed: Duration);

    /// What `Esc` means on this screen (#826). Defaults to [`EscOutcome::Ignored`],
    /// so a screen that has not thought about it cannot acquire the binding by
    /// accident — which is what keeps `Esc` away from `daft sync`'s mid-flight
    /// rebases and pushes.
    fn on_escape(&mut self) -> EscOutcome {
        EscOutcome::Ignored
    }
}

/// A screen's answer to `Esc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscOutcome {
    /// `Esc` does nothing here. The default.
    Ignored,
    /// The screen dropped its decorative work and wants the loop to continue
    /// so the essential cells can still land. The driver flips the abandon
    /// signal so the producer stops too.
    Abandoned,
    /// End the run now, on the same path as Ctrl-C.
    ExitNow,
}

/// Lines the region grows by when the table outgrows it, so rows arriving
/// one at a time don't reopen it one line at a time.
const GROW_STEP: u16 = 8;

/// The part of the terminal the live table is drawn in. Never taller than the
/// terminal: ratatui scrolls the screen by the height it is asked for, not the
/// height it ends up with.
struct Region<F, B: Backend> {
    backend: F,
    terminal: Terminal<B>,
    height: u16,
    /// The terminal's size when the region was opened.
    size: Size,
}

impl<F: Fn() -> B, B: Backend> Region<F, B> {
    fn open(backend: F, screen: &impl LiveScreen) -> Result<Self, B::Error> {
        let size = backend().size()?;
        let height = screen.sheet(size.width, false).height().min(size.height);
        let terminal = Self::viewport(&backend, height)?;
        let mut region = Self {
            backend,
            terminal,
            height,
            size,
        };
        // Whatever was drawn below the cursor would show through the blanks.
        region.clear()?;
        Ok(region)
    }

    /// An inline viewport can't grow, so growing means opening another one.
    fn viewport(backend: &F, height: u16) -> Result<Terminal<B>, B::Error> {
        Terminal::with_options(
            backend(),
            TerminalOptions {
                viewport: Viewport::Inline(height),
            },
        )
    }

    /// Open the region again, `height` lines from `top`. Failing is not fatal:
    /// the region that is open stays, and shows what fits.
    fn reopen(&mut self, top: u16, height: u16, size: Size) -> Result<(), B::Error> {
        self.terminal.set_cursor_position((0, top))?;
        self.terminal = Self::viewport(&self.backend, height.min(size.height))?;
        self.clear()
    }

    /// Erase the region, and everything below it, and leave the cursor on its
    /// first line. One line at a time: tmux answers an erase that starts at
    /// the top of the screen by moving the screen into its scrollback.
    fn clear(&mut self) -> Result<(), B::Error> {
        let bottom = self.terminal.size()?.height;
        let top = self.terminal.get_frame().area().y;
        for y in (top.min(bottom.saturating_sub(1))..bottom).rev() {
            self.terminal.set_cursor_position((0, y))?;
            self.terminal
                .backend_mut()
                .clear_region(ClearType::CurrentLine)?;
        }
        Ok(())
    }

    /// Draw one frame. `may_reopen` is false while something else is reading
    /// the terminal: reopening asks it where the cursor is, and so does
    /// ratatui when the size changed.
    fn draw(
        &mut self,
        screen: &impl LiveScreen,
        scroll: &mut Scroll,
        may_reopen: bool,
    ) -> Result<(), B::Error> {
        let size = self.terminal.size()?;
        if size != self.size {
            if !may_reopen {
                return Ok(());
            }
            // Wherever the terminal moved things, it kept the cursor on its
            // line, and the cursor is parked on the region's first one.
            if let Ok(cursor) = self.terminal.get_cursor_position() {
                let _ = self.reopen(cursor.y, self.height, size);
            }
            self.size = size;
        }
        let mut sheet = screen.sheet(size.width, false);
        let wanted = sheet.height().min(size.height);
        if wanted > self.height && may_reopen {
            let top = self.terminal.get_frame().area().y;
            self.height = wanted.max(self.height + GROW_STEP).min(size.height);
            let _ = self.reopen(top, self.height, size);
        }
        let widths = std::mem::take(&mut sheet.widths);
        let height = self.terminal.get_frame().area().height;
        let lines = scroll.fit(sheet, size.width, height);
        let lines: Vec<_> = lines.iter().collect();
        // Not `Terminal::draw`: it looks at the size again, and its answer to
        // a new one is an erase that tmux moves into its scrollback. The frame
        // goes out in one write that ends with the cursor parked, so that a
        // resize never finds it elsewhere.
        self.terminal.hide_cursor()?;
        let mut frame = self.terminal.get_frame();
        let area = frame.area();
        paint(&lines, &widths, area, frame.buffer_mut());
        self.terminal.flush()?;
        self.terminal.swap_buffers();
        self.terminal.set_cursor_position(area.as_position())
    }

    /// Replace the region with the whole table, as ordinary lines.
    fn close(mut self, screen: &impl LiveScreen, out: &mut impl Write) -> anyhow::Result<()>
    where
        B::Error: Send + Sync + 'static,
    {
        let width = self.terminal.size()?.width;
        self.clear()?;
        self.terminal.show_cursor()?;
        self.terminal.backend_mut().flush()?;
        let mut printed = Vec::new();
        screen.sheet(width, true).print(width, &mut printed)?;
        out.write_all(&printed)?;
        out.flush()?;
        Ok(())
    }
}

/// The next terminal event, if one is waiting.
fn next_event() -> Option<Event> {
    if event::poll(Duration::ZERO).unwrap_or(false) {
        event::read().ok()
    } else {
        None
    }
}

/// Drives the inline TUI render loop, consuming collector events and updating
/// the ratatui terminal until the screen reports completion.
pub struct TuiRenderer<S: LiveScreen> {
    pub(crate) state: S,
    receiver: mpsc::Receiver<S::Event>,
    /// Optional cooperative-cancellation flag. When set externally OR by a
    /// Ctrl-C key event observed during the render loop, the renderer flips
    /// the signal and exits cleanly after one final draw.
    pub(crate) cancel_signal: Option<Arc<AtomicBool>>,
    /// Optional decorative-cancel flag, flipped when the screen answers
    /// [`EscOutcome::Abandoned`]. Distinct from `cancel_signal`: it stops the
    /// producer's slow decoration (the size walk) and leaves the rest running.
    pub(crate) abandon_signal: Option<Arc<AtomicBool>>,
    /// Cancelled along with the run (see [`Self::with_interrupt`]).
    interrupt: Option<Arc<CancelFlag>>,
    /// Set while something else reads the terminal's input.
    keys_paused: Arc<AtomicBool>,
    scroll: Scroll,
}

impl<S: LiveScreen> TuiRenderer<S> {
    pub fn new(state: S, receiver: mpsc::Receiver<S::Event>) -> Self {
        Self {
            state,
            receiver,
            cancel_signal: None,
            abandon_signal: None,
            interrupt: None,
            keys_paused: Arc::default(),
            scroll: Scroll::default(),
        }
    }

    /// For a caller that doesn't hold raw mode: the flag its SIGINT handler
    /// cancels, whether keys reach this run at all, and the flag that is set
    /// while a prompt or an interactive hook is the one reading them.
    pub fn with_interrupt(
        mut self,
        interrupt: Arc<CancelFlag>,
        has_keys: bool,
        keys_paused: Arc<AtomicBool>,
    ) -> Self {
        self.interrupt = Some(interrupt);
        self.scroll.keys = has_keys;
        self.keys_paused = keys_paused;
        self
    }

    /// Attach a cancel signal shared with an upstream producer (typically the
    /// streaming collector). Ctrl-C in the render loop flips this flag; the
    /// producer observes it between cluster calls and exits cooperatively.
    pub fn with_cancel_signal(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel_signal = Some(cancel);
        self
    }

    /// Attach the producer's decorative-cancel flag. Flipped when the screen
    /// answers [`EscOutcome::Abandoned`], so the slow decoration stops while
    /// the essential work the run is still waiting on carries on.
    pub fn with_abandon_signal(mut self, abandon: Arc<AtomicBool>) -> Self {
        self.abandon_signal = Some(abandon);
        self
    }

    /// Run the render loop until the screen completes.
    /// Returns the final screen state for post-render summary.
    pub fn run(self) -> anyhow::Result<S> {
        self.run_on(
            || CrosstermBackend::new(BufWriter::with_capacity(1 << 16, io::stderr())),
            next_event,
            &mut io::stderr(),
        )
    }

    /// [`run`](Self::run) on a given terminal: where to draw, what the person
    /// types, and where the printed table goes.
    fn run_on<B>(
        mut self,
        backend: impl Fn() -> B,
        mut next_event: impl FnMut() -> Option<Event>,
        out: &mut impl Write,
    ) -> anyhow::Result<S>
    where
        B: Backend,
        B::Error: Send + Sync + 'static,
    {
        let render_start = Instant::now();

        // Foreign `daft:` warnings must not reach stderr while the inline
        // region owns it (#720). Callers usually hold a raw-mode guard
        // that already defers them for the whole window; this guard makes
        // the render loop safe even without that discipline. Declared
        // before the region so it drops after the final print.
        let _defer_warnings = deferred_warn::live_region_guard();

        let mut region = Region::open(backend, &self.state)?;

        let tick_rate = Duration::from_millis(80);
        let mut last_tick = Instant::now();

        let (signal, interrupt) = (self.cancel_signal.clone(), self.interrupt.clone());
        let cancelled = || {
            let by_signal = signal.as_ref().is_some_and(|s| s.load(Ordering::Relaxed));
            by_signal || interrupt.as_ref().is_some_and(|i| i.is_cancelled())
        };

        'run: loop {
            // Honor an externally-set cancel signal (e.g. flipped by a sibling
            // thread or a SIGINT handler) before we draw, so we exit promptly
            // and the printed table shows the cancelled state.
            let stop = cancelled();
            let keys_paused = self.keys_paused.load(Ordering::SeqCst);
            if !stop {
                region.draw(&self.state, &mut self.scroll, !keys_paused)?;
            }

            // Process all pending events.
            loop {
                match self.receiver.try_recv() {
                    Ok(event) if cancelled() && !S::counts_after_cancel(&event) => {}
                    Ok(event) => {
                        self.state.apply_event(&event);
                        if self.state.is_complete() {
                            break 'run;
                        }
                    }
                    Err(mpsc::TryRecvError::Disconnected) if !cancelled() => break 'run,
                    Err(_) => break,
                }
            }
            if stop {
                self.state.mark_cancelled();
                break;
            }

            // Drain the keyboard. Non-blocking. If a Ctrl-C is observed, flip
            // the optional cancel signal so the producer exits cooperatively,
            // and mark the screen cancelled.
            // Press only. Windows and the kitty protocol also report `Release`
            // (and `Repeat` for a held key), which would hand `on_escape` two
            // events for one keypress — the two-stage Esc would collapse into
            // one and exit while the essential cells were still landing.
            // Ctrl-C is idempotent and doesn't care, but the guard is cheaper
            // to reason about applied to the whole arm.
            while !keys_paused && let Some(event) = next_event() {
                let Event::Key(key) = event else { continue };
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                let ctrl_c =
                    key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
                // Esc asks the screen what it means here; Ctrl-C never does.
                let esc = match key.code {
                    KeyCode::Esc => self.state.on_escape(),
                    _ => EscOutcome::Ignored,
                };
                if esc == EscOutcome::Abandoned
                    && let Some(sig) = &self.abandon_signal
                {
                    sig.store(true, Ordering::Relaxed);
                }
                if ctrl_c || esc == EscOutcome::ExitNow {
                    if let Some(sig) = &self.cancel_signal {
                        sig.store(true, Ordering::Relaxed);
                    }
                    // Asking the terminal where the cursor is takes raw mode
                    // for a moment, so a Ctrl-C can arrive as a key here too.
                    if let Some(interrupt) = &self.interrupt {
                        interrupt.soft_escalate_once();
                    }
                    self.state.mark_cancelled();
                    break 'run;
                }
                self.scroll.key(key.code);
            }

            // Tick spinner animation.
            if last_tick.elapsed() >= tick_rate {
                self.state.on_tick(render_start.elapsed());
                last_tick = Instant::now();
            }

            std::thread::sleep(Duration::from_millis(16));
        }

        // The last events can leave a resort for a tick that isn't coming.
        self.state.on_tick(render_start.elapsed());
        region.close(&self.state, out)?;
        Ok(self.state)
    }
}

impl LiveScreen for TuiState {
    type Event = DagEvent;

    fn sheet(&self, width: u16, final_frame: bool) -> Sheet {
        render::sheet(self, width, final_frame)
    }

    fn apply_event(&mut self, event: &DagEvent) {
        // Resolves to the inherent `TuiState::apply_event` (inherent methods
        // take precedence over trait methods in path resolution).
        Self::apply_event(self, event);
    }

    fn is_complete(&self) -> bool {
        Self::is_complete(self)
    }

    fn mark_cancelled(&mut self) {
        self.live.mark_cancelled();
        self.done = true;
    }

    fn is_cancelled(&self) -> bool {
        self.live.cancelled
    }

    fn counts_after_cancel(event: &DagEvent) -> bool {
        match event {
            DagEvent::TaskStarted { .. } => true,
            // Not every success is something done: a prune that was kept from
            // removing a worktree, by a git that died, reports one too.
            DagEvent::TaskCompleted {
                status, message, ..
            } => {
                use TaskMessage::{
                    Deferred, NoActionNeeded, SkippedDirty, SkippedRefined, SkippedUnmerged,
                };
                *status == TaskStatus::Succeeded
                    && !matches!(
                        message,
                        NoActionNeeded | Deferred | SkippedDirty | SkippedRefined | SkippedUnmerged
                    )
            }
            _ => false,
        }
    }

    fn on_tick(&mut self, render_start_elapsed: Duration) {
        self.render_start_elapsed = render_start_elapsed;
        self.tick();
    }

    /// Two-stage: the first `Esc` gives up on the decorative cells and keeps
    /// waiting for the essential ones; a second exits, because the essential
    /// work can itself be the slow part (a `git status` on a fat worktree is
    /// not interruptible mid-command) and the user needs a way out that isn't
    /// Ctrl-C.
    fn on_escape(&mut self) -> EscOutcome {
        if !self.live.esc_abandons {
            return EscOutcome::Ignored;
        }
        if self.live.has_abandoned() {
            return EscOutcome::ExitNow;
        }
        self.live
            .abandon(crate::core::worktree::info_field::FieldSet::DECORATIVE);
        EscOutcome::Abandoned
    }
}

/// RAII guard that enables crossterm raw mode now and restores cooked mode
/// on drop. Best-effort: if `enable_raw_mode` fails (e.g. stdin isn't a
/// terminal), the guard is still returned so its `Drop` is safe to run.
/// Disabling raw mode on a terminal that wasn't in raw mode is a no-op.
///
/// Raw mode is what routes Ctrl+C into the render loop as a key event
/// (ISIG off) instead of a process-wide SIGINT, and stops the terminal
/// driver echoing `^C` mid-render. Callers keep a process-global SIGINT
/// handler installed as the fallback for when raw mode fails to enable —
/// and for the moment this guard drops, when Ctrl+C is a signal again.
///
/// The guard also holds a [`deferred_warn`] live-region guard: `daft:`
/// warnings from worker threads queue for the whole raw-mode window instead
/// of staircasing through the render (#720).
pub fn enable_raw_mode_guard() -> RawModeGuard {
    let defer_warnings = deferred_warn::live_region_guard();
    let _ = crossterm::terminal::enable_raw_mode();
    RawModeGuard {
        _defer_warnings: defer_warnings,
    }
}

pub struct RawModeGuard {
    /// Struct fields drop after the `Drop::drop` body runs, so the queued
    /// warnings flush after `disable_raw_mode` — in cooked mode, below the
    /// region.
    _defer_warnings: LiveRegionGuard,
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::worktree::list::Stat;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn cancel_signal_can_be_set_externally() {
        let signal = Arc::new(AtomicBool::new(false));
        let state = TuiState::new(
            Vec::new(),
            Vec::new(),
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp"),
            Stat::Summary,
            0,
            None,
            false,
            None,
            None,
            false,
            false,
            crate::core::worktree::info_field::FieldSet::EMPTY,
        );
        let (_tx, rx) = mpsc::channel();
        let renderer = TuiRenderer::new(state, rx).with_cancel_signal(Arc::clone(&signal));

        // Renderer should be holding the signal.
        assert!(renderer.cancel_signal.is_some());

        // Flipping the external clone is observable through the renderer's
        // own clone (single source of truth).
        signal.store(true, Ordering::Relaxed);
        assert!(
            renderer
                .cancel_signal
                .as_ref()
                .unwrap()
                .load(Ordering::Relaxed)
        );
    }

    #[test]
    fn renderer_without_cancel_signal_defaults_to_none() {
        let state = TuiState::new(
            Vec::new(),
            Vec::new(),
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp"),
            Stat::Summary,
            0,
            None,
            false,
            None,
            None,
            false,
            false,
            crate::core::worktree::info_field::FieldSet::EMPTY,
        );
        let (_tx, rx) = mpsc::channel();
        let renderer = TuiRenderer::new(state, rx);
        assert!(renderer.cancel_signal.is_none());
    }

    #[test]
    fn mark_cancelled_flips_live_cancelled_and_done() {
        // Direct unit test for the post-Ctrl-C state mutation the driver's
        // Ctrl-C arm performs via `LiveScreen::mark_cancelled`. We can't
        // easily synthesize a crossterm Event in a unit test, so we exercise
        // the trait method the arm calls.
        let phases = Vec::<crate::core::worktree::sync_dag::OperationPhase>::new();
        let infos = vec![crate::core::worktree::list::WorktreeInfo::empty("a")];
        let mut state = TuiState::new(
            phases,
            infos,
            std::path::PathBuf::from("/tmp"),
            std::path::PathBuf::from("/tmp"),
            crate::core::worktree::list::Stat::Summary,
            0,
            None,
            false,
            None,
            None,
            true,
            false,
            crate::core::worktree::info_field::FieldSet::EMPTY,
        );
        assert!(!state.live.cancelled);
        assert!(!state.live.collection_complete);

        LiveScreen::mark_cancelled(&mut state);

        assert!(state.live.cancelled);
        assert!(state.live.collection_complete);
        assert!(state.done);
        assert!(LiveScreen::is_complete(&state));
        assert!(LiveScreen::is_cancelled(&state));
    }

    /// Same reason as above — a crossterm `Event` can't easily be synthesized
    /// here, so this exercises the trait method the Esc arm calls.
    #[test]
    fn escape_is_ignored_unless_the_screen_opted_in() {
        // The default that keeps Esc away from sync/prune/clone: they build
        // their `TuiState` internally and never set the flag.
        let mut state = escape_test_state();
        assert_eq!(LiveScreen::on_escape(&mut state), EscOutcome::Ignored);
        // ...and it stays inert, however many times it is pressed.
        assert_eq!(LiveScreen::on_escape(&mut state), EscOutcome::Ignored);
        assert!(!state.live.has_abandoned());
        assert!(!state.live.cancelled);
    }

    #[test]
    fn escape_abandons_first_then_exits() {
        let mut state = escape_test_state();
        state.live.esc_abandons = true;

        // First press: drop the decorations, keep the run alive so the
        // essential cells can still land.
        assert_eq!(LiveScreen::on_escape(&mut state), EscOutcome::Abandoned);
        assert!(state.live.has_abandoned());
        assert!(!LiveScreen::is_complete(&state));
        assert!(!LiveScreen::is_cancelled(&state));

        // Second press: the way out when the essential work is itself slow.
        assert_eq!(LiveScreen::on_escape(&mut state), EscOutcome::ExitNow);
    }

    fn escape_test_state() -> TuiState {
        let phases = Vec::<crate::core::worktree::sync_dag::OperationPhase>::new();
        let infos = vec![crate::core::worktree::list::WorktreeInfo::empty("a")];
        TuiState::new(
            phases,
            infos,
            std::path::PathBuf::from("/tmp"),
            std::path::PathBuf::from("/tmp"),
            crate::core::worktree::list::Stat::Summary,
            0,
            None,
            false,
            None,
            None,
            true,
            false,
            crate::core::worktree::info_field::FieldSet::EMPTY,
        )
    }

    // ── The running loop, on a terminal the tests can read ──────────────

    use crate::core::worktree::info_field::FieldSet;
    use crate::core::worktree::list::{EntryKind, WorktreeInfo};
    use crate::core::worktree::sync_dag::OperationPhase;
    use crate::output::tui::{CatalogRepoCells, CatalogTable, Column};
    use ratatui::backend::{TestBackend, WindowSize};
    use ratatui::buffer::{Buffer, Cell};
    use ratatui::layout::{Position, Size};
    use std::cell::RefCell;
    use std::convert::Infallible;
    use std::rc::Rc;

    /// A `TestBackend` that outlives the terminal drawing on it, as a real
    /// terminal does when the region is reopened.
    #[derive(Clone)]
    struct Screen(Rc<RefCell<TestBackend>>);

    impl Screen {
        fn new(width: u16, height: u16) -> Self {
            Self(Rc::new(RefCell::new(TestBackend::new(width, height))))
        }

        fn text(&self) -> Vec<String> {
            text_of(self.0.borrow().buffer())
        }

        fn scrollback(&self) -> Vec<String> {
            text_of(self.0.borrow().scrollback())
        }
    }

    fn text_of(buffer: &Buffer) -> Vec<String> {
        buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(Cell::symbol).collect::<String>())
            .map(|row| row.trim_end().to_string())
            .collect()
    }

    impl Backend for Screen {
        type Error = Infallible;

        fn draw<'a, I>(&mut self, content: I) -> Result<(), Infallible>
        where
            I: Iterator<Item = (u16, u16, &'a Cell)>,
        {
            self.0.borrow_mut().draw(content)
        }
        fn append_lines(&mut self, n: u16) -> Result<(), Infallible> {
            self.0.borrow_mut().append_lines(n)
        }
        fn hide_cursor(&mut self) -> Result<(), Infallible> {
            self.0.borrow_mut().hide_cursor()
        }
        fn show_cursor(&mut self) -> Result<(), Infallible> {
            self.0.borrow_mut().show_cursor()
        }
        fn get_cursor_position(&mut self) -> Result<Position, Infallible> {
            self.0.borrow_mut().get_cursor_position()
        }
        fn set_cursor_position<P: Into<Position>>(&mut self, at: P) -> Result<(), Infallible> {
            self.0.borrow_mut().set_cursor_position(at)
        }
        fn clear(&mut self) -> Result<(), Infallible> {
            self.0.borrow_mut().clear()
        }
        fn clear_region(&mut self, what: ClearType) -> Result<(), Infallible> {
            self.0.borrow_mut().clear_region(what)
        }
        fn size(&self) -> Result<Size, Infallible> {
            self.0.borrow().size()
        }
        fn window_size(&mut self) -> Result<WindowSize, Infallible> {
            self.0.borrow_mut().window_size()
        }
        fn flush(&mut self) -> Result<(), Infallible> {
            self.0.borrow_mut().flush()
        }
    }

    /// Run `state` on `screen`, pressing `keys` one per loop, and return what
    /// was printed on the way out, escapes removed.
    fn run_on<S: LiveScreen>(
        screen: &Screen,
        state: S,
        events: Vec<S::Event>,
        keep_open: bool,
        keys: Vec<KeyCode>,
    ) -> (S, Vec<String>) {
        let (tx, rx) = mpsc::channel();
        for event in events {
            tx.send(event).unwrap();
        }
        let _tx = keep_open.then_some(tx);
        let mut keys = keys.into_iter();
        let mut out = Vec::new();
        let state = TuiRenderer::new(state, rx)
            .run_on(
                || screen.clone(),
                || keys.next().map(|code| Event::Key(code.into())),
                &mut out,
            )
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        let lines = out
            .split_terminator("\r\n")
            .map(|line| console::strip_ansi_codes(line).into_owned())
            .collect();
        (state, lines)
    }

    fn names(count: usize) -> Vec<String> {
        (1..=count).map(|n| format!("w{n:02}")).collect()
    }

    fn table(phases: Vec<OperationPhase>, rows: usize, verbose: u8) -> TuiState {
        TuiState::new(
            phases,
            names(rows).iter().map(|n| WorktreeInfo::empty(n)).collect(),
            PathBuf::from("/tmp"),
            PathBuf::from("/tmp"),
            Stat::Summary,
            verbose,
            Some(vec![Column::Name, Column::Size]),
            true,
            None,
            None,
            false,
            false,
            FieldSet::EMPTY,
        )
    }

    /// The printed rows' names, in print order.
    fn printed_names(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .flat_map(|l| l.split_whitespace())
            .filter(|word| word.len() == 3 && word.starts_with('w'))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn every_row_is_printed_once_and_in_order_past_the_screen() {
        let screen = Screen::new(60, 10);
        let done = vec![DagEvent::WorktreeInfoCollectionDone];
        let (_, lines) = run_on(&screen, table(vec![], 41, 0), done, true, vec![]);
        assert_eq!(printed_names(&lines), names(41));
        assert_eq!(lines[42..], ["", "      <1K", "41 worktrees"]);
    }

    #[test]
    fn the_region_is_cleared_and_scrolls_nothing_but_what_was_above_it() {
        for height in [10, 60] {
            let screen = Screen::new(60, height);
            let state = table(vec![OperationPhase::Update], 41, 1);
            run_on(&screen, state, vec![DagEvent::AllDone], true, vec![]);
            assert_eq!(
                screen.scrollback(),
                Vec::<String>::new(),
                "no line scrolls off a {height}-row screen the region started at the top of"
            );
            assert!(
                screen.text().iter().all(String::is_empty),
                "live rows left on a {height}-row screen: {:?}",
                screen.text()
            );
            assert_eq!(screen.0.borrow().cursor_position(), Position::ORIGIN);
        }
    }

    #[test]
    fn the_region_grows_for_rows_that_arrive_mid_run() {
        let screen = Screen::new(60, 30);
        let region_rows = |screen: &Screen| printed_names(&screen.text()).len();
        let mut scroll = Scroll::default();
        let mut region = Region::open(|| screen.clone(), &table(vec![], 5, 0)).unwrap();
        region
            .draw(&table(vec![], 5, 0), &mut scroll, true)
            .unwrap();
        assert_eq!(region_rows(&screen), 5);
        region
            .draw(&table(vec![], 20, 0), &mut scroll, true)
            .unwrap();
        assert_eq!(region_rows(&screen), 20);
        // Past the terminal it stops growing and shows what fits.
        region
            .draw(&table(vec![], 90, 0), &mut scroll, true)
            .unwrap();
        assert_eq!(region.height, 30);
        // All but the column header, the marker and the footer's three lines.
        assert_eq!(region_rows(&screen), 25);
    }

    /// A cold forge cache: the PR rows land after the table is on screen. They
    /// must reach the print, in their section, even when the run ends before
    /// another tick sorts them in.
    #[test]
    fn rows_from_a_late_forge_refresh_are_printed_in_order() {
        use crate::core::worktree::forge_ref::ForgePrLookup;
        use crate::core::worktree::pr_rows::ForgePrRowsRefresh;

        let late = |name: &str| WorktreeInfo {
            kind: EntryKind::ForgePr,
            ..WorktreeInfo::empty(name)
        };
        let refresh = ForgePrRowsRefresh {
            lookup: ForgePrLookup::default(),
            add_rows: vec![late("w99"), late("w98")],
            drop_rows: vec![],
        };
        let events = vec![
            DagEvent::ForgePrsRefreshed(Some(refresh)),
            DagEvent::WorktreeInfoCollectionDone,
        ];
        let (_, lines) = run_on(
            &Screen::new(60, 10),
            table(vec![], 30, 0),
            events,
            true,
            vec![],
        );
        let mut expected = names(30);
        expected.extend(["w98".to_string(), "w99".to_string()]);
        assert_eq!(printed_names(&lines), expected);
    }

    #[test]
    fn every_exit_path_prints_the_whole_table() {
        let ctrl_c = {
            let screen = Screen::new(60, 10);
            let (_tx, rx) = mpsc::channel();
            let mut out = Vec::new();
            let key = event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
            let state = TuiRenderer::new(table(vec![], 41, 0), rx)
                .run_on(|| screen.clone(), || Some(Event::Key(key)), &mut out)
                .unwrap();
            assert!(state.live.cancelled);
            let text = console::strip_ansi_codes(&String::from_utf8(out).unwrap()).into_owned();
            text.lines().map(str::to_string).collect::<Vec<_>>()
        };
        assert_eq!(printed_names(&ctrl_c), names(41), "Ctrl-C");
        assert_eq!(ctrl_c.iter().filter(|l| l.contains('\u{2014}')).count(), 41);

        let mut list = table(vec![], 41, 0);
        list.live.esc_abandons = true;
        let twice = vec![KeyCode::Esc, KeyCode::Esc];
        let (_, esc) = run_on(&Screen::new(60, 10), list, vec![], true, twice);
        assert_eq!(printed_names(&esc), names(41), "Esc");

        let sync = table(vec![OperationPhase::Update], 41, 0);
        let (_, gone) = run_on(&Screen::new(60, 10), sync, vec![], false, vec![]);
        assert_eq!(printed_names(&gone), names(41), "disconnected producer");

        let signal = Arc::new(AtomicBool::new(true));
        let (_tx, rx) = mpsc::channel();
        let mut out = Vec::new();
        let screen = Screen::new(60, 10);
        TuiRenderer::new(table(vec![], 41, 0), rx)
            .with_cancel_signal(signal)
            .run_on(|| screen.clone(), || None, &mut out)
            .unwrap();
        let text = console::strip_ansi_codes(&String::from_utf8(out).unwrap()).into_owned();
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        assert_eq!(printed_names(&lines), names(41), "cancel signal");
    }

    /// Whatever state a run ends in, nothing printed may look in progress.
    #[test]
    fn nothing_printed_looks_in_progress() {
        use crate::core::worktree::sync_dag::DagHookPhase;
        use crate::output::tui::state::{
            ChildSubRow, HookSubRow, HookSubStatus, JobSubRow, JobSubStatus, PhaseStatus,
        };
        use crate::output::tui::{WorktreeStatus, render};

        let mut sync = table(vec![OperationPhase::Update], 2, 1);
        sync.phases[0].status = PhaseStatus::Active;
        sync.live.rows[0].status = WorktreeStatus::Active("updating".into());
        sync.live.rows[0].hook_sub_rows = vec![HookSubRow {
            hook_type: DagHookPhase::Lifecycle(crate::hooks::HookType::PostCreate),
            status: HookSubStatus::Running,
            manager: None,
            job_sub_rows: vec![JobSubRow {
                name: "build".into(),
                status: JobSubStatus::Running,
                children: vec![ChildSubRow {
                    name: "child".into(),
                    status: JobSubStatus::Running,
                }],
            }],
        }];
        sync.live.cfg.forge_prs_loading = true;
        sync.live.cfg.columns.as_mut().unwrap().push(Column::Pr);
        let (_, lines) = run_on(&Screen::new(80, 20), sync, vec![], false, vec![]);
        let text = lines.join("\n");
        let moving = |c: char| c == '\u{25AC}' || ('\u{2800}'..='\u{28FF}').contains(&c);
        assert!(!text.contains(moving), "{text}");
        assert!(text.contains("\u{2298} interrupted"), "{text}");
        assert!(text.contains("waiting"), "a row that never started: {text}");
        assert!(text.contains("build \u{2298}"), "{text}");
        assert!(text.contains("child \u{2298}"), "{text}");
        assert!(text.contains('\u{2014}'), "unfilled cells: {text}");

        let repo = CatalogRepoCells {
            current: false,
            removed: false,
            name: "api".into(),
            worktrees: Some(1),
            layout: None,
            branch: None,
            path: "~/api".into(),
            remote: None,
            children: vec![],
        };
        let columns = crate::core::columns::RepoColumnSelection::parse("+size")
            .unwrap()
            .columns;
        let catalog = CatalogTable::new(vec![repo], columns);
        let (_, lines) = run_on(&Screen::new(80, 20), catalog, vec![], false, vec![]);
        let text = lines.join("\n");
        assert!(text.contains("api") && !text.contains(moving), "{text}");

        // The live frame does show the spinner the print must not.
        let mut live = table(vec![OperationPhase::Update], 1, 0);
        live.live.rows[0].status = WorktreeStatus::Active("updating".into());
        let mut out = Vec::new();
        render::sheet(&live, 80, false).print(80, &mut out).unwrap();
        assert!(String::from_utf8(out).unwrap().contains(moving));
    }

    /// The total sits under its own column, after every row.
    #[test]
    fn the_size_total_keeps_its_column() {
        let mut state = table(vec![], 41, 0);
        for row in &mut state.live.rows {
            row.info.size_bytes = Some(5 * 1024 * 1024 * 1024);
        }
        let done = vec![DagEvent::WorktreeInfoCollectionDone];
        let (_, lines) = run_on(&Screen::new(60, 10), state, done, true, vec![]);
        let column = lines[0].find("Size").unwrap();
        assert_eq!(
            lines[lines.len() - 2].find("205.0G"),
            Some(column),
            "{lines:?}"
        );
    }

    /// Drive `renderer` with one key per loop, and return the screen as it
    /// was before each of them, and after the last.
    fn frames(
        renderer: TuiRenderer<TuiState>,
        screen: &Screen,
        keys: Vec<KeyCode>,
    ) -> Vec<Vec<String>> {
        let mut seen = Vec::new();
        let mut keys = keys.into_iter();
        let mut pressed = false;
        let mut done = false;
        renderer
            .run_on(
                || screen.clone(),
                || {
                    // One key, then let the loop draw.
                    if std::mem::take(&mut pressed) {
                        return None;
                    }
                    pressed = true;
                    seen.push(screen.text());
                    let key = keys.next().map(event::KeyEvent::from);
                    let end = event::KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
                    assert!(!std::mem::replace(&mut done, key.is_none()), "kept running");
                    Some(Event::Key(key.unwrap_or(end)))
                },
                &mut Vec::new(),
            )
            .unwrap();
        seen
    }

    #[test]
    fn keys_scroll_the_running_table_under_its_header() {
        let screen = Screen::new(60, 10);
        let (_tx, rx) = mpsc::channel();
        let keys = vec![KeyCode::Char('j'), KeyCode::PageDown, KeyCode::Char('G')];
        let seen = frames(TuiRenderer::new(table(vec![], 41, 0), rx), &screen, keys);
        let first = |frame: &[String]| printed_names(frame)[0].clone();
        // Header, 5 rows, marker, and the footer's three lines.
        let firsts: Vec<String> = seen.iter().map(|frame| first(frame)).collect();
        assert_eq!(firsts, ["w01", "w02", "w07", "w37"]);
        for frame in &seen {
            assert!(frame[0].starts_with("Name"), "{frame:?}");
            assert!(frame[6].contains("j/k scroll"), "{frame:?}");
            assert_eq!(frame[9], "41 worktrees");
        }
    }

    #[test]
    fn a_phased_run_follows_the_row_it_is_working_on() {
        use crate::output::tui::WorktreeStatus;

        let run = |phases: Vec<OperationPhase>| {
            let screen = Screen::new(60, 10);
            let mut state = table(phases, 41, 0);
            state.live.rows[29].status = WorktreeStatus::Active("updating".into());
            let (_tx, rx) = mpsc::channel();
            let seen = frames(TuiRenderer::new(state, rx), &screen, vec![]);
            printed_names(&seen[0])
        };
        assert!(run(vec![OperationPhase::Update]).contains(&"w30".to_string()));
        // `daft list` has no phases and stays at the top.
        assert!(!run(vec![]).contains(&"w30".to_string()));
    }

    #[test]
    fn keys_are_left_alone_while_something_else_reads_them() {
        let screen = Screen::new(60, 10);
        let (tx, rx) = mpsc::channel();
        // Ends on the second frame: one whole turn of the loop goes by first.
        let state = Tripwire {
            state: table(vec![OperationPhase::Update], 3, 0),
            drawn: std::cell::Cell::new(0),
            at: 2,
            during_draw: || tx.send(DagEvent::AllDone).unwrap(),
        };
        let paused = Arc::new(AtomicBool::new(true));
        TuiRenderer::new(state, rx)
            .with_interrupt(Arc::new(CancelFlag::new()), true, paused)
            .run_on(
                || screen.clone(),
                || panic!("read a key that belongs to a hook"),
                &mut Vec::new(),
            )
            .unwrap();
    }

    /// After a Ctrl-C the executor resolves what it will not start, and says
    /// so down the channel. Those rows never started, and must not be printed
    /// as skipped or up to date.
    #[test]
    fn an_interrupted_run_prints_the_rows_that_never_started_as_waiting() {
        use crate::core::worktree::sync_dag::{TaskMessage, TaskStatus};

        let screen = Screen::new(60, 10);
        let (tx, rx) = mpsc::channel();
        let interrupt = Arc::new(CancelFlag::new());
        let mut state = table(vec![OperationPhase::Prune], 2, 0);
        state.live.rows[0].status = crate::output::tui::WorktreeStatus::Active("pruning".into());
        // Interrupted from the loop's first look at the keyboard, the way a
        // signal lands mid-frame.
        let flag = Arc::clone(&interrupt);
        let mut out = Vec::new();
        TuiRenderer::new(state, rx)
            .with_interrupt(interrupt, true, Arc::default())
            .run_on(
                || screen.clone(),
                || {
                    flag.soft_escalate_once();
                    let _ = tx.send(DagEvent::TaskCompleted {
                        phase: OperationPhase::Prune,
                        branch_name: "w02".into(),
                        status: TaskStatus::Cancelled,
                        message: TaskMessage::Cancelled,
                    });
                    let _ = tx.send(DagEvent::AllDone);
                    None
                },
                &mut out,
            )
            .unwrap();
        let text = console::strip_ansi_codes(&String::from_utf8(out).unwrap()).into_owned();
        assert!(text.contains("interrupted"), "{text}");
        assert!(text.contains("waiting"), "{text}");
        assert!(
            !text.contains("up to date") && !text.contains("skipped"),
            "{text}"
        );
    }

    /// A screen that runs `during_draw` while its `at`-th frame is being drawn,
    /// which is between the loop's check for a cancel and its look at the
    /// channel.
    struct Tripwire<F> {
        state: TuiState,
        drawn: std::cell::Cell<usize>,
        at: usize,
        during_draw: F,
    }

    impl<F: Fn()> LiveScreen for Tripwire<F> {
        type Event = DagEvent;
        fn sheet(&self, width: u16, final_frame: bool) -> Sheet {
            // The first layout only sizes the region.
            if self.drawn.get() == self.at {
                (self.during_draw)();
            }
            self.drawn.set(self.drawn.get() + 1);
            self.state.sheet(width, final_frame)
        }
        fn apply_event(&mut self, event: &DagEvent) {
            self.state.apply_event(event);
        }
        fn is_complete(&self) -> bool {
            self.state.is_complete()
        }
        fn mark_cancelled(&mut self) {
            LiveScreen::mark_cancelled(&mut self.state);
        }
        fn is_cancelled(&self) -> bool {
            self.state.live.cancelled
        }
        fn on_tick(&mut self, elapsed: Duration) {
            LiveScreen::on_tick(&mut self.state, elapsed);
        }
    }

    /// What `sync` and `clone` had finished is an outcome as well.
    #[test]
    fn whatever_was_really_done_counts_after_a_cancel() {
        for message in [
            TaskMessage::Ok("Fast-forward".into()),
            TaskMessage::UpToDate,
            TaskMessage::Pushed,
            TaskMessage::Created,
            TaskMessage::BaseCreated,
            TaskMessage::Removed,
        ] {
            let counts = |status| {
                TuiState::counts_after_cancel(&DagEvent::TaskCompleted {
                    phase: OperationPhase::Update,
                    branch_name: "w01".into(),
                    status,
                    message: message.clone(),
                })
            };
            assert!(counts(TaskStatus::Succeeded), "{message:?}");
            assert!(!counts(TaskStatus::Cancelled), "{message:?}");
        }
    }

    /// A removal that finished as the Ctrl-C landed is reported as what it
    /// is, not as interrupted: its report may still be queued.
    #[test]
    fn an_interrupted_run_keeps_the_outcomes_that_were_already_in() {
        use crate::core::worktree::sync_dag::{TaskMessage, TaskStatus};

        let screen = Screen::new(60, 10);
        let (tx, rx) = mpsc::channel();
        let interrupt = Arc::new(CancelFlag::new());
        let mut state = table(vec![OperationPhase::Prune], 3, 0);
        for row in &mut state.live.rows[..2] {
            row.status = crate::output::tui::WorktreeStatus::Active("pruning".into());
        }
        let completed = |name: &str, status, message| DagEvent::TaskCompleted {
            phase: OperationPhase::Prune,
            branch_name: name.into(),
            status,
            message,
        };
        tx.send(completed(
            "w01",
            TaskStatus::Succeeded,
            TaskMessage::Removed,
        ))
        .unwrap();
        // What prune reports of a removal that its git's death cut short.
        let nothing_done = [
            (TaskStatus::Failed, TaskMessage::Failed("killed".into())),
            (TaskStatus::Succeeded, TaskMessage::NoActionNeeded),
            (TaskStatus::Succeeded, TaskMessage::SkippedUnmerged),
            (TaskStatus::Succeeded, TaskMessage::SkippedDirty),
            (TaskStatus::Succeeded, TaskMessage::SkippedRefined),
            (TaskStatus::Succeeded, TaskMessage::Deferred),
        ];
        for (status, message) in nothing_done {
            tx.send(completed("w02", status, message)).unwrap();
        }
        // Begun as the Ctrl-C landed: not waiting any more.
        tx.send(DagEvent::TaskStarted {
            phase: OperationPhase::Prune,
            branch_name: "w03".into(),
        })
        .unwrap();
        interrupt.soft_escalate_once();
        // The producer is gone, which would otherwise read as a run that ended.
        drop(tx);
        let mut out = Vec::new();
        let state = TuiRenderer::new(state, rx)
            .with_interrupt(interrupt, true, Arc::default())
            .run_on(|| screen.clone(), || None, &mut out)
            .unwrap();
        assert!(state.is_cancelled());
        let text = console::strip_ansi_codes(&String::from_utf8(out).unwrap()).into_owned();
        let row = |name: &str| text.lines().find(|l| l.contains(name)).unwrap().to_string();
        assert!(row("w01").contains("pruned"), "{text}");
        assert!(row("w02").contains("interrupted"), "{text}");
        assert!(row("w03").contains("interrupted"), "{text}");
    }

    /// The same when the interrupt lands mid-frame, with the executor's
    /// answer already queued by the time the loop reads the channel.
    #[test]
    fn events_sent_after_an_interrupt_are_not_applied() {
        let (tx, rx) = mpsc::channel();
        let interrupt = Arc::new(CancelFlag::new());
        let flag = Arc::clone(&interrupt);
        let screen = Screen::new(60, 10);
        let state = Tripwire {
            state: table(vec![OperationPhase::Prune], 2, 0),
            drawn: std::cell::Cell::new(0),
            at: 1,
            during_draw: || {
                flag.soft_escalate_once();
                tx.send(DagEvent::AllDone).unwrap();
            },
        };
        let mut out = Vec::new();
        TuiRenderer::new(state, rx)
            .with_interrupt(interrupt, true, Arc::default())
            .run_on(|| screen.clone(), || None, &mut out)
            .unwrap();
        let text = console::strip_ansi_codes(&String::from_utf8(out).unwrap()).into_owned();
        assert!(
            text.contains("waiting") && !text.contains("up to date"),
            "{text}"
        );
    }

    #[test]
    fn a_resize_mid_run_leaves_one_table_and_nothing_in_scrollback() {
        for (width, height) in [(60, 8), (60, 30), (40, 12), (90, 12), (60, 50)] {
            let screen = Screen::new(60, 12);
            let state = table(vec![], 41, 0);
            let mut scroll = Scroll::default();
            let mut region = Region::open(|| screen.clone(), &state).unwrap();
            region.draw(&state, &mut scroll, true).unwrap();
            screen.0.borrow_mut().resize(width, height);
            for _ in 0..2 {
                region.draw(&state, &mut scroll, true).unwrap();
            }
            let text = screen.text();
            let names = printed_names(&text);
            let headers = text.iter().filter(|l| l.starts_with("Name")).count();
            assert_eq!(headers, 1, "{width}x{height}: {text:?}");
            let shown = usize::from(height).saturating_sub(5).clamp(3, 41);
            assert_eq!(names, self::names(41)[..shown], "{width}x{height}");
            assert_eq!(
                screen.scrollback(),
                Vec::<String>::new(),
                "{width}x{height}"
            );
        }
    }

    /// What was printed doesn't depend on where the terminal says the cursor
    /// is: a resize can move it between the last frame and the print.
    #[test]
    fn the_print_ignores_where_the_cursor_is() {
        let screen = Screen::new(60, 10);
        let state = table(vec![], 41, 0);
        let mut region = Region::open(|| screen.clone(), &state).unwrap();
        region.draw(&state, &mut Scroll::default(), true).unwrap();
        screen.0.borrow_mut().set_cursor_position((30, 7)).unwrap();
        screen.0.borrow_mut().resize(50, 6);
        let mut out = Vec::new();
        region.close(&state, &mut out).unwrap();
        let text = console::strip_ansi_codes(&String::from_utf8(out).unwrap()).into_owned();
        let lines: Vec<String> = text.lines().map(str::to_string).collect();
        assert_eq!(printed_names(&lines), names(41));
        assert_eq!(screen.0.borrow().cursor_position(), Position::ORIGIN);
        assert!(screen.text().iter().all(String::is_empty));

        // Lower down the screen, the print starts where the region was drawn.
        let screen = Screen::new(60, 20);
        let state = table(vec![], 3, 0);
        screen.0.borrow_mut().set_cursor_position((0, 4)).unwrap();
        let mut region = Region::open(|| screen.clone(), &state).unwrap();
        region.draw(&state, &mut Scroll::default(), true).unwrap();
        screen.0.borrow_mut().set_cursor_position((0, 1)).unwrap();
        screen.0.borrow_mut().resize(50, 20);
        region.close(&state, &mut Vec::new()).unwrap();
        let cursor = screen.0.borrow().cursor_position();
        assert_eq!(cursor, Position::new(0, 4));
    }

    /// A resize finds the region again by the cursor, so every frame leaves
    /// it on the region's first line.
    #[test]
    fn a_frame_leaves_the_cursor_on_the_first_line_of_the_region() {
        let screen = Screen::new(60, 20);
        let state = table(vec![], 3, 0);
        screen.0.borrow_mut().set_cursor_position((0, 4)).unwrap();
        let mut region = Region::open(|| screen.clone(), &state).unwrap();
        screen.0.borrow_mut().set_cursor_position((9, 7)).unwrap();
        region.draw(&state, &mut Scroll::default(), true).unwrap();
        let cursor = screen.0.borrow().cursor_position();
        assert_eq!(cursor, Position::new(0, 4));
    }

    /// Reopening asks the terminal where the cursor is, and a hook that is
    /// reading the terminal would get the answer.
    #[test]
    fn nothing_is_reopened_while_something_else_reads_the_terminal() {
        let screen = Screen::new(60, 30);
        let opened = std::cell::Cell::new(0);
        let backend = || {
            opened.set(opened.get() + 1);
            assert!(opened.get() <= 2, "reopened while something else reads");
            screen.clone()
        };
        let mut region = Region::open(backend, &table(vec![], 5, 0)).unwrap();
        let mut scroll = Scroll::default();
        let mut draw = |rows| region.draw(&table(vec![], rows, 0), &mut scroll, false);
        draw(5).unwrap();
        draw(20).unwrap();
        // 9 lines: header, 4 rows, the marker and the footer's three.
        assert_eq!(printed_names(&screen.text()).len(), 4);

        screen.0.borrow_mut().resize(50, 30);
        let before = screen.text();
        draw(2).unwrap();
        assert_eq!(screen.text(), before);
    }
}
