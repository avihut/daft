//! The counts that end a table: `60 worktrees · 4 branches · 3 open PRs`.

use crate::core::worktree::list::EntryKind;
use std::io::IsTerminal;

pub const SEPARATOR: &str = " \u{b7} ";

/// A count in words. A count of none goes without saying.
fn count(n: usize, one: &str, many: &str) -> Option<String> {
    match n {
        0 => None,
        1 => Some(format!("1 {one}")),
        n => Some(format!("{n} {many}")),
    }
}

/// A worktree table's rows by kind, since they aren't all worktrees.
pub fn kinds(rows: impl Iterator<Item = EntryKind>) -> Vec<String> {
    let rows: Vec<EntryKind> = rows.collect();
    [
        (EntryKind::Worktree, "worktree", "worktrees"),
        (EntryKind::LocalBranch, "branch", "branches"),
        (EntryKind::RemoteBranch, "remote branch", "remote branches"),
        (EntryKind::ForgePr, "open PR", "open PRs"),
    ]
    .into_iter()
    .filter_map(|(kind, one, many)| count(rows.iter().filter(|k| **k == kind).count(), one, many))
    .collect()
}

/// A repo table's rows, and the worktrees listed under them.
pub fn repositories(live: usize, removed: usize, worktrees: usize) -> Vec<String> {
    [
        count(live, "repository", "repositories"),
        count(removed, "removed", "removed"),
        count(worktrees, "worktree", "worktrees"),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// End a table printed to stdout with its counts. Only in a terminal: what
/// reads a pipe gets the rows and nothing else. The blank line that sets it
/// apart is already there when the table ends with a size total.
pub fn print(parts: &[String], after_total: bool) {
    if parts.is_empty() || !std::io::stdout().is_terminal() {
        return;
    }
    if !after_total {
        println!();
    }
    let line = parts.join(SEPARATOR);
    if crate::styles::colors_enabled() {
        println!(" {}", crate::styles::dim(&line));
    } else {
        println!(" {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_are_counted_apart_in_display_order() {
        use EntryKind::{ForgePr, LocalBranch, RemoteBranch, Worktree};
        let of = |rows: &[EntryKind]| kinds(rows.iter().copied()).join(SEPARATOR);
        assert_eq!(
            of(&[
                ForgePr,
                Worktree,
                RemoteBranch,
                LocalBranch,
                Worktree,
                ForgePr,
                LocalBranch,
                RemoteBranch
            ]),
            "2 worktrees · 2 branches · 2 remote branches · 2 open PRs"
        );
        assert_eq!(
            of(&[Worktree, LocalBranch, RemoteBranch, ForgePr]),
            "1 worktree · 1 branch · 1 remote branch · 1 open PR"
        );
        assert_eq!(of(&[Worktree, ForgePr]), "1 worktree · 1 open PR");
        assert_eq!(of(&[]), "");
    }

    #[test]
    fn repositories_count_the_live_ones_first() {
        let of = |live, removed, worktrees| repositories(live, removed, worktrees).join(SEPARATOR);
        assert_eq!(of(12, 2, 0), "12 repositories · 2 removed");
        assert_eq!(of(1, 0, 1), "1 repository · 1 worktree");
        assert_eq!(of(0, 1, 0), "1 removed");
    }
}
