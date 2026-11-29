//! Terminal state management.
//!
//! This module provides [`TerminalState`], a thread-safe wrapper around alacritty's
//! [`Term`] structure. It manages the terminal
//! emulator state, including the character grid, cursor position, and VTE parser.
//!
//! # Architecture
//!
//! `TerminalState` wraps the alacritty terminal in `Arc<Mutex<>>` to allow safe
//! concurrent access from:
//!
//! - The async reader task (writing bytes to the terminal)
//! - The render thread (reading the grid for display)
//! - The main thread (handling resize events)
//!
//! # VTE Parsing
//!
//! The terminal uses alacritty's VTE parser to process byte streams. When bytes
//! arrive from the PTY, they are fed through the parser via [`process_bytes`],
//! which calls handler methods on the `Term` to update the grid:
//!
//! ```text
//! PTY bytes → VTE Parser → Term handlers → Grid updates
//!                          ├─ print()     (regular characters)
//!                          ├─ execute()   (control chars: BEL, BS, etc.)
//!                          ├─ esc_dispatch()  (escape sequences)
//!                          └─ csi_dispatch()  (CSI sequences: colors, cursor, etc.)
//! ```
//!
//! # Example
//!
//! ```
//! use std::sync::mpsc::channel;
//! use gpui_terminal::event::GpuiEventProxy;
//! use gpui_terminal::terminal::TerminalState;
//!
//! let (tx, rx) = channel();
//! let event_proxy = GpuiEventProxy::new(tx);
//! let mut terminal = TerminalState::new(80, 24, event_proxy);
//!
//! // Process some output (e.g., colored text)
//! terminal.process_bytes(b"\x1b[31mRed text\x1b[0m");
//! ```
//!
//! [`process_bytes`]: TerminalState::process_bytes

use crate::event::GpuiEventProxy;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use parking_lot::Mutex;
use std::sync::Arc;

/// Simple dimensions implementation for terminal initialization.
struct TermDimensions {
    columns: usize,
    screen_lines: usize,
}

impl TermDimensions {
    fn new(columns: usize, screen_lines: usize) -> Self {
        Self {
            columns,
            screen_lines,
        }
    }
}

impl Dimensions for TermDimensions {
    fn total_lines(&self) -> usize {
        // For initial setup, total lines equals screen lines
        // The scrollback buffer will be managed by the Term itself
        self.screen_lines
    }

    fn screen_lines(&self) -> usize {
        self.screen_lines
    }

    fn columns(&self) -> usize {
        self.columns
    }

    fn last_column(&self) -> alacritty_terminal::index::Column {
        alacritty_terminal::index::Column(self.columns.saturating_sub(1))
    }
}

/// Thread-safe terminal state wrapper.
///
/// This struct wraps alacritty's [`Term`] in an
/// `Arc<parking_lot::Mutex<>>` to allow safe concurrent access from multiple threads.
/// It also manages the VTE parser for processing incoming bytes from the PTY.
///
/// # Thread Safety
///
/// The terminal state can be safely shared across threads:
///
/// - Use [`term_arc`](Self::term_arc) to get a cloned `Arc` for sharing
/// - Use [`with_term`](Self::with_term) for read access to the grid
/// - Use [`with_term_mut`](Self::with_term_mut) for write access
///
/// The mutex is held only for the duration of the closure, minimizing contention.
///
/// # Grid Access
///
/// The terminal grid is accessed through the `Term` structure:
///
/// ```ignore
/// terminal_state.with_term(|term| {
///     let grid = term.grid();
///     let cursor = grid.cursor.point;
///     let cell = &grid[cursor];
///     // Read cell content, colors, flags, etc.
/// });
/// ```
///
/// # Performance Notes
///
/// - `parking_lot::Mutex` is used for faster locking than `std::sync::Mutex`
/// - Lock contention is minimized by keeping critical sections short
/// - The VTE parser state is kept outside the mutex (only accessed from one thread)
pub struct TerminalState {
    /// The underlying alacritty terminal emulator.
    term: Arc<Mutex<Term<GpuiEventProxy>>>,

    /// VTE parser for converting byte streams into terminal actions.
    parser: Processor,

    options: Config,

    /// Number of columns in the terminal.
    cols: usize,

    /// Number of rows (lines) in the terminal.
    rows: usize,
}

impl TerminalState {
    /// Create a new terminal state with the given dimensions.
    ///
    /// # Arguments
    ///
    /// * `cols` - The number of columns (character width) of the terminal
    /// * `rows` - The number of rows (lines) of the terminal
    /// * `event_proxy` - The event proxy for forwarding terminal events to GPUI
    ///
    /// # Returns
    ///
    /// A new `TerminalState` instance.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::sync::mpsc::channel;
    /// use gpui_terminal::event::GpuiEventProxy;
    /// use gpui_terminal::terminal::TerminalState;
    ///
    /// let (tx, rx) = channel();
    /// let event_proxy = GpuiEventProxy::new(tx);
    /// let terminal = TerminalState::new(80, 24, event_proxy);
    /// ```
    pub fn new(cols: usize, rows: usize, event_proxy: GpuiEventProxy) -> Self {
        Self::new_with_scrollback(cols, rows, 10_000, event_proxy)
    }

    /// Construct a terminal with a bounded history budget.
    pub fn new_with_scrollback(
        cols: usize,
        rows: usize,
        scrollback: usize,
        event_proxy: GpuiEventProxy,
    ) -> Self {
        // Create a default configuration
        // The Config struct controls various terminal behaviors like scrolling history
        let config = Config {
            scrolling_history: scrollback.min(100_000),
            ..Config::default()
        };

        // Create dimensions for terminal initialization
        let dimensions = TermDimensions::new(cols, rows);

        // Create the terminal with the given configuration and dimensions
        let term = Term::new(config.clone(), &dimensions, event_proxy);

        // Create the VTE parser for processing incoming bytes
        let parser = Processor::new();

        Self {
            term: Arc::new(Mutex::new(term)),
            parser,
            options: config,
            cols,
            rows,
        }
    }

    /// Update history and the default cursor without replacing the terminal or its parser.
    /// Application-selected cursor styles remain in effect until the application resets them.
    pub fn update_preferences(
        &mut self,
        scrollback: usize,
        cursor: alacritty_terminal::vte::ansi::CursorStyle,
    ) {
        self.options.scrolling_history = scrollback.min(100_000);
        self.options.default_cursor_style = cursor;
        self.term.lock().set_options(self.options.clone());
    }

    /// Process incoming bytes from the PTY.
    ///
    /// This method feeds the bytes through the VTE parser, which will call
    /// the appropriate handler methods on the terminal to update its state.
    ///
    /// # Arguments
    ///
    /// * `bytes` - The bytes received from the PTY
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::sync::mpsc::channel;
    /// # use gpui_terminal::event::GpuiEventProxy;
    /// # use gpui_terminal::terminal::TerminalState;
    /// # let (tx, rx) = channel();
    /// # let event_proxy = GpuiEventProxy::new(tx);
    /// # let mut terminal = TerminalState::new(80, 24, event_proxy);
    /// // Process some output from the PTY
    /// terminal.process_bytes(b"Hello, world!\r\n");
    /// ```
    pub fn process_bytes(&mut self, bytes: &[u8]) {
        let mut term = self.term.lock();
        // The parser.advance method calls handler methods on the Term
        // The Term implements the Handler trait from the VTE crate
        self.parser.advance(&mut *term, bytes);
    }

    /// Return the highlighted text when a mouse selection finishes with automatic copy enabled.
    pub(crate) fn completed_selection_text(&self, copy_on_select: bool) -> Option<String> {
        if !copy_on_select {
            return None;
        }
        self.with_term(|term| term.selection_to_string())
            .filter(|text| !text.is_empty())
    }

    /// Resize the terminal to new dimensions.
    ///
    /// This method updates the terminal's internal grid to match the new size.
    /// It should be called when the terminal view is resized.
    ///
    /// # Arguments
    ///
    /// * `cols` - The new number of columns
    /// * `rows` - The new number of rows
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::sync::mpsc::channel;
    /// # use gpui_terminal::event::GpuiEventProxy;
    /// # use gpui_terminal::terminal::TerminalState;
    /// # let (tx, rx) = channel();
    /// # let event_proxy = GpuiEventProxy::new(tx);
    /// # let mut terminal = TerminalState::new(80, 24, event_proxy);
    /// // Resize to 120x30
    /// terminal.resize(120, 30);
    /// ```
    pub fn resize(&mut self, cols: usize, rows: usize) {
        self.cols = cols;
        self.rows = rows;

        let mut term = self.term.lock();

        // Create dimensions for the resize
        let dimensions = TermDimensions::new(cols, rows);

        // Resize the terminal
        term.resize(dimensions);
    }

    /// Get the current terminal mode.
    ///
    /// The terminal mode affects how certain key sequences are interpreted,
    /// particularly arrow keys in application cursor mode.
    ///
    /// # Returns
    ///
    /// The current `TermMode` flags.
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::sync::mpsc::channel;
    /// # use gpui_terminal::event::GpuiEventProxy;
    /// # use gpui_terminal::terminal::TerminalState;
    /// # let (tx, rx) = channel();
    /// # let event_proxy = GpuiEventProxy::new(tx);
    /// # let terminal = TerminalState::new(80, 24, event_proxy);
    /// use alacritty_terminal::term::TermMode;
    ///
    /// let mode = terminal.mode();
    /// if mode.contains(TermMode::APP_CURSOR) {
    ///     println!("Application cursor mode is enabled");
    /// }
    /// ```
    pub fn mode(&self) -> TermMode {
        let term = self.term.lock();
        *term.mode()
    }

    /// Execute a function with read access to the terminal.
    ///
    /// This method provides safe read access to the underlying `Term` structure.
    /// The terminal is locked for the duration of the function call.
    ///
    /// # Arguments
    ///
    /// * `f` - A function that takes a reference to the `Term` and returns a value
    ///
    /// # Returns
    ///
    /// The value returned by the function `f`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::sync::mpsc::channel;
    /// # use gpui_terminal::event::GpuiEventProxy;
    /// # use gpui_terminal::terminal::TerminalState;
    /// # let (tx, rx) = channel();
    /// # let event_proxy = GpuiEventProxy::new(tx);
    /// # let terminal = TerminalState::new(80, 24, event_proxy);
    /// let cursor_pos = terminal.with_term(|term| {
    ///     term.grid().cursor.point
    /// });
    /// ```
    pub fn with_term<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&Term<GpuiEventProxy>) -> R,
    {
        let term = self.term.lock();
        f(&term)
    }

    /// Execute a function with mutable access to the terminal.
    ///
    /// This method provides safe write access to the underlying `Term` structure.
    /// The terminal is locked for the duration of the function call.
    ///
    /// # Arguments
    ///
    /// * `f` - A function that takes a mutable reference to the `Term` and returns a value
    ///
    /// # Returns
    ///
    /// The value returned by the function `f`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use std::sync::mpsc::channel;
    /// # use gpui_terminal::event::GpuiEventProxy;
    /// # use gpui_terminal::terminal::TerminalState;
    /// # let (tx, rx) = channel();
    /// # let event_proxy = GpuiEventProxy::new(tx);
    /// # let terminal = TerminalState::new(80, 24, event_proxy);
    /// terminal.with_term_mut(|term| {
    ///     // Perform some mutation on the term
    ///     term.scroll_display(alacritty_terminal::grid::Scroll::Delta(5));
    /// });
    /// ```
    pub fn with_term_mut<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Term<GpuiEventProxy>) -> R,
    {
        let mut term = self.term.lock();
        f(&mut term)
    }

    /// Get the number of columns in the terminal.
    ///
    /// # Returns
    ///
    /// The current number of columns.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Get the number of rows in the terminal.
    ///
    /// # Returns
    ///
    /// The current number of rows.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Get a cloned reference to the underlying terminal Arc.
    ///
    /// This allows sharing the terminal state across multiple threads or components.
    ///
    /// # Returns
    ///
    /// A cloned `Arc<Mutex<Term<GpuiEventProxy>>>`.
    pub fn term_arc(&self) -> Arc<Mutex<Term<GpuiEventProxy>>> {
        Arc::clone(&self.term)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    #[test]
    fn test_terminal_creation() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let terminal = TerminalState::new(80, 24, event_proxy);

        assert_eq!(terminal.cols(), 80);
        assert_eq!(terminal.rows(), 24);
    }

    #[test]
    fn test_process_bytes() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let mut terminal = TerminalState::new(80, 24, event_proxy);

        // Process some text
        terminal.process_bytes(b"Hello, world!");

        // Verify the text was written to the grid
        terminal.with_term(|term| {
            let grid = term.grid();
            // The text should be at the cursor position
            // We can't easily test the exact content without more complex grid inspection
            assert!(grid.columns() == 80);
        });
    }

    #[test]
    fn test_resize() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let mut terminal = TerminalState::new(80, 24, event_proxy);

        terminal.resize(120, 30);

        assert_eq!(terminal.cols(), 120);
        assert_eq!(terminal.rows(), 30);

        terminal.with_term(|term| {
            let grid = term.grid();
            assert_eq!(grid.columns(), 120);
            assert_eq!(grid.screen_lines(), 30);
        });
    }

    #[test]
    fn test_mode() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let terminal = TerminalState::new(80, 24, event_proxy);

        let mode = terminal.mode();
        // Mode should be a valid TermMode value (just verify we can get it)
        let _bits = mode.bits();
    }

    #[test]
    fn test_with_term() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let terminal = TerminalState::new(80, 24, event_proxy);

        let cols = terminal.with_term(|term| term.grid().columns());
        assert_eq!(cols, 80);
    }

    #[test]
    fn test_with_term_mut() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let terminal = TerminalState::new(80, 24, event_proxy);

        terminal.with_term_mut(|term| {
            // Just verify we can get mutable access
            let _grid = term.grid_mut();
        });
    }

    #[test]
    fn test_term_arc() {
        let (tx, _rx) = channel();
        let event_proxy = GpuiEventProxy::new(tx);
        let terminal = TerminalState::new(80, 24, event_proxy);

        let arc1 = terminal.term_arc();
        let arc2 = terminal.term_arc();

        // Both Arcs should point to the same terminal
        assert!(Arc::ptr_eq(&arc1, &arc2));
    }
}

#[cfg(test)]
mod syncssh_tests {
    use super::*;
    use crate::ColorPalette;
    use crate::event::TerminalEvent;
    use alacritty_terminal::{
        grid::Scroll,
        index::{Column, Line, Point, Side},
        selection::{Selection, SelectionType},
    };

    fn color_reply(
        terminal: &TerminalState,
        rx: &std::sync::mpsc::Receiver<TerminalEvent>,
        palette: &ColorPalette,
    ) -> String {
        rx.try_iter()
            .find_map(|event| match event {
                TerminalEvent::ColorRequest(request) => {
                    terminal.with_term(|term| request.reply(palette, term.colors()))
                }
                _ => None,
            })
            .expect("terminal should answer the color query")
    }

    #[test]
    fn vim_background_query_reports_the_active_theme() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut terminal = TerminalState::new(20, 3, GpuiEventProxy::new(tx));
        for ((r, g, b), expected) in [
            ((0x0a, 0x10, 0x1c), "\x1b]11;rgb:0a0a/1010/1c1c\x07"),
            ((0xf5, 0xf7, 0xfb), "\x1b]11;rgb:f5f5/f7f7/fbfb\x07"),
        ] {
            let palette = ColorPalette::builder().background(r, g, b).build();
            terminal.process_bytes(b"\x1b]11;");
            terminal.process_bytes(b"?\x07");
            assert_eq!(color_reply(&terminal, &rx, &palette), expected);
        }
    }

    #[test]
    fn indexed_color_query_follows_osc_override_and_reset() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut terminal = TerminalState::new(20, 3, GpuiEventProxy::new(tx));
        let palette = ColorPalette::default();
        terminal.process_bytes(b"\x1b]4;240;#123456\x07\x1b]4;240;?\x1b\\");
        assert_eq!(
            color_reply(&terminal, &rx, &palette),
            "\x1b]4;240;rgb:1212/3434/5656\x1b\\"
        );
        terminal.process_bytes(b"\x1b]104;240\x07\x1b]4;240;?\x1b\\");
        assert_eq!(
            color_reply(&terminal, &rx, &palette),
            "\x1b]4;240;rgb:5858/5858/5858\x1b\\"
        );
    }

    #[test]
    fn copy_on_select_uses_the_existing_nonempty_highlight() {
        let (tx, _) = std::sync::mpsc::channel();
        let mut terminal = TerminalState::new(20, 3, GpuiEventProxy::new(tx));
        terminal.process_bytes(b"alpha beta");
        let point = |col| Point::new(Line(0), Column(col));
        let begin = |kind, col| {
            terminal.with_term_mut(|term| {
                term.selection = Some(Selection::new(kind, point(col), Side::Left))
            });
        };
        let drag = |col| {
            terminal.with_term_mut(|term| {
                term.selection
                    .as_mut()
                    .unwrap()
                    .update(point(col), Side::Right)
            });
        };
        begin(SelectionType::Simple, 0);
        assert_eq!(terminal.completed_selection_text(true), None);
        drag(4);
        assert_eq!(terminal.completed_selection_text(false), None);
        assert_eq!(
            terminal.completed_selection_text(true).as_deref(),
            Some("alpha")
        );
        begin(SelectionType::Semantic, 7);
        assert_eq!(
            terminal.completed_selection_text(true).as_deref(),
            Some("beta")
        );
        begin(SelectionType::Lines, 7);
        assert_eq!(
            terminal.completed_selection_text(true).as_deref(),
            Some("alpha beta\n")
        );
        assert!(terminal.with_term(|term| term.selection.is_some()));
        begin(SelectionType::Simple, 12);
        drag(16);
        assert_eq!(terminal.completed_selection_text(true), None);
    }

    #[test]
    fn terminal_protocol_and_selection_survive_scrollback() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut terminal = TerminalState::new_with_scrollback(20, 3, 8, GpuiEventProxy::new(tx));
        terminal.process_bytes(b"alpha\r\nbeta\r\ngamma\r\ndelta");
        terminal.with_term_mut(|term| {
            assert_eq!(term.grid().history_size(), 1);
            term.scroll_display(Scroll::Delta(1));
            assert_eq!(term.grid().display_offset(), 1);
            let mut selection = Selection::new(
                SelectionType::Simple,
                Point::new(Line(-1), Column(0)),
                Side::Left,
            );
            selection.update(Point::new(Line(-1), Column(4)), Side::Right);
            term.selection = Some(selection);
            assert_eq!(term.selection_to_string().as_deref(), Some("alpha"));
        });
        terminal.process_bytes(b"\x1b[6n");
        assert!(
            rx.try_iter()
                .any(|event| matches!(event, TerminalEvent::PtyWrite(text) if text == "\x1b[3;6R"))
        );
    }

    #[test]
    fn alternate_screen_restores_grid_and_cursor_modes() {
        let (tx, _) = std::sync::mpsc::channel();
        let mut terminal = TerminalState::new(20, 3, GpuiEventProxy::new(tx));
        terminal.process_bytes(b"keep\x1b[?1049h\x1b[2Jother\x1b[?25l");
        assert!(terminal.mode().contains(TermMode::ALT_SCREEN));
        assert!(!terminal.mode().contains(TermMode::SHOW_CURSOR));
        terminal.process_bytes(b"\x1b[?1049l\x1b[?25h");
        assert!(!terminal.mode().contains(TermMode::ALT_SCREEN));
        assert!(terminal.mode().contains(TermMode::SHOW_CURSOR));
        terminal.with_term(|term| assert_eq!(term.grid()[Point::new(Line(0), Column(0))].c, 'k'));
    }

    #[test]
    fn runtime_preferences_keep_screen_and_application_cursor_override() {
        use alacritty_terminal::vte::ansi::{CursorShape, CursorStyle};
        let (tx, _) = std::sync::mpsc::channel();
        let mut terminal = TerminalState::new_with_scrollback(20, 2, 8, GpuiEventProxy::new(tx));
        terminal.process_bytes(b"one\r\ntwo\r\nthree\r\nfour\r\nfive");
        terminal.with_term(|term| assert_eq!(term.grid().history_size(), 3));
        terminal.update_preferences(
            1,
            CursorStyle {
                shape: CursorShape::Beam,
                blinking: true,
            },
        );
        terminal.with_term(|term| {
            assert_eq!(term.grid().history_size(), 1);
            assert_eq!(term.grid()[Point::new(Line(0), Column(0))].c, 'f');
            assert_eq!(term.cursor_style().shape, CursorShape::Beam);
            assert!(term.cursor_style().blinking);
        });
        terminal.process_bytes(b"\x1b[2 q");
        terminal.update_preferences(
            5,
            CursorStyle {
                shape: CursorShape::Underline,
                blinking: true,
            },
        );
        terminal.with_term(|term| {
            assert_eq!(term.cursor_style().shape, CursorShape::Block);
            assert!(!term.cursor_style().blinking);
            assert_eq!(term.grid().history_size(), 1);
        });
        terminal.process_bytes(b"\x1b[0 q");
        terminal.with_term(|term| assert_eq!(term.cursor_style().shape, CursorShape::Underline));
    }
}
