//! Inline TUI renderer for sync and prune operations.
//!
//! Uses ratatui with Viewport::Inline to render an operation header
//! and worktree status table that update in-place as tasks execute.

pub mod catalog_table;
mod columns;
mod driver;
pub mod live_table;
pub mod operation_table;
mod presenter;
mod render;
pub mod shared_picker;
pub mod shell;
mod state;
mod window;

pub use catalog_table::{
    CatalogEvent, CatalogRepoCells, CatalogTable, CatalogWorktreeCells, count_rows, tree_glyph,
};
pub use columns::Column;
pub use driver::{EscOutcome, LiveScreen, RawModeGuard, TuiRenderer, enable_raw_mode_guard};
pub use live_table::{LiveTable, LiveTableConfig};
pub use operation_table::{CompletedTable, OperationTable, TableConfig};
pub use presenter::TuiPresenter;
pub use shell::restore_terminal;
pub use state::{FinalStatus, PhaseState, PhaseStatus, TuiState, WorktreeRow, WorktreeStatus};
pub use window::{Sheet, SheetLine};
