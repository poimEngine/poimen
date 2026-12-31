//! Accounts and Usage Studio (`:accounts`, `:usage`, Actions -> Accounts and usage) (#481).
//!
//! - Grouped by product (`Claude`, `Codex`, `Antigravity`, `Gemini`, ...) and account.
//! - Distinguishes default (`*`) from active/in-use (`[EN USO]`) without relying on color.
//! - Works cleanly in 80x24 narrow and wide terminals, pure ASCII and Unicode, keyboard and mouse.
//! - Sticky header + column header + position indicator (`1/5`) for 5+ accounts with scroll.
//! - Separates provider plan quota, prepaid credits, API spend, and local Poimen activity
//!   (`observed_by_poimen`); never renders a combined percentage across accounts.
//! - Supports adding, choosing for workspace/new launches, verifying, connecting, renaming,
//!   setting default, and unlinking accounts with explicit scope confirmation while preserving
//!   running sessions.

use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use poimen_config::accounts::{
    Access, Account, accounts_file, check_profile, load_accounts, prefer_in, save_accounts,
    set_default,
};
use poimen_daemon::adapters::codex_login::{CodexLogin, LoginState};
use poimen_protocol::v2::history::{
    AccountHistory, AccountUsageHistoryReport, HistoryGranularity, HistoryRange,
};
use poimen_protocol::v2::quota::{AccountQuotaReport, MeasurementState, QuotaLimit, QuotaStatus};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const ASCII_BORDER: ratatui::symbols::border::Set<'static> = ratatui::symbols::border::Set {
    top_left: "+",
    top_right: "+",
    bottom_left: "+",
    bottom_right: "+",
    vertical_left: "|",
    vertical_right: "|",
    horizontal_top: "-",
    horizontal_bottom: "-",
};

fn box_border(ascii: bool) -> ratatui::symbols::border::Set<'static> {
    if ascii {
        ASCII_BORDER
    } else {
        ratatui::symbols::border::ROUNDED
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountsScreen {
    List,
    Detail,
    History,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HistoryPeriodTab {
    Hour,
    Day,
    Week,
    Month,
}

impl HistoryPeriodTab {
    pub const ALL: [Self; 4] = [Self::Hour, Self::Day, Self::Week, Self::Month];

    pub fn label(self) -> &'static str {
        match self {
            Self::Hour => "Hora",
            Self::Day => "Dia",
            Self::Week => "Semana",
            Self::Month => "Mes",
        }
    }

    pub fn range(self) -> HistoryRange {
        match self {
            Self::Hour => HistoryRange::LastHour,
            Self::Day => HistoryRange::Day,
            Self::Week => HistoryRange::CalendarWeek,
            Self::Month => HistoryRange::Month,
        }
    }

    pub fn granularity(self) -> HistoryGranularity {
        match self {
            Self::Hour => HistoryGranularity::Hour,
            Self::Day => HistoryGranularity::Hour,
            Self::Week | Self::Month => HistoryGranularity::Day,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AccountsEffect {
    Stay,
    Close,
    /// Browse this account's threads or start a reviewed transfer from the focused chat.
    OpenThreads {
        account: poimen_protocol::v2::threads::ThreadAccount,
        transfer: bool,
    },
    /// Ask the backend to fetch quota for all accounts or one specific account.
    RefreshQuota {
        account: Option<String>,
        refresh: bool,
    },
    /// Ask the backend to fetch historical usage for one account and period.
    LoadHistory {
        account: String,
        range: HistoryRange,
        granularity: HistoryGranularity,
    },
    /// Accounts configuration on disk changed (added, renamed, preferred, default, unlinked).
    AccountsChanged {
        message: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitTarget {
    Add,
    Refresh,
    Close,
    Choose,
    Details,
    History,
    Manage,
    AccountRow(usize),
    PeriodTab(HistoryPeriodTab),
}

#[derive(Clone, Debug)]
struct AddAccountDraft {
    provider: String,
    alias: String,
    access: Access,
    profile: String,
    make_default: bool,
    field: usize,
    confirming: bool,
    error: Option<String>,
}

impl Default for AddAccountDraft {
    fn default() -> Self {
        Self {
            provider: "claude".into(),
            alias: String::new(),
            access: Access::Subscription,
            profile: String::new(),
            make_default: false,
            field: 1, // start on alias for fast entry
            confirming: false,
            error: None,
        }
    }
}

#[derive(Clone, Debug)]
enum AccountsDialog {
    Add(AddAccountDraft),
    ConfirmChoose {
        account_id: String,
        alias: String,
        provider: String,
        workspace: Option<String>,
    },
    ManageMenu {
        account_id: String,
        alias: String,
        provider: String,
        selected: usize,
    },
    Rename {
        account_id: String,
        old_alias: String,
        new_alias: String,
        confirming: bool,
        error: Option<String>,
    },
    ConfirmDefault {
        account_id: String,
        alias: String,
        provider: String,
    },
    ConfirmUnlink {
        account_id: String,
        alias: String,
        provider: String,
    },
    DeviceLogin {
        alias: String,
    },
    ConnectGuide {
        alias: String,
        provider: String,
        profile: Option<PathBuf>,
    },
}

#[derive(Clone, Debug)]
struct RenderedLine {
    account_idx: Option<usize>,
    spans: Vec<Span<'static>>,
    is_selected: bool,
}

#[derive(Clone, Debug)]
pub struct StoredHistory {
    pub range_kind: String,
    pub timezone_label: String,
    pub account: AccountHistory,
}

/// Interactive Accounts and Usage Studio overlay.
pub struct AccountsStudio {
    pub config_root: PathBuf,
    pub active_workspace: Option<String>,
    pub accounts: Vec<Account>,
    /// Account IDs (or aliases) currently used by open agents/threads in this workspace.
    pub in_use_accounts: BTreeSet<String>,
    pub reports: BTreeMap<String, AccountQuotaReport>,
    pub histories: BTreeMap<(String, HistoryPeriodTab), StoredHistory>,
    pub screen: AccountsScreen,
    pub period: HistoryPeriodTab,
    pub selected: usize,
    pub list_scroll: usize,
    pub detail_scroll: usize,
    pub loading_quota: bool,
    pub loading_history: bool,
    pub offline_error: Option<String>,
    pub notice: String,
    /// Optional fixed clock override for deterministic snapshot tests.
    pub now_override_ms: Option<i64>,
    dialog: Option<AccountsDialog>,
    login: Option<CodexLogin>,
    hit_regions: Vec<(Rect, HitTarget)>,
}

impl AccountsStudio {
    pub fn open(
        config_root: &Path,
        active_workspace: Option<String>,
        in_use_accounts: BTreeSet<String>,
    ) -> Self {
        let mut studio = Self {
            config_root: config_root.to_path_buf(),
            active_workspace,
            accounts: Vec::new(),
            in_use_accounts,
            reports: BTreeMap::new(),
            histories: BTreeMap::new(),
            screen: AccountsScreen::List,
            period: HistoryPeriodTab::Day,
            selected: 0,
            list_scroll: 0,
            detail_scroll: 0,
            loading_quota: true,
            loading_history: false,
            offline_error: None,
            notice: String::new(),
            now_override_ms: None,
            dialog: None,
            login: None,
            hit_regions: Vec::new(),
        };
        studio.reload_accounts();
        studio
    }

    /// Construct directly with explicit accounts/reports (helpful for tests or previews).
    pub fn with_accounts(
        config_root: &Path,
        active_workspace: Option<String>,
        accounts: Vec<Account>,
        in_use_accounts: BTreeSet<String>,
    ) -> Self {
        let mut studio = Self::open(config_root, active_workspace, in_use_accounts);
        studio.accounts = sort_accounts(accounts);
        studio.loading_quota = false;
        studio
    }

    pub fn reload_accounts(&mut self) {
        let prev_id = self.selected_account().map(|a| a.id.clone());
        let path = accounts_file(&self.config_root);
        let loaded = load_accounts(&path).unwrap_or_default();
        self.accounts = sort_accounts(loaded.into_iter().filter(Account::active).collect());
        self.restore_selection(prev_id.as_deref());
    }

    fn restore_selection(&mut self, prev_id: Option<&str>) {
        if self.accounts.is_empty() {
            self.selected = 0;
            self.list_scroll = 0;
            return;
        }
        if let Some(id) = prev_id
            && let Some(pos) = self.accounts.iter().position(|a| a.id == id)
        {
            self.selected = pos;
            return;
        }
        self.selected = self.selected.min(self.accounts.len().saturating_sub(1));
    }

    pub fn selected_account(&self) -> Option<&Account> {
        self.accounts.get(self.selected)
    }

    pub fn is_in_use(&self, acct: &Account) -> bool {
        self.in_use_accounts.contains(&acct.id)
            || self.in_use_accounts.contains(&acct.alias)
            || self
                .active_workspace
                .as_deref()
                .is_some_and(|ws| acct.workspaces.iter().any(|w| w == ws))
    }

    /// Apply asynchronously received quota reports without disturbing current selection or scroll!
    pub fn apply_quota_reports(&mut self, reports: Vec<AccountQuotaReport>) {
        let prev_id = self.selected_account().map(|a| a.id.clone());
        self.loading_quota = false;
        self.offline_error = None;
        for rep in reports {
            self.reports.insert(rep.account_id.clone(), rep);
        }
        self.restore_selection(prev_id.as_deref());
    }

    pub fn apply_quota_error(&mut self, err: String) {
        self.loading_quota = false;
        self.offline_error = Some(err);
    }

    pub fn apply_history_report(
        &mut self,
        period: HistoryPeriodTab,
        report: AccountUsageHistoryReport,
    ) {
        self.loading_history = false;
        let range_kind = report.range_kind;
        let timezone_label = report.timezone_label;
        for account in report.accounts {
            self.histories.insert(
                (account.account_id.clone(), period),
                StoredHistory {
                    range_kind: range_kind.clone(),
                    timezone_label: timezone_label.clone(),
                    account,
                },
            );
        }
    }

    pub fn apply_history_error(&mut self, err: String) {
        self.loading_history = false;
        self.notice = format!("Historial no disponible: {err}");
    }

    fn current_now_ms(&self) -> i64 {
        self.now_override_ms.unwrap_or_else(now_ms)
    }

    /// Returns a clear limit notice when the selected account (or any account) has an exhausted window,
    /// explicitly naming account + provider + window and stating that Poimen does not auto-switch provider.
    pub fn active_limit_notice(&self) -> Option<String> {
        let check = |acct: &Account| -> Option<String> {
            let rep = self.reports.get(&acct.id)?;
            let lim = rep
                .limits
                .iter()
                .find(|l| l.exhausted || l.measurement.is_exhausted())?;
            let win = window_short_label(lim);
            Some(format!(
                "Limite agotado: {} ({} / {}). No se cambia de proveedor automaticamente.",
                acct.alias, acct.provider, win
            ))
        };
        self.selected_account()
            .and_then(check)
            .or_else(|| self.accounts.iter().find_map(check))
    }

    pub fn handle_event(&mut self, event: &Event, mouse_enabled: bool) -> AccountsEffect {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => self.handle_key(*key),
            Event::Mouse(m) if mouse_enabled => self.handle_mouse(*m),
            _ => AccountsEffect::Stay,
        }
    }

    pub fn handle_mouse(&mut self, m: MouseEvent) -> AccountsEffect {
        if self.dialog.is_some() {
            return AccountsEffect::Stay;
        }
        match m.kind {
            MouseEventKind::ScrollDown => {
                match self.screen {
                    AccountsScreen::List => self.move_selection(1),
                    AccountsScreen::Detail | AccountsScreen::History => {
                        self.detail_scroll = self.detail_scroll.saturating_add(2);
                    }
                }
                AccountsEffect::Stay
            }
            MouseEventKind::ScrollUp => {
                match self.screen {
                    AccountsScreen::List => self.move_selection(-1),
                    AccountsScreen::Detail | AccountsScreen::History => {
                        self.detail_scroll = self.detail_scroll.saturating_sub(2);
                    }
                }
                AccountsEffect::Stay
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let target = self
                    .hit_regions
                    .iter()
                    .rev()
                    .find(|(r, _)| {
                        m.column >= r.x
                            && m.column < r.x.saturating_add(r.width)
                            && m.row >= r.y
                            && m.row < r.y.saturating_add(r.height)
                    })
                    .map(|(_, t)| *t);
                match target {
                    Some(HitTarget::Close) => self.handle_key(KeyCode::Esc.into()),
                    Some(HitTarget::Add) => self.open_add_dialog(),
                    Some(HitTarget::Refresh) => self.trigger_refresh(true),
                    Some(HitTarget::Choose) => self.open_choose_dialog(),
                    Some(HitTarget::Details) => self.open_detail(AccountsScreen::Detail),
                    Some(HitTarget::History) => self.open_detail(AccountsScreen::History),
                    Some(HitTarget::Manage) => self.open_manage_dialog(),
                    Some(HitTarget::AccountRow(idx)) => {
                        if idx < self.accounts.len() {
                            self.selected = idx;
                        }
                        AccountsEffect::Stay
                    }
                    Some(HitTarget::PeriodTab(tab)) => self.select_period(tab),
                    None => AccountsEffect::Stay,
                }
            }
            _ => AccountsEffect::Stay,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> AccountsEffect {
        if key.kind == KeyEventKind::Release {
            return AccountsEffect::Stay;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if self.dialog.is_some() {
                self.dialog = None;
                return AccountsEffect::Stay;
            }
            return AccountsEffect::Close;
        }
        if self.dialog.is_some() {
            return self.handle_dialog_key(key);
        }

        if matches!(key.code, KeyCode::Char('t' | 'x'))
            && key.modifiers.is_empty()
            && let Some(account) = self.selected_account()
        {
            return AccountsEffect::OpenThreads {
                account: poimen_protocol::v2::threads::ThreadAccount {
                    id: account.id.clone(),
                    provider: account.provider.clone(),
                    alias: Some(account.alias.clone()),
                },
                transfer: key.code == KeyCode::Char('x'),
            };
        }
        match self.screen {
            AccountsScreen::List => self.handle_list_key(key),
            AccountsScreen::Detail | AccountsScreen::History => self.handle_detail_key(key),
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent) -> AccountsEffect {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => AccountsEffect::Close,
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                AccountsEffect::Stay
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                AccountsEffect::Stay
            }
            KeyCode::PageDown => {
                self.move_selection(5);
                AccountsEffect::Stay
            }
            KeyCode::PageUp => {
                self.move_selection(-5);
                AccountsEffect::Stay
            }
            KeyCode::Home | KeyCode::Char('g') => {
                // Note: 'G' opens Manage, 'g' jumps to top if no Shift; wait — keep 'm' and 'g' distinct:
                // Use 'm' for Gestionar/Manage OR Home/'g' -> let's use 'm' for Manage and Home for top,
                // AND also support 'G' for bottom!
                self.selected = 0;
                self.list_scroll = 0;
                AccountsEffect::Stay
            }
            KeyCode::End | KeyCode::Char('G') => {
                if !self.accounts.is_empty() {
                    self.selected = self.accounts.len() - 1;
                }
                AccountsEffect::Stay
            }
            KeyCode::Char('a') => self.open_add_dialog(),
            KeyCode::Char('r') => self.trigger_refresh(true),
            KeyCode::Char('e') => self.open_choose_dialog(),
            KeyCode::Enter | KeyCode::Char('d') => self.open_detail(AccountsScreen::Detail),
            KeyCode::Char('h') => self.open_detail(AccountsScreen::History),
            KeyCode::Char('m') => self.open_manage_dialog(),
            _ => AccountsEffect::Stay,
        }
    }

    fn handle_detail_key(&mut self, key: KeyEvent) -> AccountsEffect {
        match key.code {
            KeyCode::Esc => {
                self.screen = AccountsScreen::List;
                self.detail_scroll = 0;
                AccountsEffect::Stay
            }
            KeyCode::Char('q') => AccountsEffect::Close,
            KeyCode::Down | KeyCode::Char('j') => {
                self.detail_scroll = self.detail_scroll.saturating_add(1);
                AccountsEffect::Stay
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.detail_scroll = self.detail_scroll.saturating_sub(1);
                AccountsEffect::Stay
            }
            KeyCode::PageDown => {
                self.detail_scroll = self.detail_scroll.saturating_add(6);
                AccountsEffect::Stay
            }
            KeyCode::PageUp => {
                self.detail_scroll = self.detail_scroll.saturating_sub(6);
                AccountsEffect::Stay
            }
            KeyCode::Char('1') => self.select_period(HistoryPeriodTab::Hour),
            KeyCode::Char('2') => self.select_period(HistoryPeriodTab::Day),
            KeyCode::Char('3') => self.select_period(HistoryPeriodTab::Week),
            KeyCode::Char('4') => self.select_period(HistoryPeriodTab::Month),
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                let idx = HistoryPeriodTab::ALL
                    .iter()
                    .position(|&p| p == self.period)
                    .unwrap_or(0);
                let next = HistoryPeriodTab::ALL[(idx + 1) % HistoryPeriodTab::ALL.len()];
                self.select_period(next)
            }
            KeyCode::BackTab | KeyCode::Left => {
                let idx = HistoryPeriodTab::ALL
                    .iter()
                    .position(|&p| p == self.period)
                    .unwrap_or(0);
                let prev = HistoryPeriodTab::ALL
                    [(idx + HistoryPeriodTab::ALL.len() - 1) % HistoryPeriodTab::ALL.len()];
                self.select_period(prev)
            }
            KeyCode::Char('r') => {
                if let Some(acct) = self.selected_account() {
                    let alias = acct.alias.clone();
                    if self.screen == AccountsScreen::History {
                        self.loading_history = true;
                        AccountsEffect::LoadHistory {
                            account: alias,
                            range: self.period.range(),
                            granularity: self.period.granularity(),
                        }
                    } else {
                        self.loading_quota = true;
                        AccountsEffect::RefreshQuota {
                            account: Some(alias),
                            refresh: true,
                        }
                    }
                } else {
                    AccountsEffect::Stay
                }
            }
            KeyCode::Char('h') => {
                self.screen = AccountsScreen::History;
                self.detail_scroll = 0;
                self.ensure_history_effect()
            }
            KeyCode::Char('d') => {
                self.screen = AccountsScreen::Detail;
                self.detail_scroll = 0;
                AccountsEffect::Stay
            }
            KeyCode::Char('e') => self.open_choose_dialog(),
            KeyCode::Char('m') => self.open_manage_dialog(),
            _ => AccountsEffect::Stay,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.accounts.is_empty() {
            self.selected = 0;
            return;
        }
        let max = self.accounts.len() - 1;
        self.selected = if delta >= 0 {
            self.selected.saturating_add(delta as usize).min(max)
        } else {
            self.selected.saturating_sub(delta.unsigned_abs())
        };
    }

    fn trigger_refresh(&mut self, force: bool) -> AccountsEffect {
        self.loading_quota = true;
        self.offline_error = None;
        self.notice = "Actualizando cuotas...".into();
        AccountsEffect::RefreshQuota {
            account: None,
            refresh: force,
        }
    }

    fn open_detail(&mut self, target: AccountsScreen) -> AccountsEffect {
        if self.selected_account().is_none() {
            self.notice = "No hay ninguna cuenta seleccionada.".into();
            return AccountsEffect::Stay;
        }
        self.screen = target;
        self.detail_scroll = 0;
        self.ensure_history_effect()
    }

    fn select_period(&mut self, tab: HistoryPeriodTab) -> AccountsEffect {
        self.period = tab;
        self.screen = AccountsScreen::History;
        self.detail_scroll = 0;
        self.ensure_history_effect()
    }

    fn ensure_history_effect(&mut self) -> AccountsEffect {
        let Some((id, alias)) = self
            .selected_account()
            .map(|a| (a.id.clone(), a.alias.clone()))
        else {
            return AccountsEffect::Stay;
        };
        let key = (id, self.period);
        if self.histories.contains_key(&key) {
            return AccountsEffect::Stay;
        }
        self.loading_history = true;
        AccountsEffect::LoadHistory {
            account: alias,
            range: self.period.range(),
            granularity: self.period.granularity(),
        }
    }

    fn open_add_dialog(&mut self) -> AccountsEffect {
        self.dialog = Some(AccountsDialog::Add(AddAccountDraft::default()));
        AccountsEffect::Stay
    }

    fn open_choose_dialog(&mut self) -> AccountsEffect {
        let Some(acct) = self.selected_account() else {
            self.notice = "No hay ninguna cuenta para elegir.".into();
            return AccountsEffect::Stay;
        };
        self.dialog = Some(AccountsDialog::ConfirmChoose {
            account_id: acct.id.clone(),
            alias: acct.alias.clone(),
            provider: acct.provider.clone(),
            workspace: self.active_workspace.clone(),
        });
        AccountsEffect::Stay
    }

    fn open_manage_dialog(&mut self) -> AccountsEffect {
        let Some(acct) = self.selected_account() else {
            self.notice = "No hay ninguna cuenta para gestionar.".into();
            return AccountsEffect::Stay;
        };
        self.dialog = Some(AccountsDialog::ManageMenu {
            account_id: acct.id.clone(),
            alias: acct.alias.clone(),
            provider: acct.provider.clone(),
            selected: 0,
        });
        AccountsEffect::Stay
    }

    fn handle_dialog_key(&mut self, key: KeyEvent) -> AccountsEffect {
        let Some(mut dialog) = self.dialog.take() else {
            return AccountsEffect::Stay;
        };
        match &mut dialog {
            AccountsDialog::Add(draft) => {
                if draft.confirming {
                    match key.code {
                        KeyCode::Char('y') | KeyCode::Enter => {
                            match self.commit_add_account(draft) {
                                Ok(msg) => {
                                    self.notice = msg.clone();
                                    return AccountsEffect::AccountsChanged { message: msg };
                                }
                                Err(e) => {
                                    draft.confirming = false;
                                    draft.error = Some(e);
                                    self.dialog = Some(dialog);
                                    return AccountsEffect::Stay;
                                }
                            }
                        }
                        KeyCode::Esc | KeyCode::Char('n') => {
                            draft.confirming = false;
                            self.dialog = Some(dialog);
                            return AccountsEffect::Stay;
                        }
                        _ => {
                            self.dialog = Some(dialog);
                            return AccountsEffect::Stay;
                        }
                    }
                }
                match key.code {
                    KeyCode::Esc => return AccountsEffect::Stay,
                    KeyCode::Tab | KeyCode::Down => draft.field = (draft.field + 1) % 5,
                    KeyCode::BackTab | KeyCode::Up => draft.field = (draft.field + 4) % 5,
                    KeyCode::Enter => {
                        if draft.alias.trim().is_empty() {
                            draft.error = Some("El alias es obligatorio (ej. trabajo).".into());
                        } else if let Err(e) = poimen_config::validate_slug(draft.alias.trim()) {
                            draft.error = Some(e);
                        } else {
                            draft.error = None;
                            draft.confirming = true;
                        }
                    }
                    KeyCode::Left | KeyCode::Right | KeyCode::Char(' ')
                        if draft.field == 0 || draft.field == 2 || draft.field == 4 =>
                    {
                        match draft.field {
                            0 => {
                                const PROVIDERS: [&str; 4] =
                                    ["claude", "codex", "antigravity", "gemini"];
                                let idx = PROVIDERS
                                    .iter()
                                    .position(|p| *p == draft.provider)
                                    .unwrap_or(0);
                                let next = if key.code == KeyCode::Left {
                                    (idx + PROVIDERS.len() - 1) % PROVIDERS.len()
                                } else {
                                    (idx + 1) % PROVIDERS.len()
                                };
                                draft.provider = PROVIDERS[next].into();
                            }
                            2 => {
                                draft.access = match draft.access {
                                    Access::Subscription => Access::ApiKey,
                                    Access::ApiKey => Access::Cloud,
                                    Access::Cloud => Access::Unknown,
                                    Access::Unknown => Access::Subscription,
                                };
                            }
                            4 => draft.make_default = !draft.make_default,
                            _ => {}
                        }
                    }
                    KeyCode::Backspace => match draft.field {
                        0 => {
                            draft.provider.pop();
                        }
                        1 => {
                            draft.alias.pop();
                        }
                        3 => {
                            draft.profile.pop();
                        }
                        _ => {}
                    },
                    KeyCode::Char(c) if !c.is_control() => match draft.field {
                        0 => draft.provider.push(c),
                        1 => draft.alias.push(c),
                        3 => draft.profile.push(c),
                        _ => {}
                    },
                    _ => {}
                }
                self.dialog = Some(dialog);
                AccountsEffect::Stay
            }
            AccountsDialog::ConfirmChoose {
                account_id,
                alias,
                provider,
                workspace,
            } => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    let res = self.commit_choose(account_id, alias, provider, workspace.as_deref());
                    match res {
                        Ok(msg) => {
                            self.notice = msg.clone();
                            AccountsEffect::AccountsChanged { message: msg }
                        }
                        Err(e) => {
                            self.notice = e;
                            AccountsEffect::Stay
                        }
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') => AccountsEffect::Stay,
                _ => {
                    self.dialog = Some(dialog);
                    AccountsEffect::Stay
                }
            },
            AccountsDialog::ManageMenu {
                account_id,
                alias,
                provider,
                selected,
            } => {
                // 0: Verificar ahora, 1: Conectar / login, 2: Renombrar, 3: Predeterminada, 4: Desvincular
                match key.code {
                    KeyCode::Esc => AccountsEffect::Stay,
                    KeyCode::Down | KeyCode::Char('j') => {
                        *selected = (*selected + 1) % 5;
                        self.dialog = Some(dialog);
                        AccountsEffect::Stay
                    }
                    KeyCode::Up | KeyCode::Char('k') => {
                        *selected = (*selected + 4) % 5;
                        self.dialog = Some(dialog);
                        AccountsEffect::Stay
                    }
                    KeyCode::Char('v') => self.trigger_verify_account(alias),
                    KeyCode::Char('l') => {
                        self.open_login(account_id, alias, provider);
                        AccountsEffect::Stay
                    }
                    KeyCode::Char('n') => {
                        self.dialog = Some(AccountsDialog::Rename {
                            account_id: account_id.clone(),
                            old_alias: alias.clone(),
                            new_alias: alias.clone(),
                            confirming: false,
                            error: None,
                        });
                        AccountsEffect::Stay
                    }
                    KeyCode::Char('p') => {
                        self.dialog = Some(AccountsDialog::ConfirmDefault {
                            account_id: account_id.clone(),
                            alias: alias.clone(),
                            provider: provider.clone(),
                        });
                        AccountsEffect::Stay
                    }
                    KeyCode::Char('u') => {
                        self.dialog = Some(AccountsDialog::ConfirmUnlink {
                            account_id: account_id.clone(),
                            alias: alias.clone(),
                            provider: provider.clone(),
                        });
                        AccountsEffect::Stay
                    }
                    KeyCode::Enter => match *selected {
                        0 => self.trigger_verify_account(alias),
                        1 => {
                            self.open_login(account_id, alias, provider);
                            AccountsEffect::Stay
                        }
                        2 => {
                            self.dialog = Some(AccountsDialog::Rename {
                                account_id: account_id.clone(),
                                old_alias: alias.clone(),
                                new_alias: alias.clone(),
                                confirming: false,
                                error: None,
                            });
                            AccountsEffect::Stay
                        }
                        3 => {
                            self.dialog = Some(AccountsDialog::ConfirmDefault {
                                account_id: account_id.clone(),
                                alias: alias.clone(),
                                provider: provider.clone(),
                            });
                            AccountsEffect::Stay
                        }
                        _ => {
                            self.dialog = Some(AccountsDialog::ConfirmUnlink {
                                account_id: account_id.clone(),
                                alias: alias.clone(),
                                provider: provider.clone(),
                            });
                            AccountsEffect::Stay
                        }
                    },
                    _ => {
                        self.dialog = Some(dialog);
                        AccountsEffect::Stay
                    }
                }
            }
            AccountsDialog::Rename {
                account_id,
                old_alias,
                new_alias,
                confirming,
                error,
            } => {
                if *confirming {
                    match key.code {
                        KeyCode::Char('y') | KeyCode::Enter => {
                            match self.commit_rename(account_id, old_alias, new_alias.trim()) {
                                Ok(msg) => {
                                    self.notice = msg.clone();
                                    return AccountsEffect::AccountsChanged { message: msg };
                                }
                                Err(e) => {
                                    *confirming = false;
                                    *error = Some(e);
                                    self.dialog = Some(dialog);
                                    return AccountsEffect::Stay;
                                }
                            }
                        }
                        KeyCode::Esc | KeyCode::Char('n') => {
                            *confirming = false;
                            self.dialog = Some(dialog);
                            return AccountsEffect::Stay;
                        }
                        _ => {
                            self.dialog = Some(dialog);
                            return AccountsEffect::Stay;
                        }
                    }
                }
                match key.code {
                    KeyCode::Esc => return AccountsEffect::Stay,
                    KeyCode::Enter => {
                        let trimmed = new_alias.trim();
                        if let Err(e) = poimen_config::validate_slug(trimmed) {
                            *error = Some(e);
                        } else {
                            *error = None;
                            *confirming = true;
                        }
                    }
                    KeyCode::Backspace => {
                        new_alias.pop();
                    }
                    KeyCode::Char(c) if !c.is_control() => {
                        new_alias.push(c);
                    }
                    _ => {}
                }
                self.dialog = Some(dialog);
                AccountsEffect::Stay
            }
            AccountsDialog::ConfirmDefault {
                account_id,
                alias,
                provider,
            } => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    match self.commit_default(account_id, alias, provider) {
                        Ok(msg) => {
                            self.notice = msg.clone();
                            AccountsEffect::AccountsChanged { message: msg }
                        }
                        Err(e) => {
                            self.notice = e;
                            AccountsEffect::Stay
                        }
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') => AccountsEffect::Stay,
                _ => {
                    self.dialog = Some(dialog);
                    AccountsEffect::Stay
                }
            },
            AccountsDialog::ConfirmUnlink {
                account_id,
                alias,
                provider,
            } => match key.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    match self.commit_unlink(account_id, alias, provider) {
                        Ok(msg) => {
                            self.notice = msg.clone();
                            AccountsEffect::AccountsChanged { message: msg }
                        }
                        Err(e) => {
                            self.notice = e;
                            AccountsEffect::Stay
                        }
                    }
                }
                KeyCode::Esc | KeyCode::Char('n') => AccountsEffect::Stay,
                _ => {
                    self.dialog = Some(dialog);
                    AccountsEffect::Stay
                }
            },
            AccountsDialog::DeviceLogin { alias } => {
                if let Some(login) = self.login.as_mut() {
                    login.poll();
                }
                let state = self.login.as_ref().map(CodexLogin::state);
                match key.code {
                    KeyCode::Esc => {
                        self.login.take();
                        AccountsEffect::Stay
                    }
                    KeyCode::Enter if matches!(state, Some(LoginState::Complete)) => {
                        self.login.take();
                        self.trigger_verify_account(alias)
                    }
                    KeyCode::Enter if matches!(state, Some(LoginState::Failed(_))) => {
                        self.login.take();
                        AccountsEffect::Stay
                    }
                    _ => {
                        self.dialog = Some(dialog);
                        AccountsEffect::Stay
                    }
                }
            }
            AccountsDialog::ConnectGuide { alias, .. } => match key.code {
                KeyCode::Esc | KeyCode::Enter => AccountsEffect::Stay,
                KeyCode::Char('v') | KeyCode::Char('r') => self.trigger_verify_account(alias),
                _ => {
                    self.dialog = Some(dialog);
                    AccountsEffect::Stay
                }
            },
        }
    }

    fn open_login(&mut self, id: &str, alias: &str, provider: &str) {
        let Some(account) = self.accounts.iter().find(|a| a.id == id && a.active()) else {
            self.notice = "La cuenta ya no esta disponible.".into();
            return;
        };
        if provider != "codex" || account.access != Access::Subscription {
            self.dialog = Some(AccountsDialog::ConnectGuide {
                alias: alias.into(),
                provider: provider.into(),
                profile: account.profile.clone(),
            });
            return;
        }
        let profile = match account.profile.as_deref().map(check_profile).transpose() {
            Ok(profile) => profile,
            Err(_) => {
                self.notice = "El perfil de Codex no esta disponible.".into();
                return;
            }
        };
        let command = poimen_daemon::current_uid()
            .ok()
            .and_then(|uid| poimen_config::load(&self.config_root, None, uid).ok())
            .and_then(|r| {
                r.config
                    .vendors
                    .get("codex")
                    .filter(|v| !v.disabled)
                    .map(|v| v.command.clone())
            });
        let Some(command) = command else {
            self.notice = "Codex no esta habilitado en la configuracion del usuario.".into();
            return;
        };
        match CodexLogin::start(&command, profile.as_deref()) {
            Ok(login) => {
                self.login = Some(login);
                self.dialog = Some(AccountsDialog::DeviceLogin {
                    alias: alias.into(),
                });
            }
            Err(_) => {
                self.notice =
                    "No se pudo iniciar Codex app-server. Comprueba la instalacion de Codex.".into()
            }
        }
    }

    fn trigger_verify_account(&mut self, alias: &str) -> AccountsEffect {
        self.loading_quota = true;
        self.notice = format!("Verificando cuenta {alias}...");
        AccountsEffect::RefreshQuota {
            account: Some(alias.to_owned()),
            refresh: true,
        }
    }

    fn commit_add_account(&mut self, draft: &AddAccountDraft) -> Result<String, String> {
        let provider = draft.provider.trim().to_ascii_lowercase();
        let alias = draft.alias.trim().to_owned();
        poimen_config::validate_slug(&provider)?;
        poimen_config::validate_slug(&alias)?;
        let profile = if draft.profile.trim().is_empty() {
            None
        } else {
            Some(check_profile(Path::new(draft.profile.trim())).map_err(|e| e.to_string())?)
        };
        let path = accounts_file(&self.config_root);
        let mut all = load_accounts(&path).map_err(|e| e.to_string())?;
        let id = format!(
            "acct-{}-{}-{}",
            provider,
            alias,
            now_ms().unsigned_abs() % 1_000_000
        );
        let first_for_provider = !all.iter().any(|a| a.active() && a.provider == provider);
        all.push(Account {
            id: id.clone(),
            provider: provider.clone(),
            alias: alias.clone(),
            access: draft.access,
            profile,
            default: false,
            unlinked_ms: None,
            workspaces: Vec::new(),
            authorized_peers: Vec::new(),
        });
        if draft.make_default || first_for_provider {
            set_default(&mut all, &id).map_err(|e| e.to_string())?;
        }
        save_accounts(&path, &all).map_err(|e| e.to_string())?;
        self.reload_accounts();
        if let Some(pos) = self.accounts.iter().position(|a| a.id == id) {
            self.selected = pos;
        }
        Ok(format!(
            "Cuenta {alias} ({provider}) anadida. Procesos abiertos sin cambios."
        ))
    }

    fn commit_choose(
        &mut self,
        account_id: &str,
        alias: &str,
        provider: &str,
        workspace: Option<&str>,
    ) -> Result<String, String> {
        let path = accounts_file(&self.config_root);
        let mut all = load_accounts(&path).map_err(|e| e.to_string())?;
        if let Some(ws) = workspace {
            prefer_in(&mut all, account_id, ws).map_err(|e| e.to_string())?;
            save_accounts(&path, &all).map_err(|e| e.to_string())?;
            self.reload_accounts();
            Ok(format!(
                "Cuenta {alias} ({provider}) elegida para nuevos lanzamientos en {ws}. Procesos abiertos intactos."
            ))
        } else {
            set_default(&mut all, account_id).map_err(|e| e.to_string())?;
            save_accounts(&path, &all).map_err(|e| e.to_string())?;
            self.reload_accounts();
            Ok(format!(
                "Cuenta {alias} ({provider}) fijada como predeterminada para nuevos lanzamientos. Procesos abiertos intactos."
            ))
        }
    }

    fn commit_rename(
        &mut self,
        account_id: &str,
        old_alias: &str,
        new_alias: &str,
    ) -> Result<String, String> {
        poimen_config::validate_slug(new_alias)?;
        let path = accounts_file(&self.config_root);
        let mut all = load_accounts(&path).map_err(|e| e.to_string())?;
        let acct = all
            .iter_mut()
            .find(|a| a.id == account_id && a.active())
            .ok_or_else(|| "cuenta no encontrada".to_string())?;
        acct.alias = new_alias.to_owned();
        save_accounts(&path, &all).map_err(|e| e.to_string())?;
        self.reload_accounts();
        Ok(format!(
            "Renombrada {old_alias} -> {new_alias} (ID e historial conservados; procesos abiertos intactos)."
        ))
    }

    fn commit_default(
        &mut self,
        account_id: &str,
        alias: &str,
        provider: &str,
    ) -> Result<String, String> {
        let path = accounts_file(&self.config_root);
        let mut all = load_accounts(&path).map_err(|e| e.to_string())?;
        set_default(&mut all, account_id).map_err(|e| e.to_string())?;
        save_accounts(&path, &all).map_err(|e| e.to_string())?;
        self.reload_accounts();
        Ok(format!(
            "{alias} es ahora la predeterminada de {provider} para nuevos agentes. Procesos abiertos intactos."
        ))
    }

    fn commit_unlink(
        &mut self,
        account_id: &str,
        alias: &str,
        provider: &str,
    ) -> Result<String, String> {
        let path = accounts_file(&self.config_root);
        let mut all = load_accounts(&path).map_err(|e| e.to_string())?;
        let acct = all
            .iter_mut()
            .find(|a| a.id == account_id && a.active())
            .ok_or_else(|| "cuenta no encontrada".to_string())?;
        acct.unlinked_ms = Some(now_ms().unsigned_abs());
        acct.default = false;
        acct.workspaces.clear();
        save_accounts(&path, &all).map_err(|e| e.to_string())?;
        self.reports.remove(account_id);
        self.reload_accounts();
        Ok(format!(
            "Cuenta {alias} ({provider}) desvinculada. Historial y procesos abiertos conservados."
        ))
    }

    pub(crate) fn poll_login(&mut self) -> bool {
        self.login.as_mut().is_some_and(CodexLogin::poll)
    }

    pub fn render(&mut self, frame: &mut Frame<'_>, area: Rect, ascii: bool) {
        self.hit_regions.clear();
        frame.render_widget(Clear, area);

        let bold = Style::default().add_modifier(Modifier::BOLD);
        let accent = if ascii { bold } else { bold.fg(Color::Cyan) };
        let total = self.accounts.len();
        let pos = if total == 0 { 0 } else { self.selected + 1 };
        let title = match self.screen {
            AccountsScreen::List => format!(" Cuentas y uso ({pos}/{total}) "),
            AccountsScreen::Detail => format!(" Cuentas y uso - Detalles ({pos}/{total}) "),
            AccountsScreen::History => format!(" Cuentas y uso - Historial ({pos}/{total}) "),
        };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .border_style(accent)
            .title(format!("{title} t threads  x transfer "));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width < 20 || inner.height < 8 {
            return;
        }

        // Sticky top action bar + optional limit/offline banner + main body + sticky footer.
        let banner = self.active_limit_notice().or_else(|| {
            self.offline_error
                .as_ref()
                .map(|e| format!("Sin conexion: {e}"))
        });
        let has_banner = banner.is_some();
        let mut constraints = vec![Constraint::Length(1)];
        if has_banner {
            constraints.push(Constraint::Length(1));
        }
        constraints.push(Constraint::Min(4));
        constraints.push(Constraint::Length(if self.notice.is_empty() {
            1
        } else {
            2
        }));
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(inner);

        let mut ci = 0;
        self.render_header_bar(frame, chunks[ci], ascii);
        ci += 1;
        if let Some(msg) = banner {
            let bstyle = if ascii {
                bold.add_modifier(Modifier::REVERSED)
            } else {
                bold.fg(Color::Yellow)
            };
            frame.render_widget(
                Paragraph::new(truncate_str(&msg, inner.width as usize)).style(bstyle),
                chunks[ci],
            );
            ci += 1;
        }
        let body = chunks[ci];
        let footer = chunks[ci + 1];

        let wide = body.width >= 110;
        match self.screen {
            AccountsScreen::List if wide => {
                let panes = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
                    .split(body);
                self.render_list(frame, panes[0], ascii);
                self.render_detail_or_history(frame, panes[1], ascii, false);
            }
            AccountsScreen::List => {
                self.render_list(frame, body, ascii);
            }
            AccountsScreen::Detail => {
                self.render_detail_or_history(frame, body, ascii, false);
            }
            AccountsScreen::History => {
                self.render_detail_or_history(frame, body, ascii, true);
            }
        }

        self.render_footer(frame, footer, ascii);

        if let Some(dialog) = self.dialog.clone() {
            self.render_dialog(frame, area, &dialog, ascii);
        }
    }

    fn render_header_bar(&mut self, frame: &mut Frame<'_>, area: Rect, ascii: bool) {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let accent = if ascii { bold } else { bold.fg(Color::Cyan) };
        let total = self.accounts.len();
        let pos = if total == 0 { 0 } else { self.selected + 1 };
        let left_text = if self.loading_quota {
            format!("Cuentas y uso  {pos}/{total}  [Cargando...]")
        } else {
            format!("Cuentas y uso  {pos}/{total}")
        };
        frame.render_widget(
            Paragraph::new(truncate_str(&left_text, area.width as usize)).style(bold),
            area,
        );

        // Right-aligned clickable action buttons.
        let buttons: [(&str, HitTarget); 3] = [
            ("[a Agregar]", HitTarget::Add),
            ("[r Actualizar]", HitTarget::Refresh),
            ("[Esc Volver]", HitTarget::Close),
        ];
        let mut right_x = area.right();
        for (label, target) in buttons.into_iter().rev() {
            let w = label.len() as u16;
            if right_x <= area.x + 16 || right_x < area.x + w {
                break;
            }
            right_x = right_x.saturating_sub(w + 1);
            let r = Rect::new(right_x, area.y, w, 1);
            frame.render_widget(Paragraph::new(label).style(accent), r);
            self.hit_regions.push((r, target));
        }
    }

    fn render_list(&mut self, frame: &mut Frame<'_>, area: Rect, ascii: bool) {
        if area.height < 2 {
            return;
        }
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = if ascii {
            Style::default()
        } else {
            Style::default().fg(Color::DarkGray)
        };
        let highlight = if ascii {
            bold.add_modifier(Modifier::REVERSED)
        } else {
            bold.fg(Color::Black).bg(Color::Cyan)
        };

        // Sticky column header (row 0 of body, always visible when scrolling!).
        let col_header = Rect::new(area.x, area.y, area.width, 1);
        let header_str = format!(
            "{:<18} {:<9} {:>6} {:>6} {:<13} {:<12}",
            "Cuenta", "Ventana", "Usado", "Disp.", "Reinicio", "Actualizado"
        );
        frame.render_widget(
            Paragraph::new(truncate_str(&header_str, area.width as usize)).style(bold),
            col_header,
        );

        let list_area = Rect::new(area.x, area.y + 1, area.width, area.height - 1);
        if self.accounts.is_empty() {
            let msg = if self.loading_quota {
                "Cargando cuentas y cuotas..."
            } else {
                "Sin cuentas registradas. Pulsa 'a' para agregar una cuenta."
            };
            frame.render_widget(Paragraph::new(msg).style(dim), list_area);
            return;
        }

        let now = self.current_now_ms();
        let rows = self.build_account_rows(now, area.width as usize, ascii);
        let visible_h = list_area.height as usize;

        // Keep selected account's first (and last) row inside the viewport.
        let sel_first = rows
            .iter()
            .position(|r| r.account_idx == Some(self.selected))
            .unwrap_or(0);
        let sel_last = rows
            .iter()
            .rposition(|r| r.account_idx == Some(self.selected))
            .unwrap_or(sel_first);

        if sel_first < self.list_scroll {
            // Also keep provider header directly above sel_first visible when possible.
            self.list_scroll = sel_first.saturating_sub(1);
        } else if sel_last >= self.list_scroll.saturating_add(visible_h) {
            self.list_scroll = sel_last.saturating_add(1).saturating_sub(visible_h);
        }
        let max_scroll = rows.len().saturating_sub(visible_h);
        self.list_scroll = self.list_scroll.min(max_scroll);

        for (offset, row) in rows
            .iter()
            .skip(self.list_scroll)
            .take(visible_h)
            .enumerate()
        {
            let rect = Rect::new(list_area.x, list_area.y + offset as u16, list_area.width, 1);
            let line = Line::from(row.spans.clone());
            let style = if row.is_selected {
                highlight
            } else {
                Style::default()
            };
            frame.render_widget(Paragraph::new(line).style(style), rect);
            if let Some(idx) = row.account_idx {
                self.hit_regions.push((rect, HitTarget::AccountRow(idx)));
            }
        }
    }

    fn build_account_rows(&self, now: i64, width: usize, ascii: bool) -> Vec<RenderedLine> {
        let mut out = Vec::new();
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let prod_style = if ascii { bold } else { bold.fg(Color::Green) };
        let mut last_provider: Option<&str> = None;

        for (idx, acct) in self.accounts.iter().enumerate() {
            if last_provider != Some(acct.provider.as_str()) {
                last_provider = Some(acct.provider.as_str());
                out.push(RenderedLine {
                    account_idx: None,
                    spans: vec![Span::styled(
                        provider_display_name(&acct.provider),
                        prod_style,
                    )],
                    is_selected: false,
                });
            }

            let is_sel = idx == self.selected;
            let cursor = if is_sel { ">" } else { " " };
            let default_mark = if acct.default { "*" } else { " " };
            let use_tag = if self.is_in_use(acct) { " [USO]" } else { "" };
            let name_col = truncate_str(
                &format!("{cursor} {}{default_mark}{use_tag}", acct.alias),
                18,
            );
            let rep = self.reports.get(&acct.id);

            match rep {
                None => {
                    let msg = if self.loading_quota {
                        "Cargando..."
                    } else if acct.access == Access::Cloud {
                        "Facturacion cloud"
                    } else if acct.access == Access::ApiKey {
                        "No aplica (API key)"
                    } else {
                        "sin datos de cuota  [Conectar]"
                    };
                    let text = format!("{name_col:<18} {msg}");
                    out.push(RenderedLine {
                        account_idx: Some(idx),
                        spans: vec![Span::raw(truncate_str(&text, width))],
                        is_selected: is_sel,
                    });
                }
                Some(r) if r.limits.is_empty() => {
                    let status_text = explain_empty_report(acct, r, now);
                    let text = format!("{name_col:<18} {status_text}");
                    out.push(RenderedLine {
                        account_idx: Some(idx),
                        spans: vec![Span::raw(truncate_str(&text, width))],
                        is_selected: is_sel,
                    });
                }
                Some(r) => {
                    let age_str = format_age(r.observed_at_ms, r.age_secs, now);
                    let status_suffix = match r.status {
                        QuotaStatus::Exhausted => " [AGOTADA]",
                        QuotaStatus::Partial => " [PARCIAL]",
                        QuotaStatus::Stale => " [CACHE]",
                        _ => "",
                    };
                    for (lidx, lim) in r.limits.iter().enumerate() {
                        let left = if lidx == 0 {
                            name_col.clone()
                        } else {
                            String::new()
                        };
                        let win = truncate_str(&window_short_label(lim), 9);
                        let (used_s, avail_s) = format_pct_pair(lim);
                        let reset_s = format_reset(lim.window.resets_at_ms, now);
                        let updated = if lidx == 0 {
                            format!("{age_str}{status_suffix}")
                        } else {
                            format_age(Some(lim.observed_at_ms), Some(lim.age_secs), now)
                        };
                        let text = format!(
                            "{left:<18} {win:<9} {used_s:>6} {avail_s:>6} {reset_s:<13} {updated}"
                        );
                        out.push(RenderedLine {
                            account_idx: Some(idx),
                            spans: vec![Span::raw(truncate_str(&text, width))],
                            is_selected: is_sel,
                        });
                    }
                }
            }
        }
        out
    }

    fn render_detail_or_history(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        ascii: bool,
        history_focus: bool,
    ) {
        let Some(acct) = self.selected_account().cloned() else {
            frame.render_widget(
                Paragraph::new("Selecciona una cuenta para ver detalles."),
                area,
            );
            return;
        };

        let bold = Style::default().add_modifier(Modifier::BOLD);
        let accent = if ascii { bold } else { bold.fg(Color::Cyan) };
        let inner = if area.width >= 40 {
            let b = Block::default()
                .borders(Borders::ALL)
                .border_set(box_border(ascii))
                .title(format!(
                    " {} ({}) ",
                    acct.alias,
                    provider_display_name(&acct.provider)
                ));
            let i = b.inner(area);
            frame.render_widget(b, area);
            i
        } else {
            area
        };
        if inner.height < 3 {
            return;
        }

        // Period selector bar at top of detail/history panel.
        let tab_bar = Rect::new(inner.x, inner.y, inner.width, 1);
        let mut x = tab_bar.x;
        let prefix = if history_focus {
            "Periodo: "
        } else {
            "Vista: "
        };
        frame.render_widget(
            Paragraph::new(prefix).style(bold),
            Rect::new(x, tab_bar.y, prefix.len() as u16, 1),
        );
        x = x.saturating_add(prefix.len() as u16);
        for (i, tab) in HistoryPeriodTab::ALL.iter().enumerate() {
            let active = *tab == self.period;
            let label = if active {
                format!("[{}:{}*]", i + 1, tab.label())
            } else {
                format!("[{}:{}]", i + 1, tab.label())
            };
            let w = label.len() as u16;
            if x.saturating_add(w) > tab_bar.right() {
                break;
            }
            let r = Rect::new(x, tab_bar.y, w, 1);
            let st = if active {
                if ascii {
                    bold.add_modifier(Modifier::REVERSED)
                } else {
                    bold.fg(Color::Black).bg(Color::Cyan)
                }
            } else {
                accent
            };
            frame.render_widget(Paragraph::new(label).style(st), r);
            self.hit_regions.push((r, HitTarget::PeriodTab(*tab)));
            x = x.saturating_add(w + 1);
        }

        let content_area = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 1);
        let now = self.current_now_ms();
        let mut lines: Vec<Line<'static>> = Vec::new();

        // Account metadata (default vs in-use clearly distinguished without color).
        let role_flags = format!(
            "Estado: {} | {} | Acceso: {}",
            if acct.default {
                "* Predeterminada"
            } else {
                "No predeterminada"
            },
            if self.is_in_use(&acct) {
                "[EN USO]"
            } else {
                "Sin sesion activa"
            },
            access_label(acct.access)
        );
        lines.push(Line::from(role_flags).style(bold));
        if let Some(p) = &acct.profile {
            lines.push(Line::from(format!("Perfil: {}", p.display())));
        }
        lines.push(Line::from(""));

        // 1. Provider plan quota (strictly separate from local Poimen activity, credits & API spend).
        lines.push(Line::from("== Cuota del proveedor (plan) ==").style(accent));
        match self.reports.get(&acct.id) {
            None if self.loading_quota => {
                lines.push(Line::from("Cargando cuota del proveedor..."));
            }
            None => {
                lines.push(Line::from(
                    "Sin lectura de cuota todavia. Pulsa 'r' para verificar o 'm' -> Conectar.",
                ));
            }
            Some(rep) => {
                lines.push(Line::from(format!(
                    "Estado: {} | Actualizado: {}",
                    status_label(rep.status),
                    format_age(rep.observed_at_ms, rep.age_secs, now)
                )));
                if let Some(reason) = &rep.stale_reason {
                    lines.push(Line::from(format!("Detalle: {reason}")));
                }
                if let Some(retry) = rep.retry_after_secs {
                    lines.push(Line::from(format!(
                        "Reintento sugerido por proveedor en {retry} s."
                    )));
                }
                if rep.limits.is_empty() {
                    lines.push(Line::from(explain_empty_report(&acct, rep, now)));
                } else {
                    for lim in &rep.limits {
                        let (used_s, avail_s) = format_pct_pair(lim);
                        let reset_s = format_reset(lim.window.resets_at_ms, now);
                        let group = lim
                            .model_group
                            .as_deref()
                            .map(|g| format!(" grupo={g}"))
                            .unwrap_or_default();
                        let models = if lim.models.is_empty() {
                            String::new()
                        } else {
                            format!(" modelos=[{}]", lim.models.join(", "))
                        };
                        let exh = if lim.exhausted {
                            " [AGOTADA - sin cambio automatico de proveedor]"
                        } else {
                            ""
                        };
                        lines.push(Line::from(format!(
                            "  - {} | usado {used_s} | disp {avail_s} | reinicio {reset_s} | fuente={}{group}{models}{exh}",
                            window_short_label(lim),
                            lim.source
                        )));
                    }
                }

                // 2. Prepaid credits (separate from percentages!)
                lines.push(Line::from(""));
                lines.push(Line::from("== Creditos prepago ==").style(accent));
                if rep.credits.is_empty() {
                    lines.push(Line::from("  No aplica / sin creditos reportados."));
                } else {
                    for c in &rep.credits {
                        let rem = c
                            .remaining
                            .map(|v| format!("{v:.2}"))
                            .unwrap_or_else(|| "sin datos".into());
                        let tot = c.total.map(|v| format!(" / {v:.2}")).unwrap_or_default();
                        lines.push(Line::from(format!(
                            "  - {} ({}): {rem}{tot} {} (fuente={})",
                            c.id,
                            format_reset(c.resets_at_ms, now),
                            c.unit,
                            c.source
                        )));
                    }
                }

                // 3. API / monetary spend (strictly separate from plan %)
                lines.push(Line::from(""));
                lines.push(Line::from("== Gasto por API / extra ==").style(accent));
                if rep.spend.is_empty() {
                    lines.push(Line::from("  Sin gasto monetario reportado."));
                } else {
                    for s in &rep.spend {
                        let spent = s
                            .spent
                            .map(|v| format!("{v:.2}"))
                            .unwrap_or_else(|| "sin datos".into());
                        let lim = s
                            .limit
                            .map(|v| format!(" / limite {v:.2}"))
                            .unwrap_or_default();
                        lines.push(Line::from(format!(
                            "  - {} ({}): {spent}{lim} {} (fuente={})",
                            s.id, s.period, s.currency, s.source
                        )));
                    }
                }
            }
        }

        // 4. Historical usage & local Poimen activity by selected period.
        lines.push(Line::from(""));
        lines.push(
            Line::from(format!(
                "== Historial ({}) - Cuota proveedor vs actividad local ==",
                self.period.label()
            ))
            .style(accent),
        );
        if self.loading_history {
            lines.push(Line::from("Cargando historial del periodo..."));
        } else if let Some(stored) = self.histories.get(&(acct.id.clone(), self.period)) {
            let hist = &stored.account;
            lines.push(Line::from(format!(
                "Rango: {} ({}) | Cobertura: {}/{} con cuota, {}/{} local, {} sin datos",
                stored.range_kind,
                stored.timezone_label,
                hist.coverage.buckets_with_quota_samples,
                hist.coverage.total_buckets,
                hist.coverage.buckets_with_local_activity,
                hist.coverage.total_buckets,
                hist.coverage.missing_buckets
            )));
            if !hist.coverage.resets_detected_ms.is_empty() {
                lines.push(Line::from(format!(
                    "Reinicios detectados en el periodo: {}",
                    hist.coverage.resets_detected_ms.len()
                )));
            }
            if !hist.coverage.plan_changes_detected_ms.is_empty() {
                lines.push(Line::from(format!(
                    "Cambios de plan detectados: {}",
                    hist.coverage.plan_changes_detected_ms.len()
                )));
            }
            for note in &hist.coverage.notes {
                lines.push(Line::from(format!("Nota: {note}")));
            }
            for b in &hist.buckets {
                if b.missing_data {
                    lines.push(Line::from(format!(
                        "  {} | sin datos (hueco preservado)",
                        b.label
                    )));
                    continue;
                }
                lines.push(Line::from(format!("  {}", b.label)).style(bold));
                for q in &b.quota_closing {
                    let used = q
                        .used_pct
                        .map(|p| format!("{p:.0}%"))
                        .unwrap_or_else(|| "sin datos".into());
                    let rem = q
                        .remaining_pct
                        .map(|p| format!("{p:.0}%"))
                        .unwrap_or_else(|| "sin datos".into());
                    let delta = q
                        .interval_consumed_pct
                        .map(|d| format!(" | intervalo={d:.1}%"))
                        .unwrap_or_default();
                    let flags = format!(
                        "{}{}",
                        if q.reset_in_bucket { " [REINICIO]" } else { "" },
                        if q.plan_changed_in_bucket {
                            " [CAMBIO PLAN]"
                        } else {
                            ""
                        }
                    );
                    lines.push(Line::from(format!(
                        "    [cuota proveedor:{}] {} usado={used} disp={rem}{delta}{flags}",
                        q.source,
                        q.window_label.as_deref().unwrap_or(&q.limit_id)
                    )));
                }
                for loc in &b.local_activity {
                    let model = loc.model.as_deref().unwrap_or("sin modelo");
                    let toks = loc
                        .total_tokens
                        .map(|t| format!("{t} tok"))
                        .unwrap_or_else(|| "tok sin datos".into());
                    let cost = match (&loc.cost, &loc.currency) {
                        (Some(c), Some(cur)) => {
                            format!(" | {c} {cur} ({})", loc.session_cost_basis)
                        }
                        _ => String::new(),
                    };
                    lines.push(Line::from(format!(
                        "    [actividad local:{}] {} | {} turnos | {toks}{cost}",
                        loc.origin, model, loc.turns
                    )));
                }
            }
        } else {
            lines.push(Line::from(
                "Sin historial cargado para este periodo. Pulsa 1-4 o 'r' para consultar.",
            ));
        }

        let max_scroll = lines.len().saturating_sub(content_area.height as usize);
        self.detail_scroll = self.detail_scroll.min(max_scroll);
        frame.render_widget(
            Paragraph::new(lines)
                .scroll((self.detail_scroll as u16, 0))
                .wrap(Wrap { trim: false }),
            content_area,
        );
    }

    fn render_footer(&mut self, frame: &mut Frame<'_>, area: Rect, ascii: bool) {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let accent = if ascii { bold } else { bold.fg(Color::Cyan) };
        let mut row_y = area.y;
        if !self.notice.is_empty() && area.height >= 2 {
            frame.render_widget(
                Paragraph::new(truncate_str(&self.notice, area.width as usize)).style(bold),
                Rect::new(area.x, row_y, area.width, 1),
            );
            row_y += 1;
        }
        let bar = Rect::new(area.x, row_y, area.width, 1);
        let legend = "* Predet.  [USO] Activa ";
        frame.render_widget(
            Paragraph::new(truncate_str(legend, area.width as usize)),
            bar,
        );
        let buttons: [(&str, HitTarget); 4] = [
            ("[e Elegir]", HitTarget::Choose),
            ("[d Detalles]", HitTarget::Details),
            ("[h Historial]", HitTarget::History),
            ("[m Gestionar]", HitTarget::Manage),
        ];
        let mut rx = bar.right();
        for (label, target) in buttons.into_iter().rev() {
            let w = label.len() as u16;
            if rx <= bar.x + 12 || rx < bar.x + w {
                break;
            }
            rx = rx.saturating_sub(w + 1);
            let r = Rect::new(rx, bar.y, w, 1);
            frame.render_widget(Paragraph::new(label).style(accent), r);
            self.hit_regions.push((r, target));
        }
    }

    fn render_dialog(
        &self,
        frame: &mut Frame<'_>,
        area: Rect,
        dialog: &AccountsDialog,
        ascii: bool,
    ) {
        let w = area.width.min(68).max(32.min(area.width));
        let h = area.height.min(16).max(8.min(area.height));
        let rect = Rect::new(
            area.x + area.width.saturating_sub(w) / 2,
            area.y + area.height.saturating_sub(h) / 2,
            w,
            h,
        );
        frame.render_widget(Clear, rect);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let accent = if ascii { bold } else { bold.fg(Color::Cyan) };
        let (title, lines): (&str, Vec<Line<'static>>) = match dialog {
            AccountsDialog::Add(d) if d.confirming => (
                " Confirmar nueva cuenta ",
                vec![
                    Line::from(format!("Proveedor: {}", d.provider)),
                    Line::from(format!("Alias:     {}", d.alias.trim())),
                    Line::from(format!("Acceso:    {}", access_label(d.access))),
                    Line::from(format!(
                        "Perfil:    {}",
                        if d.profile.trim().is_empty() {
                            "(perfil habitual del proveedor)"
                        } else {
                            d.profile.trim()
                        }
                    )),
                    Line::from(""),
                    Line::from("Alcance: solo afecta a nuevos agentes e hilos."),
                    Line::from("Los procesos ya abiertos conservan su cuenta actual."),
                    Line::from(""),
                    Line::from("[y/Enter Confirmar]   [n/Esc Volver]").style(accent),
                ],
            ),
            AccountsDialog::Add(d) => {
                let mark = |i: usize| if d.field == i { "> " } else { "  " };
                let mut ls = vec![
                    Line::from(format!("{}Proveedor (<-/->): {}", mark(0), d.provider)),
                    Line::from(format!("{}Alias:             {}", mark(1), d.alias)),
                    Line::from(format!(
                        "{}Acceso (Space):    {}",
                        mark(2),
                        access_label(d.access)
                    )),
                    Line::from(format!("{}Perfil (opcional): {}", mark(3), d.profile)),
                    Line::from(format!(
                        "{}Predeterminada:    {}",
                        mark(4),
                        if d.make_default { "si" } else { "no" }
                    )),
                    Line::from(""),
                    Line::from("Tab/Flechas mover | Enter revisar alcance | Esc cancelar")
                        .style(accent),
                ];
                if let Some(e) = &d.error {
                    ls.push(Line::from(format!("Error: {e}")).style(bold));
                }
                (" Agregar cuenta ", ls)
            }
            AccountsDialog::ConfirmChoose {
                alias,
                provider,
                workspace,
                ..
            } => {
                let scope = workspace
                    .as_deref()
                    .map(|ws| format!("nuevos agentes e hilos en workspace {ws}"))
                    .unwrap_or_else(|| {
                        format!("nuevos lanzamientos predeterminados de {provider}")
                    });
                (
                    " Elegir cuenta ",
                    vec![
                        Line::from(format!("Cuenta: {alias} ({provider})")),
                        Line::from(format!("Alcance: {scope}.")),
                        Line::from("Los procesos ya abiertos conservan su cuenta actual."),
                        Line::from(""),
                        Line::from("[y/Enter Confirmar]   [n/Esc Cancelar]").style(accent),
                    ],
                )
            }
            AccountsDialog::ManageMenu {
                alias,
                provider,
                selected,
                ..
            } => {
                let items = [
                    "[v] Verificar cuota e identidad ahora",
                    "[l] Conectar / iniciar sesion en el perfil",
                    "[n] Renombrar alias (conserva ID e historial)",
                    "[p] Fijar como predeterminada del proveedor",
                    "[u] Desvincular cuenta (conserva historial y sesiones)",
                ];
                let mut ls = vec![
                    Line::from(format!("Cuenta: {alias} ({provider})")).style(bold),
                    Line::from(""),
                ];
                for (i, item) in items.iter().enumerate() {
                    let m = if i == *selected { "> " } else { "  " };
                    let st = if i == *selected {
                        accent
                    } else {
                        Style::default()
                    };
                    ls.push(Line::from(format!("{m}{item}")).style(st));
                }
                ls.push(Line::from(""));
                ls.push(Line::from("Enter elegir | Esc volver"));
                (" Gestionar cuenta ", ls)
            }
            AccountsDialog::Rename {
                old_alias,
                new_alias,
                confirming,
                error,
                ..
            } => {
                if *confirming {
                    (
                        " Confirmar cambio de alias ",
                        vec![
                            Line::from(format!("Alias: {old_alias} -> {}", new_alias.trim())),
                            Line::from("El ID interno y el historial se conservan intactos."),
                            Line::from("Los procesos ya abiertos no se ven afectados."),
                            Line::from(""),
                            Line::from("[y/Enter Confirmar]   [n/Esc Volver]").style(accent),
                        ],
                    )
                } else {
                    let mut ls = vec![
                        Line::from(format!("Alias actual: {old_alias}")),
                        Line::from(format!("Nuevo alias:  {new_alias}_")),
                        Line::from(""),
                        Line::from("Enter revisar | Esc cancelar").style(accent),
                    ];
                    if let Some(e) = error {
                        ls.push(Line::from(format!("Error: {e}")).style(bold));
                    }
                    (" Renombrar cuenta ", ls)
                }
            }
            AccountsDialog::ConfirmDefault {
                alias, provider, ..
            } => (
                " Confirmar predeterminada ",
                vec![
                    Line::from(format!("Fijar {alias} como predeterminada de {provider}.")),
                    Line::from("Alcance: solo nuevos agentes e hilos sin perfil explicito."),
                    Line::from("Los procesos ya abiertos conservan su cuenta actual."),
                    Line::from(""),
                    Line::from("[y/Enter Confirmar]   [n/Esc Cancelar]").style(accent),
                ],
            ),
            AccountsDialog::ConfirmUnlink {
                alias, provider, ..
            } => (
                " Confirmar desvinculacion ",
                vec![
                    Line::from(format!("Desvincular cuenta {alias} ({provider}).")),
                    Line::from("Alcance: dejara de ofrecerse en nuevos lanzamientos."),
                    Line::from("El historial y los procesos ya abiertos se conservan."),
                    Line::from("Poimen nunca borra tus credenciales ni el perfil del proveedor."),
                    Line::from(""),
                    Line::from("[y/Enter Desvincular]   [n/Esc Cancelar]").style(accent),
                ],
            ),
            AccountsDialog::DeviceLogin { alias } => {
                let mut lines = vec![Line::from(format!("Conectar {alias} a Codex")).style(bold)];
                match self.login.as_ref().map(CodexLogin::state) {
                    Some(LoginState::Connecting) => {
                        lines.push(Line::from("Esperando el servidor local de Codex..."))
                    }
                    Some(LoginState::Waiting {
                        verification_url,
                        code,
                    }) => {
                        lines.push(Line::from("Abre esta direccion e introduce el codigo:"));
                        lines.push(Line::from(verification_url.clone()));
                        lines.push(Line::from(code.clone()).style(accent));
                    }
                    Some(LoginState::Complete) => {
                        lines.push(Line::from("Cuenta conectada. Enter para verificar."))
                    }
                    Some(LoginState::Failed(reason)) => lines.push(Line::from(*reason)),
                    None => lines.push(Line::from("La sesion ya no esta disponible.")),
                }
                lines.push(Line::from("[Esc Cerrar]").style(accent));
                (" Conectar cuenta ", lines)
            }
            AccountsDialog::ConnectGuide {
                alias,
                provider,
                profile,
            } => {
                let mut ls = vec![
                    Line::from(format!("Conectar cuenta {alias} ({provider}):")).style(bold),
                    Line::from(""),
                    Line::from(format!("  poimen account login {alias}")),
                    Line::from(""),
                    Line::from("Poimen abre el inicio de sesion oficial del proveedor"),
                    Line::from("sin leer ni almacenar tus tokens."),
                ];
                if let Some(p) = profile {
                    ls.push(Line::from(format!("Perfil aislado: {}", p.display())));
                }
                ls.push(Line::from(""));
                ls.push(Line::from("[v Verificar ahora]   [Enter/Esc Cerrar]").style(accent));
                (" Conectar cuenta ", ls)
            }
        };

        let block = Block::default()
            .borders(Borders::ALL)
            .border_set(box_border(ascii))
            .border_style(accent)
            .title(title);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
    }
}

fn sort_accounts(mut accounts: Vec<Account>) -> Vec<Account> {
    accounts.sort_by(|a, b| {
        provider_sort_key(&a.provider)
            .cmp(&provider_sort_key(&b.provider))
            .then_with(|| a.provider.cmp(&b.provider))
            .then_with(|| b.default.cmp(&a.default))
            .then_with(|| a.alias.cmp(&b.alias))
    });
    accounts
}

fn provider_sort_key(provider: &str) -> u8 {
    match provider {
        "claude" => 0,
        "codex" => 1,
        "antigravity" => 2,
        "gemini" => 3,
        _ => 10,
    }
}

fn provider_display_name(provider: &str) -> String {
    match provider {
        "claude" => "Claude".into(),
        "codex" => "Codex".into(),
        "antigravity" => "Antigravity".into(),
        "gemini" => "Gemini".into(),
        other => other.to_owned(),
    }
}

fn access_label(a: Access) -> &'static str {
    match a {
        Access::Subscription => "Suscripcion",
        Access::ApiKey => "API key",
        Access::Cloud => "Cloud",
        Access::Unknown => "Desconocido",
    }
}

fn status_label(s: QuotaStatus) -> &'static str {
    match s {
        QuotaStatus::Ok => "OK",
        QuotaStatus::Partial => "Datos parciales",
        QuotaStatus::Exhausted => "Cuota agotada",
        QuotaStatus::NoData => "Sin datos de cuota",
        QuotaStatus::Stale => "Desactualizado (cache)",
        QuotaStatus::Unavailable => "No disponible",
        QuotaStatus::Unsupported => "No aplica / sin soporte",
    }
}

fn explain_empty_report(acct: &Account, rep: &AccountQuotaReport, now: i64) -> String {
    let reason = rep.stale_reason.as_deref().unwrap_or("");
    let lower = reason.to_ascii_lowercase();
    if acct.access == Access::Cloud {
        return "Facturacion cloud".into();
    }
    if acct.access == Access::ApiKey {
        if let Some(sp) = rep.spend.first()
            && let Some(amount) = sp.spent
        {
            return format!("No aplica (API) | gasto {amount:.2} {}", sp.currency);
        }
        return "No aplica (API key)".into();
    }
    match rep.status {
        QuotaStatus::Unsupported => "No aplica / sin soporte".into(),
        QuotaStatus::NoData => {
            if lower.contains("statusline") || lower.contains("first response") {
                "sin datos (hasta 1a respuesta)".into()
            } else {
                "sin datos de cuota  [Conectar]".into()
            }
        }
        QuotaStatus::Unavailable => {
            if lower.contains("not logged")
                || lower.contains("expired")
                || lower.contains("login")
                || lower.contains("identity")
            {
                "Sesion vencida  [Conectar]".into()
            } else {
                format!(
                    "Sin conexion ({})",
                    truncate_str(
                        if reason.is_empty() {
                            "reintentar"
                        } else {
                            reason
                        },
                        24
                    )
                )
            }
        }
        QuotaStatus::Stale => format!(
            "Cache desactualizada ({})",
            format_age(rep.observed_at_ms, rep.age_secs, now)
        ),
        QuotaStatus::Exhausted => "AGOTADA (100% / 0%)".into(),
        QuotaStatus::Partial => "Datos parciales".into(),
        QuotaStatus::Ok => "sin ventanas de cuota".into(),
    }
}

fn window_short_label(lim: &QuotaLimit) -> String {
    if let Some(g) = &lim.model_group
        && !g.is_empty()
    {
        if let Some(lbl) = &lim.window.label
            && !lbl.is_empty()
            && lbl != g
        {
            return format!("{g} {lbl}");
        }
        return g.clone();
    }
    if let Some(lbl) = &lim.window.label
        && !lbl.is_empty()
    {
        return lbl.clone();
    }
    if let Some(secs) = lim.window.duration_secs {
        if secs % 86_400 == 0 {
            return format!("{} d", secs / 86_400);
        }
        if secs % 3_600 == 0 {
            return format!("{} h", secs / 3_600);
        }
        return format!("{} m", secs / 60);
    }
    lim.id.clone()
}

fn format_pct_pair(lim: &QuotaLimit) -> (String, String) {
    match &lim.measurement.state {
        MeasurementState::Known => {
            let u = lim
                .measurement
                .used_pct
                .map(|p| format!("{p:.0}%"))
                .unwrap_or_else(|| "?".into());
            let r = lim
                .measurement
                .remaining_pct
                .map(|p| format!("{p:.0}%"))
                .unwrap_or_else(|| "?".into());
            (u, r)
        }
        MeasurementState::Unknown => ("?".into(), "?".into()),
        MeasurementState::Invalid { .. } => ("err".into(), "err".into()),
    }
}

fn format_reset(resets_at_ms: Option<i64>, now: i64) -> String {
    let Some(at) = resets_at_ms else {
        return "sin datos".into();
    };
    let diff = at - now;
    if diff <= 0 {
        return "reiniciado".into();
    }
    let mins = (diff / 60_000).max(1);
    let days = mins / 1440;
    let hours = (mins % 1440) / 60;
    let rem_m = mins % 60;
    if days > 0 {
        if hours > 0 {
            format!("en {days} d {hours} h")
        } else {
            format!("en {days} d")
        }
    } else if hours > 0 {
        format!("en {hours} h {rem_m} m")
    } else {
        format!("en {rem_m} min")
    }
}

fn format_age(observed_at_ms: Option<i64>, age_secs: Option<u64>, now: i64) -> String {
    let secs = observed_at_ms
        .map(|obs| now.saturating_sub(obs).max(0) as u64 / 1000)
        .or(age_secs);
    let Some(s) = secs else {
        return "sin fecha".into();
    };
    if s < 60 {
        format!("hace {s} s")
    } else if s < 3600 {
        format!("hace {} min", s / 60)
    } else if s < 86_400 {
        format!("hace {} h", s / 3600)
    } else {
        format!("hace {} d", s / 86_400)
    }
}

fn truncate_str(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max {
        return s.to_owned();
    }
    if max <= 3 {
        return s.chars().take(max).collect();
    }
    let mut out: String = s.chars().take(max - 2).collect();
    out.push_str("..");
    out
}
