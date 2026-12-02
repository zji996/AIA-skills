use crate::colab::{format_idle_reason_detail, ColabState};
use crate::data::extract_result_excerpt;
use crate::gpu::GpuState;
use crate::model::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusPane {
    List,
    Detail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewTab {
    Work,
    Overview,
    Quota,
    Events,
}

impl ViewTab {
    pub const ALL: [ViewTab; 4] = [
        ViewTab::Overview,
        ViewTab::Work,
        ViewTab::Quota,
        ViewTab::Events,
    ];

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&t| t == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&t| t == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverviewFocus {
    Attention,
    WorkChains,
    Running,
    Deliveries,
}

impl OverviewFocus {
    pub const ALL: [OverviewFocus; 4] = [
        OverviewFocus::Attention,
        OverviewFocus::WorkChains,
        OverviewFocus::Running,
        OverviewFocus::Deliveries,
    ];

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let idx = Self::ALL.iter().position(|&f| f == self).unwrap_or(0);
        Self::ALL[(idx + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverviewAttentionEntry {
    OwnerWork { work_idx: usize },
    TableAlert { table_idx: usize, alert_idx: usize },
    PendingRun { repo_idx: usize, run_idx: usize },
    StaleFold { count: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkFilterMode {
    All,
    OwnerOnly,
    RunningOnly,
    DroppedOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WorkFoldKind {
    Deferred,
    Candidates,
    Done,
    Dropped,
    Unregistered,
    UnregisteredHistory,
    DagQueue,
    DagQueueHistory,
    Merges,
    ExternalTables,
}

fn is_unregistered_active_run(r: &RunItem) -> bool {
    matches!(
        r.group,
        GroupKind::Running | GroupKind::Queued | GroupKind::Pending
    )
}

fn unregistered_active_rank(g: GroupKind) -> u8 {
    match g {
        GroupKind::Running => 0,
        GroupKind::Queued => 1,
        GroupKind::Pending => 2,
        _ => 3,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkRow {
    GroupHeader {
        bucket: WorkBucket,
        own_count: usize,
        attached_downstream: usize,
    },
    Item {
        work_idx: usize,
        depth: usize,
        /// For each ancestor level 0..depth-1, true if a vertical guide `│` continues downward.
        branch_guides: Vec<bool>,
        is_last_sibling: bool,
        /// Number of additional prerequisites beyond the parent this item is attached to.
        extra_deps: usize,
        /// Number of linked runs under this work item.
        run_count: usize,
        /// True when linked runs are expanded as indented sub-rows below this work item.
        runs_expanded: bool,
    },
    RunSub {
        /// Owning work item index in `snapshot.work`, or `None` when inside the「未登记」group.
        work_idx: Option<usize>,
        repo_idx: usize,
        run_idx: usize,
        /// Index into `run.chain_rounds` when multi-round reply chains are flattened chronologically.
        round_idx: Option<usize>,
        parent_depth: usize,
        branch_guides: Vec<bool>,
        is_last: bool,
    },
    FoldToggle {
        kind: WorkFoldKind,
        count: usize,
        expanded: bool,
    },
    Candidate {
        cand_idx: usize,
    },
    DagQueueEntry {
        idx: usize,
    },
    MergeEntry {
        idx: usize,
    },
    ExternalTableHeader {
        table_idx: usize,
        expanded: bool,
        row_count: usize,
    },
    ExternalTableRow {
        table_idx: usize,
        row_idx: usize,
    },
    ExternalTableFoldedRows {
        table_idx: usize,
        count: usize,
        expanded: bool,
    },
}

impl WorkRow {
    pub fn is_selectable(&self) -> bool {
        matches!(
            self,
            WorkRow::Item { .. }
                | WorkRow::RunSub { .. }
                | WorkRow::FoldToggle { .. }
                | WorkRow::Candidate { .. }
                | WorkRow::DagQueueEntry { .. }
                | WorkRow::MergeEntry { .. }
                | WorkRow::ExternalTableHeader { .. }
                | WorkRow::ExternalTableRow { .. }
                | WorkRow::ExternalTableFoldedRows { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteAction {
    Apply,
    Clean,
    Stop,
    Reply,
}

impl WriteAction {
    pub fn label(self) -> &'static str {
        match self {
            WriteAction::Apply => "合入 (apply)",
            WriteAction::Clean => "清理 (clean)",
            WriteAction::Stop => "停止 (stop)",
            WriteAction::Reply => "续做/答复 (reply)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    None,
    FullResult {
        run_id: String,
        title: String,
        content: String,
        scroll: usize,
    },
    DiffStat {
        run_id: String,
        title: String,
        content: String,
        scroll: usize,
    },
    CommandModal {
        action_label: String,
        command: String,
        note: String,
    },
    WorkCard {
        work_id: String,
        scroll: usize,
    },
    ConfirmAccountSwitch {
        id: String,
        email: String,
        current_active: Option<String>,
        is_already_active: bool,
        running_count: usize,
    },
    ConfirmHostLoginSwitch {
        id: String,
        email: String,
        bare_running_count: usize,
        current_host: String,
        force_suggested: bool,
    },
    ConfirmColabStop {
        session_name: Option<String>,
        gpu: String,
        rate_per_hr_x100: u64,
        balance_x100: Option<i64>,
        active_assignments: usize,
        run_name: Option<String>,
        step: Option<u64>,
        idle_reason: Option<String>,
    },
    Help,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppAction {
    None,
    Redraw,
    Refresh,
    LoadSelectedResult,
    OpenFullResult,
    OpenDiffStat,
    CopyClipboard(String),
    OpenPager(String),
    SwitchAgyAccount(String),
    SwitchAgyHostLogin { id: String, force: bool },
    AckQuotaRateShift(Option<String>),
    RefreshQuota,
    RefreshColab,
    StopColab(Option<String>),
    Quit,
    QuitAndPrint(String),
}

pub struct App {
    pub snapshot: AppSnapshot,
    pub last_fingerprint: u64,
    pub detail_scroll: usize,
    pub focus: FocusPane,
    pub tab: ViewTab,
    pub filtered_events: Vec<usize>,
    pub selected_event: Option<usize>,
    pub events_scroll: usize,
    pub events_follow: bool,
    pub filtered_merges: Vec<usize>,
    pub selected_merge: Option<usize>,
    pub merges_scroll: usize,
    pub filtered_candidates: Vec<usize>,
    pub selected_candidate: Option<usize>,
    pub candidates_scroll: usize,
    pub filtered_accounts: Vec<AccountRow>,
    pub selected_account: Option<usize>,
    pub accounts_scroll: usize,
    pub revealed_accounts: HashSet<String>,
    pub switching_account: Option<String>,
    pub account_switch_error: Option<String>,
    pub overview_focus: OverviewFocus,
    pub overview_attention_sel: usize,
    pub overview_attention_scroll: usize,
    pub overview_stale_expanded: bool,
    pub overview_running_sel: usize,
    pub overview_running_scroll: usize,
    pub overview_work_sel: usize,
    pub overview_work_scroll: usize,
    pub overview_deliveries_sel: usize,
    pub overview_deliveries_scroll: usize,
    pub overview_scroll: usize,
    pub quota_models_expanded: bool,
    pub quota_acked_shifts_expanded: bool,
    pub quota_refreshing: bool,
    pub quota_last_error: Option<String>,
    pub lines_refreshing: bool,
    pub line_stats_error: Option<String>,
    pub colab: Option<ColabState>,
    pub colab_refreshing: bool,
    pub colab_stopping: bool,
    pub gpu: Option<GpuState>,
    pub gpu_refreshing: bool,
    pub show_lane_events: bool,
    pub hidden_lane_events: usize,
    pub work_rows: Vec<WorkRow>,
    pub selected_work_row: Option<usize>,
    pub work_scroll_line: usize,
    pub work_filter_mode: WorkFilterMode,
    pub repo_scope: Option<String>,
    pub work_item_expanded: HashMap<String, bool>,
    pub work_unregistered_expanded: Option<bool>,
    pub work_unregistered_history_expanded: bool,
    pub work_deferred_expanded: bool,
    pub work_candidates_expanded: bool,
    pub work_done_expanded: bool,
    pub work_dropped_expanded: bool,
    pub work_dag_queue_expanded: Option<bool>,
    pub work_merges_expanded: bool,
    pub work_tables_expanded: Option<bool>,
    pub work_table_expanded: HashMap<String, bool>,
    pub work_table_folded_expanded: HashMap<String, bool>,
    pub filter: String,
    pub filter_mode: bool,
    pub show_all: bool,
    pub overlay: Overlay,
    pub result_cache: HashMap<String, Result<String, String>>,
    pub diff_cache: HashMap<String, Result<String, String>>,
    pub card_cache: HashMap<String, Option<RunCardL1>>,
    pub toast: Option<(String, Instant)>,
    pub refresh_interval_secs: u64,
    pub delegate_bin: PathBuf,
    pub cwd: PathBuf,
    pub last_terminal_width: u16,
    pub loading: bool,
    pub dirty: bool,
}

impl App {
    pub fn new(
        snapshot: AppSnapshot,
        delegate_bin: PathBuf,
        cwd: PathBuf,
        refresh_interval_secs: u64,
    ) -> Self {
        let fp = snapshot.data_fingerprint();
        let mut app = Self {
            snapshot,
            last_fingerprint: fp,
            detail_scroll: 0,
            focus: FocusPane::List,
            tab: ViewTab::Overview,
            filtered_events: Vec::new(),
            selected_event: None,
            events_scroll: 0,
            events_follow: true,
            filtered_merges: Vec::new(),
            selected_merge: None,
            merges_scroll: 0,
            filtered_candidates: Vec::new(),
            selected_candidate: None,
            candidates_scroll: 0,
            filtered_accounts: Vec::new(),
            selected_account: None,
            accounts_scroll: 0,
            revealed_accounts: HashSet::new(),
            switching_account: None,
            account_switch_error: None,
            overview_focus: OverviewFocus::Attention,
            overview_attention_sel: 0,
            overview_attention_scroll: 0,
            overview_stale_expanded: false,
            overview_running_sel: 0,
            overview_running_scroll: 0,
            overview_work_sel: 0,
            overview_work_scroll: 0,
            overview_deliveries_sel: 0,
            overview_deliveries_scroll: 0,
            overview_scroll: 0,
            quota_models_expanded: false,
            quota_acked_shifts_expanded: false,
            quota_refreshing: false,
            quota_last_error: None,
            lines_refreshing: false,
            line_stats_error: None,
            colab: None,
            colab_refreshing: false,
            colab_stopping: false,
            gpu: None,
            gpu_refreshing: false,
            show_lane_events: false,
            hidden_lane_events: 0,
            work_rows: Vec::new(),
            selected_work_row: None,
            work_scroll_line: 0,
            work_filter_mode: WorkFilterMode::All,
            repo_scope: None,
            work_item_expanded: HashMap::new(),
            work_unregistered_expanded: None,
            work_unregistered_history_expanded: false,
            work_deferred_expanded: false,
            work_candidates_expanded: false,
            work_done_expanded: false,
            work_dropped_expanded: false,
            work_dag_queue_expanded: None,
            work_merges_expanded: false,
            work_tables_expanded: None,
            work_table_expanded: HashMap::new(),
            work_table_folded_expanded: HashMap::new(),
            filter: String::new(),
            filter_mode: false,
            show_all: false,
            overlay: Overlay::None,
            result_cache: HashMap::new(),
            diff_cache: HashMap::new(),
            card_cache: HashMap::new(),
            toast: None,
            refresh_interval_secs,
            delegate_bin,
            cwd,
            last_terminal_width: 180,
            loading: false,
            dirty: true,
        };
        app.rebuild_rows(None);
        app
    }

    /// Apply a newly collected snapshot; returns true if anything changed and a redraw is needed.
    pub fn apply_snapshot(&mut self, mut incoming: AppSnapshot, force_update_time: bool) -> bool {
        let was_loading = self.loading;
        self.loading = false;
        if incoming.line_stats.is_none() && self.snapshot.line_stats.is_some() {
            incoming.line_stats = self.snapshot.line_stats.clone();
        }
        let new_fp = incoming.data_fingerprint();
        if new_fp == self.last_fingerprint && !force_update_time && !was_loading {
            return false;
        }
        let prev_work_key = self.current_work_selection_id();
        self.snapshot = incoming;
        self.last_fingerprint = new_fp;
        self.rebuild_side_lists();
        self.rebuild_work_rows(prev_work_key);
        self.dirty = true;
        true
    }

    pub fn rebuild_rows(&mut self, preserve: Option<(PathBuf, String)>) {
        let prev_key = preserve
            .map(|(_, run_id)| format!("__run_id__{run_id}"))
            .or_else(|| self.current_work_selection_id());
        self.rebuild_side_lists();
        self.rebuild_work_rows(prev_key);
    }

    fn rebuild_side_lists(&mut self) {
        let query = self.filter.trim().to_lowercase();

        // Rebuild filtered events list and keep follow cursor synced.
        // Hide noisy `lane_acquired`/`lane_released` events by default unless toggled on (`l`)
        // or explicitly searched for in `/`.
        let prev_event_seq = self.selected_event_item().map(|e| e.seq);
        let include_lane = self.show_lane_events
            || query.contains("lane")
            || query.contains("占槽")
            || query.contains("放槽");
        let mut hidden_lane = 0usize;
        self.filtered_events = self
            .snapshot
            .events
            .iter()
            .enumerate()
            .filter(|(_, ev)| {
                if !self.matches_repo_scope(&ev.repo) {
                    return false;
                }
                let is_lane = matches!(ev.kind.as_str(), "lane_acquired" | "lane_released");
                if is_lane && !include_lane {
                    hidden_lane += 1;
                    return false;
                }
                ev.matches_filter(&query)
            })
            .map(|(i, _)| i)
            .collect();
        self.hidden_lane_events = hidden_lane;
        if self.filtered_events.is_empty() {
            self.selected_event = None;
            self.events_scroll = 0;
        } else if self.events_follow {
            self.selected_event = Some(self.filtered_events.len() - 1);
        } else if let Some(seq) = prev_event_seq {
            self.selected_event = self
                .filtered_events
                .iter()
                .position(|&idx| self.snapshot.events[idx].seq == seq)
                .or(Some(self.filtered_events.len() - 1));
        } else {
            self.selected_event = Some(self.filtered_events.len() - 1);
        }

        // Rebuild filtered merges list preserving selection by merge_run id.
        let prev_merge_id = self.selected_merge_item().map(|m| m.merge_run.clone());
        self.filtered_merges = self
            .snapshot
            .merges
            .iter()
            .enumerate()
            .filter(|(_, m)| m.matches_filter(&query))
            .map(|(i, _)| i)
            .collect();
        if self.filtered_merges.is_empty() {
            self.selected_merge = None;
            self.merges_scroll = 0;
        } else if let Some(ref mid) = prev_merge_id {
            self.selected_merge = self
                .filtered_merges
                .iter()
                .position(|&idx| self.snapshot.merges[idx].merge_run == *mid)
                .or(Some(0));
        } else {
            self.selected_merge = Some(0);
        }

        // Rebuild filtered radar candidates list preserving selection by candidate id.
        let prev_cand_id = self
            .selected_candidate_item()
            .map(|c| (c.repo_path.clone(), c.id.clone()));
        self.filtered_candidates = self
            .snapshot
            .candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| c.matches_filter(&query))
            .map(|(i, _)| i)
            .collect();
        if self.filtered_candidates.is_empty() {
            self.selected_candidate = None;
            self.candidates_scroll = 0;
        } else if let Some((ref repo, ref cid)) = prev_cand_id {
            self.selected_candidate = self
                .filtered_candidates
                .iter()
                .position(|&idx| {
                    let c = &self.snapshot.candidates[idx];
                    c.repo_path == *repo && c.id == *cid
                })
                .or(Some(0));
        } else {
            self.selected_candidate = Some(0);
        }

        // Rebuild filtered agy accounts list preserving selection by account id (or `"auto"`).
        let prev_acct_id: Option<String> = match self.selected_account_row() {
            Some(AccountRow::Auto) => Some("auto".to_string()),
            Some(AccountRow::Slot(idx)) => self
                .snapshot
                .agy_accounts
                .accounts
                .get(idx)
                .map(|a| a.id.clone()),
            None => None,
        };
        let mut acct_rows: Vec<AccountRow> = self
            .snapshot
            .agy_accounts
            .accounts
            .iter()
            .enumerate()
            .filter(|(_, a)| a.matches_filter(&query))
            .map(|(i, _)| AccountRow::Slot(i))
            .collect();
        if !self.snapshot.agy_accounts.accounts.is_empty()
            && (query.is_empty()
                || "auto 自动选号".contains(&query)
                || self
                    .snapshot
                    .agy_accounts
                    .auto_switch
                    .pool_summary
                    .iter()
                    .any(|p| p.selected.to_ascii_lowercase().contains(&query)))
        {
            acct_rows.push(AccountRow::Auto);
        }
        self.filtered_accounts = acct_rows;
        if self.filtered_accounts.is_empty() {
            self.selected_account = None;
            self.accounts_scroll = 0;
        } else if let Some(ref aid) = prev_acct_id {
            self.selected_account = self
                .filtered_accounts
                .iter()
                .position(|row| match row {
                    AccountRow::Auto => aid == "auto",
                    AccountRow::Slot(idx) => self.snapshot.agy_accounts.accounts[*idx].id == *aid,
                })
                .or(Some(0));
        } else if self.snapshot.agy_accounts.auto_switch.enabled {
            self.selected_account = self
                .filtered_accounts
                .iter()
                .position(|row| matches!(row, AccountRow::Auto))
                .or(Some(0));
        } else {
            // Default select active account if present, else first
            self.selected_account = self
                .filtered_accounts
                .iter()
                .position(|row| match row {
                    AccountRow::Slot(idx) => self.snapshot.agy_accounts.accounts[*idx].active,
                    AccountRow::Auto => false,
                })
                .or(Some(0));
        }
    }

    pub fn selected_work_item(&self) -> Option<&WorkItem> {
        let row_idx = self.selected_work_row?;
        match self.work_rows.get(row_idx)? {
            WorkRow::Item { work_idx, .. } => self.snapshot.work.get(*work_idx),
            _ => None,
        }
    }

    pub fn selected_work_candidate(&self) -> Option<&RadarCandidateItem> {
        let row_idx = self.selected_work_row?;
        match self.work_rows.get(row_idx)? {
            WorkRow::Candidate { cand_idx } => self.snapshot.candidates.get(*cand_idx),
            _ => None,
        }
    }

    pub fn selected_run_indices(&self) -> Option<(usize, usize)> {
        let row_idx = self.selected_work_row?;
        match self.work_rows.get(row_idx)? {
            WorkRow::RunSub {
                repo_idx, run_idx, ..
            } => Some((*repo_idx, *run_idx)),
            _ => None,
        }
    }

    pub fn selected_run_parent_work_id(&self) -> Option<String> {
        let row_idx = self.selected_work_row?;
        match self.work_rows.get(row_idx)? {
            WorkRow::RunSub {
                work_idx: Some(widx),
                ..
            } => self.snapshot.work.get(*widx).map(|w| w.id.clone()),
            _ => None,
        }
    }

    fn work_row_selection_key(&self, row: &WorkRow) -> Option<String> {
        match row {
            WorkRow::Item { work_idx, .. } => {
                self.snapshot.work.get(*work_idx).map(|w| w.id.clone())
            }
            WorkRow::RunSub {
                work_idx,
                repo_idx,
                run_idx,
                round_idx,
                ..
            } => {
                let run = self.snapshot.repos.get(*repo_idx)?.runs.get(*run_idx)?;
                let owner = work_idx
                    .and_then(|wi| self.snapshot.work.get(wi))
                    .map(|w| w.id.as_str())
                    .unwrap_or("__unreg__");
                let r_part = round_idx.map(|i| i.to_string()).unwrap_or_default();
                Some(format!("__run__{owner}::{}::{r_part}", run.run))
            }
            WorkRow::Candidate { cand_idx } => self
                .snapshot
                .candidates
                .get(*cand_idx)
                .map(|c| format!("__cand__{}", c.id)),
            WorkRow::DagQueueEntry { idx } => self
                .snapshot
                .dag_queue
                .get(*idx)
                .map(|q| format!("__dag__{}", q.name)),
            WorkRow::MergeEntry { idx } => self
                .snapshot
                .merges
                .get(*idx)
                .map(|m| format!("__merge__{}", m.merge_run)),
            WorkRow::ExternalTableHeader { table_idx, .. } => self
                .snapshot
                .tables
                .get(*table_idx)
                .map(|t| format!("__table__{}", t.selection_key())),
            WorkRow::ExternalTableRow { table_idx, row_idx } => self
                .snapshot
                .tables
                .get(*table_idx)
                .and_then(|t| {
                    t.rows
                        .get(*row_idx)
                        .map(|r| format!("__table_row__{}::{}", t.selection_key(), r.id))
                }),
            WorkRow::ExternalTableFoldedRows { table_idx, .. } => self
                .snapshot
                .tables
                .get(*table_idx)
                .map(|t| format!("__table_fold__{}", t.selection_key())),
            WorkRow::FoldToggle { kind, .. } => Some(match kind {
                WorkFoldKind::Deferred => "__fold_deferred__".to_string(),
                WorkFoldKind::Candidates => "__fold_candidates__".to_string(),
                WorkFoldKind::Done => "__fold_done__".to_string(),
                WorkFoldKind::Dropped => "__fold_dropped__".to_string(),
                WorkFoldKind::Unregistered => "__fold_unregistered__".to_string(),
                WorkFoldKind::UnregisteredHistory => "__fold_unregistered_history__".to_string(),
                WorkFoldKind::DagQueue => "__fold_dag_queue__".to_string(),
                WorkFoldKind::DagQueueHistory => "__fold_dag_queue_history__".to_string(),
                WorkFoldKind::Merges => "__fold_merges__".to_string(),
                WorkFoldKind::ExternalTables => "__fold_tables__".to_string(),
            }),
            WorkRow::GroupHeader { .. } => None,
        }
    }

    fn current_work_selection_id(&self) -> Option<String> {
        let row_idx = self.selected_work_row?;
        self.work_row_selection_key(self.work_rows.get(row_idx)?)
    }

    fn is_work_item_runs_expanded(
        &self,
        item: &WorkItem,
        runs: &[(usize, usize)],
        query: &str,
    ) -> bool {
        if runs.is_empty() {
            return false;
        }
        if !query.is_empty()
            && runs
                .iter()
                .any(|&(ri, rj)| self.snapshot.repos[ri].runs[rj].matches_filter(query))
        {
            return true;
        }
        if let Some(&explicit) = self.work_item_expanded.get(&item.id) {
            return explicit;
        }
        runs.iter().any(|&(ri, rj)| {
            matches!(
                self.snapshot.repos[ri].runs[rj].group,
                GroupKind::Running | GroupKind::Queued
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn push_run_sub_rows(
        &self,
        work_idx: Option<usize>,
        runs: &[(usize, usize)],
        parent_depth: usize,
        branch_guides: &[bool],
        rows: &mut Vec<WorkRow>,
    ) {
        let mut flat: Vec<(usize, usize, Option<usize>)> = Vec::new();
        for &(repo_idx, run_idx) in runs {
            let run = &self.snapshot.repos[repo_idx].runs[run_idx];
            if run.chain_rounds.len() > 1 {
                // Show only the current active round in the left list to avoid multi-round row clutter;
                // full round history remains visible in the right-hand detail card.
                let cur_idx = run
                    .chain_rounds
                    .iter()
                    .rposition(|cr| cr.current)
                    .unwrap_or(run.chain_rounds.len() - 1);
                flat.push((repo_idx, run_idx, Some(cur_idx)));
            } else {
                flat.push((repo_idx, run_idx, None));
            }
        }
        let total = flat.len();
        for (pos, (repo_idx, run_idx, round_idx)) in flat.into_iter().enumerate() {
            rows.push(WorkRow::RunSub {
                work_idx,
                repo_idx,
                run_idx,
                round_idx,
                parent_depth,
                branch_guides: branch_guides.to_vec(),
                is_last: pos + 1 == total,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_single_work_item_with_runs(
        &self,
        work_idx: usize,
        depth: usize,
        branch_guides: &[bool],
        is_last_sibling: bool,
        extra_deps: usize,
        query: &str,
        rows: &mut Vec<WorkRow>,
    ) {
        let item = &self.snapshot.work[work_idx];
        let all_runs = self.snapshot.runs_for_work(item);
        let filtering = !query.is_empty();
        let display_runs: Vec<(usize, usize)> = if filtering && !item.matches_filter(query) {
            all_runs
                .iter()
                .copied()
                .filter(|&(ri, rj)| self.snapshot.repos[ri].runs[rj].matches_filter(query))
                .collect()
        } else {
            all_runs
        };
        let run_count = display_runs.len();
        let runs_expanded = self.is_work_item_runs_expanded(item, &display_runs, query);
        rows.push(WorkRow::Item {
            work_idx,
            depth,
            branch_guides: branch_guides.to_vec(),
            is_last_sibling,
            extra_deps,
            run_count,
            runs_expanded,
        });
        if runs_expanded && !display_runs.is_empty() {
            let mut sub_guides = branch_guides.to_vec();
            if depth > 0 {
                sub_guides.push(!is_last_sibling);
            }
            self.push_run_sub_rows(Some(work_idx), &display_runs, depth, &sub_guides, rows);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_work_subtree_with_runs(
        &self,
        idx: usize,
        depth: usize,
        guides: &mut Vec<bool>,
        is_last_sibling: bool,
        children_of: &HashMap<usize, Vec<usize>>,
        extra_deps_of: &HashMap<usize, usize>,
        query: &str,
        emitted: &mut HashSet<usize>,
        rows: &mut Vec<WorkRow>,
    ) {
        if !emitted.insert(idx) {
            return;
        }
        let extra_deps = extra_deps_of.get(&idx).copied().unwrap_or(0);
        self.emit_single_work_item_with_runs(
            idx,
            depth,
            guides,
            is_last_sibling,
            extra_deps,
            query,
            rows,
        );
        if let Some(kids) = children_of.get(&idx) {
            let len = kids.len();
            for (pos, &kid) in kids.iter().enumerate() {
                let kid_last = pos + 1 == len;
                if depth > 0 {
                    guides.push(!is_last_sibling);
                }
                self.emit_work_subtree_with_runs(
                    kid,
                    depth + 1,
                    guides,
                    kid_last,
                    children_of,
                    extra_deps_of,
                    query,
                    emitted,
                    rows,
                );
                if depth > 0 {
                    guides.pop();
                }
            }
        }
    }

    /// Normalize a repository label or path into a concise lane key (e.g. `~/demo-app` -> `demo-app`).
    pub fn repo_lane_key(raw: &str) -> String {
        let trimmed = raw.trim().trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            return String::new();
        }
        Path::new(trimmed)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(trimmed)
            .to_string()
    }

    /// Resolve the repository lane key for `self.cwd` (following linked worktrees back to their
    /// primary repository root, with a fallback to matching a known `snapshot.repos` path).
    pub fn cwd_repo_key(&self) -> Option<String> {
        if let Some(root) = crate::data::find_primary_repo_root(&self.cwd) {
            let key = Self::repo_lane_key(&root.to_string_lossy());
            if !key.is_empty() {
                return Some(key);
            }
        }
        // Fallback for synthetic test paths or non-existent cwd matching a snapshot repo path.
        let mut best: Option<(usize, String)> = None;
        for repo in &self.snapshot.repos {
            if repo.path.as_os_str().is_empty() || repo.path == Path::new(".") {
                continue;
            }
            if self.cwd == repo.path || self.cwd.starts_with(&repo.path) {
                let len = repo.path.as_os_str().len();
                let key = Self::repo_lane_key(&repo.path.to_string_lossy());
                let key = if key.is_empty() {
                    Self::repo_lane_key(&repo.label)
                } else {
                    key
                };
                if !key.is_empty() && best.as_ref().is_none_or(|(b, _)| len > *b) {
                    best = Some((len, key));
                }
            }
        }
        best.map(|(_, k)| k)
    }

    pub fn matches_repo_scope(&self, raw_label: &str) -> bool {
        let Some(ref target) = self.repo_scope else {
            return true;
        };
        let key = Self::repo_lane_key(raw_label);
        !key.is_empty() && key == *target
    }

    fn matches_work_repo_lane(&self, raw_label: &str) -> bool {
        self.matches_repo_scope(raw_label)
    }

    fn matches_delivery_scope(&self, d: &RecentDeliveryItem) -> bool {
        if self.repo_scope.is_none() {
            return true;
        }
        self.matches_repo_scope(&d.repo)
            || (!d.source_root.is_empty() && self.matches_repo_scope(&d.source_root))
    }

    /// Deduplicated repository keys across work, runs, candidates, queue, merges, events, and
    /// recent deliveries. Sorted alphabetically with `cwd_repo_key()` promoted to index 0 when
    /// present so the first `L` press lands on the current repo.
    pub fn available_work_repos(&self) -> Vec<String> {
        let mut set: Vec<String> = Vec::new();
        let mut push = |raw: &str| {
            let key = Self::repo_lane_key(raw);
            if !key.is_empty() && !set.iter().any(|x| x == &key) {
                set.push(key);
            }
        };
        for w in &self.snapshot.work {
            if !w.ephemeral {
                push(&w.repo_label);
            }
        }
        for repo in &self.snapshot.repos {
            for r in &repo.runs {
                let dname = r.display_repo_name();
                push(&dname);
            }
        }
        for c in &self.snapshot.candidates {
            push(&c.repo_label);
        }
        for q in &self.snapshot.dag_queue {
            if q.status != "cancelled" {
                push(&q.repo);
            }
        }
        for m in &self.snapshot.merges {
            push(&m.repo_label);
        }
        for t in &self.snapshot.tables {
            if !t.is_empty_quiet() {
                push(&t.repo_label);
            }
        }
        for ev in &self.snapshot.events {
            if !ev.repo.is_empty() {
                push(&ev.repo);
            }
        }
        for d in &self.snapshot.recent_deliveries {
            if !d.repo.is_empty() {
                push(&d.repo);
            } else if !d.source_root.is_empty() {
                push(&d.source_root);
            }
        }
        set.sort();
        if let Some(cwd_key) = self.cwd_repo_key() {
            if let Some(pos) = set.iter().position(|r| r == &cwd_key) {
                if pos > 0 {
                    let key = set.remove(pos);
                    set.insert(0, key);
                }
            }
        }
        set
    }

    /// True if `key` matches any active repo in `available_work_repos()` or any configured
    /// repository in `snapshot.repos`.
    pub fn is_known_repo_key(&self, key: &str) -> bool {
        if key.is_empty() {
            return false;
        }
        if self.available_work_repos().iter().any(|r| r == key) {
            return true;
        }
        self.snapshot.repos.iter().any(|repo| {
            Self::repo_lane_key(&repo.label) == key
                || Self::repo_lane_key(&repo.path.to_string_lossy()) == key
        })
    }

    /// Set the global repository scope (across Top Bar, Overview, Work, and Events) and rebuild
    /// scoped views with reset scroll offsets.
    pub fn set_repo_scope(&mut self, scope: Option<String>) {
        self.repo_scope = scope.and_then(|raw| {
            let key = Self::repo_lane_key(&raw);
            (!key.is_empty()).then_some(key)
        });
        self.work_scroll_line = 0;
        self.detail_scroll = 0;
        self.events_scroll = 0;
        self.overview_attention_sel = 0;
        self.overview_attention_scroll = 0;
        self.overview_running_sel = 0;
        self.overview_running_scroll = 0;
        self.overview_work_sel = 0;
        self.overview_work_scroll = 0;
        self.overview_deliveries_sel = 0;
        self.overview_deliveries_scroll = 0;
        self.overview_scroll = 0;
        self.rebuild_rows(None);
        self.dirty = true;
    }

    /// Cycle `repo_scope`: `None (全部) -> repo[0] -> repo[1] -> ... -> None`.
    pub fn cycle_repo_scope(&mut self) -> Option<String> {
        let repos = self.available_work_repos();
        let next = if repos.is_empty() {
            None
        } else {
            match &self.repo_scope {
                None => Some(repos[0].clone()),
                Some(cur) => repos
                    .iter()
                    .position(|r| r == cur)
                    .and_then(|pos| repos.get(pos + 1).cloned()),
            }
        };
        self.set_repo_scope(next);
        self.repo_scope.clone()
    }

    /// Alias kept for compatibility; cycles global `repo_scope`.
    pub fn cycle_work_repo_filter(&mut self) -> Option<String> {
        self.cycle_repo_scope()
    }

    /// Toggle between the current working directory's repository and `None (全部)`.
    /// Returns `Err` when `cwd` is not inside any known repository.
    pub fn toggle_cwd_repo_scope(&mut self) -> Result<Option<String>, &'static str> {
        let Some(cwd_key) = self.cwd_repo_key() else {
            return Err("当前目录不在已知仓库内");
        };
        if !self.is_known_repo_key(&cwd_key) {
            return Err("当前目录不在已知仓库内");
        }
        if self.repo_scope.as_deref() == Some(cwd_key.as_str()) {
            self.set_repo_scope(None);
            Ok(None)
        } else {
            self.set_repo_scope(Some(cwd_key.clone()));
            Ok(Some(cwd_key))
        }
    }

    /// Pulse counters scoped to the active `repo_scope` (or global `snapshot.effective_pulse()`
    /// when `repo_scope` is `None`). Physical-resource alerts (`quota_alert`) remain host-wide.
    pub fn scoped_pulse(&self) -> SnapshotPulse {
        let base = self.snapshot.effective_pulse();
        if self.repo_scope.is_none() {
            return base;
        }
        let wc = self.filtered_work_counts();
        let open_work_ids: HashSet<&str> = self
            .snapshot
            .work
            .iter()
            .filter(|w| !w.ephemeral && w.state != "done" && self.matches_repo_scope(&w.repo_label))
            .map(|w| w.id.as_str())
            .collect();
        let open_work_runs: HashSet<&str> = self
            .snapshot
            .work
            .iter()
            .filter(|w| !w.ephemeral && w.state != "done" && self.matches_repo_scope(&w.repo_label))
            .flat_map(|w| w.runs.iter().map(String::as_str))
            .collect();

        let mut controller_pending = 0usize;
        let mut stale_pending = 0usize;
        let mut running_runs = 0usize;
        let mut queued_runs = 0usize;
        let mut pending_has_urgent = false;

        for repo in &self.snapshot.repos {
            for r in &repo.runs {
                if !self.matches_repo_scope(&r.display_repo_name()) {
                    continue;
                }
                match r.group {
                    GroupKind::Running => running_runs += 1,
                    GroupKind::Queued => queued_runs += 1,
                    GroupKind::Pending => {
                        if r.claim_label.is_some() || r.defer_label.is_some() {
                            continue;
                        }
                        let attached = open_work_runs.contains(r.run.as_str())
                            || r.work_id
                                .as_deref()
                                .is_some_and(|wid| open_work_ids.contains(wid));
                        if r.is_stale_pending() && !attached {
                            stale_pending += 1;
                        } else {
                            controller_pending += 1;
                            if r.is_urgent_pending() {
                                pending_has_urgent = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        let merged_today = if !self.snapshot.today_ymd.is_empty() {
            self.overview_delivery_entries()
                .iter()
                .filter(|d| {
                    iso_to_local_ymd(&d.applied_at)
                        .is_some_and(|ymd| ymd == self.snapshot.today_ymd)
                })
                .count()
        } else {
            0
        };

        let p0_alert = self
            .snapshot
            .effective_alerts()
            .into_iter()
            .filter(|a| a.level == AlertLevel::P0)
            .any(|a| {
                if a.target_tab == 3 {
                    return true;
                }
                if a.target_tab == 2 {
                    if let Some(ref tid) = a.target_id {
                        if let Some((_, tbl)) = self.find_table_by_target_id(tid) {
                            return self.matches_repo_scope(&tbl.repo_label);
                        }
                        if let Some((_, _, run)) = self.snapshot.find_run_by_id(tid) {
                            return self.matches_repo_scope(&run.display_repo_name());
                        }
                        if let Some(work) = self.snapshot.work_item_by_id(tid) {
                            return self.matches_repo_scope(&work.repo_label);
                        }
                    }
                }
                true
            });

        SnapshotPulse {
            owner_open: wc.owner,
            controller_pending,
            stale_pending,
            running_runs,
            queued_runs,
            work_active_pool: wc.active_pool(),
            work_deferred: wc.deferred,
            work_timed: wc.timed,
            merged_today,
            pending_has_urgent,
            quota_alert: base.quota_alert,
            p0_alert,
        }
    }

    /// Work counts scoped to the active repository scope (or global when `repo_scope` is `None`).
    pub fn filtered_work_counts(&self) -> WorkCounts {
        if self.repo_scope.is_none() {
            return self.snapshot.work_counts();
        }
        let mut c = WorkCounts::default();
        for w in &self.snapshot.work {
            if w.ephemeral || !self.matches_repo_scope(&w.repo_label) {
                continue;
            }
            if self.snapshot.work_item_stale_info(w).is_some() {
                c.stale += 1;
            }
            match w.bucket() {
                WorkBucket::Owner => c.owner += 1,
                WorkBucket::NeedsAction => c.needs_action += 1,
                WorkBucket::InProgress => c.in_progress += 1,
                WorkBucket::Ready => c.ready += 1,
                WorkBucket::Waiting => c.waiting += 1,
                WorkBucket::TimedWait => c.timed += 1,
                WorkBucket::Deferred => c.deferred += 1,
                WorkBucket::Done => {
                    c.done_total += 1;
                    if self.snapshot.is_done_today(w) {
                        c.done_today += 1;
                    }
                }
                WorkBucket::Dropped => c.dropped_total += 1,
            }
        }
        c
    }

    /// True if any run in the snapshot currently has an active remote execution.
    pub fn has_active_remote_exec(&self) -> bool {
        self.snapshot
            .repos
            .iter()
            .flat_map(|g| &g.runs)
            .any(|r| r.remote_exec.as_ref().is_some_and(|re| re.active))
    }

    /// Collect unique remote execution hosts observed in the current snapshot.
    pub fn snapshot_remote_hosts(&self) -> Vec<String> {
        let mut hosts = Vec::new();
        for repo in &self.snapshot.repos {
            for r in &repo.runs {
                if let Some(re) = &r.remote_exec {
                    let h = re.host.trim();
                    if !h.is_empty() && !hosts.iter().any(|x| x == h) {
                        hosts.push(h.to_string());
                    }
                }
            }
        }
        hosts
    }

    /// Rebuild the unified Work + Runs row list with status grouping, owner pinning,
    /// dependency chain indentation (`work_closed` / `run_applied`), expandable chronological
    /// run sub-rows (running items default-expanded, finished default-collapsed), and bottom
    /// folded sections (deferred / candidates / done / dropped / unregistered / dag queue / merges).
    pub fn rebuild_work_rows(&mut self, preserve_id: Option<String>) {
        let prev_id = preserve_id.or_else(|| self.current_work_selection_id());
        let query = self.filter.trim().to_lowercase();
        let filtering = !query.is_empty();
        let mode = self.work_filter_mode;

        let visible_indices: Vec<usize> = self
            .snapshot
            .work
            .iter()
            .enumerate()
            .filter(|(_, w)| {
                if w.ephemeral {
                    return false;
                }
                if !self.matches_work_repo_lane(&w.repo_label) {
                    return false;
                }
                let mode_ok = match mode {
                    WorkFilterMode::All => true,
                    WorkFilterMode::OwnerOnly => w.owner.is_some(),
                    WorkFilterMode::RunningOnly => self.snapshot.work_has_active_run(w),
                    WorkFilterMode::DroppedOnly => {
                        w.state == "done" && w.closed_kind == "dropped"
                    }
                };
                if !mode_ok {
                    return false;
                }
                if !filtering || w.matches_filter(&query) {
                    return true;
                }
                self.snapshot
                    .runs_for_work(w)
                    .into_iter()
                    .any(|(ri, rj)| self.snapshot.repos[ri].runs[rj].matches_filter(&query))
            })
            .map(|(i, _)| i)
            .collect();

        let mut rows = Vec::new();

        if mode == WorkFilterMode::DroppedOnly {
            let mut dropped: Vec<usize> = visible_indices;
            dropped.sort_by(|&a, &b| {
                let wa = &self.snapshot.work[a];
                let wb = &self.snapshot.work[b];
                wb.owner
                    .is_some()
                    .cmp(&wa.owner.is_some())
                    .then_with(|| wb.updated_at.cmp(&wa.updated_at))
                    .then_with(|| wa.id.cmp(&wb.id))
            });
            if !dropped.is_empty() {
                rows.push(WorkRow::GroupHeader {
                    bucket: WorkBucket::Dropped,
                    own_count: dropped.len(),
                    attached_downstream: 0,
                });
                for idx in dropped {
                    self.emit_single_work_item_with_runs(idx, 0, &[], true, 0, &query, &mut rows);
                }
            }
            self.finish_work_rows(rows, prev_id);
            return;
        }

        // Partition visible indices into Owner, Engineering Active/Timed, Deferred, Done, and Dropped.
        let mut owner_open: Vec<usize> = Vec::new();
        let mut eng_open: Vec<usize> = Vec::new();
        let mut deferred_items: Vec<usize> = Vec::new();
        let mut done_items: Vec<usize> = Vec::new();
        let mut dropped_items: Vec<usize> = Vec::new();

        for idx in visible_indices {
            let w = &self.snapshot.work[idx];
            match w.bucket() {
                WorkBucket::Owner => owner_open.push(idx),
                WorkBucket::Deferred => deferred_items.push(idx),
                WorkBucket::Done => done_items.push(idx),
                WorkBucket::Dropped => dropped_items.push(idx),
                _ => eng_open.push(idx),
            }
        }

        // 1. Owner items pinned at top: 动手 -> 点头 -> 看卡 -> 方向, then ID
        owner_open.sort_by(|&a, &b| {
            let wa = &self.snapshot.work[a];
            let wb = &self.snapshot.work[b];
            let ka = wa.owner.as_ref().map(|o| o.kind);
            let kb = wb.owner.as_ref().map(|o| o.kind);
            ka.cmp(&kb).then_with(|| wa.id.cmp(&wb.id))
        });
        if !owner_open.is_empty() {
            rows.push(WorkRow::GroupHeader {
                bucket: WorkBucket::Owner,
                own_count: owner_open.len(),
                attached_downstream: 0,
            });
            for idx in owner_open {
                self.emit_single_work_item_with_runs(idx, 0, &[], true, 0, &query, &mut rows);
            }
        }

        // 2. Engineering open items: build dependency parent links among open engineering items
        let eng_set: HashSet<usize> = eng_open.iter().copied().collect();
        let id_to_idx: HashMap<String, usize> = eng_open
            .iter()
            .map(|&i| (self.snapshot.work[i].id.clone(), i))
            .collect();

        // Map each engineering item to its first open dependency parent (work_closed or run_applied)
        let mut parent_of: HashMap<usize, usize> = HashMap::new();
        let mut extra_deps_of: HashMap<usize, usize> = HashMap::new();
        let mut children_of: HashMap<usize, Vec<usize>> = HashMap::new();

        for &idx in &eng_open {
            let w = &self.snapshot.work[idx];
            let mut first_parent: Option<usize> = None;
            let mut dep_count: usize = 0;
            for cond in &w.wait_on {
                if let Some(wid) = cond.strip_prefix("work_closed:") {
                    dep_count += 1;
                    if first_parent.is_none() {
                        let norm = normalize_wid_for_match(wid);
                        if let Some(&pidx) = id_to_idx.get(&norm) {
                            if pidx != idx && eng_set.contains(&pidx) {
                                first_parent = Some(pidx);
                            }
                        }
                    }
                } else if let Some(run_ref) = cond.strip_prefix("run_applied:") {
                    dep_count += 1;
                    if first_parent.is_none() {
                        if let Some(pidx) =
                            find_work_by_run_ref(&self.snapshot.work, &eng_open, run_ref)
                        {
                            if pidx != idx {
                                first_parent = Some(pidx);
                            }
                        }
                    }
                } else if cond.starts_with("owner:")
                    || cond.starts_with("run_delivered:")
                    || cond.starts_with("after_time:")
                {
                    dep_count += 1;
                }
            }
            if let Some(pidx) = first_parent {
                let p_bucket = self.snapshot.work[pidx].bucket();
                let c_bucket = w.bucket();
                let can_attach = p_bucket <= c_bucket || c_bucket == WorkBucket::Waiting;
                if can_attach && !creates_parent_cycle(idx, pidx, &parent_of) {
                    parent_of.insert(idx, pidx);
                    extra_deps_of.insert(idx, dep_count.saturating_sub(1));
                    children_of.entry(pidx).or_default().push(idx);
                }
            }
        }

        let item_sort_key = |idx: usize| -> (WorkBucket, u8, String) {
            let w = &self.snapshot.work[idx];
            let sub = if w.state == "attention" {
                0
            } else if w.state == "verify" {
                1
            } else {
                2
            };
            (w.bucket(), sub, w.id.clone())
        };

        for kids in children_of.values_mut() {
            kids.sort_by_key(|&i| item_sort_key(i));
        }

        let open_buckets = [
            WorkBucket::NeedsAction,
            WorkBucket::InProgress,
            WorkBucket::Ready,
            WorkBucket::Waiting,
            WorkBucket::TimedWait,
        ];
        let mut emitted: HashSet<usize> = HashSet::new();

        for bucket in open_buckets {
            let mut roots: Vec<usize> = eng_open
                .iter()
                .copied()
                .filter(|&i| !parent_of.contains_key(&i) && self.snapshot.work[i].bucket() == bucket)
                .collect();
            roots.sort_by_key(|&i| item_sort_key(i));
            if roots.is_empty() {
                continue;
            }
            let header_idx = rows.len();
            rows.push(WorkRow::GroupHeader {
                bucket,
                own_count: 0,
                attached_downstream: 0,
            });
            let start_row = rows.len();
            for root in roots {
                self.emit_work_subtree_with_runs(
                    root,
                    0,
                    &mut Vec::new(),
                    true,
                    &children_of,
                    &extra_deps_of,
                    &query,
                    &mut emitted,
                    &mut rows,
                );
            }
            let mut own = 0usize;
            let mut downstream = 0usize;
            for r in &rows[start_row..] {
                if let WorkRow::Item { work_idx, .. } = r {
                    let w = &self.snapshot.work[*work_idx];
                    if w.bucket() == bucket {
                        own += 1;
                    } else {
                        downstream += 1;
                    }
                }
            }
            if let Some(WorkRow::GroupHeader {
                own_count,
                attached_downstream,
                ..
            }) = rows.get_mut(header_idx)
            {
                *own_count = own;
                *attached_downstream = downstream;
            }
        }

        // Safety net: emit any un-emitted open engineering items (e.g. disconnected cycle)
        let mut leftover: Vec<usize> = eng_open
            .iter()
            .copied()
            .filter(|i| !emitted.contains(i))
            .collect();
        leftover.sort_by_key(|&i| item_sort_key(i));
        for idx in leftover {
            self.emit_single_work_item_with_runs(idx, 0, &[], true, 0, &query, &mut rows);
        }

        // 3. Folded Deferred (暂缓) section
        deferred_items.sort_by(|&a, &b| {
            let wa = &self.snapshot.work[a];
            let wb = &self.snapshot.work[b];
            wa.defer_until
                .cmp(&wb.defer_until)
                .then_with(|| wa.id.cmp(&wb.id))
        });
        if !deferred_items.is_empty() {
            let expanded = self.work_deferred_expanded || filtering || mode == WorkFilterMode::RunningOnly;
            rows.push(WorkRow::FoldToggle {
                kind: WorkFoldKind::Deferred,
                count: deferred_items.len(),
                expanded,
            });
            if expanded {
                for idx in deferred_items {
                    self.emit_single_work_item_with_runs(idx, 0, &[], true, 0, &query, &mut rows);
                }
            }
        }

        // 4. Folded Radar Candidates (侦察候选) section — completely hidden when 0!
        let lane_candidates: Vec<usize> = self
            .filtered_candidates
            .iter()
            .copied()
            .filter(|&ci| self.matches_work_repo_lane(&self.snapshot.candidates[ci].repo_label))
            .collect();
        if mode == WorkFilterMode::All && !lane_candidates.is_empty() {
            let expanded = self.work_candidates_expanded || filtering;
            rows.push(WorkRow::FoldToggle {
                kind: WorkFoldKind::Candidates,
                count: lane_candidates.len(),
                expanded,
            });
            if expanded {
                for cand_idx in lane_candidates {
                    rows.push(WorkRow::Candidate { cand_idx });
                }
            }
        }

        // 5. Folded Done section (newest first; expanded when text-filtering or explicitly toggled)
        done_items.sort_by(|&a, &b| {
            let wa = &self.snapshot.work[a];
            let wb = &self.snapshot.work[b];
            wb.updated_at
                .cmp(&wa.updated_at)
                .then_with(|| wb.id.cmp(&wa.id))
        });
        if !done_items.is_empty() {
            let expanded = self.work_done_expanded || filtering || mode == WorkFilterMode::RunningOnly;
            rows.push(WorkRow::FoldToggle {
                kind: WorkFoldKind::Done,
                count: done_items.len(),
                expanded,
            });
            if expanded {
                for idx in done_items {
                    self.emit_single_work_item_with_runs(idx, 0, &[], true, 0, &query, &mut rows);
                }
            }
        }

        // 6. Folded Dropped (已否) section
        dropped_items.sort_by(|&a, &b| {
            let wa = &self.snapshot.work[a];
            let wb = &self.snapshot.work[b];
            wb.owner
                .is_some()
                .cmp(&wa.owner.is_some())
                .then_with(|| wb.updated_at.cmp(&wa.updated_at))
                .then_with(|| wb.id.cmp(&wa.id))
        });
        if !dropped_items.is_empty() {
            let expanded = self.work_dropped_expanded || filtering || mode == WorkFilterMode::RunningOnly;
            rows.push(WorkRow::FoldToggle {
                kind: WorkFoldKind::Dropped,
                count: dropped_items.len(),
                expanded,
            });
            if expanded {
                for idx in dropped_items {
                    self.emit_single_work_item_with_runs(idx, 0, &[], true, 0, &query, &mut rows);
                }
            }
        }

        let has_any_work_rows = !rows.is_empty();

        // 7. Unregistered runs (未登记) section at bottom of Work list:
        //    active/actionable runs (Running -> Queued -> Pending) appear first and default-expand;
        //    converged history (MergedUncleaned / Collected / Stopped) folds under `历史已收敛 N 条`.
        if matches!(mode, WorkFilterMode::All | WorkFilterMode::RunningOnly) {
            let unreg_runs: Vec<(usize, usize)> = self
                .snapshot
                .unregistered_runs()
                .into_iter()
                .filter(|&(ri, rj)| {
                    let r = &self.snapshot.repos[ri].runs[rj];
                    if !self.matches_work_repo_lane(&r.display_repo_name()) {
                        return false;
                    }
                    if mode == WorkFilterMode::RunningOnly
                        && !matches!(r.group, GroupKind::Running | GroupKind::Queued)
                    {
                        return false;
                    }
                    r.matches_filter(&query)
                })
                .collect();
            if !unreg_runs.is_empty() {
                let mut active_unreg: Vec<(usize, usize)> = Vec::new();
                let mut history_unreg: Vec<(usize, usize)> = Vec::new();
                for (ri, rj) in unreg_runs {
                    let r = &self.snapshot.repos[ri].runs[rj];
                    if is_unregistered_active_run(r) {
                        active_unreg.push((ri, rj));
                    } else {
                        history_unreg.push((ri, rj));
                    }
                }
                active_unreg.sort_by(|&(ra, ia), &(rb, ib)| {
                    let a = &self.snapshot.repos[ra].runs[ia];
                    let b = &self.snapshot.repos[rb].runs[ib];
                    unregistered_active_rank(a.group)
                        .cmp(&unregistered_active_rank(b.group))
                        .then_with(|| a.sort_start_key().cmp(&b.sort_start_key()))
                        .then_with(|| a.run.cmp(&b.run))
                });
                let total_unreg = active_unreg.len() + history_unreg.len();
                let has_active_unreg = active_unreg.iter().any(|&(ri, rj)| {
                    matches!(
                        self.snapshot.repos[ri].runs[rj].group,
                        GroupKind::Running | GroupKind::Queued
                    )
                });
                let expanded = if filtering || mode == WorkFilterMode::RunningOnly {
                    true
                } else if let Some(explicit) = self.work_unregistered_expanded {
                    explicit
                } else {
                    has_active_unreg || !has_any_work_rows
                };
                rows.push(WorkRow::FoldToggle {
                    kind: WorkFoldKind::Unregistered,
                    count: total_unreg,
                    expanded,
                });
                if expanded {
                    if !active_unreg.is_empty() {
                        self.push_run_sub_rows(None, &active_unreg, 0, &[], &mut rows);
                    }
                    if !history_unreg.is_empty() {
                        let hist_expanded = filtering || self.work_unregistered_history_expanded;
                        rows.push(WorkRow::FoldToggle {
                            kind: WorkFoldKind::UnregisteredHistory,
                            count: history_unreg.len(),
                            expanded: hist_expanded,
                        });
                        if hist_expanded {
                            self.push_run_sub_rows(None, &history_unreg, 0, &[], &mut rows);
                        }
                    }
                }
            }
        }

        // 8. Optional DAG queue (续派队列) section — hidden when 0
        if matches!(mode, WorkFilterMode::All | WorkFilterMode::RunningOnly) {
            let now_epoch = self.snapshot.generated_epoch.unwrap_or_else(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0)
            });
            let mut active_queue: Vec<usize> = Vec::new();
            let mut dispatched_queue: Vec<usize> = Vec::new();
            for (i, q) in self.snapshot.dag_queue.iter().enumerate() {
                if q.status == "cancelled"
                    || !self.matches_work_repo_lane(&q.repo)
                    || !q.matches_filter(&query)
                {
                    continue;
                }
                if q.status == "dispatched" {
                    if !self.show_all && q.is_stale_dispatched(now_epoch) {
                        continue;
                    }
                    dispatched_queue.push(i);
                } else {
                    active_queue.push(i);
                }
            }
            let visible_queue: Vec<usize> = if mode == WorkFilterMode::RunningOnly {
                active_queue.clone()
            } else if self.show_all || filtering {
                active_queue
                    .iter()
                    .chain(dispatched_queue.iter())
                    .copied()
                    .collect()
            } else if !active_queue.is_empty() {
                active_queue.clone()
            } else {
                dispatched_queue.clone()
            };
            if !visible_queue.is_empty() {
                let kind = if active_queue.is_empty() {
                    WorkFoldKind::DagQueueHistory
                } else {
                    WorkFoldKind::DagQueue
                };
                let default_expanded = !active_queue.is_empty() || self.show_all || filtering;
                let expanded = self.work_dag_queue_expanded.unwrap_or(default_expanded);
                rows.push(WorkRow::FoldToggle {
                    kind,
                    count: visible_queue.len(),
                    expanded,
                });
                if expanded {
                    for idx in visible_queue {
                        rows.push(WorkRow::DagQueueEntry { idx });
                    }
                }
            }
        }

        // 9. Optional Merges (合入批次) section — hidden when 0
        let lane_merges: Vec<usize> = self
            .filtered_merges
            .iter()
            .copied()
            .filter(|&idx| self.matches_work_repo_lane(&self.snapshot.merges[idx].repo_label))
            .collect();
        if mode == WorkFilterMode::All && !lane_merges.is_empty() {
            let expanded = self.work_merges_expanded || filtering;
            rows.push(WorkRow::FoldToggle {
                kind: WorkFoldKind::Merges,
                count: lane_merges.len(),
                expanded,
            });
            if expanded {
                for idx in lane_merges {
                    rows.push(WorkRow::MergeEntry { idx });
                }
            }
        }

        // 10. Optional External Tables (外挂表) collapsible section — hidden when empty/quiet
        let lane_tables: Vec<usize> = self
            .snapshot
            .tables
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.status != "missing"
                    && (!t.is_empty_quiet() || self.show_all)
                    && self.matches_work_repo_lane(&t.repo_label)
                    && (!filtering || t.matches_filter(&query))
            })
            .map(|(i, _)| i)
            .collect();
        if mode == WorkFilterMode::All && !lane_tables.is_empty() {
            let any_active_or_alert = lane_tables
                .iter()
                .any(|&ti| self.snapshot.tables[ti].has_active_or_alert());
            let default_expanded = any_active_or_alert || self.show_all || filtering;
            let expanded = self.work_tables_expanded.unwrap_or(default_expanded);
            rows.push(WorkRow::FoldToggle {
                kind: WorkFoldKind::ExternalTables,
                count: lane_tables.len(),
                expanded,
            });
            if expanded {
                for table_idx in lane_tables {
                    let tbl = &self.snapshot.tables[table_idx];
                    let tkey = tbl.selection_key();
                    let mut active_rows: Vec<usize> = Vec::new();
                    let mut folded_rows: Vec<usize> = Vec::new();
                    for (ri, r) in tbl.rows.iter().enumerate() {
                        if filtering && !r.matches_filter(&query) && !tbl.title.to_lowercase().contains(&query) && !tbl.id.to_lowercase().contains(&query) {
                            continue;
                        }
                        if r.is_folded_by_default() {
                            folded_rows.push(ri);
                        } else {
                            active_rows.push(ri);
                        }
                    }
                    active_rows.sort_by(|&a, &b| {
                        let ra = &tbl.rows[a];
                        let rb = &tbl.rows[b];
                        ra.state_priority()
                            .cmp(&rb.state_priority())
                            .then_with(|| ra.id.cmp(&rb.id))
                    });
                    folded_rows.sort_by(|&a, &b| {
                        let ra = &tbl.rows[a];
                        let rb = &tbl.rows[b];
                        ra.state_priority()
                            .cmp(&rb.state_priority())
                            .then_with(|| ra.id.cmp(&rb.id))
                    });
                    let total_rows = active_rows.len() + folded_rows.len();
                    let tbl_expanded = if filtering {
                        true
                    } else {
                        self.work_table_expanded
                            .get(&tkey)
                            .copied()
                            .unwrap_or(true)
                    };
                    rows.push(WorkRow::ExternalTableHeader {
                        table_idx,
                        expanded: tbl_expanded,
                        row_count: total_rows,
                    });
                    if tbl_expanded {
                        for row_idx in active_rows {
                            rows.push(WorkRow::ExternalTableRow { table_idx, row_idx });
                        }
                        if !folded_rows.is_empty() {
                            let folded_exp = self
                                .work_table_folded_expanded
                                .get(&tkey)
                                .copied()
                                .unwrap_or(self.show_all || filtering);
                            rows.push(WorkRow::ExternalTableFoldedRows {
                                table_idx,
                                count: folded_rows.len(),
                                expanded: folded_exp,
                            });
                            if folded_exp {
                                for row_idx in folded_rows {
                                    rows.push(WorkRow::ExternalTableRow { table_idx, row_idx });
                                }
                            }
                        }
                    }
                }
            }
        }

        self.finish_work_rows(rows, prev_id);
    }

    fn finish_work_rows(&mut self, rows: Vec<WorkRow>, prev_id: Option<String>) {
        self.work_rows = rows;
        let mut next_sel = None;
        if let Some(ref key) = prev_id {
            if let Some(target_run_id) = key.strip_prefix("__run_id__") {
                // Match exact chain round first, else latest/head RunSub for this run_id.
                for (i, row) in self.work_rows.iter().enumerate() {
                    if let WorkRow::RunSub {
                        repo_idx,
                        run_idx,
                        round_idx,
                        ..
                    } = row
                    {
                        let run = &self.snapshot.repos[*repo_idx].runs[*run_idx];
                        let round_matches = round_idx
                            .and_then(|ri| run.chain_rounds.get(ri))
                            .is_some_and(|cr| cr.run == target_run_id);
                        if round_matches || (round_idx.is_none() && run.run == target_run_id) {
                            next_sel = Some(i);
                            break;
                        }
                        if run.run == target_run_id
                            || run.chain_ids.iter().any(|c| c == target_run_id)
                        {
                            next_sel = Some(i);
                        }
                    }
                }
            } else {
                for (i, row) in self.work_rows.iter().enumerate() {
                    if self.work_row_selection_key(row).as_deref() == Some(key.as_str()) {
                        next_sel = Some(i);
                        break;
                    }
                }
            }
        }
        if next_sel.is_none() {
            next_sel = self
                .work_rows
                .iter()
                .position(|r| {
                    matches!(
                        r,
                        WorkRow::Item { .. }
                            | WorkRow::RunSub { .. }
                            | WorkRow::Candidate { .. }
                            | WorkRow::DagQueueEntry { .. }
                            | WorkRow::MergeEntry { .. }
                            | WorkRow::ExternalTableHeader { .. }
                            | WorkRow::ExternalTableRow { .. }
                    )
                })
                .or_else(|| self.work_rows.iter().position(WorkRow::is_selectable));
        }
        if next_sel != self.selected_work_row {
            self.selected_work_row = next_sel;
            self.detail_scroll = 0;
        }
        if self.selected_work_row.is_none() {
            self.work_scroll_line = 0;
        }
    }

    pub fn move_work_selection(&mut self, delta: isize) -> bool {
        let selectable: Vec<usize> = self
            .work_rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| r.is_selectable().then_some(i))
            .collect();
        if selectable.is_empty() {
            self.selected_work_row = None;
            return false;
        }
        let cur_pos = self
            .selected_work_row
            .and_then(|sel| selectable.iter().position(|&i| i == sel))
            .unwrap_or(0);
        let next_pos = if delta >= 0 {
            (cur_pos + delta as usize).min(selectable.len() - 1)
        } else {
            cur_pos.saturating_sub((-delta) as usize)
        };
        let next_row = Some(selectable[next_pos]);
        if next_row != self.selected_work_row {
            self.selected_work_row = next_row;
            self.detail_scroll = 0;
            true
        } else {
            false
        }
    }

    pub fn toggle_selected_work_fold(&mut self) -> bool {
        let Some(row_idx) = self.selected_work_row else {
            return false;
        };
        match self.work_rows.get(row_idx).cloned() {
            Some(WorkRow::FoldToggle { kind, expanded, .. }) => {
                let preserve = match kind {
                    WorkFoldKind::Deferred => {
                        self.work_deferred_expanded = !expanded;
                        "__fold_deferred__".to_string()
                    }
                    WorkFoldKind::Candidates => {
                        self.work_candidates_expanded = !expanded;
                        "__fold_candidates__".to_string()
                    }
                    WorkFoldKind::Done => {
                        self.work_done_expanded = !expanded;
                        "__fold_done__".to_string()
                    }
                    WorkFoldKind::Dropped => {
                        self.work_dropped_expanded = !expanded;
                        "__fold_dropped__".to_string()
                    }
                    WorkFoldKind::Unregistered => {
                        self.work_unregistered_expanded = Some(!expanded);
                        "__fold_unregistered__".to_string()
                    }
                    WorkFoldKind::UnregisteredHistory => {
                        self.work_unregistered_history_expanded = !expanded;
                        "__fold_unregistered_history__".to_string()
                    }
                    WorkFoldKind::DagQueue => {
                        self.work_dag_queue_expanded = Some(!expanded);
                        "__fold_dag_queue__".to_string()
                    }
                    WorkFoldKind::DagQueueHistory => {
                        self.work_dag_queue_expanded = Some(!expanded);
                        "__fold_dag_queue_history__".to_string()
                    }
                    WorkFoldKind::Merges => {
                        self.work_merges_expanded = !expanded;
                        "__fold_merges__".to_string()
                    }
                    WorkFoldKind::ExternalTables => {
                        self.work_tables_expanded = Some(!expanded);
                        "__fold_tables__".to_string()
                    }
                };
                self.rebuild_work_rows(Some(preserve));
                self.dirty = true;
                true
            }
            Some(WorkRow::ExternalTableHeader {
                table_idx,
                expanded,
                row_count,
            }) => {
                if row_count == 0 {
                    return false;
                }
                let Some(tbl) = self.snapshot.tables.get(table_idx) else {
                    return false;
                };
                let tkey = tbl.selection_key();
                self.work_table_expanded.insert(tkey.clone(), !expanded);
                self.rebuild_work_rows(Some(format!("__table__{tkey}")));
                self.dirty = true;
                true
            }
            Some(WorkRow::ExternalTableFoldedRows {
                table_idx,
                expanded,
                ..
            }) => {
                let Some(tbl) = self.snapshot.tables.get(table_idx) else {
                    return false;
                };
                let tkey = tbl.selection_key();
                self.work_table_folded_expanded
                    .insert(tkey.clone(), !expanded);
                self.rebuild_work_rows(Some(format!("__table_fold__{tkey}")));
                self.dirty = true;
                true
            }
            _ => false,
        }
    }

    pub fn set_selected_work_fold(&mut self, want_expanded: bool) -> bool {
        let Some(row_idx) = self.selected_work_row else {
            return false;
        };
        let expanded = match self.work_rows.get(row_idx) {
            Some(&WorkRow::FoldToggle { expanded, .. }) => expanded,
            Some(&WorkRow::ExternalTableHeader {
                expanded,
                row_count,
                ..
            }) if row_count > 0 => expanded,
            Some(&WorkRow::ExternalTableFoldedRows { expanded, .. }) => expanded,
            _ => return false,
        };
        if expanded == want_expanded {
            return false;
        }
        self.toggle_selected_work_fold()
    }

    /// Expand or collapse linked run sub-rows under the currently selected `WorkRow::Item`.
    /// Returns `true` if the expansion state changed.
    pub fn set_selected_work_item_runs_expanded(&mut self, force: Option<bool>) -> bool {
        let Some(row_idx) = self.selected_work_row else {
            return false;
        };
        let Some(&WorkRow::Item {
            work_idx,
            run_count,
            runs_expanded,
            ..
        }) = self.work_rows.get(row_idx)
        else {
            return false;
        };
        if run_count == 0 {
            return false;
        }
        let next = force.unwrap_or(!runs_expanded);
        if next == runs_expanded {
            return false;
        }
        let wid = self.snapshot.work[work_idx].id.clone();
        self.work_item_expanded.insert(wid.clone(), next);
        self.rebuild_work_rows(Some(wid));
        self.dirty = true;
        true
    }

    /// Jump directly to a Run by ID inside `2 工作`, expanding its owning work item (or the
    ///「未登记」group) and selecting the matching `WorkRow::RunSub`.
    pub fn jump_to_run_by_id(&mut self, run_id: &str) -> bool {
        let Some((_, _, run_ref)) = self.snapshot.find_run_by_id(run_id) else {
            return false;
        };
        let target_run_id = run_ref.run.clone();
        let owner_wid = self.snapshot.registered_work_id_for_run(run_ref);
        if !self.filter.is_empty() && !run_ref.matches_filter(&self.filter.trim().to_lowercase()) {
            self.filter.clear();
        }
        if !self.matches_repo_scope(&run_ref.display_repo_name()) {
            self.repo_scope = None;
        }
        self.work_filter_mode = WorkFilterMode::All;

        if let Some(wid) = owner_wid {
            if let Some(w) = self.snapshot.work_item_by_id(&wid).cloned() {
                if !self.matches_repo_scope(&w.repo_label) {
                    self.repo_scope = None;
                }
                if w.state == "deferred" {
                    self.work_deferred_expanded = true;
                } else if w.state == "done" {
                    if w.closed_kind == "dropped" {
                        self.work_dropped_expanded = true;
                    } else {
                        self.work_done_expanded = true;
                    }
                }
            }
            self.work_item_expanded.insert(wid, true);
        } else {
            self.work_unregistered_expanded = Some(true);
            if !is_unregistered_active_run(run_ref) {
                self.work_unregistered_history_expanded = true;
            }
        }

        let lookup_id = if run_id.is_empty() {
            target_run_id
        } else {
            run_id.to_string()
        };
        self.rebuild_side_lists();
        self.rebuild_work_rows(Some(format!("__run_id__{lookup_id}")));
        self.overlay = Overlay::None;
        self.tab = ViewTab::Work;
        self.focus = FocusPane::List;
        self.detail_scroll = 0;
        self.dirty = true;
        true
    }

    /// Jump from a Work item (or open WorkCard) to its linked Run sub-row in the Work view.
    pub fn jump_to_work_run(&mut self, work_id: Option<&str>) -> bool {
        let item = match work_id {
            Some(id) => self.snapshot.work_item_by_id(id).cloned(),
            None => self.selected_work_item().cloned(),
        };
        let Some(item) = item else {
            self.set_toast("当前没有选中的工作项");
            return false;
        };
        let Some((_, _, run_ref)) = self.snapshot.find_run_for_work(&item) else {
            if let Some(last_rid) = item.runs.last() {
                self.set_toast(format!("关联 run 已清理（delegate show {last_rid}）"));
            } else {
                self.set_toast("该工作项暂无关联 run");
            }
            return false;
        };
        let target_run_id = run_ref.run.clone();
        self.jump_to_run_by_id(&target_run_id)
    }

    /// Jump to a specific work item ID in the Work tab (expanding folds if needed).
    pub fn jump_to_work_id(&mut self, work_id: &str) -> bool {
        let Some(item) = self.snapshot.work_item_by_id(work_id).cloned() else {
            return false;
        };
        if item.state == "deferred" {
            self.work_deferred_expanded = true;
        } else if item.state == "done" {
            if item.closed_kind == "dropped" {
                self.work_dropped_expanded = true;
            } else {
                self.work_done_expanded = true;
            }
        }
        let mut cleared_scope = false;
        if !self.matches_repo_scope(&item.repo_label) {
            self.repo_scope = None;
            cleared_scope = true;
        }
        self.work_filter_mode = WorkFilterMode::All;
        if cleared_scope {
            self.rebuild_side_lists();
        }
        self.rebuild_work_rows(Some(work_id.to_string()));
        self.tab = ViewTab::Work;
        self.focus = FocusPane::List;
        self.detail_scroll = 0;
        self.dirty = true;
        true
    }

    /// Jump to the first (or next, if already selected) active alert targeting `2 工作`.
    pub fn jump_to_work_alert(&mut self) -> bool {
        let targets: Vec<String> = self
            .snapshot
            .effective_alerts()
            .into_iter()
            .filter(|a| a.target_tab == 2)
            .filter_map(|a| a.target_id)
            .collect();
        if targets.is_empty() {
            return false;
        }
        let current_id = self
            .selected_work_item()
            .map(|w| w.id.clone())
            .or_else(|| self.selected_run().map(|r| r.run.clone()))
            .or_else(|| {
                self.selected_external_table_header()
                    .map(ExternalTableItem::alert_target_id)
            });
        let start_idx = current_id
            .as_deref()
            .and_then(|cur| targets.iter().position(|t| t == cur))
            .map(|pos| (pos + 1) % targets.len())
            .unwrap_or(0);
        for offset in 0..targets.len() {
            let tid = &targets[(start_idx + offset) % targets.len()];
            if self.jump_to_table_target(tid)
                || self.jump_to_work_id(tid)
                || self.jump_to_run_by_id(tid)
            {
                return true;
            }
        }
        false
    }

    pub fn find_table_by_target_id(&self, target_id: &str) -> Option<(usize, &ExternalTableItem)> {
        if let Some(rest) = target_id.strip_prefix("table::") {
            if let Some((repo, tid)) = rest.rsplit_once("::") {
                if let Some(found) = self
                    .snapshot
                    .tables
                    .iter()
                    .enumerate()
                    .find(|(_, t)| t.repo == repo && t.id == tid)
                {
                    return Some(found);
                }
                return self
                    .snapshot
                    .tables
                    .iter()
                    .enumerate()
                    .find(|(_, t)| t.id == tid);
            }
            return self
                .snapshot
                .tables
                .iter()
                .enumerate()
                .find(|(_, t)| t.id == rest);
        }
        None
    }

    pub fn jump_to_table_target(&mut self, target_id: &str) -> bool {
        let Some((table_idx, _)) = self.find_table_by_target_id(target_id) else {
            return false;
        };
        self.jump_to_table_by_index(table_idx)
    }

    pub fn jump_to_table_by_index(&mut self, table_idx: usize) -> bool {
        let Some(tbl) = self.snapshot.tables.get(table_idx) else {
            return false;
        };
        let tkey = tbl.selection_key();
        let repo_label = tbl.repo_label.clone();
        let mut need_side = false;
        if self.repo_scope.is_some() && !self.matches_work_repo_lane(&repo_label) {
            self.repo_scope = None;
            need_side = true;
        }
        if self.work_filter_mode != WorkFilterMode::All {
            self.work_filter_mode = WorkFilterMode::All;
        }
        if !self.filter.is_empty() {
            self.filter.clear();
            need_side = true;
        }
        if need_side {
            self.rebuild_side_lists();
        }
        self.work_tables_expanded = Some(true);
        self.rebuild_work_rows(Some(format!("__table__{tkey}")));
        self.tab = ViewTab::Work;
        self.focus = FocusPane::List;
        self.detail_scroll = 0;
        self.dirty = true;
        true
    }

    pub fn selected_external_table_header(&self) -> Option<&ExternalTableItem> {
        let row_idx = self.selected_work_row?;
        match self.work_rows.get(row_idx)? {
            WorkRow::ExternalTableHeader { table_idx, .. } => self.snapshot.tables.get(*table_idx),
            _ => None,
        }
    }

    pub fn selected_external_table_row(&self) -> Option<(&ExternalTableItem, &ExternalTableRow)> {
        let row_idx = self.selected_work_row?;
        match self.work_rows.get(row_idx)? {
            WorkRow::ExternalTableRow { table_idx, row_idx } => {
                let tbl = self.snapshot.tables.get(*table_idx)?;
                let row = tbl.rows.get(*row_idx)?;
                Some((tbl, row))
            }
            _ => None,
        }
    }

    pub fn selected_external_table_folded_rows(&self) -> Option<(&ExternalTableItem, usize, bool)> {
        let row_idx = self.selected_work_row?;
        match self.work_rows.get(row_idx)? {
            WorkRow::ExternalTableFoldedRows {
                table_idx,
                count,
                expanded,
            } => self
                .snapshot
                .tables
                .get(*table_idx)
                .map(|t| (t, *count, *expanded)),
            _ => None,
        }
    }

    pub fn selected_run(&self) -> Option<&RunItem> {
        let (repo_idx, run_idx) = self.selected_run_indices()?;
        self.snapshot.repos.get(repo_idx)?.runs.get(run_idx)
    }

    /// Selected run indices `(repo_idx, run_idx)` when a run sub-row is highlighted in Work view.
    pub fn preview_run_indices(&self) -> Option<(usize, usize)> {
        self.selected_run_indices()
    }

    /// On-demand read + cache of `<runsDir>/<run>/card.json` for a single run (zero snapshot bloat).
    pub fn get_or_load_run_card(&mut self, repo_idx: usize, run_idx: usize) -> Option<&RunCardL1> {
        let repo = self.snapshot.repos.get(repo_idx)?;
        let run = repo.runs.get(run_idx)?;
        let key = run.cache_key();
        if !self.card_cache.contains_key(&key) {
            let runs_dir = repo.effective_runs_dir();
            let loaded = crate::data::read_run_card_json(&runs_dir, &run.run);
            self.card_cache.insert(key.clone(), loaded);
        }
        self.card_cache.get(&key).and_then(|o| o.as_ref())
    }

    pub fn selected_merge_row(&self) -> Option<&MergeRunItem> {
        let row_idx = self.selected_work_row?;
        match self.work_rows.get(row_idx)? {
            WorkRow::MergeEntry { idx } => self.snapshot.merges.get(*idx),
            _ => None,
        }
    }

    /// Interactive entries for `1 总览` card ① (需要关注).
    pub fn overview_attention_entries(&self) -> Vec<OverviewAttentionEntry> {
        let mut out = Vec::new();
        // Owner open items first
        let mut owners: Vec<usize> = self
            .snapshot
            .work
            .iter()
            .enumerate()
            .filter(|(_, w)| {
                !w.ephemeral
                    && w.state != "done"
                    && w.owner.is_some()
                    && self.matches_repo_scope(&w.repo_label)
            })
            .map(|(i, _)| i)
            .collect();
        owners.sort_by(|&a, &b| {
            let wa = &self.snapshot.work[a];
            let wb = &self.snapshot.work[b];
            wa.owner
                .as_ref()
                .map(|o| o.kind)
                .cmp(&wb.owner.as_ref().map(|o| o.kind))
                .then_with(|| wa.id.cmp(&wb.id))
        });
        for work_idx in owners {
            out.push(OverviewAttentionEntry::OwnerWork { work_idx });
        }

        // Active external table alerts (`high` before pending runs, `normal` after)
        let mut table_high: Vec<(usize, usize)> = Vec::new();
        let mut table_normal: Vec<(usize, usize)> = Vec::new();
        for (ti, tbl) in self.snapshot.tables.iter().enumerate() {
            if !self.matches_repo_scope(&tbl.repo_label) {
                continue;
            }
            for (ai, al) in tbl.active_alerts() {
                if al.severity == "high" {
                    table_high.push((ti, ai));
                } else {
                    table_normal.push((ti, ai));
                }
            }
        }
        for (table_idx, alert_idx) in table_high {
            out.push(OverviewAttentionEntry::TableAlert {
                table_idx,
                alert_idx,
            });
        }

        // Fresh pending runs across repos (stale >24h without open work folded into StaleFold)
        let open_work_ids: HashSet<&str> = self
            .snapshot
            .work
            .iter()
            .filter(|w| !w.ephemeral && w.state != "done" && self.matches_repo_scope(&w.repo_label))
            .map(|w| w.id.as_str())
            .collect();
        let open_work_runs: HashSet<&str> = self
            .snapshot
            .work
            .iter()
            .filter(|w| !w.ephemeral && w.state != "done" && self.matches_repo_scope(&w.repo_label))
            .flat_map(|w| w.runs.iter().map(String::as_str))
            .collect();

        let mut fresh: Vec<(usize, usize)> = Vec::new();
        let mut stale: Vec<(usize, usize)> = Vec::new();
        for (ri, repo) in self.snapshot.repos.iter().enumerate() {
            for (rj, r) in repo.runs.iter().enumerate() {
                if !self.matches_repo_scope(&r.display_repo_name()) {
                    continue;
                }
                if r.group != GroupKind::Pending
                    || r.claim_label.is_some()
                    || r.defer_label.is_some()
                {
                    continue;
                }
                let attached = open_work_runs.contains(r.run.as_str())
                    || r.work_id
                        .as_deref()
                        .is_some_and(|wid| open_work_ids.contains(wid));
                if r.is_stale_pending() && !attached {
                    stale.push((ri, rj));
                } else {
                    fresh.push((ri, rj));
                }
            }
        }
        fresh.sort_by(|&(ra, ia), &(rb, ib)| {
            let a = &self.snapshot.repos[ra].runs[ia];
            let b = &self.snapshot.repos[rb].runs[ib];
            b.is_urgent_pending()
                .cmp(&a.is_urgent_pending())
                .then_with(|| a.last_activity_seconds().cmp(&b.last_activity_seconds()))
        });
        for (repo_idx, run_idx) in fresh {
            out.push(OverviewAttentionEntry::PendingRun { repo_idx, run_idx });
        }
        for (table_idx, alert_idx) in table_normal {
            out.push(OverviewAttentionEntry::TableAlert {
                table_idx,
                alert_idx,
            });
        }
        if !stale.is_empty() {
            out.push(OverviewAttentionEntry::StaleFold { count: stale.len() });
            if self.overview_stale_expanded {
                stale.sort_by(|&(ra, ia), &(rb, ib)| {
                    self.snapshot.repos[ra].runs[ia]
                        .last_activity_seconds()
                        .cmp(&self.snapshot.repos[rb].runs[ib].last_activity_seconds())
                });
                for (repo_idx, run_idx) in stale {
                    out.push(OverviewAttentionEntry::PendingRun { repo_idx, run_idx });
                }
            }
        }
        out
    }

    /// Interactive entries for `1 总览` card ② (正在运行与波次预估).
    pub fn overview_running_entries(&self) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        for (ri, repo) in self.snapshot.repos.iter().enumerate() {
            for (rj, r) in repo.runs.iter().enumerate() {
                if !self.matches_repo_scope(&r.display_repo_name()) {
                    continue;
                }
                if matches!(r.group, GroupKind::Running | GroupKind::Queued) {
                    out.push((ri, rj));
                }
            }
        }
        out.sort_by(|&(ra, ia), &(rb, ib)| {
            let a = &self.snapshot.repos[ra].runs[ia];
            let b = &self.snapshot.repos[rb].runs[ib];
            a.group
                .cmp(&b.group)
                .then_with(|| a.idle_seconds.unwrap_or(u64::MAX).cmp(&b.idle_seconds.unwrap_or(u64::MAX)))
                .then_with(|| b.run.cmp(&a.run))
        });
        out
    }

    /// Interactive active chain rows for `1 总览` card ③ (工作表推进链): active pool items
    /// (excluding TimedWait, Deferred, Done, Dropped, and Candidates).
    pub fn overview_work_chain_rows(&self) -> Vec<WorkRow> {
        let mut out = Vec::new();
        for row in &self.work_rows {
            if let WorkRow::Item { work_idx, .. } = row {
                let b = self.snapshot.work[*work_idx].bucket();
                if matches!(
                    b,
                    WorkBucket::Owner
                        | WorkBucket::NeedsAction
                        | WorkBucket::InProgress
                        | WorkBucket::Ready
                        | WorkBucket::Waiting
                ) {
                    out.push(row.clone());
                }
            }
        }
        out
    }

    /// Recent deliveries for `1 总览` card ⑤ (最近交付).
    pub fn overview_delivery_entries(&self) -> Vec<RecentDeliveryItem> {
        self.snapshot
            .effective_recent_deliveries()
            .into_iter()
            .filter(|d| self.matches_delivery_scope(d))
            .collect()
    }

    pub fn selected_dag_queue(&self) -> Option<&DagQueueItem> {
        let row_idx = self.selected_work_row?;
        match self.work_rows.get(row_idx)? {
            WorkRow::DagQueueEntry { idx } => self.snapshot.dag_queue.get(*idx),
            _ => None,
        }
    }

    pub fn selected_event_item(&self) -> Option<&EventItem> {
        let pos = self.selected_event?;
        let &ev_idx = self.filtered_events.get(pos)?;
        self.snapshot.events.get(ev_idx)
    }

    pub fn selected_merge_item(&self) -> Option<&MergeRunItem> {
        let pos = self.selected_merge?;
        let &idx = self.filtered_merges.get(pos)?;
        self.snapshot.merges.get(idx)
    }

    pub fn selected_candidate_item(&self) -> Option<&RadarCandidateItem> {
        let pos = self.selected_candidate?;
        let &idx = self.filtered_candidates.get(pos)?;
        self.snapshot.candidates.get(idx)
    }

    pub fn selected_account_row(&self) -> Option<AccountRow> {
        let pos = self.selected_account?;
        self.filtered_accounts.get(pos).copied()
    }

    pub fn selected_account_item(&self) -> Option<&AgyAccountItem> {
        match self.selected_account_row()? {
            AccountRow::Slot(idx) => self.snapshot.agy_accounts.accounts.get(idx),
            AccountRow::Auto => None,
        }
    }

    /// Returns `(unacked, acked)` quota rate shift counts relevant to the currently selected
    /// row on the Quota tab (`Auto` aggregates all accounts; `Slot` scopes to that account).
    pub fn selected_quota_shift_counts(&self) -> (usize, usize) {
        let shifts = &self.snapshot.agy_accounts.rate_shifts;
        match self.selected_account_row() {
            Some(AccountRow::Auto) => {
                let unacked = shifts.iter().filter(|s| !s.acked).count();
                let acked = shifts.iter().filter(|s| s.acked).count();
                (unacked, acked)
            }
            Some(AccountRow::Slot(idx)) => {
                let Some(acct) = self.snapshot.agy_accounts.accounts.get(idx) else {
                    return (0, 0);
                };
                let unacked = shifts
                    .iter()
                    .filter(|s| s.account == acct.id && !s.acked)
                    .count();
                let acked = shifts
                    .iter()
                    .filter(|s| s.account == acct.id && s.acked)
                    .count();
                (unacked, acked)
            }
            None => (0, 0),
        }
    }

    pub fn is_account_revealed(&self, id: &str) -> bool {
        self.revealed_accounts.contains(id)
    }

    pub fn move_account_selection(&mut self, delta: isize) -> bool {
        if self.filtered_accounts.is_empty() {
            self.selected_account = None;
            return false;
        }
        let len = self.filtered_accounts.len();
        let cur = self.selected_account.unwrap_or(0);
        let next = if delta >= 0 {
            (cur + delta as usize).min(len - 1)
        } else {
            cur.saturating_sub((-delta) as usize)
        };
        if Some(next) != self.selected_account {
            self.selected_account = Some(next);
            self.detail_scroll = 0;
            self.account_switch_error = None;
            true
        } else {
            false
        }
    }

    pub fn open_auto_switch_confirm(&mut self) -> bool {
        if self.switching_account.is_some() {
            self.set_toast("正在切换账号，请稍候…");
            return false;
        }
        if self.snapshot.agy_accounts.auto_switch.enabled {
            self.set_toast("委派当前已是 auto 负载均衡");
            return false;
        }
        let available_slots = self
            .snapshot
            .agy_accounts
            .accounts
            .iter()
            .filter(|a| !a.is_auth_failed())
            .count();
        if available_slots < 2 {
            self.set_toast("开启 auto 负载均衡需要至少 2 个可用槽位");
            return false;
        }
        self.overlay = Overlay::ConfirmAccountSwitch {
            id: "auto".to_string(),
            email: String::new(),
            current_active: self.snapshot.agy_accounts.active.clone(),
            is_already_active: false,
            running_count: self.snapshot.agy_accounts.running_agy.len(),
        };
        self.dirty = true;
        true
    }

    pub fn open_account_switch_confirm(&mut self) -> bool {
        if self.switching_account.is_some() {
            self.set_toast("正在切换账号，请稍候…");
            return false;
        }
        let is_auto_now = self.snapshot.agy_accounts.auto_switch.enabled;
        let current_label = if is_auto_now {
            Some("auto".to_string())
        } else {
            self.snapshot.agy_accounts.active.clone()
        };
        match self.selected_account_row() {
            Some(AccountRow::Auto) => self.open_auto_switch_confirm(),
            Some(AccountRow::Slot(idx)) => {
                let Some(acct) = self.snapshot.agy_accounts.accounts.get(idx).cloned() else {
                    self.set_toast("当前没有可切换的 agy 账号");
                    return false;
                };
                self.overlay = Overlay::ConfirmAccountSwitch {
                    id: acct.id,
                    email: acct.email,
                    current_active: current_label,
                    is_already_active: acct.active && !is_auto_now,
                    running_count: self.snapshot.agy_accounts.running_agy.len(),
                };
                self.dirty = true;
                true
            }
            None => {
                self.set_toast("当前没有可切换的 agy 账号");
                false
            }
        }
    }

    pub fn open_host_login_switch_confirm(&mut self) -> AppAction {
        if self.switching_account.is_some() {
            self.set_toast("正在切换账号，请稍候…");
            return AppAction::Redraw;
        }
        match self.selected_account_row() {
            Some(AccountRow::Auto) => {
                self.set_toast("主控登录不支持 auto，请先选中具体账号再按 m");
                AppAction::Redraw
            }
            Some(AccountRow::Slot(idx)) => {
                let Some(acct) = self.snapshot.agy_accounts.accounts.get(idx).cloned() else {
                    self.set_toast("当前没有可切换的 agy 账号");
                    return AppAction::Redraw;
                };
                let agy = &self.snapshot.agy_accounts;
                if agy.is_host_login(&acct.id) && !agy.live_drifted {
                    if agy.pending_host_login_slot().is_some() {
                        let target_id = acct.id;
                        self.switching_account = Some(target_id.clone());
                        self.account_switch_error = None;
                        self.dirty = true;
                        return AppAction::SwitchAgyHostLogin {
                            id: target_id,
                            force: false,
                        };
                    }
                    self.set_toast(format!("{} 已是当前主控登录", acct.id));
                    return AppAction::Redraw;
                }
                let bare_running_count = agy.bare_running_agy_count();
                let current_host = agy.host_login_display();
                let untracked_live =
                    agy.host_login_slot().is_none() && !agy.live_email.trim().is_empty();
                let force_suggested = bare_running_count > 0 || untracked_live;
                self.overlay = Overlay::ConfirmHostLoginSwitch {
                    id: acct.id,
                    email: acct.email,
                    bare_running_count,
                    current_host,
                    force_suggested,
                };
                self.dirty = true;
                AppAction::Redraw
            }
            None => {
                self.set_toast("当前没有可切换的 agy 账号");
                AppAction::Redraw
            }
        }
    }

    pub fn open_colab_stop_confirm(&mut self) -> AppAction {
        let Some(ref colab) = self.colab else {
            return AppAction::None;
        };
        if colab.active_assignments == 0 {
            return AppAction::None;
        }
        if self.colab_stopping {
            self.set_toast("Colab 停机正在执行中…");
            return AppAction::Redraw;
        }
        if !colab.cli_available {
            self.set_toast("未检测到 colab 命令，无法执行停机");
            return AppAction::Redraw;
        }
        let target = colab.primary_stop_session();
        let session_name = target
            .filter(|s| s.has_concrete_name())
            .map(|s| s.name.trim().to_string());
        let gpu = target
            .map(|s| s.gpu.trim())
            .filter(|g| !g.is_empty())
            .map(ToString::to_string)
            .or_else(|| colab.idle_alert.as_ref().map(|a| a.gpu.clone()))
            .unwrap_or_else(|| colab.primary_gpu());
        let run_name = target.and_then(|s| s.run_name.clone());
        let step = target.and_then(|s| s.step);
        let idle_reason = colab.idle_alert.as_ref().map(format_idle_reason_detail);
        self.overlay = Overlay::ConfirmColabStop {
            session_name,
            gpu,
            rate_per_hr_x100: colab.rate_per_hr_x100,
            balance_x100: colab.balance_x100,
            active_assignments: colab.active_assignments,
            run_name,
            step,
            idle_reason,
        };
        self.dirty = true;
        AppAction::Redraw
    }

    pub fn move_merge_selection(&mut self, delta: isize) -> bool {
        if self.filtered_merges.is_empty() {
            self.selected_merge = None;
            return false;
        }
        let len = self.filtered_merges.len();
        let cur = self.selected_merge.unwrap_or(0);
        let next = if delta >= 0 {
            (cur + delta as usize).min(len - 1)
        } else {
            cur.saturating_sub((-delta) as usize)
        };
        if Some(next) != self.selected_merge {
            self.selected_merge = Some(next);
            self.detail_scroll = 0;
            true
        } else {
            false
        }
    }

    pub fn move_candidate_selection(&mut self, delta: isize) -> bool {
        if self.filtered_candidates.is_empty() {
            self.selected_candidate = None;
            return false;
        }
        let len = self.filtered_candidates.len();
        let cur = self.selected_candidate.unwrap_or(0);
        let next = if delta >= 0 {
            (cur + delta as usize).min(len - 1)
        } else {
            cur.saturating_sub((-delta) as usize)
        };
        if Some(next) != self.selected_candidate {
            self.selected_candidate = Some(next);
            self.detail_scroll = 0;
            true
        } else {
            false
        }
    }

    pub fn move_event_selection(&mut self, delta: isize) -> bool {
        if self.filtered_events.is_empty() {
            self.selected_event = None;
            return false;
        }
        let len = self.filtered_events.len();
        let cur = self.selected_event.unwrap_or(len - 1);
        let next = if delta >= 0 {
            (cur + delta as usize).min(len - 1)
        } else {
            cur.saturating_sub((-delta) as usize)
        };
        self.events_follow = next + 1 >= len;
        if Some(next) != self.selected_event {
            self.selected_event = Some(next);
            self.detail_scroll = 0;
            true
        } else {
            false
        }
    }

    pub fn selected_result_excerpt(&self) -> Option<(String, bool, usize)> {
        let run = self.selected_run()?;
        let cached = self.result_cache.get(&run.cache_key())?;
        match cached {
            Ok(text) => {
                let total_chars = text.chars().count();
                let (excerpt, truncated) = extract_result_excerpt(text, 4, 14);
                Some((excerpt, truncated, total_chars))
            }
            Err(_) => None,
        }
    }

    pub fn selected_result_error(&self) -> Option<&str> {
        let run = self.selected_run()?;
        match self.result_cache.get(&run.cache_key())? {
            Err(e) => Some(e.as_str()),
            Ok(_) => None,
        }
    }

    pub fn needs_selected_result(&self) -> bool {
        let Some(run) = self.selected_run() else {
            return false;
        };
        run.has_result && !self.result_cache.contains_key(&run.cache_key())
    }

    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
        self.dirty = true;
    }

    pub fn expire_toast(&mut self) -> bool {
        if let Some((_, at)) = &self.toast {
            if at.elapsed() >= Duration::from_secs(4) {
                self.toast = None;
                self.dirty = true;
                return true;
            }
        }
        false
    }

    pub fn open_command_modal(&mut self, action: WriteAction) {
        let Some(run) = self.selected_run().cloned() else {
            self.set_toast("请先展开并选中一条运行子行");
            return;
        };
        let (command, note) = build_write_command(&self.delegate_bin, &self.cwd, &run, action);
        self.overlay = Overlay::CommandModal {
            action_label: action.label().to_string(),
            command,
            note,
        };
        self.dirty = true;
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> AppAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return AppAction::Quit;
        }

        if self.filter_mode {
            return self.handle_filter_key(key);
        }

        match &mut self.overlay {
            Overlay::None => self.handle_main_key(key),
            Overlay::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') | KeyCode::Enter
                ) {
                    self.overlay = Overlay::None;
                    self.dirty = true;
                    AppAction::Redraw
                } else {
                    AppAction::None
                }
            }
            Overlay::CommandModal { command, .. } => {
                let cmd_clone = command.clone();
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') => {
                        self.overlay = Overlay::None;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Char('y') | KeyCode::Enter => {
                        self.overlay = Overlay::None;
                        self.dirty = true;
                        AppAction::CopyClipboard(cmd_clone)
                    }
                    KeyCode::Char('o') => AppAction::QuitAndPrint(cmd_clone),
                    _ => AppAction::None,
                }
            }
            Overlay::FullResult {
                run_id,
                content,
                scroll,
                ..
            } => {
                let run_id_clone = run_id.clone();
                let content_clone = content.clone();
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter => {
                        self.overlay = Overlay::None;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        *scroll = scroll.saturating_add(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        *scroll = scroll.saturating_sub(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::PageDown | KeyCode::Char(' ') => {
                        *scroll = scroll.saturating_add(15);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::PageUp => {
                        *scroll = scroll.saturating_sub(15);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Home | KeyCode::Char('g') => {
                        *scroll = 0;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::End | KeyCode::Char('G') => {
                        *scroll = usize::MAX / 2;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Char('P') => AppAction::OpenPager(content_clone),
                    KeyCode::Char('y') => {
                        let cmd = self
                            .selected_run()
                            .map(|r| {
                                format_repo_cmd(
                                    &self.cwd,
                                    &r.repo_path,
                                    &format!(
                                        "{} result {}",
                                        shell_quote(&self.delegate_bin.to_string_lossy()),
                                        shell_quote(&run_id_clone)
                                    ),
                                )
                            })
                            .unwrap_or_default();
                        AppAction::CopyClipboard(cmd)
                    }
                    _ => AppAction::None,
                }
            }
            Overlay::DiffStat { run_id, scroll, .. } => {
                let run_id_clone = run_id.clone();
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('d') => {
                        self.overlay = Overlay::None;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        *scroll = scroll.saturating_add(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        *scroll = scroll.saturating_sub(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::PageDown => {
                        *scroll = scroll.saturating_add(15);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::PageUp => {
                        *scroll = scroll.saturating_sub(15);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Home | KeyCode::Char('g') => {
                        *scroll = 0;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::End | KeyCode::Char('G') => {
                        *scroll = usize::MAX / 2;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Char('y') => {
                        let cmd = self
                            .selected_run()
                            .map(|r| {
                                format_repo_cmd(
                                    &self.cwd,
                                    &r.repo_path,
                                    &format!(
                                        "{} diff --total {}",
                                        shell_quote(&self.delegate_bin.to_string_lossy()),
                                        shell_quote(&run_id_clone)
                                    ),
                                )
                            })
                            .unwrap_or_default();
                        AppAction::CopyClipboard(cmd)
                    }
                    _ => AppAction::None,
                }
            }
            Overlay::ConfirmAccountSwitch { id, .. } => {
                let target_id = id.clone();
                match key.code {
                    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => {
                        self.overlay = Overlay::None;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Enter | KeyCode::Char('y') => {
                        self.overlay = Overlay::None;
                        self.switching_account = Some(target_id.clone());
                        self.account_switch_error = None;
                        self.dirty = true;
                        AppAction::SwitchAgyAccount(target_id)
                    }
                    _ => AppAction::None,
                }
            }
            Overlay::ConfirmHostLoginSwitch { id, .. } => {
                let target_id = id.clone();
                match key.code {
                    KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('q') => {
                        self.overlay = Overlay::None;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Enter | KeyCode::Char('y') => {
                        self.overlay = Overlay::None;
                        self.switching_account = Some(target_id.clone());
                        self.account_switch_error = None;
                        self.dirty = true;
                        AppAction::SwitchAgyHostLogin {
                            id: target_id,
                            force: false,
                        }
                    }
                    KeyCode::Char('f') => {
                        self.overlay = Overlay::None;
                        self.switching_account = Some(target_id.clone());
                        self.account_switch_error = None;
                        self.dirty = true;
                        AppAction::SwitchAgyHostLogin {
                            id: target_id,
                            force: true,
                        }
                    }
                    _ => AppAction::None,
                }
            }
            Overlay::ConfirmColabStop { session_name, .. } => {
                let target = session_name.clone();
                match key.code {
                    KeyCode::Esc
                    | KeyCode::Char('n')
                    | KeyCode::Char('N')
                    | KeyCode::Char('q') => {
                        self.overlay = Overlay::None;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                        self.overlay = Overlay::None;
                        self.colab_stopping = true;
                        self.dirty = true;
                        AppAction::StopColab(target)
                    }
                    _ => AppAction::None,
                }
            }
            Overlay::WorkCard { work_id, scroll } => {
                let wid = work_id.clone();
                match key.code {
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Enter | KeyCode::Left => {
                        self.overlay = Overlay::None;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Down | KeyCode::Char('j') => {
                        *scroll = scroll.saturating_add(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        *scroll = scroll.saturating_sub(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::PageDown | KeyCode::Char(' ') => {
                        *scroll = scroll.saturating_add(12);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::PageUp => {
                        *scroll = scroll.saturating_sub(12);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Home | KeyCode::Char('g') => {
                        *scroll = 0;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::End | KeyCode::Char('G') => {
                        *scroll = usize::MAX / 2;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                    KeyCode::Char('t') | KeyCode::Right => {
                        if self.jump_to_work_run(Some(&wid)) {
                            if self.needs_selected_result() {
                                AppAction::LoadSelectedResult
                            } else {
                                AppAction::Redraw
                            }
                        } else {
                            AppAction::Redraw
                        }
                    }
                    KeyCode::Char('y') => {
                        let cmd = self
                            .snapshot
                            .work_item_by_id(&wid)
                            .map(|w| build_work_next_command(&self.delegate_bin, &self.cwd, w))
                            .unwrap_or_default();
                        if cmd.is_empty() {
                            AppAction::None
                        } else {
                            AppAction::CopyClipboard(cmd)
                        }
                    }
                    _ => AppAction::None,
                }
            }
        }
    }

    fn handle_filter_key(&mut self, key: KeyEvent) -> AppAction {
        match key.code {
            KeyCode::Enter => {
                self.filter_mode = false;
                self.dirty = true;
                if self.needs_selected_result() {
                    AppAction::LoadSelectedResult
                } else {
                    AppAction::Redraw
                }
            }
            KeyCode::Esc => {
                self.filter_mode = false;
                if !self.filter.is_empty() {
                    let prev = self.selected_run().map(|r| (r.repo_path.clone(), r.run.clone()));
                    self.filter.clear();
                    self.rebuild_rows(prev);
                }
                self.dirty = true;
                AppAction::Redraw
            }
            KeyCode::Backspace => {
                let prev = self.selected_run().map(|r| (r.repo_path.clone(), r.run.clone()));
                self.filter.pop();
                self.rebuild_rows(prev);
                self.dirty = true;
                AppAction::Redraw
            }
            KeyCode::Char(c) => {
                let prev = self.selected_run().map(|r| (r.repo_path.clone(), r.run.clone()));
                self.filter.push(c);
                self.rebuild_rows(prev);
                self.dirty = true;
                AppAction::Redraw
            }
            _ => AppAction::None,
        }
    }

    fn handle_cycle_repo_scope(&mut self) -> AppAction {
        let repos = self.available_work_repos();
        if repos.len() <= 1 && self.repo_scope.is_none() {
            self.set_toast("当前仅单个仓库，无需切换作用域");
        } else {
            match self.cycle_repo_scope() {
                Some(repo) => {
                    self.set_toast(format!(
                        "仓库作用域：{repo}（L 切下一仓 · . 当前仓 · Esc 恢复全部）"
                    ));
                }
                None => {
                    self.set_toast("仓库作用域：全部仓库");
                }
            }
        }
        if self.tab == ViewTab::Work && self.needs_selected_result() {
            AppAction::LoadSelectedResult
        } else {
            AppAction::Redraw
        }
    }

    fn handle_toggle_cwd_repo_scope(&mut self) -> AppAction {
        match self.toggle_cwd_repo_scope() {
            Ok(Some(repo)) => {
                self.set_toast(format!("仓库作用域：当前目录仓 {repo}（再按 . 恢复全部）"));
            }
            Ok(None) => {
                self.set_toast("仓库作用域：全部仓库");
            }
            Err(msg) => {
                self.set_toast(msg);
            }
        }
        if self.tab == ViewTab::Work && self.needs_selected_result() {
            AppAction::LoadSelectedResult
        } else {
            AppAction::Redraw
        }
    }

    fn handle_main_key(&mut self, key: KeyEvent) -> AppAction {
        // Unified 4-tab navigation: `1`..=`4` (`总览 / 工作 / 额度 / 事件`) and `[` / `]`.
        let switch_tab = |app: &mut App, next: ViewTab| -> AppAction {
            if app.tab != next {
                app.tab = next;
                app.focus = FocusPane::List;
                app.detail_scroll = 0;
                app.dirty = true;
                if next == ViewTab::Work && app.needs_selected_result() {
                    return AppAction::LoadSelectedResult;
                }
                return AppAction::Redraw;
            }
            AppAction::None
        };
        match key.code {
            KeyCode::Char('1') => return switch_tab(self, ViewTab::Overview),
            KeyCode::Char('2') => {
                if self.tab == ViewTab::Work {
                    if self.jump_to_work_alert() {
                        if self.needs_selected_result() {
                            return AppAction::LoadSelectedResult;
                        }
                        return AppAction::Redraw;
                    }
                    return AppAction::None;
                }
                return switch_tab(self, ViewTab::Work);
            }
            KeyCode::Char('3') => return switch_tab(self, ViewTab::Quota),
            KeyCode::Char('4') => return switch_tab(self, ViewTab::Events),
            KeyCode::Char('[') => {
                let prev = self.tab.prev();
                return switch_tab(self, prev);
            }
            KeyCode::Char(']') => {
                let next = self.tab.next();
                return switch_tab(self, next);
            }
            KeyCode::Char('L') => return self.handle_cycle_repo_scope(),
            KeyCode::Char('.') => return self.handle_toggle_cwd_repo_scope(),
            KeyCode::Char('X') => {
                return self.open_colab_stop_confirm();
            }
            _ => {}
        }

        if self.tab == ViewTab::Overview {
            return self.handle_overview_key(key);
        }

        if self.tab == ViewTab::Quota {
            return match key.code {
                KeyCode::Char('q') => AppAction::Quit,
                KeyCode::Tab | KeyCode::BackTab => {
                    self.focus = match self.focus {
                        FocusPane::List => FocusPane::Detail,
                        FocusPane::Detail => FocusPane::List,
                    };
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Down | KeyCode::Char('j') => match self.focus {
                    FocusPane::List => {
                        if self.move_account_selection(1) {
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_add(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::Up | KeyCode::Char('k') => match self.focus {
                    FocusPane::List => {
                        if self.move_account_selection(-1) {
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_sub(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::PageDown => match self.focus {
                    FocusPane::List => {
                        if self.move_account_selection(10) {
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_add(10);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::PageUp => match self.focus {
                    FocusPane::List => {
                        if self.move_account_selection(-10) {
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_sub(10);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::Home | KeyCode::Char('g') => match self.focus {
                    FocusPane::List => {
                        if !self.filtered_accounts.is_empty() {
                            self.selected_account = Some(0);
                            self.detail_scroll = 0;
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = 0;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::End | KeyCode::Char('G') => match self.focus {
                    FocusPane::List => {
                        if !self.filtered_accounts.is_empty() {
                            self.selected_account = Some(self.filtered_accounts.len() - 1);
                            self.detail_scroll = 0;
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = usize::MAX / 2;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                // Enter is pure read-only focus shift to detail; NEVER triggers account switch.
                KeyCode::Enter => {
                    self.focus = match self.focus {
                        FocusPane::List => FocusPane::Detail,
                        FocusPane::Detail => FocusPane::List,
                    };
                    self.dirty = true;
                    AppAction::Redraw
                }
                // `a` switches delegation mode to `auto` load balancing from any row.
                KeyCode::Char('a') => {
                    self.open_auto_switch_confirm();
                    AppAction::Redraw
                }
                // `u` switches delegation account (fixes selected slot; on `auto` row behaves like `a`).
                KeyCode::Char('u') => {
                    self.open_account_switch_confirm();
                    AppAction::Redraw
                }
                // `m` switches host interactive `~/.gemini` login (`delegate agy login <id>`),
                // or cancels a pending host switch when pressed on the current host slot.
                KeyCode::Char('m') => self.open_host_login_switch_confirm(),
                // `c` confirms quota rate shifts (selected account, or all when on `auto` row).
                KeyCode::Char('c') => match self.selected_account_row() {
                    Some(AccountRow::Auto) => {
                        if self.snapshot.agy_accounts.rate_shifts.iter().any(|s| !s.acked) {
                            AppAction::AckQuotaRateShift(None)
                        } else {
                            self.set_toast("当前无未确认的费率变化");
                            AppAction::Redraw
                        }
                    }
                    Some(AccountRow::Slot(idx)) => {
                        if let Some(acct) = self.snapshot.agy_accounts.accounts.get(idx) {
                            if self
                                .snapshot
                                .agy_accounts
                                .rate_shifts
                                .iter()
                                .any(|s| s.account == acct.id && !s.acked)
                            {
                                AppAction::AckQuotaRateShift(Some(acct.id.clone()))
                            } else if self
                                .snapshot
                                .agy_accounts
                                .rate_shifts
                                .iter()
                                .any(|s| !s.acked)
                            {
                                self.set_toast("该账号无未确认的费率变化（选 auto 按 c 可全部确认）");
                                AppAction::Redraw
                            } else {
                                self.set_toast("当前无未确认的费率变化");
                                AppAction::Redraw
                            }
                        } else {
                            AppAction::None
                        }
                    }
                    None => AppAction::None,
                },
                KeyCode::Char('e') => {
                    let (_, acked_cnt) = self.selected_quota_shift_counts();
                    if acked_cnt > 0 || self.quota_acked_shifts_expanded {
                        self.quota_acked_shifts_expanded = !self.quota_acked_shifts_expanded;
                        self.dirty = true;
                        AppAction::Redraw
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Char(' ') => {
                    self.quota_models_expanded = !self.quota_models_expanded;
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Char('i') => {
                    if let Some(id) = self.selected_account_item().map(|a| a.id.clone()) {
                        if !self.revealed_accounts.remove(&id) {
                            self.revealed_accounts.insert(id);
                        }
                        self.dirty = true;
                        AppAction::Redraw
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Char('y') => match self.selected_account_row() {
                    Some(AccountRow::Auto) => {
                        let cmd = format!(
                            "{} agy account use auto",
                            shell_quote(&self.delegate_bin.to_string_lossy()),
                        );
                        AppAction::CopyClipboard(cmd)
                    }
                    Some(AccountRow::Slot(idx)) => {
                        if let Some(a) = self.snapshot.agy_accounts.accounts.get(idx) {
                            let cmd = format!(
                                "{} agy account use {}",
                                shell_quote(&self.delegate_bin.to_string_lossy()),
                                shell_quote(&a.id)
                            );
                            AppAction::CopyClipboard(cmd)
                        } else {
                            AppAction::None
                        }
                    }
                    None => AppAction::None,
                },
                KeyCode::Char('Q') => AppAction::RefreshQuota,
                KeyCode::Char('R') => AppAction::RefreshColab,
                KeyCode::Char('r') => AppAction::Refresh,
                KeyCode::Char('/') => {
                    self.filter_mode = true;
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Esc => {
                    let mut changed = false;
                    if !self.filter.is_empty() {
                        self.filter.clear();
                        changed = true;
                    }
                    if self.repo_scope.is_some() {
                        self.set_repo_scope(None);
                        changed = true;
                    } else if changed {
                        self.rebuild_rows(None);
                    }
                    if self.account_switch_error.is_some() {
                        self.account_switch_error = None;
                        changed = true;
                    }
                    if changed {
                        self.dirty = true;
                        AppAction::Redraw
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Char('?') => {
                    self.overlay = Overlay::Help;
                    self.dirty = true;
                    AppAction::Redraw
                }
                _ => AppAction::None,
            };
        }

        if self.tab == ViewTab::Work {
            return match key.code {
                KeyCode::Char('q') => AppAction::Quit,
                KeyCode::Tab | KeyCode::BackTab => {
                    self.focus = match self.focus {
                        FocusPane::List => FocusPane::Detail,
                        FocusPane::Detail => FocusPane::List,
                    };
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Down | KeyCode::Char('j') => match self.focus {
                    FocusPane::List => {
                        if self.move_work_selection(1) {
                            self.dirty = true;
                            if self.needs_selected_result() {
                                AppAction::LoadSelectedResult
                            } else {
                                AppAction::Redraw
                            }
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_add(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::Up | KeyCode::Char('k') => match self.focus {
                    FocusPane::List => {
                        if self.move_work_selection(-1) {
                            self.dirty = true;
                            if self.needs_selected_result() {
                                AppAction::LoadSelectedResult
                            } else {
                                AppAction::Redraw
                            }
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_sub(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::PageDown => match self.focus {
                    FocusPane::List => {
                        if self.move_work_selection(10) {
                            self.dirty = true;
                            if self.needs_selected_result() {
                                AppAction::LoadSelectedResult
                            } else {
                                AppAction::Redraw
                            }
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_add(10);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::PageUp => match self.focus {
                    FocusPane::List => {
                        if self.move_work_selection(-10) {
                            self.dirty = true;
                            if self.needs_selected_result() {
                                AppAction::LoadSelectedResult
                            } else {
                                AppAction::Redraw
                            }
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_sub(10);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::Home | KeyCode::Char('g') => match self.focus {
                    FocusPane::List => {
                        let first = self.work_rows.iter().position(WorkRow::is_selectable);
                        if first != self.selected_work_row {
                            self.selected_work_row = first;
                            self.detail_scroll = 0;
                            self.dirty = true;
                            if self.needs_selected_result() {
                                AppAction::LoadSelectedResult
                            } else {
                                AppAction::Redraw
                            }
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = 0;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::End | KeyCode::Char('G') => match self.focus {
                    FocusPane::List => {
                        let last = self.work_rows.iter().rposition(WorkRow::is_selectable);
                        if last != self.selected_work_row {
                            self.selected_work_row = last;
                            self.detail_scroll = 0;
                            self.dirty = true;
                            if self.needs_selected_result() {
                                AppAction::LoadSelectedResult
                            } else {
                                AppAction::Redraw
                            }
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = usize::MAX / 2;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::Enter => {
                    if let Some((tbl, row)) = self.selected_external_table_row() {
                        if self.last_terminal_width < 110 {
                            let mut body = format!(
                                "表：[{}] {}\n行：{}  [{}]\n标题：{}\n",
                                tbl.id,
                                tbl.title,
                                row.id,
                                row.state_badge(),
                                row.title
                            );
                            if !row.focus.is_empty() {
                                body.push_str(&format!("焦点：{}\n", row.focus));
                            }
                            if !row.next.is_empty() {
                                body.push_str(&format!("下一步：{}\n", row.next));
                            }
                            if let Some(ref wid) = row.work_id {
                                body.push_str(&format!("关联工作项：{wid}\n"));
                            }
                            if let Some(ref det) = row.detail {
                                body.push_str(&format!("\n{det}\n"));
                            }
                            if let Some(ref dp) = row.detail_path {
                                body.push_str(&format!("\n原文：{dp}\n"));
                            }
                            self.overlay = Overlay::FullResult {
                                run_id: format!("{}:{}", tbl.id, row.id),
                                title: format!("外挂表行 · {} {}", tbl.title, row.id),
                                content: body,
                                scroll: 0,
                            };
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            self.focus = match self.focus {
                                FocusPane::List => FocusPane::Detail,
                                FocusPane::Detail => FocusPane::List,
                            };
                            self.dirty = true;
                            AppAction::Redraw
                        }
                    } else if let Some(tbl) = self.selected_external_table_header().cloned() {
                        if self.last_terminal_width < 110 {
                            let mut body = format!("外挂表：[{}] {}\n", tbl.id, tbl.title);
                            if !tbl.summary.is_empty() {
                                body.push_str(&format!("摘要：{}\n", tbl.summary));
                            }
                            if let Some(ref ts) = tbl.updated_at {
                                body.push_str(&format!(
                                    "更新时间：{}{}\n",
                                    ts,
                                    if tbl.stale { "（过旧）" } else { "" }
                                ));
                            }
                            if let Some(ref err) = tbl.error {
                                body.push_str(&format!("错误：{err}\n"));
                            }
                            if !tbl.alerts.is_empty() {
                                body.push_str("\n告警：\n");
                                for al in &tbl.alerts {
                                    body.push_str(&format!(
                                        "- [{}] {} · 下一步：{}\n",
                                        al.severity, al.message, al.next
                                    ));
                                }
                            }
                            self.overlay = Overlay::FullResult {
                                run_id: tbl.id.clone(),
                                title: format!("外挂表 · {}", tbl.title),
                                content: body,
                                scroll: 0,
                            };
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            self.focus = match self.focus {
                                FocusPane::List => FocusPane::Detail,
                                FocusPane::Detail => FocusPane::List,
                            };
                            self.dirty = true;
                            AppAction::Redraw
                        }
                    } else if self.toggle_selected_work_fold() {
                        AppAction::Redraw
                    } else if self.selected_run().is_some() {
                        AppAction::OpenFullResult
                    } else if self.selected_work_item().is_some_and(|w| w.owner.is_some()) {
                        if self.last_terminal_width < 110 {
                            if let Some(w) = self.selected_work_item().cloned() {
                                self.overlay = Overlay::WorkCard {
                                    work_id: w.id,
                                    scroll: 0,
                                };
                                self.dirty = true;
                                AppAction::Redraw
                            } else {
                                AppAction::None
                            }
                        } else {
                            self.focus = match self.focus {
                                FocusPane::List => FocusPane::Detail,
                                FocusPane::Detail => FocusPane::List,
                            };
                            self.dirty = true;
                            AppAction::Redraw
                        }
                    } else if self.set_selected_work_item_runs_expanded(None) {
                        AppAction::Redraw
                    } else if self.last_terminal_width < 110 {
                        if let Some(w) = self.selected_work_item().cloned() {
                            self.overlay = Overlay::WorkCard {
                                work_id: w.id,
                                scroll: 0,
                            };
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    } else {
                        self.focus = match self.focus {
                            FocusPane::List => FocusPane::Detail,
                            FocusPane::Detail => FocusPane::List,
                        };
                        self.dirty = true;
                        AppAction::Redraw
                    }
                }
                KeyCode::Char(' ') => {
                    if self.toggle_selected_work_fold()
                        || self.set_selected_work_item_runs_expanded(None)
                    {
                        AppAction::Redraw
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Right => {
                    if self.set_selected_work_fold(true)
                        || self.set_selected_work_item_runs_expanded(Some(true))
                    {
                        AppAction::Redraw
                    } else if let Some(row_idx) = self.selected_work_row {
                        match self.work_rows.get(row_idx) {
                            Some(WorkRow::Item {
                                run_count,
                                runs_expanded: true,
                                ..
                            }) if *run_count > 0 => {
                                // Already expanded: step into the first RunSub below
                                if self.move_work_selection(1) {
                                    self.dirty = true;
                                    if self.needs_selected_result() {
                                        AppAction::LoadSelectedResult
                                    } else {
                                        AppAction::Redraw
                                    }
                                } else {
                                    AppAction::None
                                }
                            }
                            Some(WorkRow::Item { .. }) => {
                                self.set_toast("该工作项暂无关联运行");
                                AppAction::Redraw
                            }
                            Some(WorkRow::RunSub { .. }) => {
                                if self.last_terminal_width < 110 {
                                    AppAction::OpenFullResult
                                } else {
                                    self.focus = FocusPane::Detail;
                                    self.dirty = true;
                                    AppAction::Redraw
                                }
                            }
                            Some(WorkRow::ExternalTableHeader {
                                expanded: true,
                                row_count,
                                ..
                            }) if *row_count > 0 => {
                                if self.move_work_selection(1) {
                                    self.dirty = true;
                                    AppAction::Redraw
                                } else {
                                    AppAction::None
                                }
                            }
                            Some(WorkRow::ExternalTableRow { .. }) => {
                                if self.last_terminal_width >= 110 {
                                    self.focus = FocusPane::Detail;
                                    self.dirty = true;
                                    AppAction::Redraw
                                } else {
                                    AppAction::None
                                }
                            }
                            _ => AppAction::None,
                        }
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Left => {
                    if self.focus == FocusPane::Detail {
                        self.focus = FocusPane::List;
                        self.dirty = true;
                        AppAction::Redraw
                    } else if self.set_selected_work_fold(false)
                        || self.set_selected_work_item_runs_expanded(Some(false))
                    {
                        AppAction::Redraw
                    } else if let Some(wid) = self.selected_run_parent_work_id() {
                        // On a RunSub nested under a work item: jump back to parent WorkItem
                        self.rebuild_work_rows(Some(wid));
                        self.dirty = true;
                        AppAction::Redraw
                    } else if let Some(run_ref) = self.selected_run() {
                        // On an unregistered RunSub: jump back to its owning fold toggle
                        let target = if is_unregistered_active_run(run_ref) {
                            "__fold_unregistered__"
                        } else {
                            "__fold_unregistered_history__"
                        };
                        self.rebuild_work_rows(Some(target.to_string()));
                        self.dirty = true;
                        AppAction::Redraw
                    } else if matches!(
                        self.selected_work_row.and_then(|i| self.work_rows.get(i)),
                        Some(WorkRow::FoldToggle {
                            kind: WorkFoldKind::UnregisteredHistory,
                            ..
                        })
                    ) {
                        self.rebuild_work_rows(Some("__fold_unregistered__".to_string()));
                        self.dirty = true;
                        AppAction::Redraw
                    } else if let Some((tbl, _)) = self.selected_external_table_row() {
                        let target = format!("__table__{}", tbl.selection_key());
                        self.rebuild_work_rows(Some(target));
                        self.dirty = true;
                        AppAction::Redraw
                    } else if let Some((tbl, _, _)) = self.selected_external_table_folded_rows() {
                        let target = format!("__table__{}", tbl.selection_key());
                        self.rebuild_work_rows(Some(target));
                        self.dirty = true;
                        AppAction::Redraw
                    } else if self.selected_external_table_header().is_some() {
                        self.rebuild_work_rows(Some("__fold_tables__".to_string()));
                        self.dirty = true;
                        AppAction::Redraw
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Char('i') => {
                    // Narrow-screen quick WorkCard overlay even when work item has runs
                    if let Some(w) = self.selected_work_item().cloned() {
                        self.overlay = Overlay::WorkCard {
                            work_id: w.id,
                            scroll: 0,
                        };
                        self.dirty = true;
                        AppAction::Redraw
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Char('t') => {
                    if self.jump_to_work_run(None) {
                        if self.needs_selected_result() {
                            AppAction::LoadSelectedResult
                        } else {
                            AppAction::Redraw
                        }
                    } else {
                        AppAction::Redraw
                    }
                }
                KeyCode::Char('w') => {
                    if let Some(wid) = self.selected_run_parent_work_id() {
                        self.rebuild_work_rows(Some(wid));
                        self.dirty = true;
                        AppAction::Redraw
                    } else if self.selected_run().is_some() {
                        self.set_toast("当前运行未登记工作项");
                        AppAction::Redraw
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Char('l') => self.handle_cycle_repo_scope(),
                KeyCode::Char('u') => {
                    self.work_filter_mode =
                        if self.work_filter_mode == WorkFilterMode::RunningOnly {
                            WorkFilterMode::All
                        } else {
                            WorkFilterMode::RunningOnly
                        };
                    self.work_scroll_line = 0;
                    self.detail_scroll = 0;
                    self.rebuild_work_rows(None);
                    self.dirty = true;
                    if self.needs_selected_result() {
                        AppAction::LoadSelectedResult
                    } else {
                        AppAction::Redraw
                    }
                }
                KeyCode::Char('o') => {
                    self.work_filter_mode = if self.work_filter_mode == WorkFilterMode::OwnerOnly {
                        WorkFilterMode::All
                    } else {
                        WorkFilterMode::OwnerOnly
                    };
                    self.work_scroll_line = 0;
                    self.detail_scroll = 0;
                    self.rebuild_work_rows(None);
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Char('x') => {
                    self.work_filter_mode =
                        if self.work_filter_mode == WorkFilterMode::DroppedOnly {
                            WorkFilterMode::All
                        } else {
                            WorkFilterMode::DroppedOnly
                        };
                    self.work_scroll_line = 0;
                    self.detail_scroll = 0;
                    self.rebuild_work_rows(None);
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Char('d') => {
                    if self.selected_run().is_some() {
                        AppAction::OpenDiffStat
                    } else {
                        self.set_toast("请先展开并选中一条运行子行再按 d 看 Diff");
                        AppAction::Redraw
                    }
                }
                KeyCode::Char('a') => {
                    if let Some(m) = self.selected_merge_row().cloned() {
                        let cmd = format_repo_cmd(
                            &self.cwd,
                            &m.repo_path,
                            &format!(
                                "{} apply --keep-commits {}",
                                shell_quote(&self.delegate_bin.to_string_lossy()),
                                shell_quote(&m.merge_run)
                            ),
                        );
                        let note = if m.applied {
                            "该合入批次已合回源仓库。".to_string()
                        } else if !m.merge_accept_ok {
                            "最终 mergeAccept 未通过，请先排查报告再合回。".to_string()
                        } else {
                            "把集成提交链落回源仓库，不推送远端。".to_string()
                        };
                        self.overlay = Overlay::CommandModal {
                            action_label: "合回源仓库 (apply --keep-commits)".to_string(),
                            command: cmd,
                            note,
                        };
                        self.dirty = true;
                    } else {
                        self.open_command_modal(WriteAction::Apply);
                    }
                    AppAction::Redraw
                }
                KeyCode::Char('c') => {
                    self.open_command_modal(WriteAction::Clean);
                    AppAction::Redraw
                }
                KeyCode::Char('s') => {
                    self.open_command_modal(WriteAction::Stop);
                    AppAction::Redraw
                }
                KeyCode::Char('p') => {
                    if let Some(c) = self.selected_work_candidate().cloned() {
                        let cmd = format_repo_cmd(
                            &self.cwd,
                            &c.repo_path,
                            &format!(
                                "{} radar pick {}",
                                shell_quote(&self.delegate_bin.to_string_lossy()),
                                shell_quote(&c.id)
                            ),
                        );
                        self.overlay = Overlay::CommandModal {
                            action_label: "生成任务说明草稿 (radar pick)".to_string(),
                            command: cmd,
                            note: String::new(),
                        };
                        self.dirty = true;
                        AppAction::Redraw
                    } else if self.selected_run().is_some() {
                        self.open_command_modal(WriteAction::Reply);
                        AppAction::Redraw
                    } else {
                        self.set_toast("请先选中运行子行（reply）或侦察候选（radar pick）");
                        AppAction::Redraw
                    }
                }
                KeyCode::Char('R') => {
                    self.open_command_modal(WriteAction::Reply);
                    AppAction::Redraw
                }
                KeyCode::Char('y') => {
                    if let Some(run) = self.selected_run().cloned() {
                        let action = recommended_action(&run);
                        let (cmd, _) =
                            build_write_command(&self.delegate_bin, &self.cwd, &run, action);
                        AppAction::CopyClipboard(cmd)
                    } else if let Some(w) = self.selected_work_item().cloned() {
                        let cmd = build_work_next_command(&self.delegate_bin, &self.cwd, &w);
                        AppAction::CopyClipboard(cmd)
                    } else if let Some(c) = self.selected_work_candidate().cloned() {
                        let cmd = format_repo_cmd(
                            &self.cwd,
                            &c.repo_path,
                            &format!(
                                "{} radar pick {}",
                                shell_quote(&self.delegate_bin.to_string_lossy()),
                                shell_quote(&c.id)
                            ),
                        );
                        AppAction::CopyClipboard(cmd)
                    } else if let Some(m) = self.selected_merge_row().cloned() {
                        let cmd = format_repo_cmd(
                            &self.cwd,
                            &m.repo_path,
                            &format!(
                                "{} apply --keep-commits {}",
                                shell_quote(&self.delegate_bin.to_string_lossy()),
                                shell_quote(&m.merge_run)
                            ),
                        );
                        AppAction::CopyClipboard(cmd)
                    } else if let Some((tbl, row)) = self.selected_external_table_row() {
                        let cmd = if !row.next.trim().is_empty() {
                            row.next.trim().to_string()
                        } else {
                            format!(
                                "{} table {} {}",
                                shell_quote(&self.delegate_bin.to_string_lossy()),
                                shell_quote(&tbl.id),
                                shell_quote(&row.id)
                            )
                        };
                        AppAction::CopyClipboard(cmd)
                    } else if let Some(tbl) = self.selected_external_table_header() {
                        let cmd = if let Some((_, al)) = tbl.active_alerts().first() {
                            if !al.next.trim().is_empty() {
                                al.next.trim().to_string()
                            } else {
                                format!(
                                    "{} table {}",
                                    shell_quote(&self.delegate_bin.to_string_lossy()),
                                    shell_quote(&tbl.id)
                                )
                            }
                        } else if tbl.refresh_cmd.is_some() {
                            format!(
                                "{} table refresh {}",
                                shell_quote(&self.delegate_bin.to_string_lossy()),
                                shell_quote(&tbl.id)
                            )
                        } else {
                            format!(
                                "{} table {}",
                                shell_quote(&self.delegate_bin.to_string_lossy()),
                                shell_quote(&tbl.id)
                            )
                        };
                        AppAction::CopyClipboard(cmd)
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Char('Q') => AppAction::RefreshQuota,
                KeyCode::Char('r') => AppAction::Refresh,
                KeyCode::Char('/') => {
                    self.filter_mode = true;
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Esc => {
                    if !self.filter.is_empty()
                        || self.work_filter_mode != WorkFilterMode::All
                        || self.repo_scope.is_some()
                    {
                        self.filter.clear();
                        self.work_filter_mode = WorkFilterMode::All;
                        self.set_repo_scope(None);
                        AppAction::Redraw
                    } else if self.focus == FocusPane::Detail {
                        self.focus = FocusPane::List;
                        self.dirty = true;
                        AppAction::Redraw
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Char('?') => {
                    self.overlay = Overlay::Help;
                    self.dirty = true;
                    AppAction::Redraw
                }
                _ => AppAction::None,
            };
        }

        if self.tab == ViewTab::Events {
            return match key.code {
                KeyCode::Char('q') => AppAction::Quit,
                KeyCode::Tab | KeyCode::BackTab => {
                    self.focus = match self.focus {
                        FocusPane::List => FocusPane::Detail,
                        FocusPane::Detail => FocusPane::List,
                    };
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Char('f') => {
                    self.events_follow = !self.events_follow;
                    if self.events_follow && !self.filtered_events.is_empty() {
                        self.selected_event = Some(self.filtered_events.len() - 1);
                        self.detail_scroll = 0;
                    }
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Char('l') => {
                    self.show_lane_events = !self.show_lane_events;
                    self.rebuild_rows(None);
                    self.detail_scroll = 0;
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Char('t') | KeyCode::Enter => {
                    if let Some(ev) = self.selected_event_item().cloned() {
                        if !ev.run.is_empty() && self.jump_to_run_by_id(&ev.run) {
                            if self.needs_selected_result() {
                                AppAction::LoadSelectedResult
                            } else {
                                AppAction::Redraw
                            }
                        } else if !ev.run.is_empty() {
                            self.set_toast(format!("该运行已清理（delegate show {}）", ev.run));
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Char('y') => {
                    if let Some(ev) = self.selected_event_item().cloned() {
                        let cmd = if !ev.run.is_empty() {
                            format!(
                                "{} show {}",
                                shell_quote(&self.delegate_bin.to_string_lossy()),
                                shell_quote(&ev.run)
                            )
                        } else {
                            format!(
                                "{} events --since {}",
                                shell_quote(&self.delegate_bin.to_string_lossy()),
                                ev.seq.saturating_sub(1)
                            )
                        };
                        AppAction::CopyClipboard(cmd)
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Down | KeyCode::Char('j') => match self.focus {
                    FocusPane::List => {
                        if self.move_event_selection(1) {
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_add(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::Up | KeyCode::Char('k') => match self.focus {
                    FocusPane::List => {
                        if self.move_event_selection(-1) {
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_sub(1);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::PageDown => match self.focus {
                    FocusPane::List => {
                        if self.move_event_selection(10) {
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_add(10);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::PageUp => match self.focus {
                    FocusPane::List => {
                        if self.move_event_selection(-10) {
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = self.detail_scroll.saturating_sub(10);
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::Home | KeyCode::Char('g') => match self.focus {
                    FocusPane::List => {
                        if !self.filtered_events.is_empty() {
                            self.selected_event = Some(0);
                            self.events_follow = false;
                            self.detail_scroll = 0;
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = 0;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::End | KeyCode::Char('G') => match self.focus {
                    FocusPane::List => {
                        if !self.filtered_events.is_empty() {
                            self.selected_event = Some(self.filtered_events.len() - 1);
                            self.events_follow = true;
                            self.detail_scroll = 0;
                            self.dirty = true;
                            AppAction::Redraw
                        } else {
                            AppAction::None
                        }
                    }
                    FocusPane::Detail => {
                        self.detail_scroll = usize::MAX / 2;
                        self.dirty = true;
                        AppAction::Redraw
                    }
                },
                KeyCode::Char('Q') => AppAction::RefreshQuota,
                KeyCode::Char('R') => AppAction::RefreshColab,
                KeyCode::Char('r') => AppAction::Refresh,
                KeyCode::Char('/') => {
                    self.filter_mode = true;
                    self.dirty = true;
                    AppAction::Redraw
                }
                KeyCode::Esc => {
                    if !self.filter.is_empty() || self.repo_scope.is_some() {
                        self.filter.clear();
                        self.set_repo_scope(None);
                        AppAction::Redraw
                    } else {
                        AppAction::None
                    }
                }
                KeyCode::Char('?') => {
                    self.overlay = Overlay::Help;
                    self.dirty = true;
                    AppAction::Redraw
                }
                _ => AppAction::None,
            };
        }

        AppAction::None
    }

    fn handle_overview_key(&mut self, key: KeyEvent) -> AppAction {
        let move_sel = |sel: &mut usize, len: usize, delta: isize| -> bool {
            if len == 0 {
                *sel = 0;
                return false;
            }
            let cur = (*sel).min(len - 1);
            let next = if delta >= 0 {
                (cur + delta as usize).min(len - 1)
            } else {
                cur.saturating_sub((-delta) as usize)
            };
            if next != *sel {
                *sel = next;
                true
            } else {
                false
            }
        };
        let is_narrow = self.last_terminal_width < 110;
        match key.code {
            KeyCode::Char('q') => AppAction::Quit,
            KeyCode::Tab => {
                self.overview_focus = self.overview_focus.next();
                self.dirty = true;
                AppAction::Redraw
            }
            KeyCode::BackTab => {
                self.overview_focus = self.overview_focus.prev();
                self.dirty = true;
                AppAction::Redraw
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if is_narrow {
                    self.overview_scroll = self.overview_scroll.saturating_add(1);
                    self.dirty = true;
                    return AppAction::Redraw;
                }
                let changed = match self.overview_focus {
                    OverviewFocus::Attention => {
                        let len = self.overview_attention_entries().len();
                        move_sel(&mut self.overview_attention_sel, len, 1)
                    }
                    OverviewFocus::Running => {
                        let len = self.overview_running_entries().len();
                        move_sel(&mut self.overview_running_sel, len, 1)
                    }
                    OverviewFocus::WorkChains => {
                        let len = self.overview_work_chain_rows().len();
                        move_sel(&mut self.overview_work_sel, len, 1)
                    }
                    OverviewFocus::Deliveries => {
                        let len = self.overview_delivery_entries().len();
                        move_sel(&mut self.overview_deliveries_sel, len, 1)
                    }
                };
                if changed {
                    self.dirty = true;
                    AppAction::Redraw
                } else {
                    AppAction::None
                }
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if is_narrow {
                    self.overview_scroll = self.overview_scroll.saturating_sub(1);
                    self.dirty = true;
                    return AppAction::Redraw;
                }
                let changed = match self.overview_focus {
                    OverviewFocus::Attention => {
                        let len = self.overview_attention_entries().len();
                        move_sel(&mut self.overview_attention_sel, len, -1)
                    }
                    OverviewFocus::Running => {
                        let len = self.overview_running_entries().len();
                        move_sel(&mut self.overview_running_sel, len, -1)
                    }
                    OverviewFocus::WorkChains => {
                        let len = self.overview_work_chain_rows().len();
                        move_sel(&mut self.overview_work_sel, len, -1)
                    }
                    OverviewFocus::Deliveries => {
                        let len = self.overview_delivery_entries().len();
                        move_sel(&mut self.overview_deliveries_sel, len, -1)
                    }
                };
                if changed {
                    self.dirty = true;
                    AppAction::Redraw
                } else {
                    AppAction::None
                }
            }
            KeyCode::PageDown => {
                if is_narrow {
                    self.overview_scroll = self.overview_scroll.saturating_add(8);
                    self.dirty = true;
                    return AppAction::Redraw;
                }
                match self.overview_focus {
                    OverviewFocus::Attention => {
                        let len = self.overview_attention_entries().len();
                        move_sel(&mut self.overview_attention_sel, len, 6);
                    }
                    OverviewFocus::Running => {
                        let len = self.overview_running_entries().len();
                        move_sel(&mut self.overview_running_sel, len, 6);
                    }
                    OverviewFocus::WorkChains => {
                        let len = self.overview_work_chain_rows().len();
                        move_sel(&mut self.overview_work_sel, len, 6);
                    }
                    OverviewFocus::Deliveries => {
                        let len = self.overview_delivery_entries().len();
                        move_sel(&mut self.overview_deliveries_sel, len, 6);
                    }
                }
                self.dirty = true;
                AppAction::Redraw
            }
            KeyCode::PageUp => {
                if is_narrow {
                    self.overview_scroll = self.overview_scroll.saturating_sub(8);
                    self.dirty = true;
                    return AppAction::Redraw;
                }
                match self.overview_focus {
                    OverviewFocus::Attention => {
                        let len = self.overview_attention_entries().len();
                        move_sel(&mut self.overview_attention_sel, len, -6);
                    }
                    OverviewFocus::Running => {
                        let len = self.overview_running_entries().len();
                        move_sel(&mut self.overview_running_sel, len, -6);
                    }
                    OverviewFocus::WorkChains => {
                        let len = self.overview_work_chain_rows().len();
                        move_sel(&mut self.overview_work_sel, len, -6);
                    }
                    OverviewFocus::Deliveries => {
                        let len = self.overview_delivery_entries().len();
                        move_sel(&mut self.overview_deliveries_sel, len, -6);
                    }
                }
                self.dirty = true;
                AppAction::Redraw
            }
            KeyCode::Home | KeyCode::Char('g') => {
                if is_narrow {
                    self.overview_scroll = 0;
                } else {
                    match self.overview_focus {
                        OverviewFocus::Attention => self.overview_attention_sel = 0,
                        OverviewFocus::Running => self.overview_running_sel = 0,
                        OverviewFocus::WorkChains => self.overview_work_sel = 0,
                        OverviewFocus::Deliveries => self.overview_deliveries_sel = 0,
                    }
                }
                self.dirty = true;
                AppAction::Redraw
            }
            KeyCode::End | KeyCode::Char('G') => {
                if is_narrow {
                    self.overview_scroll = usize::MAX / 2;
                } else {
                    match self.overview_focus {
                        OverviewFocus::Attention => {
                            self.overview_attention_sel =
                                self.overview_attention_entries().len().saturating_sub(1);
                        }
                        OverviewFocus::Running => {
                            self.overview_running_sel =
                                self.overview_running_entries().len().saturating_sub(1);
                        }
                        OverviewFocus::WorkChains => {
                            self.overview_work_sel =
                                self.overview_work_chain_rows().len().saturating_sub(1);
                        }
                        OverviewFocus::Deliveries => {
                            self.overview_deliveries_sel =
                                self.overview_delivery_entries().len().saturating_sub(1);
                        }
                    }
                }
                self.dirty = true;
                AppAction::Redraw
            }
            KeyCode::Char(' ') => {
                if self.overview_focus == OverviewFocus::Attention {
                    let entries = self.overview_attention_entries();
                    if let Some(OverviewAttentionEntry::StaleFold { .. }) =
                        entries.get(self.overview_attention_sel)
                    {
                        self.overview_stale_expanded = !self.overview_stale_expanded;
                        self.dirty = true;
                        return AppAction::Redraw;
                    }
                }
                AppAction::None
            }
            KeyCode::Enter => match self.overview_focus {
                OverviewFocus::Attention => {
                    let entries = self.overview_attention_entries();
                    match entries.get(self.overview_attention_sel) {
                        Some(OverviewAttentionEntry::OwnerWork { work_idx }) => {
                            if let Some(w) = self.snapshot.work.get(*work_idx) {
                                let wid = w.id.clone();
                                self.jump_to_work_id(&wid);
                                return AppAction::Redraw;
                            }
                            AppAction::None
                        }
                        Some(OverviewAttentionEntry::TableAlert { table_idx, .. }) => {
                            if self.jump_to_table_by_index(*table_idx) {
                                AppAction::Redraw
                            } else {
                                AppAction::None
                            }
                        }
                        Some(OverviewAttentionEntry::PendingRun { repo_idx, run_idx }) => {
                            if let Some(r) = self
                                .snapshot
                                .repos
                                .get(*repo_idx)
                                .and_then(|rp| rp.runs.get(*run_idx))
                            {
                                let rid = r.run.clone();
                                if self.jump_to_run_by_id(&rid) {
                                    return if self.needs_selected_result() {
                                        AppAction::LoadSelectedResult
                                    } else {
                                        AppAction::Redraw
                                    };
                                }
                            }
                            AppAction::None
                        }
                        Some(OverviewAttentionEntry::StaleFold { .. }) => {
                            self.overview_stale_expanded = !self.overview_stale_expanded;
                            self.dirty = true;
                            AppAction::Redraw
                        }
                        None => AppAction::None,
                    }
                }
                OverviewFocus::Running => {
                    let entries = self.overview_running_entries();
                    if let Some(&(ri, rj)) = entries.get(self.overview_running_sel) {
                        if let Some(r) = self.snapshot.repos.get(ri).and_then(|rp| rp.runs.get(rj))
                        {
                            let rid = r.run.clone();
                            if self.jump_to_run_by_id(&rid) {
                                return if self.needs_selected_result() {
                                    AppAction::LoadSelectedResult
                                } else {
                                    AppAction::Redraw
                                };
                            }
                        }
                    }
                    AppAction::None
                }
                OverviewFocus::WorkChains => {
                    let rows = self.overview_work_chain_rows();
                    if let Some(WorkRow::Item { work_idx, .. }) = rows.get(self.overview_work_sel) {
                        if let Some(w) = self.snapshot.work.get(*work_idx) {
                            let wid = w.id.clone();
                            self.jump_to_work_id(&wid);
                            return AppAction::Redraw;
                        }
                    }
                    AppAction::None
                }
                OverviewFocus::Deliveries => {
                    let deliveries = self.overview_delivery_entries();
                    if let Some(d) = deliveries.get(self.overview_deliveries_sel) {
                        let when = format_iso_local_short(&d.applied_at, &self.snapshot.today_ymd)
                            .unwrap_or_else(|| d.applied_at.clone());
                        let mut body = format!(
                            "运行: {}\n仓库: {}\n合入时刻: {}{}\n改动: {} 文件 (+{}/-{}) · 耗时 {} · {} 轮\n\n",
                            d.run,
                            d.repo,
                            when,
                            if d.applied_head.is_empty() {
                                String::new()
                            } else {
                                format!(" · 提交 {}", d.applied_head)
                            },
                            d.changes_files,
                            d.added,
                            d.deleted,
                            format_duration(Some(d.elapsed_seconds.max(0) as u64)),
                            d.rounds.max(1)
                        );
                        if d.conclusion.trim().is_empty() {
                            body.push_str(&format!(
                                "（历史记录无摘要，完整全文请运行：delegate show {}）",
                                d.run
                            ));
                        } else {
                            body.push_str(&d.conclusion);
                        }
                        self.overlay = Overlay::FullResult {
                            run_id: d.run.clone(),
                            title: format!("最近交付 · {}", d.name),
                            content: body,
                            scroll: 0,
                        };
                        self.dirty = true;
                        AppAction::Redraw
                    } else {
                        AppAction::None
                    }
                }
            },
            KeyCode::Char('y') => match self.overview_focus {
                OverviewFocus::Deliveries => {
                    let deliveries = self.overview_delivery_entries();
                    if let Some(d) = deliveries.get(self.overview_deliveries_sel) {
                        let cmd = format!(
                            "{} show {}",
                            shell_quote(&self.delegate_bin.to_string_lossy()),
                            shell_quote(&d.run)
                        );
                        AppAction::CopyClipboard(cmd)
                    } else {
                        AppAction::None
                    }
                }
                OverviewFocus::Attention => {
                    let entries = self.overview_attention_entries();
                    match entries.get(self.overview_attention_sel) {
                        Some(OverviewAttentionEntry::OwnerWork { work_idx }) => {
                            if let Some(w) = self.snapshot.work.get(*work_idx) {
                                let cmd = build_work_next_command(&self.delegate_bin, &self.cwd, w);
                                AppAction::CopyClipboard(cmd)
                            } else {
                                AppAction::None
                            }
                        }
                        Some(OverviewAttentionEntry::TableAlert {
                            table_idx,
                            alert_idx,
                        }) => {
                            if let Some(al) = self
                                .snapshot
                                .tables
                                .get(*table_idx)
                                .and_then(|t| t.alerts.get(*alert_idx))
                            {
                                if !al.next.trim().is_empty() {
                                    AppAction::CopyClipboard(al.next.trim().to_string())
                                } else {
                                    AppAction::None
                                }
                            } else {
                                AppAction::None
                            }
                        }
                        Some(OverviewAttentionEntry::PendingRun { repo_idx, run_idx }) => {
                            if let Some(r) = self
                                .snapshot
                                .repos
                                .get(*repo_idx)
                                .and_then(|rp| rp.runs.get(*run_idx))
                            {
                                let action = recommended_action(r);
                                let (cmd, _) =
                                    build_write_command(&self.delegate_bin, &self.cwd, r, action);
                                AppAction::CopyClipboard(cmd)
                            } else {
                                AppAction::None
                            }
                        }
                        _ => AppAction::None,
                    }
                }
                OverviewFocus::WorkChains => {
                    let rows = self.overview_work_chain_rows();
                    if let Some(WorkRow::Item { work_idx, .. }) = rows.get(self.overview_work_sel) {
                        if let Some(w) = self.snapshot.work.get(*work_idx) {
                            let cmd = build_work_next_command(&self.delegate_bin, &self.cwd, w);
                            return AppAction::CopyClipboard(cmd);
                        }
                    }
                    AppAction::None
                }
                OverviewFocus::Running => {
                    let entries = self.overview_running_entries();
                    if let Some(&(ri, rj)) = entries.get(self.overview_running_sel) {
                        if let Some(r) = self.snapshot.repos.get(ri).and_then(|rp| rp.runs.get(rj))
                        {
                            let cmd = format_repo_cmd(
                                &self.cwd,
                                &r.repo_path,
                                &format!(
                                    "{} status {}",
                                    shell_quote(&self.delegate_bin.to_string_lossy()),
                                    shell_quote(&r.run)
                                ),
                            );
                            return AppAction::CopyClipboard(cmd);
                        }
                    }
                    AppAction::None
                }
            },
            KeyCode::Char('l') => self.handle_cycle_repo_scope(),
            KeyCode::Char('/') => {
                self.filter_mode = true;
                self.dirty = true;
                AppAction::Redraw
            }
            KeyCode::Esc => {
                if !self.filter.is_empty() || self.repo_scope.is_some() {
                    self.filter.clear();
                    self.set_repo_scope(None);
                    AppAction::Redraw
                } else {
                    AppAction::None
                }
            }
            KeyCode::Char('Q') => AppAction::RefreshQuota,
            KeyCode::Char('R') => AppAction::RefreshColab,
            KeyCode::Char('r') => AppAction::Refresh,
            KeyCode::Char('?') => {
                self.overlay = Overlay::Help;
                self.dirty = true;
                AppAction::Redraw
            }
            _ => AppAction::None,
        }
    }
}

pub fn recommended_action(run: &RunItem) -> WriteAction {
    if matches!(run.group, GroupKind::Running | GroupKind::Queued) {
        WriteAction::Stop
    } else if run.applied {
        WriteAction::Clean
    } else if run.question || matches!(run.state.as_str(), "rejected" | "failed" | "timeout" | "stalled") {
        WriteAction::Reply
    } else if run.has_worktree && run.display_changes().0 > 0 {
        WriteAction::Apply
    } else {
        WriteAction::Clean
    }
}

pub fn build_write_command(
    delegate_bin: &Path,
    cwd: &Path,
    run: &RunItem,
    action: WriteAction,
) -> (String, String) {
    let bin = shell_quote(&delegate_bin.to_string_lossy());
    let id = shell_quote(&run.run);
    let (inner, note) = match action {
        WriteAction::Apply => {
            let note = if matches!(run.group, GroupKind::Running | GroupKind::Queued) {
                "任务仍在运行/排队中，建议结束后再合入。".to_string()
            } else if run.applied {
                "该任务已合入。".to_string()
            } else if run.has_protect_violation() {
                "检测到受保护路径改动，合入前请先核对 diff。".to_string()
            } else {
                String::new()
            };
            (format!("{bin} diff --total {id} && {bin} apply {id}"), note)
        }
        WriteAction::Clean => {
            let needs_force = !run.applied && matches!(run.group, GroupKind::Pending);
            let cmd = if needs_force {
                format!("{bin} clean --force {id}")
            } else {
                format!("{bin} clean {id}")
            };
            let note = if matches!(run.group, GroupKind::Running | GroupKind::Queued) {
                "活跃任务需先 stop 后再 clean。".to_string()
            } else if needs_force {
                "未合入任务需 --force，清理前自动归档记录与证据。".to_string()
            } else {
                String::new()
            };
            (cmd, note)
        }
        WriteAction::Stop => {
            let note = if matches!(run.group, GroupKind::Running | GroupKind::Queued) {
                String::new()
            } else {
                "该任务已结束。".to_string()
            };
            (format!("{bin} stop {id}"), note)
        }
        WriteAction::Reply => {
            let (cmd, note) = if matches!(run.group, GroupKind::Running | GroupKind::Queued) {
                (
                    format!("{bin} reply {id} '<追加问题>'"),
                    "运行中直接追加，当前轮结束后在同一会话接着答。".to_string(),
                )
            } else if run.question {
                (
                    format!("{bin} reply {id} '<决定内容>'"),
                    String::new(),
                )
            } else {
                (
                    format!("{bin} reply {id} '<下一步说明>'"),
                    String::new(),
                )
            };
            (cmd, note)
        }
    };
    (format_repo_cmd(cwd, &run.repo_path, &inner), note)
}

fn format_repo_cmd(cwd: &Path, repo: &Path, cmd: &str) -> String {
    if cwd == repo || repo.as_os_str().is_empty() {
        cmd.to_string()
    } else {
        format!("cd {} && {cmd}", shell_quote(&repo.to_string_lossy()))
    }
}

pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'=' | b'+'))
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Copy text using OSC 52 plus best-effort local clipboard tool (`wl-copy`/`xclip`/`xsel`).
pub fn copy_to_clipboard(text: &str) -> String {
    let b64 = base64_encode(text.as_bytes());
    let mut stdout = std::io::stdout().lock();
    let _ = write!(stdout, "\x1b]52;c;{b64}\x07");
    let _ = stdout.flush();

    let candidates: &[(&str, &[&str])] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    for (prog, args) in candidates {
        if let Ok(mut child) = Command::new(prog)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(text.as_bytes());
            }
            if child.wait().is_ok_and(|s| s.success()) {
                // Copied via local clipboard tool (wl-copy/xclip/xsel) plus OSC 52.
                return "已复制到剪贴板".to_string();
            }
        }
    }
    // Fallback: sent to terminal clipboard via OSC 52.
    "已复制到剪贴板".to_string()
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

pub(crate) fn normalize_wid_for_match(raw: &str) -> String {
    let t = raw.trim();
    for (up, low, pad) in [('W', 'w', 3usize), ('Q', 'q', 2usize), ('D', 'd', 3usize)] {
        if let Some(rest) = t.strip_prefix(up).or_else(|| t.strip_prefix(low)) {
            if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = rest.parse::<u64>() {
                    return format!("{up}{n:0pad$}");
                }
            }
        }
    }
    t.to_string()
}

fn find_work_by_run_ref(work: &[WorkItem], candidates: &[usize], run_ref: &str) -> Option<usize> {
    let needle = run_ref.trim();
    if needle.is_empty() {
        return None;
    }
    // Exact match first, then unique suffix/contains match (e.g. short run slug)
    for &idx in candidates {
        if work[idx].runs.iter().any(|r| r == needle) {
            return Some(idx);
        }
    }
    candidates
        .iter()
        .find(|&&idx| {
            work[idx]
                .runs
                .iter()
                .any(|r| r.ends_with(needle) || r.contains(needle))
        })
        .copied()
}

fn creates_parent_cycle(
    child: usize,
    proposed_parent: usize,
    parent_of: &HashMap<usize, usize>,
) -> bool {
    let mut cur = Some(proposed_parent);
    let mut steps = 0usize;
    while let Some(node) = cur {
        if node == child {
            return true;
        }
        steps += 1;
        if steps > parent_of.len() + 2 {
            return true;
        }
        cur = parent_of.get(&node).copied();
    }
    false
}

pub fn build_work_next_command(delegate_bin: &Path, cwd: &Path, w: &WorkItem) -> String {
    let bin = shell_quote(&delegate_bin.to_string_lossy());
    let next = if w.next.is_empty() {
        format!("work show {}", w.id)
    } else {
        w.next.clone()
    };
    let cmd = if let Some(stripped) = next.strip_prefix("delegate ") {
        format!("{bin} {stripped}")
    } else if next.starts_with("work ")
        || next.starts_with("start ")
        || next.starts_with("apply ")
        || next.starts_with("reply ")
        || next.starts_with("result ")
        || next.starts_with("status ")
        || next.starts_with("wait")
    {
        format!("{bin} {next}")
    } else {
        format!("{bin} work show {}", w.id)
    };
    if w.repo.is_empty() {
        cmd
    } else {
        format_repo_cmd(cwd, Path::new(&w.repo), &cmd)
    }
}

#[cfg(test)]
mod quota_two_layer_key_tests {
    use super::*;

    fn mk_account(id: &str, email: &str, active: bool, auth_failed: bool) -> AgyAccountItem {
        let quota = auth_failed.then(|| AccountRealQuota {
            ok: false,
            auth_failed_epoch: 1_796_184_000,
            error: Some("401 Unauthorized".to_string()),
            ..AccountRealQuota::default()
        });
        AgyAccountItem {
            id: id.to_string(),
            email: email.to_string(),
            label: String::new(),
            active,
            added_at: String::new(),
            last_used_at: String::new(),
            last_synced_at: String::new(),
            token_expires_at: String::new(),
            file_count: 4,
            files: Vec::new(),
            source: String::new(),
            usage: AccountUsageStats::default(),
            quota,
            quota_note: None,
            quota_estimate: None,
        }
    }

    fn mk_quota_app(
        auto_enabled: bool,
        live_slot: Option<&str>,
        accounts: Vec<AgyAccountItem>,
        running_agy: Vec<RunningAgyProc>,
        rate_shifts: Vec<QuotaRateShiftItem>,
    ) -> App {
        let active = accounts.iter().find(|a| a.active).map(|a| a.id.clone());
        let snap = AppSnapshot {
            agy_accounts: AgyAccountsState {
                active,
                live_slot: live_slot.map(str::to_string),
                accounts,
                running_agy,
                auto_switch: AgyAutoSwitchInfo {
                    enabled: auto_enabled,
                    ..AgyAutoSwitchInfo::default()
                },
                rate_shifts,
                ..AgyAccountsState::default()
            },
            ..AppSnapshot::default()
        };
        let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("."), 5);
        app.tab = ViewTab::Quota;
        app
    }

    #[test]
    fn key_a_guards_already_auto_and_fewer_than_two_available_slots() {
        // 1. Fewer than 2 healthy slots (1 healthy + 1 auth_failed) -> toast, no modal.
        let mut app_one = mk_quota_app(
            false,
            Some("alpha"),
            vec![
                mk_account("alpha", "alpha@example.test", true, false),
                mk_account("broken", "broken@example.test", false, true),
            ],
            vec![],
            vec![],
        );
        app_one.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(app_one.overlay, Overlay::None);
        assert_eq!(
            app_one.toast.as_ref().map(|(m, _)| m.as_str()),
            Some("开启 auto 负载均衡需要至少 2 个可用槽位")
        );

        // 2. Already in auto mode -> toast, no modal.
        let mut app_auto = mk_quota_app(
            true,
            Some("danny"),
            vec![
                mk_account("alpha", "alpha@example.test", true, false),
                mk_account("danny", "danny@example.test", false, false),
            ],
            vec![],
            vec![],
        );
        app_auto.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(app_auto.overlay, Overlay::None);
        assert_eq!(
            app_auto.toast.as_ref().map(|(m, _)| m.as_str()),
            Some("委派当前已是 auto 负载均衡")
        );

        // 3. Fixed mode with >= 2 healthy slots -> opens ConfirmAccountSwitch("auto") from any row.
        let mut app_fixed = mk_quota_app(
            false,
            Some("danny"),
            vec![
                mk_account("alpha", "alpha@example.test", true, false),
                mk_account("danny", "danny@example.test", false, false),
            ],
            vec![],
            vec![],
        );
        app_fixed.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)); // on `danny`
        app_fixed.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert!(matches!(
            app_fixed.overlay,
            Overlay::ConfirmAccountSwitch { ref id, .. } if id == "auto"
        ));
        assert_eq!(
            app_fixed.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            AppAction::SwitchAgyAccount("auto".to_string())
        );
    }

    #[test]
    fn key_m_and_c_handle_host_switch_force_and_rate_shift_ack() {
        let bare_proc = RunningAgyProc {
            pid: 9001,
            run: None,
            run_name: None,
            repo: None,
            tier: None,
            mode: None,
            role: None,
            round: None,
            account: Some("danny".to_string()),
            cmdline: "agy".to_string(),
        };
        let shift = QuotaRateShiftItem {
            account: "alpha".to_string(),
            pool: "gemini".to_string(),
            pool_label: "Gemini".to_string(),
            window: "weekly".to_string(),
            window_label: "周额度".to_string(),
            baseline_rate: 2_000_000,
            current_rate: 1_000_000,
            acked: false,
            ..QuotaRateShiftItem::default()
        };
        let mut app = mk_quota_app(
            false,
            Some("danny"),
            vec![
                mk_account("alpha", "alpha@example.test", true, false),
                mk_account("danny", "danny@example.test", false, false),
            ],
            vec![bare_proc],
            vec![shift],
        );

        // Selected row is `alpha`: `c` acks `alpha`'s rate shift.
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)),
            AppAction::AckQuotaRateShift(Some("alpha".to_string()))
        );

        // `m` on `alpha` opens host login modal with bare_running_count=1 and force_suggested=true.
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
        assert!(matches!(
            app.overlay,
            Overlay::ConfirmHostLoginSwitch {
                ref id,
                bare_running_count: 1,
                ref current_host,
                force_suggested: true,
                ..
            } if id == "alpha" && current_host == "danny"
        ));
        // `f` emits force=true.
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE)),
            AppAction::SwitchAgyHostLogin {
                id: "alpha".to_string(),
                force: true,
            }
        );
        app.switching_account = None;

        // `m` on `danny` (already host) without pending -> toast.
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(
            app.toast.as_ref().map(|(m, _)| m.as_str()),
            Some("danny 已是当前主控登录")
        );

        // `m` on `danny` (already host) WITH pending_host_login -> directly emits SwitchAgyHostLogin to cancel pending.
        app.snapshot.agy_accounts.pending_host_login = Some("alpha".to_string());
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE)),
            AppAction::SwitchAgyHostLogin {
                id: "danny".to_string(),
                force: false,
            }
        );
        assert_eq!(app.overlay, Overlay::None);
        app.switching_account = None;
        app.snapshot.agy_accounts.pending_host_login = None;

        // `m` on `auto` row -> toast; `c` on `auto` row -> ack all.
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
        assert_eq!(app.overlay, Overlay::None);
        assert_eq!(
            app.toast.as_ref().map(|(m, _)| m.as_str()),
            Some("主控登录不支持 auto，请先选中具体账号再按 m")
        );
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)),
            AppAction::AckQuotaRateShift(None)
        );
    }
}
