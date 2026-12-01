use crate::output::annotation::{AnnotationGlyph, AnnotationSlots};

use super::columns::{
    ALL_COLUMNS, Column, column_content_width, fit_widths_to_available, truncate_with_ellipsis,
};
use super::state::{FinalStatus, PhaseStatus, TuiState, WorktreeStatus};
use super::window::{COLUMN_SPACING, Sheet, SheetLine};
use crate::core::sort::SortSpec;
use crate::core::worktree::forge_ref::{PrStatus, PrStatusColor};
use crate::core::worktree::info_field::FieldSet;
use crate::core::worktree::list::{EntryKind, Stat, WorktreeInfo};
use crate::output::format::{self, ColumnContext, ColumnValues, format_human_size};
use crate::output::summary;
use crate::styles;
use ratatui::{
    layout::Constraint,
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Cell, Row},
};

const SPINNER_FRAMES: &[&str] = &[
    "\u{280b}", "\u{2819}", "\u{2839}", "\u{2838}", "\u{283c}", "\u{2834}", "\u{2826}", "\u{2827}",
    "\u{2807}", "\u{280f}",
];
const CHECKMARK: &str = "\u{2713}";
const CROSS: &str = "\u{2717}";
const SKIP: &str = "\u{2298}";
const DASH: &str = "\u{2014}";

/// The whole screen: phase progress, the table, and the footer line.
pub fn sheet(state: &TuiState, width: u16, final_frame: bool) -> Sheet {
    let mut sheet = table_sheet(state, width, final_frame);
    sheet.head.splice(0..0, phase_lines(state, final_frame));
    sheet.push_summary(summary_spans(state, final_frame), width);
    let footer = footer_text(state, final_frame);
    if !footer.is_empty() {
        sheet.foot.push(SheetLine::Text(footer.dim().into()));
    }
    sheet
}

/// Work in progress: a spinner while the run lasts, and on the final frame
/// the mark of something that was interrupted.
fn progress_span(tick: usize, final_frame: bool) -> Span<'static> {
    if final_frame {
        SKIP.dim()
    } else {
        SPINNER_FRAMES[tick % SPINNER_FRAMES.len()].yellow()
    }
}

/// One line per phase, then a blank one. Phase-less screens (`daft list`)
/// have neither.
fn phase_lines(state: &TuiState, final_frame: bool) -> Vec<SheetLine> {
    let mut lines: Vec<SheetLine> = state
        .phases
        .iter()
        .map(|ps| {
            let label = ps.phase.label();
            SheetLine::Text(match ps.status {
                PhaseStatus::Pending => Line::from(format!("  {label}").dim()),
                PhaseStatus::Active => Line::from(vec![
                    progress_span(state.tick, final_frame),
                    Span::raw(" "),
                    if final_frame {
                        label.dim()
                    } else {
                        label.yellow()
                    },
                ]),
                PhaseStatus::Completed => {
                    Line::from(vec![format!("{CHECKMARK} ").green(), label.dim()])
                }
            })
        })
        .collect();
    if !lines.is_empty() {
        lines.push(SheetLine::blank());
    }
    lines
}

/// What the Status column says of a pruned row whose hook failed.
const HOOK_FAILED: &str = "hook failed";
/// A row the run ended without an outcome for.
const UNFINISHED: &str = "unfinished";

/// The counts under the table: the rows by kind, and in a phased command what
/// became of them. Outcomes are the Status column's own words.
fn summary_spans(state: &TuiState, final_frame: bool) -> Vec<Span<'static>> {
    let rows = &state.live.rows;
    let kinds = summary::kinds(rows.iter().map(|wt| wt.info.kind));
    let mut spans: Vec<Span> = kinds.into_iter().map(Stylize::dim).collect();
    if state.phases.is_empty() {
        return spans;
    }
    let outcomes: Vec<&str> = rows
        .iter()
        .filter_map(|wt| match &wt.status {
            WorktreeStatus::Done(FinalStatus::Pruned) if wt.hook_failed => Some(HOOK_FAILED),
            WorktreeStatus::Done(status) => Some(status.word()),
            _ => final_frame.then_some(UNFINISHED),
        })
        .collect();
    let failed = FinalStatus::Failed.word();
    let order = [
        FinalStatus::UpToDate.word(),
        FinalStatus::Updated.word(),
        FinalStatus::Rebased.word(),
        FinalStatus::Pushed.word(),
        FinalStatus::Pruned.word(),
        FinalStatus::Diverged.word(),
        FinalStatus::Skipped.word(),
        FinalStatus::Dirty.word(),
        FinalStatus::NoPushUpstream.word(),
        FinalStatus::Conflict.word(),
        HOOK_FAILED,
        failed,
        UNFINISHED,
    ];
    for word in order {
        match outcomes.iter().filter(|o| **o == word).count() {
            0 => {}
            n if word == failed => spans.push(format!("{n} {word}").red()),
            n => spans.push(format!("{n} {word}").dim()),
        }
    }
    spans
}

/// Build styled spans for the "Sorted by" summary (e.g., "Branch ↓, Size ↑").
fn render_sort_summary_spans(spec: &SortSpec) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    for (rank, key) in spec.keys.iter().enumerate() {
        if rank > 0 {
            spans.push(Span::styled(
                ", ",
                Style::default().add_modifier(Modifier::DIM),
            ));
        }
        let arrow_color = match rank {
            0 => Color::White,
            1 => Color::Gray,
            _ => Color::DarkGray,
        };
        spans.push(Span::styled(
            key.column.display_name().to_string(),
            Style::default().add_modifier(Modifier::DIM),
        ));
        spans.push(Span::styled(
            format!(" {}", SortSpec::arrow(key.direction)),
            Style::default().fg(arrow_color),
        ));
    }
    spans
}

/// Rows still owed a field this run has not stopped producing.
///
/// Abandoned-and-settled fields are masked out. Without that, `Esc` freezes
/// the number: the rows it counts are exactly the ones whose SIZE patch is
/// never coming, so the footer would hold its pre-`Esc` value for the whole
/// remaining wait — the one figure meant to show progress, stuck.
fn inflight_rows(state: &TuiState) -> usize {
    let owed = crate::core::worktree::info_field::FieldSet::ALL & !state.live.settled_fields();
    state
        .live
        .received_patches
        .iter()
        .filter(|fs| !fs.contains(owed))
        .count()
}

/// The footer's text for this frame — empty when there is no footer.
///
/// Two reasons it appears: verbose mode (inflight cell count + elapsed time),
/// and an `Esc` that abandoned the decorative cells — a keypress with no
/// visible answer reads as a broken key, and the essential cells it is still
/// waiting on can take a while.
///
/// The abandon half is deliberately transient. It offers a way out of a wait,
/// so it goes the moment there is nothing left to wait for — including on the
/// final frame, whatever ended the run.
pub fn footer_text(state: &TuiState, final_frame: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if state.show_hook_sub_rows {
        let elapsed_secs = state.render_start_elapsed.as_secs_f32();
        parts.push(format!("inflight: {}", inflight_rows(state)));
        parts.push(format!("elapsed: {elapsed_secs:.1}s"));
    }
    if state.live.has_abandoned()
        && !final_frame
        && !state.live.collection_complete
        && !state.live.cancelled
    {
        // Name what is still owed, so the wait reads as progress rather than a
        // hang, and name the way out — `Esc` is the key they just pressed, so
        // "again" is the whole instruction. The count can legitimately reach
        // zero before the completion sentinel fires; "waiting for 0" is worse
        // than silence, so only the way out survives.
        let inflight = inflight_rows(state);
        if inflight == 1 {
            parts.push("waiting for 1 worktree".to_string());
        } else if inflight > 1 {
            parts.push(format!("waiting for {inflight} worktrees"));
        }
        parts.push("esc again to exit".to_string());
    }
    // Verbose only, as before the abandon line existed: a non-verbose Ctrl-C
    // has never printed a footer, and an abandon that ends in one should not
    // start.
    if state.live.cancelled && state.show_hook_sub_rows {
        parts.push("cancelled".to_string());
    }
    if parts.is_empty() {
        return String::new();
    }
    format!(" {}", parts.join(" \u{00B7} "))
}

/// Lay out the worktree status table for `width` columns.
///
/// `final_frame` marks the last draw of the run, settling animated cells so
/// nothing freezes mid-animation — see `stale_cell`.
fn table_sheet(state: &TuiState, width: u16, final_frame: bool) -> Sheet {
    let mut sheet = Sheet::default();
    let now = chrono::Utc::now().timestamp();
    let ctx = ColumnContext {
        project_root: &state.live.cfg.project_root,
        cwd: &state.live.cfg.cwd,
        now,
        stat: state.live.cfg.stat,
        forge_prs: state.live.cfg.forge_prs.as_ref(),
        // The TUI always styles cells, so the PR status rides in color and
        // the cell text stays the bare number.
        colors: true,
    };

    // Pre-compute all column values for sizing and reuse.
    let mut row_vals: Vec<ColumnValues> = state
        .live
        .rows
        .iter()
        .map(|wt| format::compute_column_values(&wt.info, &ctx))
        .collect();

    // Select columns and compute dynamic constraints from content widths.
    let sort_ref = state.live.cfg.sort_spec.as_ref();

    // "Sorted by" summary line if column headers can't convey the sort.
    if let Some(spec) = sort_ref {
        // Collect displayed ListColumns (excluding Status which is TUI-only).
        let displayed: Vec<crate::core::columns::ListColumn> = state
            .live
            .cfg
            .columns
            .as_deref()
            .map(|cols| cols.iter().filter_map(|c| c.to_list_column()).collect())
            .unwrap_or_else(|| crate::core::columns::ListColumn::list_defaults().to_vec());
        if spec.needs_summary_line(&displayed) {
            let mut spans = vec!["Sorted by ".dim()];
            spans.extend(render_sort_summary_spans(spec));
            sheet.head.push(SheetLine::Text(Line::from(spans)));
            sheet.head.push(SheetLine::blank());
        }
    }
    let columns = if state.phases.is_empty() {
        // Phase-less = daft list. Use user-selected columns as-is in canonical
        // order (matching the blocking print_table behavior). No Status column
        // (no operations to track), no responsive dropping (let the table wrap
        // or truncate via Branch/Path widths instead of dropping data columns).
        state.live.cfg.columns.clone().unwrap_or_else(|| {
            // Fallback to defaults converted from ListColumn::list_defaults.
            crate::core::columns::ListColumn::list_defaults()
                .iter()
                .map(|lc| Column::from_list_column(*lc))
                .collect()
        })
    } else {
        // Phased commands: render the caller's columns (already resolved by
        // ColumnSelection::parse — replace mode is the user's list verbatim,
        // modifier mode is defaults +/- the user's adjustments) or fall back
        // to ALL_COLUMNS. No width-based dropping: fit_widths_to_available
        // shrinks Branch/Path/LastCommit for narrow terminals, then accepts
        // overflow rather than removing data columns. See #494.
        //
        // Sync and prune always pass Some (they resolve tui_defaults() and
        // apply the pr visibility gate at the command layer), so the
        // ALL_COLUMNS fallback now serves only clone and repo remove — the
        // one place the old no-flag-includes-Hash asymmetry survives.
        let columns = state
            .live
            .cfg
            .columns
            .clone()
            .unwrap_or_else(|| ALL_COLUMNS.to_vec());
        // Status is always prepended for TUI commands with phases.
        if columns.contains(&Column::Status) {
            columns
        } else {
            let mut with_status = vec![Column::Status];
            with_status.extend(columns);
            with_status
        }
    };

    // Pre-compute the Size column's formatted TOTAL once and reuse for both
    // (a) the natural-width hint passed to `column_content_width` (so the
    // column is sized to fit the summary cell that's appended later) and
    // (b) the summary footer row build below. The summary row otherwise
    // doesn't participate in width sizing — regression: #501.
    // If a future column also gets a summary row, thread its width through
    // the same way; `column_content_width`'s `extra_width` is single-valued.
    let total_size: Option<String> = if columns.contains(&Column::Size) {
        let (total_bytes, measured, missing) = state
            .live
            .rows
            .iter()
            .filter(|wt| wt.info.kind == EntryKind::Worktree)
            .filter(|wt| !matches!(wt.status, WorktreeStatus::Done(FinalStatus::Pruned)))
            .fold(
                (0u64, 0usize, 0usize),
                |(sum, measured, missing), wt| match wt.info.size_bytes {
                    Some(bytes) => (sum.saturating_add(bytes), measured + 1, missing),
                    None => (sum, measured, missing + 1),
                },
            );
        // A walk the user called off leaves rows with no figure at all, and
        // those contribute nothing to the sum. Unlike Ctrl-C, the run then ends
        // normally — final frame, exit 0 — so an unmarked short number reads as
        // the answer. Computed here rather than at the summary row below so the
        // marker is inside the width hint.
        let abandoned_walk = state
            .live
            .abandoned
            .intersects(crate::core::worktree::info_field::FieldSet::SIZE);
        Some(match (abandoned_walk && missing > 0, measured > 0) {
            // Some rows measured, some not: the sum is a floor, not the answer.
            (true, true) => format!("\u{2265}{}", format_human_size(total_bytes)),
            // Nothing measured at all. The sum is zero, which `format_human_size`
            // renders `<1K` — a claim about a total nobody measured, and
            // `≥<1K` on top of it is a double inequality that says nothing.
            // The cells themselves read `—` here; the total says the same.
            (true, false) => DASH.to_string(),
            _ => format_human_size(total_bytes),
        })
    } else {
        None
    };
    let size_total_width: u16 = total_size
        .as_ref()
        .map(|s| s.chars().count() as u16)
        .unwrap_or(0);

    // Compute natural column widths, then shrink Branch/Path so the table fits
    // in the available area. Without this step a single long path or branch
    // name in `live.rows` (often off-screen) blows out those columns and
    // squeezes `LastCommit` (Fill(1)) down to nearly zero width.
    let natural_widths: Vec<u16> = columns
        .iter()
        .map(|col| {
            let extra = if matches!(col, Column::Size) {
                size_total_width
            } else {
                0
            };
            column_content_width(
                *col,
                &state.live.rows,
                &row_vals,
                sort_ref,
                extra,
                state.live.cfg.annotation_slots,
            )
        })
        .collect();
    let assigned_widths = fit_widths_to_available(&columns, &natural_widths, width);

    // When Branch / Path / LastCommit were shrunk below natural, pre-truncate
    // the displayed text so the renderer shows "..." rather than ratatui's
    // silent hard cut. For LastCommit the user-visible string is
    // "<age> <subject>"; truncate the subject so the combined length fits.
    for (i, col) in columns.iter().enumerate() {
        if assigned_widths[i] >= natural_widths[i] {
            continue;
        }
        match col {
            Column::Name => {
                for vals in &mut row_vals {
                    vals.branch = truncate_with_ellipsis(&vals.branch, assigned_widths[i]);
                }
            }
            Column::Path => {
                for vals in &mut row_vals {
                    vals.path = truncate_with_ellipsis(&vals.path, assigned_widths[i]);
                }
            }
            Column::LastCommit => {
                let width = assigned_widths[i];
                for vals in &mut row_vals {
                    if vals.last_commit_subject.is_empty() {
                        // Only age is shown — that's already short, but fall
                        // back to direct truncation in pathological cases.
                        if !vals.last_commit_age.is_empty() {
                            vals.last_commit_age =
                                truncate_with_ellipsis(&vals.last_commit_age, width);
                        }
                        continue;
                    }
                    let prefix = if vals.last_commit_age.is_empty() {
                        0
                    } else {
                        vals.last_commit_age.chars().count() as u16 + 1 // " "
                    };
                    let subject_room = width.saturating_sub(prefix);
                    vals.last_commit_subject =
                        truncate_with_ellipsis(&vals.last_commit_subject, subject_room);
                }
            }
            _ => {}
        }
    }

    let constraints: Vec<Constraint> = assigned_widths
        .iter()
        .map(|w| Constraint::Length(*w))
        .collect();

    // X offset where the first data column (Branch) starts — used for
    // positioning pruned-row overlays with continuous strikethrough.
    let pruned_x_offset: u16 = columns
        .iter()
        .zip(constraints.iter())
        .take_while(|(col, _)| matches!(col, Column::Status | Column::Annotation))
        .map(|(_, c)| match c {
            Constraint::Length(w) => w + COLUMN_SPACING,
            _ => COLUMN_SPACING,
        })
        .sum();

    let header_cells: Vec<Cell> = columns
        .iter()
        .map(|col| {
            let dim_underline = Style::default()
                .add_modifier(Modifier::DIM)
                .add_modifier(Modifier::UNDERLINED);
            let indicator = col.to_list_column().and_then(|lc| {
                state
                    .live
                    .cfg
                    .sort_spec
                    .as_ref()
                    .and_then(|s| s.direction_indicator(lc))
            });
            match indicator {
                Some((arrow, rank)) => {
                    let arrow_color = match rank {
                        0 => Color::White,
                        1 => Color::Gray,
                        _ => Color::DarkGray,
                    };
                    Cell::from(Line::from(vec![
                        Span::styled(col.label(), dim_underline),
                        Span::styled(format!(" {arrow}"), Style::default().fg(arrow_color)),
                    ]))
                }
                None => Cell::from(Span::styled(col.label(), dim_underline)),
            }
        })
        .collect();
    sheet.head.push(SheetLine::Cells(Row::new(header_cells)));

    for (wt_idx, (wt, vals)) in state.live.rows.iter().zip(row_vals.iter()).enumerate() {
        // Section divider between owned and unowned worktrees.
        if state.live.unowned_start_index == Some(wt_idx) {
            sheet
                .body
                .push(SheetLine::Text("Not included".dim().italic().into()));
        }

        let is_pruned = matches!(wt.status, WorktreeStatus::Done(FinalStatus::Pruned));
        let row_idx = wt_idx;
        let main_cells: Vec<Cell> = if is_pruned {
            // Status and Annotation keep their normal cells; other columns are
            // left empty because their content is overlaid with a single
            // continuous strikethrough line.
            columns
                .iter()
                .enumerate()
                .map(|(i, col)| {
                    if matches!(col, Column::Status | Column::Annotation) {
                        render_cell(
                            col,
                            wt,
                            vals,
                            state.tick,
                            state.live.cfg.stat,
                            assigned_widths[i],
                            state.live.cfg.annotation_slots,
                            |fs| state.live.is_cell_loading(row_idx, fs),
                            |fs| state.live.is_cell_unloaded(row_idx, fs),
                            |fs| state.live.is_cell_stale(row_idx, fs),
                            |fs| state.live.is_cell_stale_settled(fs),
                            final_frame,
                        )
                    } else {
                        Cell::from("")
                    }
                })
                .collect()
        } else {
            columns
                .iter()
                .enumerate()
                .map(|(i, col)| {
                    render_cell(
                        col,
                        wt,
                        vals,
                        state.tick,
                        state.live.cfg.stat,
                        assigned_widths[i],
                        state.live.cfg.annotation_slots,
                        |fs| state.live.is_cell_loading(row_idx, fs),
                        |fs| state.live.is_cell_unloaded(row_idx, fs),
                        |fs| state.live.is_cell_stale(row_idx, fs),
                        |fs| state.live.is_cell_stale_settled(fs),
                        final_frame,
                    )
                })
                .collect()
        };
        let mut row = Row::new(main_cells);
        if wt.info.is_current {
            row =
                row.style(Style::default().bg(Color::Indexed(crate::styles::CURRENT_ROW_BG_INDEX)));
        }
        let first_line = sheet.body.len();
        sheet.body.push(if is_pruned {
            SheetLine::Overlaid(
                row,
                pruned_x_offset,
                format_pruned_overlay(vals, &columns, &constraints),
            )
        } else {
            SheetLine::Cells(row)
        });

        // Hook, job and child lines take the full width, so they aren't
        // constrained by the columns.
        if state.show_hook_sub_rows {
            let tick = state.tick;
            let hook_count = wt.hook_sub_rows.len();
            for (i, sub) in wt.hook_sub_rows.iter().enumerate() {
                let is_last_hook = i == hook_count - 1;
                let hook_prefix = if is_last_hook { "\u{2514}" } else { "\u{251C}" };
                sheet.body.push(SheetLine::Text(format_hook_line(
                    sub,
                    hook_prefix,
                    tick,
                    final_frame,
                )));

                let job_count = sub.job_sub_rows.len();
                for (j, job) in sub.job_sub_rows.iter().enumerate() {
                    let is_last_job = j == job_count - 1;
                    sheet.body.push(SheetLine::Text(format_job_line(
                        job,
                        is_last_hook,
                        is_last_job,
                        tick,
                        final_frame,
                    )));
                    // Nested manager children (#753): one more tree tier.
                    let child_count = job.children.len();
                    for (c, child) in job.children.iter().enumerate() {
                        sheet.body.push(SheetLine::Text(format_child_line(
                            child,
                            is_last_hook,
                            is_last_job,
                            c == child_count - 1,
                            tick,
                            final_frame,
                        )));
                    }
                }
            }
        }

        // Follow the rows being worked on. Phase-less screens have none.
        if matches!(wt.status, WorktreeStatus::Active(_)) && !state.phases.is_empty() {
            let start = sheet.follow.map_or(first_line, |range| range.start);
            sheet.follow = Some(start..sheet.body.len());
        }
    }

    // Total for the Size column. `total_size` is computed once above so the
    // natural-width hint and the rendered cell stay in lockstep.
    if let Some(total_size) = total_size {
        let cells = columns.iter().map(|col| match col {
            Column::Size => Cell::from(total_size.clone().dim()),
            _ => Cell::from(""),
        });
        sheet.foot.push(SheetLine::blank());
        sheet.foot.push(SheetLine::Cells(Row::new(cells)));
    }

    sheet.widths = constraints;
    sheet
}

// ─────────────────────────────────────────────────────────────────────────────
// Colored cell rendering
// ─────────────────────────────────────────────────────────────────────────────

/// Render ahead/behind counts as colored spans: green for `+N`, red for `-N`.
fn render_ahead_behind_spans(ahead: Option<usize>, behind: Option<usize>) -> Line<'static> {
    let mut spans = Vec::new();
    if let Some(a) = ahead
        && a > 0
    {
        spans.push(Span::styled(
            format!("+{a}"),
            Style::default().fg(Color::Green),
        ));
    }
    if let Some(b) = behind
        && b > 0
    {
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(
            format!("-{b}"),
            Style::default().fg(Color::Red),
        ));
    }
    Line::from(spans)
}

/// Render the Base column cell with green/red coloring.
fn render_base_cell(info: &WorktreeInfo, stat: Stat) -> Cell<'static> {
    if stat == Stat::Lines {
        Cell::from(render_ahead_behind_spans(
            info.base_lines_inserted,
            info.base_lines_deleted,
        ))
    } else {
        Cell::from(render_ahead_behind_spans(info.ahead, info.behind))
    }
}

/// Render the Changes column cell with colored indicators.
fn render_changes_cell(info: &WorktreeInfo, stat: Stat) -> Cell<'static> {
    let mut spans = Vec::new();
    // Conflicts lead in both stat modes, mirroring the blocking renderer
    // (`format_head_status` / `format_head_status_lines`): they are the one
    // state here that blocks the user, and a conflict count is a file count
    // even under `--stat lines`.
    if info.conflicted > 0 {
        spans.push(Span::styled(
            format!("!{}", info.conflicted),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    }
    if stat == Stat::Lines {
        let ins =
            info.staged_lines_inserted.unwrap_or(0) + info.unstaged_lines_inserted.unwrap_or(0);
        let del = info.staged_lines_deleted.unwrap_or(0) + info.unstaged_lines_deleted.unwrap_or(0);
        if ins > 0 {
            if !spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(
                format!("+{ins}"),
                Style::default().fg(Color::Green),
            ));
        }
        if del > 0 {
            if !spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(
                format!("-{del}"),
                Style::default().fg(Color::Red),
            ));
        }
    } else {
        if info.staged > 0 {
            if !spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(
                format!("+{}", info.staged),
                Style::default().fg(Color::Green),
            ));
        }
        if info.unstaged > 0 {
            if !spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(
                format!("-{}", info.unstaged),
                Style::default().fg(Color::Red),
            ));
        }
    }
    if info.untracked > 0 {
        if !spans.is_empty() {
            spans.push(Span::raw(" "));
        }
        spans.push(Span::styled(
            format!("?{}", info.untracked),
            Style::default().add_modifier(Modifier::DIM),
        ));
    }
    Cell::from(Line::from(spans))
}

/// Render the Remote column cell with colored indicators.
fn render_remote_cell(info: &WorktreeInfo, stat: Stat) -> Cell<'static> {
    if stat == Stat::Lines {
        Cell::from(render_ahead_behind_spans(
            info.remote_lines_inserted,
            info.remote_lines_deleted,
        ))
    } else {
        let mut spans = Vec::new();
        if let Some(a) = info.remote_ahead
            && a > 0
        {
            spans.push(Span::styled(
                format!("\u{21E1}{a}"),
                Style::default().fg(Color::Green),
            ));
        }
        if let Some(b) = info.remote_behind
            && b > 0
        {
            if !spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(
                format!("\u{21E3}{b}"),
                Style::default().fg(Color::Red),
            ));
        }
        Cell::from(Line::from(spans))
    }
}

/// Frames in one full breath (dim → bright → dim). At the driver's 80ms tick
/// rate, 16 frames = ~1.3s full cycle. Halve for a snappier pulse, double
/// for a slower one. Shared by the loading skeleton and the stale-value
/// breath so both animate on one cadence.
pub(super) const SKELETON_BREATH_FRAMES: usize = 16;

/// xterm 256-color grayscale ramp endpoints. Indices 232 (near-black) through
/// 255 (white) form a 24-step ramp — supported by every terminal that does
/// 256 colors (effectively all modern terminals).
/// Index 239 on the xterm grayscale ramp ≈ 30% luminance (RGB 78,78,78).
const SKELETON_GRAY_DARKEST: u8 = 239;
/// Index 252 on the xterm grayscale ramp ≈ 80% luminance (RGB 208,208,208).
const SKELETON_GRAY_BRIGHTEST: u8 = 252;

/// Render a skeleton placeholder for an unfilled cell — a row of `▬`
/// (BLACK RECTANGLE U+25AC) characters sized to the column's assigned
/// width, breathing uniformly along the xterm 256-color grayscale ramp
/// via a triangle wave. The rectangle char is centered vertically in the
/// cell and shorter than `█`, giving the bar a soft low-profile feel
/// without any height-mismatch caps.
pub(super) fn loading_shimmer_cell(width: u16, tick: usize) -> Cell<'static> {
    if width == 0 {
        return Cell::from("");
    }
    const BAR_CHAR: &str = "\u{25AC}"; // ▬
    let bar: String = BAR_CHAR.repeat(width as usize);
    Cell::from(Span::styled(
        bar,
        Style::default().fg(Color::Indexed(skeleton_pulse_color(tick))),
    ))
}

/// Triangle-wave brightness selector. Returns a 256-color palette index that
/// ramps from `SKELETON_GRAY_DARKEST` up to `SKELETON_GRAY_BRIGHTEST` and
/// back, completing one full breath every `SKELETON_BREATH_FRAMES` ticks.
fn skeleton_pulse_color(tick: usize) -> u8 {
    let half = SKELETON_BREATH_FRAMES / 2;
    let phase = tick % SKELETON_BREATH_FRAMES;
    let t = if phase < half {
        phase
    } else {
        SKELETON_BREATH_FRAMES - phase
    };
    let span = (SKELETON_GRAY_BRIGHTEST - SKELETON_GRAY_DARKEST) as usize;
    let offset = (t * span) / half;
    SKELETON_GRAY_DARKEST + offset as u8
}

/// Render a "data didn't load" placeholder for a cell whose patch was not
/// received before the user cancelled (Ctrl-C). Single em-dash (U+2014) in
/// `Color::Gray`, centered within the column's assigned `width` via leading
/// spaces. Distinct from the loading shimmer (full-width bar of U+25AC) and
/// from a legitimately-empty cell (a blank).
pub(super) fn not_loaded_cell(width: u16) -> Cell<'static> {
    if width == 0 {
        return Cell::from("");
    }
    let left_pad = (width as usize).saturating_sub(1) / 2;
    let padded: String = " ".repeat(left_pad) + "\u{2014}";
    Cell::from(Span::styled(padded, Style::default().fg(Color::Gray)))
}

/// Tick that renders a stale value settled — phase 0 of the breath, i.e. the
/// darkest point of the ramp. Used on the final frame so a value the walk
/// never refreshed cannot freeze mid-breath at near-full brightness and pass
/// for a fresh figure.
const STALE_SETTLED_TICK: usize = 0;

/// Render a persisted (stale) cell value — a last-known figure shown while a
/// fresh walk runs in the background. The value stays fully legible (it is a
/// real figure) but breathes along the same grayscale ramp, cadence, and
/// shared `tick` as the loading skeleton, so it reads as "real, and actively
/// refreshing" rather than merely dim. It is never colored and never the
/// loading shimmer, and supersedes cleanly (to the plain, full-brightness
/// value) the moment the fresh patch lands.
///
/// When `settled` the breath rests at its darkest phase instead of moving (or
/// freezing wherever the tick happened to land). That covers both the last
/// draw of the run and a refresh that concluded without superseding the value:
/// either way the figure is cached-and-unverified, so it keeps its muted ink
/// but stops advertising activity that is not happening.
///
/// Shared by the worktree and catalog tables so the stale convention lives in
/// one place — any column rendered through it inherits the breath for free.
pub(super) fn stale_cell(value: &str, tick: usize, settled: bool) -> Cell<'static> {
    let phase = if settled { STALE_SETTLED_TICK } else { tick };
    Cell::from(Span::styled(
        value.to_string(),
        Style::default().fg(Color::Indexed(skeleton_pulse_color(phase))),
    ))
}

/// Render a single cell for the given column and worktree row.
///
/// `width` is the column's assigned width — used to size shimmer bars when
/// the cell is in a loading state.
/// `is_cell_unloaded` returns true when the user cancelled before the cell's
/// patch arrived; takes precedence over `is_cell_loading`.
/// `is_cell_stale` returns true when the cell holds a persisted value awaiting
/// a fresh walk; applies only to cells that already have a value to show.
/// `is_cell_stale_settled` narrows that: the awaited refresh has concluded
/// without superseding the value, so it stays muted but stops breathing.
/// `final_frame` settles animated cells on the last draw — see `stale_cell`
/// and `progress_span`.
#[allow(clippy::too_many_arguments)]
fn render_cell(
    col: &Column,
    wt: &super::state::WorktreeRow,
    vals: &ColumnValues,
    tick: usize,
    stat: Stat,
    width: u16,
    annotation_slots: AnnotationSlots,
    is_cell_loading: impl Fn(FieldSet) -> bool,
    is_cell_unloaded: impl Fn(FieldSet) -> bool,
    is_cell_stale: impl Fn(FieldSet) -> bool,
    is_cell_stale_settled: impl Fn(FieldSet) -> bool,
    final_frame: bool,
) -> Cell<'static> {
    // Nothing more is coming after the final frame, so a cell still waiting
    // for its value didn't load.
    let is_cell_unloaded = |fs| is_cell_unloaded(fs) || (final_frame && is_cell_loading(fs));
    match col {
        Column::Status => render_status_cell(wt, tick, final_frame),
        Column::Annotation => render_annotation_cell(&wt.info, annotation_slots),
        Column::BranchStatus => {
            if vals.status.is_empty() {
                Cell::from("")
            } else {
                // Same attention colour as the operation glyph next to it.
                Cell::from(Span::styled(
                    vals.status.clone(),
                    Style::default().fg(Color::Yellow),
                ))
            }
        }
        Column::Name => Cell::from(vals.branch.clone()),
        Column::Path => Cell::from(vals.path.clone()),
        Column::Size => {
            if vals.size.is_empty() {
                if is_cell_unloaded(FieldSet::SIZE) {
                    not_loaded_cell(width)
                } else if is_cell_loading(FieldSet::SIZE) {
                    loading_shimmer_cell(width, tick)
                } else {
                    Cell::from(vals.size.clone())
                }
            } else if is_cell_stale(FieldSet::SIZE) {
                stale_cell(
                    &vals.size,
                    tick,
                    final_frame || is_cell_stale_settled(FieldSet::SIZE),
                )
            } else {
                Cell::from(vals.size.clone())
            }
        }
        Column::Base => {
            let unfilled = wt.info.ahead.is_none() && wt.info.behind.is_none();
            if unfilled && is_cell_unloaded(FieldSet::BASE_AHEAD_BEHIND) {
                not_loaded_cell(width)
            } else if unfilled && is_cell_loading(FieldSet::BASE_AHEAD_BEHIND) {
                loading_shimmer_cell(width, tick)
            } else {
                render_base_cell(&wt.info, stat)
            }
        }
        Column::Changes => {
            let unfilled =
                wt.info.staged + wt.info.unstaged + wt.info.untracked + wt.info.conflicted == 0;
            if unfilled && is_cell_unloaded(FieldSet::CHANGES) {
                not_loaded_cell(width)
            } else if unfilled && is_cell_loading(FieldSet::CHANGES) {
                loading_shimmer_cell(width, tick)
            } else {
                render_changes_cell(&wt.info, stat)
            }
        }
        Column::Remote => {
            let unfilled = wt.info.remote_ahead.is_none() && wt.info.remote_behind.is_none();
            if unfilled && is_cell_unloaded(FieldSet::REMOTE_AHEAD_BEHIND) {
                not_loaded_cell(width)
            } else if unfilled && is_cell_loading(FieldSet::REMOTE_AHEAD_BEHIND) {
                loading_shimmer_cell(width, tick)
            } else {
                render_remote_cell(&wt.info, stat)
            }
        }
        Column::Age => {
            if vals.branch_age.is_empty() {
                if is_cell_unloaded(FieldSet::BRANCH_AGE) {
                    not_loaded_cell(width)
                } else if is_cell_loading(FieldSet::BRANCH_AGE) {
                    loading_shimmer_cell(width, tick)
                } else {
                    Cell::from(vals.branch_age.clone())
                }
            } else {
                let cell = Cell::from(vals.branch_age.clone());
                if vals.is_old_branch {
                    cell.style(Style::default().add_modifier(Modifier::DIM))
                } else {
                    cell
                }
            }
        }
        Column::Pr => {
            if vals.pr.is_empty() {
                if is_cell_unloaded(FieldSet::FORGE_REF) {
                    not_loaded_cell(width)
                } else if is_cell_loading(FieldSet::FORGE_REF) {
                    loading_shimmer_cell(width, tick)
                } else {
                    Cell::from(vals.pr.clone())
                }
            } else if is_cell_stale(FieldSet::FORGE_REF) {
                // A warm cache stripped to identity: the number is real, its
                // fate is still in flight. No status has loaded yet, so there
                // is no color to preserve — breathe the identity itself until
                // the refresh lands and the colored value supersedes it. If
                // the refresh ends without data the number stays muted (it was
                // never verified) but stops moving.
                stale_cell(
                    &vals.pr,
                    tick,
                    final_frame || is_cell_stale_settled(FieldSet::FORGE_REF),
                )
            } else {
                // Color carries the status here (a ratatui buffer can't hold
                // the colorless glyph fallback's escape-free sibling — plain
                // renderers append `✓`/`✗`/`●`/`◆`/`○` instead). LightMagenta
                // matches the ✦ default-branch purple. The status→slot mapping
                // is shared with the blocking renderer via `semantic_color`.
                let cell = Cell::from(vals.pr.clone());
                match vals.pr_status.and_then(PrStatus::semantic_color) {
                    Some(PrStatusColor::Pass) => cell.style(Style::default().fg(Color::Green)),
                    Some(PrStatusColor::Fail) => cell.style(Style::default().fg(Color::Red)),
                    Some(PrStatusColor::Pending) => cell.style(Style::default().fg(Color::Yellow)),
                    Some(PrStatusColor::Merged) => {
                        cell.style(Style::default().fg(Color::LightMagenta))
                    }
                    Some(PrStatusColor::Closed) => {
                        cell.style(Style::default().add_modifier(Modifier::DIM))
                    }
                    None => cell,
                }
            }
        }
        Column::Owner => {
            if vals.owner.is_empty() {
                if is_cell_unloaded(FieldSet::OWNER) {
                    not_loaded_cell(width)
                } else if is_cell_loading(FieldSet::OWNER) {
                    loading_shimmer_cell(width, tick)
                } else {
                    Cell::from(vals.owner.clone())
                }
            } else {
                Cell::from(vals.owner.clone())
            }
        }
        Column::Hash => {
            if vals.hash.is_empty() {
                if is_cell_unloaded(FieldSet::LAST_COMMIT) {
                    not_loaded_cell(width)
                } else if is_cell_loading(FieldSet::LAST_COMMIT) {
                    loading_shimmer_cell(width, tick)
                } else {
                    Cell::from(vals.hash.clone())
                }
            } else {
                Cell::from(vals.hash.clone())
            }
        }
        Column::LastCommit => {
            if vals.last_commit_age.is_empty() && vals.last_commit_subject.is_empty() {
                if is_cell_unloaded(FieldSet::LAST_COMMIT) {
                    not_loaded_cell(width)
                } else if is_cell_loading(FieldSet::LAST_COMMIT) {
                    loading_shimmer_cell(width, tick)
                } else {
                    Cell::from("")
                }
            } else if vals.last_commit_age.is_empty() {
                Cell::from(vals.last_commit_subject.clone())
            } else if vals.last_commit_subject.is_empty() {
                let cell = Cell::from(vals.last_commit_age.clone());
                if vals.is_old_commit {
                    cell.style(Style::default().add_modifier(Modifier::DIM))
                } else {
                    cell
                }
            } else {
                let age_style = if vals.is_old_commit {
                    Style::default().add_modifier(Modifier::DIM)
                } else {
                    Style::default()
                };
                Cell::from(Line::from(vec![
                    Span::styled(vals.last_commit_age.clone(), age_style),
                    Span::raw(format!(" {}", vals.last_commit_subject)),
                ]))
            }
        }
    }
}

/// Render the status cell with appropriate icon and color.
fn render_status_cell(
    wt: &super::state::WorktreeRow,
    tick: usize,
    final_frame: bool,
) -> Cell<'static> {
    match &wt.status {
        WorktreeStatus::Idle => Cell::from(Line::from(Span::styled(
            "waiting",
            Style::default().add_modifier(Modifier::DIM),
        ))),
        // Governor-held (#678): dim like Idle — deliberately not running,
        // nothing is wrong.
        WorktreeStatus::Throttled(label) => Cell::from(Line::from(Span::styled(
            label.clone(),
            Style::default().add_modifier(Modifier::DIM),
        ))),
        WorktreeStatus::Active(_) if final_frame => Cell::from(Line::from(vec![
            progress_span(tick, final_frame),
            " interrupted".dim(),
        ])),
        WorktreeStatus::Active(label) => Cell::from(Line::from(vec![
            progress_span(tick, final_frame),
            format!(" {label}").yellow(),
        ])),
        WorktreeStatus::Done(final_status) => {
            let word = final_status.word();
            match final_status {
                FinalStatus::Updated => Cell::from(Line::from(Span::styled(
                    format!("{CHECKMARK} {word}"),
                    Style::default().fg(Color::Green),
                ))),
                FinalStatus::UpToDate => Cell::from(Line::from(Span::styled(
                    format!("{CHECKMARK} {word}"),
                    Style::default().add_modifier(Modifier::DIM),
                ))),
                FinalStatus::Rebased => Cell::from(Line::from(Span::styled(
                    format!("{CHECKMARK} {word}"),
                    Style::default().fg(Color::Green),
                ))),
                FinalStatus::Conflict => Cell::from(Line::from(Span::styled(
                    format!("{CROSS} {word}"),
                    Style::default().fg(Color::Red),
                ))),
                FinalStatus::Diverged => Cell::from(Line::from(Span::styled(
                    format!("{SKIP} {word}"),
                    Style::default().fg(Color::Yellow),
                ))),
                FinalStatus::Skipped => Cell::from(Line::from(Span::styled(
                    format!("{SKIP} {word}"),
                    Style::default().fg(Color::Yellow),
                ))),
                FinalStatus::Dirty => Cell::from(Line::from(Span::styled(
                    format!("{SKIP} {word}"),
                    Style::default().fg(Color::Yellow),
                ))),
                FinalStatus::Pruned => {
                    if wt.hook_failed {
                        Cell::from(Line::from(Span::styled(
                            format!("{CROSS} {HOOK_FAILED}"),
                            Style::default().fg(Color::Red),
                        )))
                    } else if wt.hook_warned {
                        Cell::from(Line::from(vec![
                            Span::styled(
                                format!("{DASH} {word} "),
                                Style::default().fg(Color::Red),
                            ),
                            Span::styled("\u{26A0}", Style::default().fg(Color::Yellow)),
                        ]))
                    } else {
                        Cell::from(Line::from(Span::styled(
                            format!("{DASH} {word}"),
                            Style::default().fg(Color::Red),
                        )))
                    }
                }
                FinalStatus::Pushed => Cell::from(Line::from(Span::styled(
                    format!("{CHECKMARK} {word}"),
                    Style::default().fg(Color::Green),
                ))),
                FinalStatus::NoPushUpstream => Cell::from(Line::from(Span::styled(
                    format!("{SKIP} {word}"),
                    Style::default().fg(Color::Yellow),
                ))),
                FinalStatus::Failed => Cell::from(Line::from(Span::styled(
                    format!("{CROSS} {word}"),
                    Style::default().fg(Color::Red),
                ))),
            }
        }
    }
}

/// Format a hook sub-row as a full-width line (not constrained by table columns).
fn format_hook_line(
    sub: &super::state::HookSubRow,
    prefix: &str,
    tick: usize,
    final_frame: bool,
) -> Line<'static> {
    use super::state::HookSubStatus;

    let name = sub.hook_type.hook_name();
    let status_span = match &sub.status {
        HookSubStatus::Running => progress_span(tick, final_frame),
        HookSubStatus::Succeeded(d) => Span::styled(
            format!("{CHECKMARK} {}ms", d.as_millis()),
            Style::default().fg(Color::Green),
        ),
        HookSubStatus::Warned(d) => Span::styled(
            format!("\u{26A0} {}ms", d.as_millis()),
            Style::default().fg(Color::Yellow),
        ),
        HookSubStatus::Failed(d) => Span::styled(
            format!("{CROSS} {}ms", d.as_millis()),
            Style::default().fg(Color::Red),
        ),
    };

    let mut spans = vec![
        Span::styled(
            format!("  {prefix} "),
            Style::default().add_modifier(Modifier::DIM),
        ),
        Span::styled(
            format!("{name} "),
            Style::default().fg(Color::Indexed(styles::ACCENT_COLOR_INDEX)),
        ),
    ];
    // A recognized manager's identity (#753): the job sub-rows below are
    // its jobs — say whose. Dim, so it reads as provenance, not status.
    if let Some(manager) = &sub.manager {
        spans.push(Span::styled(
            format!("\u{b7} {manager} "),
            Style::default().add_modifier(Modifier::DIM),
        ));
    }
    spans.push(status_span);
    Line::from(spans)
}

/// Format a job sub-row as a full-width line with nested tree indentation.
///
/// Job lines are indented one level deeper than their parent hook line.
/// The tree prefix depends on whether the parent hook is last and whether
/// this job is last within its hook.
fn format_job_line(
    job: &super::state::JobSubRow,
    parent_hook_is_last: bool,
    job_is_last: bool,
    tick: usize,
    final_frame: bool,
) -> Line<'static> {
    let prefix = match (parent_hook_is_last, job_is_last) {
        (false, false) => "  \u{2502} \u{251C} ", // "  │ ├ "
        (false, true) => "  \u{2502} \u{2514} ",  // "  │ └ "
        (true, false) => "    \u{251C} ",         // "    ├ "
        (true, true) => "    \u{2514} ",          // "    └ "
    };

    let (status_span, name_style) = job_status_spans(&job.status, tick, final_frame);

    Line::from(vec![
        Span::styled(prefix, Style::default().add_modifier(Modifier::DIM)),
        Span::styled(format!("{} ", job.name), name_style),
        status_span,
    ])
}

/// The status glyph + name style shared by job sub-rows and their nested
/// manager children (#753) — one status vocabulary across both tiers.
fn job_status_spans(
    status: &super::state::JobSubStatus,
    tick: usize,
    final_frame: bool,
) -> (Span<'static>, Style) {
    use super::state::JobSubStatus;

    if final_frame && *status == JobSubStatus::Running {
        return (progress_span(tick, final_frame), Style::new().dim());
    }

    let (status_span, name_color) = match status {
        JobSubStatus::Running => (progress_span(tick, final_frame), Color::Yellow),
        JobSubStatus::DonePending => (
            // Finished running, verdict pending (#753): a neutral grey check,
            // no duration yet. Deliberately not green — the confirmed success
            // (with the official duration) lands with the summary's
            // `Succeeded`, and a job the summary reveals as failed flips this
            // grey check straight to red, having never claimed success.
            Span::styled(CHECKMARK.to_string(), Style::default().fg(Color::DarkGray)),
            Color::DarkGray,
        ),
        JobSubStatus::Succeeded(d) => (
            Span::styled(
                format!("{CHECKMARK} {}ms", d.as_millis()),
                Style::default().fg(Color::Green),
            ),
            Color::Green,
        ),
        JobSubStatus::Failed(d) => (
            Span::styled(
                format!("{CROSS} {}ms", d.as_millis()),
                Style::default().fg(Color::Red),
            ),
            Color::Red,
        ),
        JobSubStatus::Skipped { reason, .. } => {
            let text = if reason.is_empty() {
                format!("{SKIP} skipped")
            } else {
                format!("{SKIP} {reason}")
            };
            (
                Span::styled(text, Style::default().add_modifier(Modifier::DIM)),
                Color::Reset,
            )
        }
    };

    let name_style = if matches!(status, JobSubStatus::Skipped { .. }) {
        Style::default().add_modifier(Modifier::DIM)
    } else {
        Style::default().fg(name_color)
    };
    (status_span, name_style)
}

/// Format a nested manager child (#753): one tree tier under its parent job
/// line, same status vocabulary.
fn format_child_line(
    child: &super::state::ChildSubRow,
    parent_hook_is_last: bool,
    parent_job_is_last: bool,
    child_is_last: bool,
    tick: usize,
    final_frame: bool,
) -> Line<'static> {
    let hook_segment = if parent_hook_is_last {
        "    "
    } else {
        "  \u{2502} "
    };
    let job_segment = if parent_job_is_last {
        "  "
    } else {
        "\u{2502} "
    };
    let branch = if child_is_last {
        "\u{2514} "
    } else {
        "\u{251C} "
    };
    let prefix = format!("{hook_segment}{job_segment}{branch}");

    let (status_span, name_style) = job_status_spans(&child.status, tick, final_frame);

    Line::from(vec![
        Span::styled(prefix, Style::default().add_modifier(Modifier::DIM)),
        Span::styled(format!("{} ", child.name), name_style),
        status_span,
    ])
}

/// Extract the plain-text content for a column from pre-computed values.
fn column_plain_text(col: &Column, vals: &ColumnValues) -> String {
    match col {
        Column::BranchStatus => vals.status.clone(),
        Column::Name => vals.branch.clone(),
        Column::Path => vals.path.clone(),
        Column::Size => vals.size.clone(),
        Column::Base => vals.base.clone(),
        Column::Changes => vals.changes.clone(),
        Column::Remote => vals.remote.clone(),
        Column::Age => vals.branch_age.clone(),
        Column::Owner => vals.owner.clone(),
        Column::Hash => vals.hash.clone(),
        Column::LastCommit => {
            if vals.last_commit_age.is_empty() {
                vals.last_commit_subject.clone()
            } else if vals.last_commit_subject.is_empty() {
                vals.last_commit_age.clone()
            } else {
                format!("{} {}", vals.last_commit_age, vals.last_commit_subject)
            }
        }
        _ => String::new(),
    }
}

/// Build an overlay line for a pruned worktree row with continuous strikethrough.
///
/// Unlike per-cell styling (which leaves gaps at column separators), this
/// produces a single `Line` that spans all columns from Branch onwards so the
/// `CROSSED_OUT` modifier runs unbroken through the separator gaps, ending at
/// the last column's text boundary.
fn format_pruned_overlay(
    vals: &ColumnValues,
    columns: &[Column],
    constraints: &[Constraint],
) -> Line<'static> {
    let style = Style::default()
        .add_modifier(Modifier::CROSSED_OUT)
        .add_modifier(Modifier::DIM);

    let pruned_cols: Vec<_> = columns
        .iter()
        .zip(constraints.iter())
        .filter(|(col, _)| !matches!(col, Column::Status | Column::Annotation))
        .collect();

    if pruned_cols.is_empty() {
        return Line::from("");
    }

    let mut text = String::new();
    let last_idx = pruned_cols.len() - 1;

    for (i, (col, constraint)) in pruned_cols.iter().enumerate() {
        if i > 0 {
            text.push_str("  "); // matches column_spacing(2)
        }
        let col_text = column_plain_text(col, vals);
        if i < last_idx {
            // Pad intermediate columns to their resolved width so the
            // strikethrough spans the full column area.
            let width = match constraint {
                Constraint::Length(w) => *w as usize,
                _ => col_text.len(),
            };
            text.push_str(&format!("{col_text:<width$}"));
        } else {
            // Last column: end at the text boundary (no trailing padding).
            text.push_str(&col_text);
        }
    }

    Line::from(Span::styled(text, style))
}

/// Render the annotation cell.
///
/// Slot layout comes from [`AnnotationSlots`], shared with the plain table so
/// the two renderers cannot disagree about which sub-positions exist. This
/// only maps each glyph to a ratatui style and pads unfilled slots, keeping
/// markers in vertical columns down the table.
fn render_annotation_cell(info: &WorktreeInfo, slots: AnnotationSlots) -> Cell<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();

    for (i, glyph) in slots.glyphs(info).into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::raw(" "));
        }
        match glyph {
            None => spans.push(Span::raw(" ")),
            Some(glyph) => {
                let color = match glyph {
                    AnnotationGlyph::Current => Color::Cyan,
                    AnnotationGlyph::DefaultBranch => Color::LightMagenta,
                    AnnotationGlyph::Sandbox => Color::DarkGray,
                    // Operations and drift share the attention colour with
                    // the status column, and with the plain renderer's yellow.
                    AnnotationGlyph::Operation(_) | AnnotationGlyph::Drift => Color::Yellow,
                };
                spans.push(Span::styled(glyph.symbol(), Style::default().fg(color)));
            }
        }
    }

    Cell::from(Line::from(spans))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::sort::SortSpec;
    use crate::core::worktree::list::{Stat, WorktreeInfo};
    use crate::core::worktree::sync_dag::OperationPhase;
    use crate::output::tui::window::paint;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::widgets::Table;
    use ratatui::{Frame, Terminal};
    use std::path::PathBuf;

    fn render_table(state: &TuiState, frame: &mut Frame, area: Rect, final_frame: bool) {
        let sheet = table_sheet(state, area.width, final_frame);
        paint(&sheet.lines(), &sheet.widths, area, frame.buffer_mut());
    }

    fn render_footer(state: &TuiState, frame: &mut Frame, area: Rect, final_frame: bool) {
        frame.render_widget(footer_text(state, final_frame).dim(), area);
    }

    fn make_test_state(verbose: u8) -> TuiState {
        TuiState::new(
            Vec::<OperationPhase>::new(),
            vec![WorktreeInfo::empty("master")],
            PathBuf::from("/tmp/test"),
            PathBuf::from("/tmp/test"),
            Stat::Summary,
            verbose,
            None,
            false,
            None,
            None::<SortSpec>,
            true,
            false,
            crate::core::worktree::info_field::FieldSet::EMPTY,
        )
    }

    #[test]
    fn done_pending_job_renders_a_neutral_grey_check() {
        // #753: a flushed-but-unconfirmed manager job settles to a grey check
        // with no duration — deliberately NOT the green of a confirmed
        // success, which lands only with the summary's Succeeded.
        use crate::output::tui::state::JobSubStatus;
        use std::time::Duration;

        let (status_span, name_style) = job_status_spans(&JobSubStatus::DonePending, 0, false);
        assert_eq!(status_span.content, CHECKMARK);
        assert_eq!(status_span.style.fg, Some(Color::DarkGray));
        assert_ne!(
            status_span.style.fg,
            Some(Color::Green),
            "the interim settle must never borrow the reserved success green",
        );
        assert_eq!(name_style.fg, Some(Color::DarkGray));

        // Contrast: the confirmed success is green with its official duration.
        let (ok_span, _) = job_status_spans(
            &JobSubStatus::Succeeded(Duration::from_millis(2100)),
            0,
            false,
        );
        assert_eq!(ok_span.style.fg, Some(Color::Green));
        assert!(ok_span.content.contains("2100ms"));
    }

    #[test]
    fn loading_shimmer_cell_zero_width_returns_empty() {
        // Width-0 columns shouldn't paint anything.
        let backend = TestBackend::new(1, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let cell = loading_shimmer_cell(0, 0);
                let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(0)]);
                frame.render_widget(table, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), " ");
    }

    /// Render one cell into a tiny table and return the row's text.
    fn render_cell_text(cell: Cell<'static>, width: u16) -> (String, ratatui::buffer::Buffer) {
        let backend = TestBackend::new(width, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(width)]);
                frame.render_widget(table, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row: String = (0..width)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        (row, buffer)
    }

    /// The Changes cell must lead with `!N` — mirroring the blocking
    /// renderer's `format_head_status` — in both stat modes. Regression:
    /// conflicted files were split out of staged/unstaged and this cell was
    /// never taught the new bucket, so a conflict-only worktree rendered an
    /// empty cell on the default TTY renderer.
    #[test]
    fn changes_cell_leads_with_conflicts() {
        let mut info = WorktreeInfo::empty("feat");
        info.conflicted = 2;
        info.staged = 1;

        let (row, buffer) = render_cell_text(render_changes_cell(&info, Stat::Summary), 12);
        assert!(
            row.contains("!2 +1"),
            "summary mode leads with conflicts, separated: got {row:?}"
        );
        // Bold red separates blocking conflicts from plain-red unstaged.
        assert_eq!(buffer[(0, 0)].fg, Color::Red);
        assert!(buffer[(0, 0)].modifier.contains(Modifier::BOLD));

        // A conflict count is a file count, but it survives `--stat lines`
        // too — these files need a decision regardless of stat mode.
        let (row, _) = render_cell_text(render_changes_cell(&info, Stat::Lines), 12);
        assert!(
            row.contains("!2"),
            "lines mode keeps conflicts: got {row:?}"
        );
    }

    #[test]
    fn loading_shimmer_cell_fills_column_with_rectangle_chars() {
        // Render a skeleton cell and confirm every cell in the bar is the
        // BLACK RECTANGLE U+25AC glyph across the full assigned width.
        let backend = TestBackend::new(10, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let cell = loading_shimmer_cell(10, 0);
                let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(10)]);
                frame.render_widget(table, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..10)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(
            row.chars().all(|c| c == '\u{25AC}'),
            "skeleton bar should be all ▬, got {row:?}"
        );
    }

    #[test]
    fn loading_shimmer_cell_pulses_uniformly_across_phases() {
        // The whole bar should share one foreground color at any given tick,
        // and that color should differ across pulse phases.
        let render_at = |tick: usize| -> ratatui::style::Color {
            let backend = TestBackend::new(20, 1);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    let cell = loading_shimmer_cell(20, tick);
                    let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(20)]);
                    frame.render_widget(table, frame.area());
                })
                .unwrap();
            let buffer = terminal.backend().buffer().clone();
            // Confirm uniform fg across the bar.
            let first_fg = buffer[(0, 0)].fg;
            for x in 1..20 {
                assert_eq!(
                    buffer[(x, 0)].fg,
                    first_fg,
                    "skeleton bar should be uniform in color at x={x} (tick={tick})"
                );
            }
            first_fg
        };

        // Tick 0 (darkest) vs tick at the bright peak — different colors.
        let dark = render_at(0);
        let bright = render_at(SKELETON_BREATH_FRAMES / 2);
        assert_ne!(
            dark, bright,
            "skeleton bar should pulse across the breath (dark={dark:?}, bright={bright:?})"
        );
    }

    #[test]
    fn skeleton_pulse_color_traces_a_triangle_wave() {
        // At tick 0 we're at the darkest stop.
        assert_eq!(skeleton_pulse_color(0), SKELETON_GRAY_DARKEST);
        // At the half-cycle we're at the brightest stop.
        assert_eq!(
            skeleton_pulse_color(SKELETON_BREATH_FRAMES / 2),
            SKELETON_GRAY_BRIGHTEST
        );
        // At the end of the cycle we're back at darkest (modular).
        assert_eq!(
            skeleton_pulse_color(SKELETON_BREATH_FRAMES),
            SKELETON_GRAY_DARKEST
        );
        // Symmetry: ascending and descending halves visit the same brightness.
        let quarter = SKELETON_BREATH_FRAMES / 4;
        let three_quarter = SKELETON_BREATH_FRAMES * 3 / 4;
        assert_eq!(
            skeleton_pulse_color(quarter),
            skeleton_pulse_color(three_quarter),
            "triangle wave should be symmetric around the peak"
        );
    }

    #[test]
    fn render_footer_no_op_when_not_verbose() {
        let state = make_test_state(0);
        assert!(!state.show_hook_sub_rows);
        let backend = TestBackend::new(40, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_footer(&state, frame, frame.area(), false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        // All cells should be empty (default).
        for cell in buffer.content().iter() {
            assert_eq!(cell.symbol(), " ");
        }
    }

    #[test]
    fn render_footer_shows_inflight_and_elapsed_when_verbose() {
        let mut state = make_test_state(1);
        state.render_start_elapsed = std::time::Duration::from_millis(1234);
        let backend = TestBackend::new(60, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_footer(&state, frame, frame.area(), false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(row.contains("inflight:"), "row was: {row:?}");
        assert!(row.contains("elapsed:"), "row was: {row:?}");
        assert!(row.contains("1.2s"), "row was: {row:?}");
    }

    #[test]
    fn not_loaded_cell_renders_centered_em_dash_in_gray() {
        // The "didn't load" cell should be a single em-dash (U+2014) in
        // Color::Gray, centered within the column's assigned width via
        // leading spaces. Distinct from the breathing skeleton bar (full
        // width of U+25AC).
        let backend = TestBackend::new(5, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let cell = not_loaded_cell(5);
                let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(5)]);
                frame.render_widget(table, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..5)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(
            row.contains("\u{2014}"),
            "expected em-dash in row; got {row:?}"
        );
        // Em-dash should sit at index 2 (center of 5: left_pad = (5-1)/2 = 2).
        assert_eq!(
            buffer[(2, 0)].symbol(),
            "\u{2014}",
            "em-dash should be centered at index 2 for width 5; row was {row:?}"
        );
        assert_eq!(
            buffer[(2, 0)].fg,
            ratatui::style::Color::Gray,
            "em-dash should be Color::Gray for visibility"
        );
    }

    #[test]
    fn not_loaded_cell_zero_width_returns_empty() {
        // Width 0 must not panic and should render nothing.
        let backend = TestBackend::new(1, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let cell = not_loaded_cell(0);
                let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(0)]);
                frame.render_widget(table, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), " ");
    }

    #[test]
    fn render_cell_uses_not_loaded_when_cancelled_and_unfilled() {
        // For each loadable column, with is_cell_unloaded returning true,
        // the cell should render the dim em-dash, not the shimmer bar and
        // not an empty cell.
        use crate::core::worktree::info_field::FieldSet;
        use crate::output::format::{ColumnContext, compute_column_values};
        use crate::output::tui::state::WorktreeRow;

        let info = WorktreeInfo::empty("a");
        let wt = WorktreeRow::idle(info.clone());
        let ctx = ColumnContext {
            project_root: &PathBuf::from("/tmp"),
            cwd: &PathBuf::from("/tmp"),
            now: 0,
            stat: Stat::Lines,
            forge_prs: None,
            colors: true,
        };
        let vals = compute_column_values(&info, &ctx);

        let columns = [
            (Column::Size, FieldSet::SIZE),
            (Column::Base, FieldSet::BASE_AHEAD_BEHIND),
            (Column::Changes, FieldSet::CHANGES),
            (Column::Remote, FieldSet::REMOTE_AHEAD_BEHIND),
            (Column::Age, FieldSet::BRANCH_AGE),
            (Column::Owner, FieldSet::OWNER),
            (Column::Hash, FieldSet::LAST_COMMIT),
            (Column::LastCommit, FieldSet::LAST_COMMIT),
        ];

        for (col, _field) in columns {
            let backend = TestBackend::new(10, 1);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    let cell = render_cell(
                        &col,
                        &wt,
                        &vals,
                        0,
                        Stat::Lines,
                        10,
                        Default::default(),
                        |_fs| false, // not loading (cancelled implies collection_complete)
                        |_fs| true,  // is_cell_unloaded → true
                        |_fs| false, // not stale
                        |_fs| false, // not settled-stale
                        false,       // not the final frame
                    );
                    let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(10)]);
                    frame.render_widget(table, frame.area());
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (0..10)
                .map(|x| buffer[(x, 0)].symbol().to_string())
                .collect();
            assert!(
                row.contains("\u{2014}"),
                "column {col:?} should render em-dash when cancelled and unfilled; row was {row:?}"
            );
        }
    }

    #[test]
    fn render_cell_uses_value_when_received_even_if_cancelled() {
        // If the cell value is non-empty (received), is_cell_unloaded should
        // be false and the value should render. Guards against rendering
        // "—" over real data.
        use crate::output::format::{ColumnContext, compute_column_values};
        use crate::output::tui::state::WorktreeRow;

        let mut info = WorktreeInfo::empty("a");
        info.size_bytes = Some(1024);
        let wt = WorktreeRow::idle(info.clone());
        let ctx = ColumnContext {
            project_root: &PathBuf::from("/tmp"),
            cwd: &PathBuf::from("/tmp"),
            now: 0,
            stat: Stat::Lines,
            forge_prs: None,
            colors: true,
        };
        let vals = compute_column_values(&info, &ctx);

        let backend = TestBackend::new(10, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let cell = render_cell(
                    &Column::Size,
                    &wt,
                    &vals,
                    0,
                    Stat::Lines,
                    10,
                    Default::default(),
                    |_fs| false, // not loading
                    |_fs| false, // not unloaded — received
                    |_fs| false, // not stale
                    |_fs| false, // not settled-stale
                    false,       // not the final frame
                );
                let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(10)]);
                frame.render_widget(table, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..10)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(
            !row.contains("\u{2014}"),
            "received cell should render value, not em-dash; got {row:?}"
        );
        assert!(
            row.trim_end()
                .chars()
                .any(|c| c.is_ascii_digit() || c == 'B' || c == 'K'),
            "received Size cell should render numeric/unit value; got {row:?}"
        );
    }

    /// What `Esc` actually looks like (#826). The closures are bound to a real
    /// `LiveTable`, exactly as `render_table` wires them — hand-modelling them
    /// hides the ordering that makes this work, namely that a cell holding a
    /// value never reaches the `is_cell_unloaded` branch at all.
    #[test]
    fn abandoned_size_column_settles_the_cached_figure_and_marks_only_the_bare_cell() {
        use crate::core::worktree::info_field::FieldSet;

        let mut cached_info = WorktreeInfo::empty("cached");
        cached_info.size_bytes = Some(4096);
        let mut state = make_test_state(0);
        state.live = crate::output::tui::LiveTable::new(
            vec![cached_info, WorktreeInfo::empty("bare")],
            state.live.cfg,
        );
        state.live.abandon(FieldSet::DECORATIVE);

        let render_size_cell = |state: &TuiState, row_idx: usize| -> String {
            let wt = &state.live.rows[row_idx];
            let ctx = ColumnContext {
                project_root: &state.live.cfg.project_root,
                cwd: &state.live.cfg.cwd,
                now: chrono::Utc::now().timestamp(),
                stat: Stat::Summary,
                forge_prs: None,
                colors: true,
            };
            let vals = format::compute_column_values(&wt.info, &ctx);
            let backend = TestBackend::new(10, 1);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    let cell = render_cell(
                        &Column::Size,
                        wt,
                        &vals,
                        0,
                        Stat::Summary,
                        10,
                        Default::default(),
                        |fs| state.live.is_cell_loading(row_idx, fs),
                        |fs| state.live.is_cell_unloaded(row_idx, fs),
                        |fs| state.live.is_cell_stale(row_idx, fs),
                        |fs| state.live.is_cell_stale_settled(fs),
                        false, // NOT the final frame — settling must come from
                               // the abandon, not from the run ending.
                    );
                    let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(10)]);
                    frame.render_widget(table, frame.area());
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..10)
                .map(|x| buffer[(x, 0)].symbol().to_string())
                .collect()
        };

        let cached_row = state
            .live
            .rows
            .iter()
            .position(|r| r.info.name == "cached")
            .unwrap();
        let bare_row = state
            .live
            .rows
            .iter()
            .position(|r| r.info.name == "bare")
            .unwrap();

        // The cached figure survives Esc — that is the whole point.
        let cached = render_size_cell(&state, cached_row);
        assert!(
            cached.contains("4.0K") || cached.contains("4K"),
            "abandoning must keep the cached figure, not blank it; got {cached:?}"
        );
        assert!(
            !cached.contains('\u{2014}'),
            "a row with a cached size must never fall through to the em-dash; got {cached:?}"
        );
        assert!(
            !cached.contains('\u{25AC}'),
            "an abandoned cell must stop shimmering; got {cached:?}"
        );

        // A row that never had a cached figure has nothing to settle.
        let bare = render_size_cell(&state, bare_row);
        assert!(
            bare.contains('\u{2014}'),
            "a bare cell should render the didn't-load marker; got {bare:?}"
        );
    }

    /// The Pr column's third shape. Its loading state is table-wide and
    /// out-of-band (`forge_prs_loading` outlives the collectors), while its
    /// FORGE_REF *patch* is a local `git config` read that has long since
    /// landed. So on a cold forge cache an abandon leaves a cell that is
    /// neither shimmering, nor stale, nor unloaded — it renders blank, which
    /// is the honest reading: no PR association is known for this branch.
    ///
    /// Not reachable from the PTY suite: `gate_pr_column` drops the column
    /// outright for a repo with no forge remote, which is every test fixture.
    #[test]
    fn abandoned_pr_column_on_a_cold_cache_renders_blank() {
        use crate::core::worktree::info_field::FieldSet;

        let mut state = make_test_state(0);
        // Cold cache: the refresh is in flight and nothing was seeded.
        state.live.cfg.forge_prs_loading = true;
        assert!(state.live.is_cell_loading(0, FieldSet::FORGE_REF));
        // The cheap local ref read already landed, as it does in a real run.
        state.live.received_patches[0] |= FieldSet::FORGE_REF;
        state.live.abandon(FieldSet::DECORATIVE);

        let wt = &state.live.rows[0];
        let ctx = ColumnContext {
            project_root: &state.live.cfg.project_root,
            cwd: &state.live.cfg.cwd,
            now: chrono::Utc::now().timestamp(),
            stat: Stat::Summary,
            forge_prs: None,
            colors: true,
        };
        let vals = format::compute_column_values(&wt.info, &ctx);

        let backend = TestBackend::new(10, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                let cell = render_cell(
                    &Column::Pr,
                    wt,
                    &vals,
                    0,
                    Stat::Summary,
                    10,
                    Default::default(),
                    |fs| state.live.is_cell_loading(0, fs),
                    |fs| state.live.is_cell_unloaded(0, fs),
                    |fs| state.live.is_cell_stale(0, fs),
                    |fs| state.live.is_cell_stale_settled(fs),
                    false,
                );
                let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(10)]);
                frame.render_widget(table, frame.area());
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..10)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();

        assert_eq!(row.trim(), "", "expected a blank Pr cell; got {row:?}");
        assert!(
            !row.contains('\u{25AC}'),
            "an abandoned Pr cell must stop shimmering; got {row:?}"
        );
    }

    #[test]
    fn render_cell_size_stale_breathes_on_the_skeleton_ramp() {
        // A stale (persisted, not-yet-refreshed) Size cell renders its value —
        // never the shimmer, never an em-dash — breathing along the same
        // grayscale ramp and cadence as the loading skeleton, so it reads as
        // "real, and actively refreshing" rather than merely dim.
        use crate::output::format::{ColumnContext, compute_column_values};
        use crate::output::tui::state::WorktreeRow;

        let mut info = WorktreeInfo::empty("a");
        info.size_bytes = Some(1024);
        let wt = WorktreeRow::idle(info.clone());
        let ctx = ColumnContext {
            project_root: &PathBuf::from("/tmp"),
            cwd: &PathBuf::from("/tmp"),
            now: 0,
            stat: Stat::Summary,
            forge_prs: None,
            colors: true,
        };
        let vals = compute_column_values(&info, &ctx);

        // Render the Size cell, returning the row text and the foreground
        // color of its first painted glyph.
        let render_at = |tick: usize, stale: bool, final_frame: bool| -> (String, Color) {
            let backend = TestBackend::new(10, 1);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    let cell = render_cell(
                        &Column::Size,
                        &wt,
                        &vals,
                        tick,
                        Stat::Summary,
                        10,
                        Default::default(),
                        |_fs| false, // not loading
                        |_fs| false, // not unloaded
                        |_fs| stale,
                        |_fs| false, // settled-stale is exercised via `final_frame` here
                        final_frame,
                    );
                    let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(10)]);
                    frame.render_widget(table, frame.area());
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (0..10)
                .map(|x| buffer[(x, 0)].symbol().to_string())
                .collect();
            let first_glyph = (0..10)
                .find(|&x| buffer[(x, 0)].symbol().trim() != "")
                .expect("stale cell should paint at least one glyph");
            (row, buffer[(first_glyph, 0)].fg)
        };

        // The value is shown — not a shimmer bar, not an em-dash.
        let (row, dark) = render_at(0, true, false);
        assert!(
            !row.contains('\u{25AC}') && !row.contains('\u{2014}'),
            "stale cell must render the value, not a placeholder; got {row:?}"
        );
        assert!(
            row.trim_end()
                .chars()
                .any(|c| c.is_ascii_digit() || c == 'B' || c == 'K'),
            "stale Size cell should render the numeric/unit value; got {row:?}"
        );

        // It breathes across the exact skeleton ramp, at the exact cadence.
        let (_, bright) = render_at(SKELETON_BREATH_FRAMES / 2, true, false);
        assert_eq!(dark, Color::Indexed(SKELETON_GRAY_DARKEST));
        assert_eq!(bright, Color::Indexed(SKELETON_GRAY_BRIGHTEST));
        assert_ne!(
            dark, bright,
            "stale value should pulse across the breath (dark={dark:?}, bright={bright:?})"
        );

        // The final frame settles to the darkest phase instead of freezing
        // mid-breath — a value the walk never refreshed must not be left
        // looking fresh.
        let (_, settled) = render_at(SKELETON_BREATH_FRAMES / 2, true, true);
        assert_eq!(
            settled,
            Color::Indexed(SKELETON_GRAY_DARKEST),
            "final frame should settle the stale breath to its darkest phase"
        );

        // Once the fresh patch lands the cell is no longer stale: plain,
        // full-brightness text with no ramp color left behind.
        let (_, fresh) = render_at(SKELETON_BREATH_FRAMES / 2, false, false);
        assert_eq!(
            fresh,
            Color::Reset,
            "a superseded cell should render plain, with no lingering pulse"
        );
    }

    /// The PR column is the second consumer of the stale convention: a warm
    /// forge cache is stripped to identity while the refresh runs, so the
    /// number breathes until its fate lands and the colored value supersedes.
    #[test]
    fn render_cell_pr_stale_breathes_then_supersedes_to_its_status_color() {
        use crate::core::worktree::forge_ref::{
            CiStatus, ForgeBranchRef, ForgePrLookup, ForgeRefKind, PrDecoration, PrStatus,
        };
        use crate::output::format::{ColumnContext, compute_column_values};
        use crate::output::tui::state::WorktreeRow;

        let info = WorktreeInfo::empty("feat/x");
        let wt = WorktreeRow::idle(info.clone());

        // `status: None` is what `ForgePrLookup::identity_only` leaves behind
        // while a refresh is in flight — the number without its fate.
        let lookup = |status: Option<PrStatus>| {
            let mut l = ForgePrLookup::default();
            l.by_branch.insert(
                "feat/x".into(),
                PrDecoration {
                    r: ForgeBranchRef::new(ForgeRefKind::GithubPr, 42),
                    status,
                    url: None,
                    author: None,
                },
            );
            l
        };

        let render_at = |status: Option<PrStatus>,
                         tick: usize,
                         stale: bool,
                         settled: bool,
                         final_frame: bool|
         -> (String, Color) {
            let l = lookup(status);
            let ctx = ColumnContext {
                project_root: &PathBuf::from("/tmp"),
                cwd: &PathBuf::from("/tmp"),
                now: 0,
                stat: Stat::Summary,
                forge_prs: Some(&l),
                colors: true,
            };
            let vals = compute_column_values(&info, &ctx);
            let backend = TestBackend::new(12, 1);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    let cell = render_cell(
                        &Column::Pr,
                        &wt,
                        &vals,
                        tick,
                        Stat::Summary,
                        12,
                        Default::default(),
                        |_fs| false, // not loading — the cache has a value
                        |_fs| false, // not unloaded
                        |_fs| stale,
                        |_fs| settled,
                        final_frame,
                    );
                    let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(12)]);
                    frame.render_widget(table, frame.area());
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            let row: String = (0..12)
                .map(|x| buffer[(x, 0)].symbol().to_string())
                .collect();
            let first_glyph = (0..12)
                .find(|&x| buffer[(x, 0)].symbol().trim() != "")
                .expect("PR cell should paint at least one glyph");
            (row, buffer[(first_glyph, 0)].fg)
        };

        // Identity-only + refresh in flight: the real number, breathing.
        let (row, dark) = render_at(None, 0, true, false, false);
        assert!(
            row.contains("42"),
            "a stale PR cell shows its cached identity; got {row:?}"
        );
        let (_, bright) = render_at(None, SKELETON_BREATH_FRAMES / 2, true, false, false);
        assert_eq!(dark, Color::Indexed(SKELETON_GRAY_DARKEST));
        assert_eq!(bright, Color::Indexed(SKELETON_GRAY_BRIGHTEST));

        // The final frame settles it — an unrefreshed PR must not freeze
        // bright and read as a fresh, status-bearing value.
        let (_, settled) = render_at(None, SKELETON_BREATH_FRAMES / 2, true, false, true);
        assert_eq!(settled, Color::Indexed(SKELETON_GRAY_DARKEST));

        // A refresh that concluded without data settles the cell mid-run: the
        // number was never verified, so it keeps the muted ink — but nothing
        // is loading any more, so it stops moving well before the last frame.
        let (row, unrefreshed) = render_at(None, SKELETON_BREATH_FRAMES / 2, true, true, false);
        assert_eq!(
            unrefreshed,
            Color::Indexed(SKELETON_GRAY_DARKEST),
            "an unrefreshed identity holds at the muted end of the ramp"
        );
        assert!(
            row.contains("42"),
            "settling must not drop the cached identity; got {row:?}"
        );

        // Refresh landed: no longer stale, and the fate now carries the color.
        let (_, passing) = render_at(
            Some(PrStatus::Ci(CiStatus::Pass)),
            SKELETON_BREATH_FRAMES / 2,
            false,
            false,
            false,
        );
        assert_eq!(
            passing,
            Color::Green,
            "a superseded PR cell carries its status color, not the breath"
        );
    }

    #[test]
    fn render_footer_appends_cancelled_when_live_cancelled() {
        let mut state = make_test_state(1);
        state.render_start_elapsed = std::time::Duration::from_millis(1234);
        state.live.mark_cancelled();
        let backend = TestBackend::new(80, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_footer(&state, frame, frame.area(), false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(row.contains("cancelled"), "row was: {row:?}");
        assert!(row.contains("inflight:"), "row was: {row:?}");
    }

    /// Silence after a keypress reads as a broken key, and the essential cells
    /// Esc is still waiting on can take a while — so the acknowledgement must
    /// appear even in non-verbose mode, where there is otherwise no footer.
    #[test]
    fn render_footer_acknowledges_the_abandon_even_when_not_verbose() {
        let mut state = make_test_state(0);
        assert!(!state.show_hook_sub_rows, "precondition: not verbose");
        state
            .live
            .abandon(crate::core::worktree::info_field::FieldSet::DECORATIVE);

        let backend = TestBackend::new(80, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_footer(&state, frame, frame.area(), false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(row.contains("waiting for"), "row was: {row:?}");
        assert!(row.contains("esc again to exit"), "row was: {row:?}");
        // The verbose-only diagnostics stay verbose-only.
        assert!(!row.contains("inflight:"), "row was: {row:?}");
    }

    /// Once the run ends there is nothing left to wait for, and nothing an
    /// extra Esc could do — offering it would be a lie on the final frame.
    /// Both endings count: the abandon usually resolves by the essential cells
    /// landing, not by a cancel.
    #[test]
    fn render_footer_drops_the_abandon_line_once_collection_completes() {
        let mut state = make_test_state(0);
        state
            .live
            .abandon(crate::core::worktree::info_field::FieldSet::DECORATIVE);
        state.live.collection_complete = true;

        let backend = TestBackend::new(80, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_footer(&state, frame, frame.area(), false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(!row.contains("waiting for"), "row was: {row:?}");
        assert!(!row.contains("esc again"), "row was: {row:?}");
    }

    /// A second Esc ends the run, so the way-out offer goes with it. What is
    /// left is nothing at all: `cancelled` is a verbose-mode diagnostic, and a
    /// non-verbose Ctrl-C has never printed a footer — an abandon that ends in
    /// one must not start. Asserted through `footer_text` because that is what
    /// `footer_height` reads: a non-empty string here would reserve a row on
    /// the final frame and push the parked cursor out of the viewport.
    #[test]
    fn render_footer_drops_the_whole_line_once_cancelled_and_not_verbose() {
        let mut state = make_test_state(0);
        state
            .live
            .abandon(crate::core::worktree::info_field::FieldSet::DECORATIVE);
        state.live.mark_cancelled();
        assert_eq!(footer_text(&state, false), "");
        assert_eq!(footer_text(&state, true), "");
    }

    /// The verbose half is unchanged by the abandon work: `inflight` /
    /// `elapsed` still render, and `cancelled` still joins them.
    #[test]
    fn render_footer_keeps_the_verbose_diagnostics_when_cancelled_after_abandon() {
        let mut state = make_test_state(1);
        state.render_start_elapsed = std::time::Duration::from_millis(1234);
        state
            .live
            .abandon(crate::core::worktree::info_field::FieldSet::DECORATIVE);
        state.live.mark_cancelled();
        let text = footer_text(&state, false);
        assert!(text.contains("inflight:"), "text was: {text:?}");
        assert!(text.contains("cancelled"), "text was: {text:?}");
        assert!(!text.contains("esc again"), "text was: {text:?}");
    }

    /// The abandon line is transient: `footer_text` drops it on the final
    /// frame even while the run still looks unfinished, which is what keeps
    /// `footer_height` back at its pre-`Esc` value when `render` parks the
    /// cursor. Without this the cursor lands one row past the viewport
    /// `viewport_height` sized, and the shell prompt overwrites the footer.
    #[test]
    fn footer_text_drops_the_abandon_line_on_the_final_frame() {
        let mut state = make_test_state(0);
        state
            .live
            .abandon(crate::core::worktree::info_field::FieldSet::DECORATIVE);
        assert!(
            footer_text(&state, false).contains("esc again"),
            "precondition: the line shows mid-run"
        );
        assert_eq!(footer_text(&state, true), "");
    }

    /// The count is the footer's only progress signal, and `Esc` is exactly
    /// when it would freeze: the rows it counts are the ones whose SIZE patch
    /// is never coming. Masking the settled fields is what lets it fall.
    #[test]
    fn abandoned_fields_do_not_pin_the_inflight_count() {
        use crate::core::worktree::info_field::FieldSet;
        let mut state = make_test_state(0);
        state.live.abandon(FieldSet::DECORATIVE);
        // Everything the collector owed except the abandoned SIZE.
        state.live.received_patches[0] = FieldSet::ALL & !FieldSet::SIZE;
        assert_eq!(inflight_rows(&state), 0);
        // ... and a genuinely outstanding essential cell still counts.
        state.live.received_patches[0] = FieldSet::ALL & !FieldSet::SIZE & !FieldSet::CHANGES;
        assert_eq!(inflight_rows(&state), 1);
    }

    /// The count can legitimately reach zero before the completion sentinel
    /// fires. "waiting for 0 worktrees" is worse than silence; the way out
    /// still has to be offered.
    #[test]
    fn footer_offers_the_exit_without_a_zero_count() {
        use crate::core::worktree::info_field::FieldSet;
        let mut state = make_test_state(0);
        state.live.abandon(FieldSet::DECORATIVE);
        state.live.received_patches[0] = FieldSet::ALL & !FieldSet::SIZE;
        let text = footer_text(&state, false);
        assert!(!text.contains("waiting for"), "text was: {text:?}");
        assert!(text.contains("esc again to exit"), "text was: {text:?}");
    }

    #[test]
    fn render_footer_no_cancelled_suffix_when_not_cancelled() {
        let mut state = make_test_state(1);
        state.render_start_elapsed = std::time::Duration::from_millis(1234);
        // NOT calling mark_cancelled.
        let backend = TestBackend::new(80, 1);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_footer(&state, frame, frame.area(), false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row: String = (0..buffer.area.width)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        assert!(!row.contains("cancelled"), "row was: {row:?}");
    }

    /// Regression for #494: phased commands (sync/clone/prune/repo-remove)
    /// must render the full default column set at any terminal width that
    /// admits the minimum shrunk widths. A long branch name pushes the
    /// natural total over the constrained width — pre-fix, `select_columns`
    /// would have dropped LastCommit / Hash / Owner here; post-fix,
    /// `fit_widths_to_available` shrinks Branch instead and every column
    /// header is visible.
    ///
    /// At width=100 with all 11 columns at their minimum widths the table
    /// technically overflows by a few characters. That is the spec
    /// ("accept overflow rather than dropping data"). We verify header
    /// *presence* via substring match, not pixel-level fit.
    #[test]
    fn render_table_phased_keeps_all_default_columns_at_constrained_width() {
        let state = TuiState::new(
            vec![OperationPhase::Fetch],
            vec![WorktreeInfo::empty(
                "feature/long-branch-name-to-force-shrinking",
            )],
            PathBuf::from("/tmp/test"),
            PathBuf::from("/tmp/test"),
            Stat::Summary,
            0,
            None,
            false,
            None,
            None::<SortSpec>,
            true,
            false,
            crate::core::worktree::info_field::FieldSet::EMPTY,
        );
        let backend = TestBackend::new(100, 5);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_table(&state, frame, frame.area(), false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let header: String = (0..buffer.area.width)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        for label in [
            "Status", "Name", "Path", "Base", "Changes", "Remote", "Age", "Owner", "Hash", "Commit",
        ] {
            assert!(
                header.contains(label),
                "header at width 100 should contain {label:?}; got: {header:?}"
            );
        }
    }

    /// Contract for #494: phaseless (`daft list`) was never affected by
    /// `select_columns`, but pin the behavior. With `columns: None` the
    /// `ListColumn::list_defaults()` fallback should yield every default
    /// header — Branch through Commit — at a constrained width.
    #[test]
    fn render_table_phaseless_keeps_all_default_columns_at_constrained_width() {
        let state = TuiState::new(
            Vec::<OperationPhase>::new(),
            vec![WorktreeInfo::empty(
                "feature/long-branch-name-to-force-shrinking",
            )],
            PathBuf::from("/tmp/test"),
            PathBuf::from("/tmp/test"),
            Stat::Summary,
            0,
            None,
            false,
            None,
            None::<SortSpec>,
            true,
            false,
            crate::core::worktree::info_field::FieldSet::EMPTY,
        );
        let backend = TestBackend::new(100, 5);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_table(&state, frame, frame.area(), false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let header: String = (0..buffer.area.width)
            .map(|x| buffer[(x, 0)].symbol().to_string())
            .collect();
        for label in [
            "Name", "Path", "Base", "Changes", "Remote", "Age", "Owner", "Commit",
        ] {
            assert!(
                header.contains(label),
                "header at width 100 should contain {label:?}; got: {header:?}"
            );
        }
    }

    /// Regression for #501. Three worktrees of 5 GiB each give a TOTAL of
    /// 15 GiB → "15.0G" (5 chars), wider than each per-row "5.0G" (4 chars).
    /// Pre-fix, `column_content_width` only saw data rows, so the column was
    /// allocated 4 chars and the TOTAL summary cell rendered as "15.0" — the
    /// unit suffix was silently truncated. This test pins that the full
    /// "15.0G" string appears in the rendered buffer.
    #[test]
    fn render_table_size_column_total_fits_when_wider_than_data() {
        let mut wts: Vec<WorktreeInfo> = (0..3)
            .map(|i| {
                let mut info = WorktreeInfo::empty(&format!("feat/branch{i}"));
                info.size_bytes = Some(5 * 1024 * 1024 * 1024); // 5 GiB
                info
            })
            .collect();
        // First worktree is the current one (so it gets a path).
        wts[0].path = Some(PathBuf::from("/tmp/test/feat/branch0"));

        let state = TuiState::new(
            Vec::<OperationPhase>::new(),
            wts,
            PathBuf::from("/tmp/test"),
            PathBuf::from("/tmp/test"),
            Stat::Summary,
            0,
            Some(vec![Column::Name, Column::Path, Column::Size]),
            true,
            None,
            None::<SortSpec>,
            true,
            false,
            crate::core::worktree::info_field::FieldSet::EMPTY,
        );

        // 80 cols is plenty wide — no shrinking forced. The bug being tested
        // is about natural-width sizing, not about narrow-terminal behavior.
        let backend = TestBackend::new(80, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                render_table(&state, frame, frame.area(), false);
            })
            .unwrap();
        let buffer = terminal.backend().buffer();

        // Sweep all rows for "15.0G" — the summary row position depends on
        // header + 3 data rows + separator, but pinning the row index would
        // be brittle. The full string only ever appears in the TOTAL cell.
        let full_buffer: String = (0..buffer.area.height)
            .flat_map(|y| {
                (0..buffer.area.width)
                    .map(move |x| buffer[(x, y)].symbol().to_string())
                    .chain(std::iter::once("\n".to_string()))
            })
            .collect();
        assert!(
            full_buffer.contains("15.0G"),
            "TOTAL summary should render full \"15.0G\" — got buffer:\n{full_buffer}"
        );
        assert!(
            !full_buffer.contains("15.0 ") && !full_buffer.contains("15.0\n"),
            "TOTAL must not render as truncated \"15.0\" — got buffer:\n{full_buffer}"
        );
    }

    /// Rows the abandoned walk never measured contribute nothing to the TOTAL,
    /// and unlike Ctrl-C the run then ends normally — final frame, exit 0 — so
    /// an unmarked short number reads as the answer. `≥` says it is a floor.
    /// The unmarked case is asserted alongside it, so the marker cannot start
    /// appearing on ordinary complete runs.
    #[test]
    fn abandoned_walk_marks_the_size_total_as_a_floor() {
        use crate::core::worktree::info_field::FieldSet;

        let total_for = |measured: usize, abandon: bool| -> String {
            let wts: Vec<WorktreeInfo> = (0..3)
                .map(|i| {
                    let mut info = WorktreeInfo::empty(&format!("feat/branch{i}"));
                    if i < measured {
                        info.size_bytes = Some(5 * 1024 * 1024 * 1024); // 5 GiB
                    }
                    info
                })
                .collect();
            let mut state = TuiState::new(
                Vec::<OperationPhase>::new(),
                wts,
                PathBuf::from("/tmp/test"),
                PathBuf::from("/tmp/test"),
                Stat::Summary,
                0,
                Some(vec![Column::Name, Column::Path, Column::Size]),
                true,
                None,
                None::<SortSpec>,
                true,
                false,
                FieldSet::EMPTY,
            );
            if abandon {
                state.live.abandon(FieldSet::DECORATIVE);
            }
            let backend = TestBackend::new(80, 8);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| {
                    render_table(&state, frame, frame.area(), false);
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..buffer.area.height)
                .flat_map(|y| {
                    (0..buffer.area.width)
                        .map(move |x| buffer[(x, y)].symbol().to_string())
                        .chain(std::iter::once("\n".to_string()))
                })
                .collect()
        };

        let abandoned = total_for(2, true);
        assert!(
            abandoned.contains("\u{2265}10.0G"),
            "a partial abandoned total must read as a floor — got:\n{abandoned}"
        );

        // Every row measured: the sum is the sum, abandon or not.
        let complete = total_for(3, true);
        assert!(
            complete.contains("15.0G") && !complete.contains('\u{2265}'),
            "a complete total must not be marked — got:\n{complete}"
        );

        // And the marker is the abandon's, not "some row has no size": a run
        // still streaming shows a climbing total, which is visibly partial.
        let streaming = total_for(2, false);
        assert!(
            streaming.contains("10.0G") && !streaming.contains('\u{2265}'),
            "an in-flight total must not be marked — got:\n{streaming}"
        );

        // Nothing measured: a zero sum formats as "<1K", and "≥<1K" is a
        // double inequality that claims nothing. The cells read `—` here, and
        // so does the total.
        let nothing = total_for(0, true);
        assert!(
            nothing.contains(DASH) && !nothing.contains("<1K"),
            "an unmeasured total must read as unknown, not as a floor under 1K — got:\n{nothing}"
        );
    }

    /// The annotation cell and the annotation column's width are computed
    /// from the same slot set, so a glyph can never render into space the
    /// layout did not reserve (or leave a ragged gap where it did).
    #[test]
    fn annotation_cell_width_matches_the_slot_layout() {
        use crate::git::op_state::OpKind;

        let mut current = WorktreeInfo::empty("here");
        current.is_current = true;
        let mut default = WorktreeInfo::empty("main");
        default.is_default_branch = true;
        let mut rebasing = WorktreeInfo::empty("feat/x");
        rebasing.op = Some(OpKind::Rebase);

        // Every combination of rows that can occur, from "nothing to say" up
        // to all three slots in play.
        let cases: Vec<Vec<WorktreeInfo>> = vec![
            vec![WorktreeInfo::empty("plain")],
            vec![current.clone()],
            vec![rebasing.clone()],
            vec![current.clone(), default.clone()],
            vec![current.clone(), default.clone(), rebasing.clone()],
        ];

        for rows in cases {
            let slots = AnnotationSlots::for_rows(&rows);
            let expected = slots.width();

            for info in &rows {
                let backend = TestBackend::new(16, 1);
                let mut terminal = Terminal::new(backend).unwrap();
                let cell = render_annotation_cell(info, slots);
                terminal
                    .draw(|frame| {
                        let table =
                            Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(16)]);
                        frame.render_widget(table, frame.area());
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let rendered: String = (0..16).map(|x| buffer[(x, 0)].symbol()).collect();

                assert_eq!(
                    rendered.trim_end().chars().count(),
                    expected.min(rendered.trim_end().chars().count()),
                    "row {:?} rendered {rendered:?}, wider than the {expected}-wide column",
                    info.name
                );
                assert!(
                    rendered.chars().count() >= expected,
                    "row {:?} rendered {rendered:?}, narrower than {expected}",
                    info.name
                );
            }
        }
    }

    /// A rebasing worktree paints its operation glyph, and a plain row in the
    /// same run pads the slot instead of shifting the columns after it.
    #[test]
    fn the_operation_glyph_reaches_the_annotation_cell() {
        use crate::git::op_state::OpKind;

        let mut rebasing = WorktreeInfo::empty("feat/x");
        rebasing.op = Some(OpKind::Rebase);
        let plain = WorktreeInfo::empty("main");
        let rows = vec![rebasing.clone(), plain.clone()];
        let slots = AnnotationSlots::for_rows(&rows);

        let draw = |info: &WorktreeInfo| {
            let backend = TestBackend::new(8, 1);
            let mut terminal = Terminal::new(backend).unwrap();
            let cell = render_annotation_cell(info, slots);
            terminal
                .draw(|frame| {
                    let table = Table::new(vec![Row::new(vec![cell])], &[Constraint::Length(8)]);
                    frame.render_widget(table, frame.area());
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..8)
                .map(|x| buffer[(x, 0)].symbol().to_string())
                .collect::<String>()
        };

        assert!(
            draw(&rebasing).contains(OpKind::Rebase.symbol()),
            "the rebase glyph must render"
        );
        assert!(
            draw(&plain).trim().is_empty(),
            "a row with no operation leaves its slot blank, not shifted"
        );
    }

    // ── The summary line ────────────────────────────────────────────────

    /// Rows of the given kinds and statuses, in a phased command when there
    /// are any statuses to show.
    fn counted(rows: Vec<(EntryKind, WorktreeStatus)>, phased: bool, size: bool) -> TuiState {
        let infos = rows.iter().enumerate().map(|(i, (kind, _))| WorktreeInfo {
            kind: *kind,
            ..WorktreeInfo::empty(&format!("w{i:02}"))
        });
        let mut columns = vec![Column::Name];
        if size {
            columns.push(Column::Size);
        }
        let mut state = TuiState::new(
            vec![OperationPhase::Prune; usize::from(phased)],
            infos.collect(),
            PathBuf::from("/tmp/test"),
            PathBuf::from("/tmp/test"),
            Stat::Summary,
            0,
            Some(columns),
            true,
            None,
            None::<SortSpec>,
            false,
            false,
            crate::core::worktree::info_field::FieldSet::EMPTY,
        );
        for (row, (_, status)) in state.live.rows.iter_mut().zip(rows) {
            row.status = status;
        }
        state
    }

    fn foot(state: &TuiState, width: u16, final_frame: bool) -> Vec<String> {
        let sheet = sheet(state, width, final_frame);
        let start = sheet.head.len() + sheet.body.len();
        let mut out = Vec::new();
        sheet.print(width, &mut out).unwrap();
        let text = console::strip_ansi_codes(std::str::from_utf8(&out).unwrap()).into_owned();
        text.split("\r\n").skip(start).map(str::to_string).collect()
    }

    fn done(status: FinalStatus) -> (EntryKind, WorktreeStatus) {
        (EntryKind::Worktree, WorktreeStatus::Done(status))
    }

    #[test]
    fn a_listing_ends_with_its_rows_by_kind() {
        let kinds = [EntryKind::Worktree, EntryKind::Worktree, EntryKind::ForgePr];
        let rows = || kinds.map(|kind| (kind, WorktreeStatus::Idle)).to_vec();
        let line = "2 worktrees \u{b7} 1 open PR";
        assert_eq!(
            foot(&counted(rows(), false, false), 80, true),
            ["", line, ""]
        );
        // A size total sits between the blank line and the counts.
        let with_total = foot(&counted(rows(), false, true), 80, true);
        assert_eq!(with_total[0], "");
        assert!(with_total[1].ends_with("<1K"), "{with_total:?}");
        assert_eq!(with_total[2..], [line, ""]);
    }

    #[test]
    fn an_operation_ends_with_what_became_of_its_rows() {
        let mut state = counted(
            vec![
                done(FinalStatus::Failed),
                done(FinalStatus::UpToDate),
                done(FinalStatus::Pruned),
                done(FinalStatus::UpToDate),
                done(FinalStatus::Pruned),
                (
                    EntryKind::LocalBranch,
                    WorktreeStatus::Done(FinalStatus::Pruned),
                ),
                (EntryKind::Worktree, WorktreeStatus::Idle),
                (
                    EntryKind::Worktree,
                    WorktreeStatus::Active("pruning".into()),
                ),
                (
                    EntryKind::Worktree,
                    WorktreeStatus::Throttled("held".into()),
                ),
            ],
            true,
            false,
        );
        state.live.rows[4].hook_failed = true;
        // A row can finish with a hook that failed without being pruned.
        state.live.rows[1].hook_failed = true;
        let so_far = "8 worktrees \u{b7} 1 branch \u{b7} 2 up to date \u{b7} 2 pruned \u{b7} 1 hook failed \u{b7} 1 failed";
        assert_eq!(foot(&state, 120, false)[1], so_far);
        assert_eq!(
            foot(&state, 120, true)[1],
            format!("{so_far} \u{b7} 3 unfinished")
        );
    }

    /// The Status column and the summary use the same words, for every one.
    #[test]
    fn every_outcome_is_counted_in_the_status_columns_words() {
        use FinalStatus::*;
        let all = [
            UpToDate,
            Updated,
            Rebased,
            Pushed,
            Pruned,
            Diverged,
            Skipped,
            Dirty,
            NoPushUpstream,
            Conflict,
            Failed,
        ];
        for status in all {
            let state = counted(vec![done(status.clone())], true, false);
            let line = &foot(&state, 80, true)[1];
            assert_eq!(*line, format!("1 worktree \u{b7} 1 {}", status.word()));
            let mut out = Vec::new();
            sheet(&state, 80, true).print(80, &mut out).unwrap();
            let out = String::from_utf8(out).unwrap();
            assert_eq!(out.matches(status.word()).count(), 2, "{status:?}: {out}");
        }
    }

    #[test]
    fn only_failed_stands_out_in_the_summary() {
        let rows = vec![
            done(FinalStatus::UpToDate),
            done(FinalStatus::Conflict),
            done(FinalStatus::Failed),
        ];
        for span in summary_spans(&counted(rows, true, false), true) {
            let red = span.style.fg == Some(Color::Red);
            let dim = span.style.add_modifier.contains(Modifier::DIM);
            let failed = span.content == "1 failed";
            assert_eq!((red, dim), (failed, !failed), "{span:?}");
        }
    }

    /// Cut off at the edge it would lose its end, which is where failures are.
    #[test]
    fn a_summary_that_does_not_fit_breaks_between_counts() {
        let rows = vec![done(FinalStatus::UpToDate), done(FinalStatus::Failed)];
        let state = counted(rows, true, false);
        assert_eq!(
            foot(&state, 37, true)[1..],
            ["2 worktrees \u{b7} 1 up to date \u{b7} 1 failed", ""]
        );
        assert_eq!(
            foot(&state, 36, true)[1..],
            ["2 worktrees \u{b7} 1 up to date", "1 failed", ""]
        );
        assert_eq!(
            foot(&state, 12, true)[1..],
            ["2 worktrees", "1 up to date", "1 failed", ""]
        );
    }

    #[test]
    fn the_verbose_footer_comes_after_the_summary() {
        let mut state = counted(vec![done(FinalStatus::UpToDate)], true, false);
        state.show_hook_sub_rows = true;
        let foot = foot(&state, 80, true);
        assert_eq!(foot[..2], ["", "1 worktree \u{b7} 1 up to date"]);
        assert!(foot[2].starts_with(" inflight"), "{foot:?}");
    }
}
