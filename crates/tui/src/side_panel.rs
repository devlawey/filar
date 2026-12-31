//! Shared side-panel state (#431).
//!
//! One panel with switchable content instead of one more independent
//! overlay: whatever the panel shows, `^J` opens/focuses it and `Esc` closes
//! it — `Esc` does not change meaning with the content. Operations
//! (background jobs, later fleet operations) are the first content; the
//! fleet summary (#438) plugs in as another [`PanelContent`] variant.
//!
//! Layout rule: on a terminal at least [`SIDE_PANEL_MIN_TOTAL_WIDTH`] columns
//! wide the panel is docked next to the feed whenever it has something to
//! show, so jobs can be watched while working — until the user closes it
//! (#811): then it stays away until `^J`. Below the
//! threshold it would squeeze the feed, so it becomes a drawer that slides
//! out over the feed on `^J` and back on `Esc`.

use crate::ops::Operation;

/// Narrowest terminal (in columns) on which the panel docks permanently.
/// At 80 columns the feed keeps its full width and the panel is a drawer.
pub const SIDE_PANEL_MIN_TOTAL_WIDTH: u16 = 120;

/// Width of the docked panel.
pub const SIDE_PANEL_WIDTH: u16 = 40;

/// Width of the docked panel when it shows the fleet summary (#438): a
/// difference table needs more room than a job tree, and on a terminal
/// wide enough to dock the feed still keeps 64+ columns.
pub const FLEET_PANEL_WIDTH: u16 = 56;

/// What the side panel currently shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanelContent {
    /// Operations → hosts tree with the selected host's output tail.
    #[default]
    Operations,
    /// The fleet's difference table (#438): groups of agreeing hosts with
    /// a sample answer, then the hosts without one. Shown in the fleet
    /// layer once an operation has run.
    FleetSummary,
}

/// One selectable row of the fleet summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryRow {
    /// A group of agreeing hosts (index into the view's groups).
    Group(usize),
    /// A host without a value (index into the view's dropped hosts).
    Dropped(usize),
}

/// Selectable rows of a fleet summary: every group, then every host that
/// has no value — listed apart, so "no contact" or "n/a" is never lost.
pub fn summary_rows(view: &filar_agent::fleet_view::FleetView) -> Vec<SummaryRow> {
    // A canary's stage 2 (#705) lists the canary as not asked; it has its
    // own section above, so it is not a row of its own here.
    let canary = view.canary.as_ref().map(|c| c.host.as_str());
    (0..view.groups.len())
        .map(SummaryRow::Group)
        .chain(
            (0..view.dropped.len())
                .filter(|d| Some(view.dropped[*d].host.as_str()) != canary)
                .map(SummaryRow::Dropped),
        )
        .collect()
}

/// One selectable row of the operations tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeRow {
    /// An operation header (index into the operation list).
    Operation(usize),
    /// A host under an operation: `(operation, host)`.
    Host(usize, usize),
}

impl TreeRow {
    /// The `(operation, host)` whose output a selection on this row shows.
    /// An operation row shows its first host.
    pub fn target(self) -> (usize, usize) {
        match self {
            TreeRow::Operation(op) => (op, 0),
            TreeRow::Host(op, host) => (op, host),
        }
    }
}

/// Flatten operations into tree rows: each operation followed by its hosts.
pub fn tree_rows(ops: &[Operation]) -> Vec<TreeRow> {
    let mut rows = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        rows.push(TreeRow::Operation(i));
        for h in 0..op.hosts.len() {
            rows.push(TreeRow::Host(i, h));
        }
    }
    rows
}

/// State of the shared side panel.
#[derive(Debug, Clone, Default)]
pub struct SidePanel {
    /// What the panel shows.
    pub content: PanelContent,
    /// Opened with `^J`: the panel has keyboard focus, and on a narrow
    /// terminal it is slid out over the feed.
    pub open: bool,
    /// Contents the user closed (#811): not docked again until `^J`, however
    /// much they still have to show.
    dismissed: Vec<PanelContent>,
    /// Selected tree row.
    pub selected: usize,
    /// Fleet-summary groups shown in full rather than as one clamped line
    /// (#438). Cleared when a new operation's summary arrives.
    pub expanded: std::collections::BTreeSet<usize>,
    /// Extra lines the fleet summary is scrolled by (`PgUp`/`PgDn`), on top
    /// of keeping the selected row in view — so an expanded answer taller
    /// than the panel can be read to the end. Reset when the selection moves.
    pub scroll: usize,
}

impl SidePanel {
    /// `^J`: open (focus) the panel showing `content`, or close it if
    /// already open.
    pub fn toggle(&mut self, content: PanelContent) {
        if !self.close(content) {
            self.open = true;
            self.restore(content);
        }
    }

    /// `Esc`: close the panel showing `content` and keep it off the screen,
    /// docked or not (#811). Returns whether anything changed, so the caller
    /// can let `Esc` fall through when the panel was not open.
    pub fn close(&mut self, content: PanelContent) -> bool {
        let was_open = std::mem::replace(&mut self.open, false);
        if was_open && !self.dismissed.contains(&content) {
            self.dismissed.push(content);
        }
        was_open
    }

    /// Let `content` dock again after it was closed (#811).
    pub fn restore(&mut self, content: PanelContent) {
        self.dismissed.retain(|c| *c != content);
    }

    /// Move the selection by `delta` rows within `rows` rows.
    pub fn move_selection(&mut self, delta: isize, rows: usize) {
        self.scroll = 0;
        if rows == 0 {
            self.selected = 0;
            return;
        }
        let max = rows as isize - 1;
        self.selected = (self.selected as isize + delta).clamp(0, max) as usize;
    }

    /// Expand a collapsed fleet-summary group, or collapse an expanded one.
    pub fn toggle_expanded(&mut self, group: usize) {
        if !self.expanded.remove(&group) {
            self.expanded.insert(group);
        }
    }

    /// Keep the selection within `rows` after the content changed.
    pub fn clamp(&mut self, rows: usize) {
        self.selected = self.selected.min(rows.saturating_sub(1));
    }

    /// Whether the panel is drawn on a terminal `width` columns wide,
    /// given what it would show and whether there is any of it.
    pub fn visible(&self, width: u16, content: PanelContent, has_content: bool) -> bool {
        self.open || (docks(width) && has_content && !self.dismissed.contains(&content))
    }
}

/// Whether a terminal this wide docks the panel permanently.
pub fn docks(width: u16) -> bool {
    width >= SIDE_PANEL_MIN_TOTAL_WIDTH
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::SessionId;
    use crate::ops::{HostOpState, OpHost};

    fn op(hosts: usize) -> Operation {
        Operation {
            session: SessionId(1),
            id: "job-1".into(),
            label: "x".into(),
            about: String::new(),
            hosts: (0..hosts)
                .map(|i| OpHost {
                    name: format!("h{i}"),
                    state: HostOpState::Running,
                    exit_code: None,
                    tail: String::new(),
                    stale: false,
                    settled: true,
                    times: None,
                })
                .collect(),
        }
    }

    #[test]
    fn tree_lists_each_operation_then_its_hosts() {
        let rows = tree_rows(&[op(1), op(2)]);
        assert_eq!(
            rows,
            vec![
                TreeRow::Operation(0),
                TreeRow::Host(0, 0),
                TreeRow::Operation(1),
                TreeRow::Host(1, 0),
                TreeRow::Host(1, 1),
            ]
        );
        assert_eq!(rows[2].target(), (1, 0));
        assert_eq!(rows[4].target(), (1, 1));
    }

    #[test]
    fn docked_on_wide_drawer_on_narrow() {
        let ops = PanelContent::Operations;
        let mut p = SidePanel::default();
        assert!(p.visible(160, ops, true), "wide + content: docked");
        assert!(!p.visible(160, ops, false), "wide + nothing to show: no space taken");
        assert!(!p.visible(80, ops, true), "80 columns: the feed keeps its width");
        p.toggle(ops);
        assert!(p.visible(80, ops, true), "^J slides the drawer out");
        assert!(p.visible(160, ops, false), "^J shows the panel even when empty");
        assert!(p.close(ops));
        assert!(!p.visible(80, ops, true));
        assert!(!p.close(ops), "second Esc is not the panel's");
    }

    /// #811: closing hides a docked panel too, and only what was closed.
    #[test]
    fn a_closed_panel_stays_hidden_until_reopened() {
        let (ops, fleet) = (PanelContent::Operations, PanelContent::FleetSummary);
        let mut p = SidePanel::default();
        assert!(!p.close(ops), "no focus: Esc is not the panel's");
        assert!(p.visible(160, ops, true), "and hides nothing");
        for by_esc in [true, false] {
            p.toggle(ops);
            if by_esc {
                p.close(ops);
            } else {
                p.toggle(ops);
            }
            assert!(!p.visible(160, ops, true));
            assert!(p.visible(160, fleet, true), "the other content is not affected");
        }
        p.toggle(ops);
        assert!(p.visible(160, ops, true));
    }

    #[test]
    fn selection_is_clamped() {
        let mut p = SidePanel::default();
        p.move_selection(5, 3);
        assert_eq!(p.selected, 2);
        p.move_selection(-10, 3);
        assert_eq!(p.selected, 0);
        p.selected = 4;
        p.clamp(2);
        assert_eq!(p.selected, 1);
        p.clamp(0);
        assert_eq!(p.selected, 0);
    }
}
