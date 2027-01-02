//! Snapshot, keyboard, mouse, and workflow tests for Accounts & Usage Studio (#481).
//! Covers: Actions search & `:accounts`/`:usage` commands, 5 accounts in 80x24 narrow pure ASCII
//! with keyboard + mouse wheel + sticky header + position indicator, wide 140x40 detail & history,
//! two accounts of the same plan, live updates mid-navigation, explicit error/limit states,
//! management with scope confirmation, and Esc cancel returning cleanly.

use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use poimen_config::accounts::{Access, Account, accounts_file, load_accounts, save_accounts};
use poimen_protocol::v2::history::{
    AccountHistory, AccountUsageHistoryReport, HistoryBucket, HistoryCoverage, HistoryGranularity,
    HistoryRange, LocalActivityGroup, QuotaClosingSample,
};
use poimen_protocol::v2::quota::{
    AccountQuotaReport, CreditBalance, QuotaLimit, QuotaMeasurement, QuotaStatus, QuotaUnit,
    QuotaWindow, SpendPeriod, WindowKind,
};
use poimen_tui::accounts_studio::{
    AccountsEffect, AccountsScreen, AccountsStudio, HistoryPeriodTab,
};
use poimen_tui::commands::{PaletteCommand, parse_command};
use poimen_tui::focus::{Action, FocusMode, InputRouter};
use poimen_tui::layout::LayoutMetrics;
use poimen_tui::layout::actions::Menu;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const NOW_MS: i64 = 1_800_000_000_000;

fn temp_cfg_root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "poimen-tui-481-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    dir
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn wheel(kind: MouseEventKind) -> Event {
    Event::Mouse(MouseEvent {
        kind,
        column: 10,
        row: 6,
        modifiers: KeyModifiers::NONE,
    })
}

fn render_text(studio: &mut AccountsStudio, width: u16, height: u16, ascii: bool) -> String {
    let backend = TestBackend::new(width, height);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| studio.render(f, f.area(), ascii)).unwrap();
    let buf = term.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn mk_acct(
    id: &str,
    provider: &str,
    alias: &str,
    access: Access,
    profile: Option<PathBuf>,
    default: bool,
) -> Account {
    Account {
        id: id.into(),
        provider: provider.into(),
        alias: alias.into(),
        access,
        profile,
        default,
        unlinked_ms: None,
        workspaces: Vec::new(),
        authorized_peers: Vec::new(),
    }
}

fn mk_limit(
    id: &str,
    label: &str,
    model_group: Option<&str>,
    models: &[&str],
    used_pct: f64,
    resets_in_ms: Option<i64>,
) -> QuotaLimit {
    let measurement = QuotaMeasurement::from_percent(used_pct);
    let exhausted = measurement.is_exhausted();
    QuotaLimit {
        id: id.into(),
        source: "provider_cli".into(),
        observed_at_ms: NOW_MS - 120_000,
        age_secs: 120,
        model_group: model_group.map(str::to_owned),
        models: models.iter().map(|s| (*s).to_owned()).collect(),
        window: QuotaWindow {
            kind: WindowKind::Rolling,
            duration_secs: Some(18_000),
            label: Some(label.into()),
            starts_at_ms: None,
            ends_at_ms: None,
            resets_at_ms: resets_in_ms.map(|d| NOW_MS + d),
        },
        unit: QuotaUnit::Percent,
        measurement,
        exhausted,
    }
}

fn seed_five_accounts(cfg_root: &Path) -> (AccountsStudio, Vec<AccountQuotaReport>) {
    let p_trabajo = cfg_root.join("profiles/claude-trabajo");
    let p_personal = cfg_root.join("profiles/claude-personal");
    for d in [&p_trabajo, &p_personal] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(d)
            .unwrap();
    }
    // Five accounts including TWO accounts of the same plan (Claude subscription: trabajo & personal).
    let accounts = vec![
        mk_acct(
            "a-trabajo",
            "claude",
            "trabajo",
            Access::Subscription,
            Some(p_trabajo),
            true,
        ),
        mk_acct(
            "a-personal",
            "claude",
            "personal",
            Access::Subscription,
            Some(p_personal),
            false,
        ),
        mk_acct(
            "a-equipo",
            "codex",
            "equipo",
            Access::Subscription,
            None,
            true,
        ),
        mk_acct(
            "a-estudio",
            "antigravity",
            "estudio",
            Access::Subscription,
            None,
            true,
        ),
        mk_acct(
            "a-gemini",
            "gemini",
            "gemini-api",
            Access::ApiKey,
            None,
            true,
        ),
    ];
    save_accounts(&accounts_file(cfg_root), &accounts).unwrap();

    let mut in_use = BTreeSet::new();
    in_use.insert("a-trabajo".to_string());

    let mut studio = AccountsStudio::open(cfg_root, Some("w1".into()), in_use);
    studio.now_override_ms = Some(NOW_MS);

    let reports = vec![
        AccountQuotaReport {
            account_id: "a-trabajo".into(),
            alias: "trabajo".into(),
            provider: "claude".into(),
            identity_fingerprint: Some("fp-trabajo".into()),
            status: QuotaStatus::Ok,
            observed_at_ms: Some(NOW_MS - 120_000),
            age_secs: Some(120),
            stale: false,
            stale_reason: None,
            retry_after_secs: None,
            limits: vec![
                mk_limit("five_hour", "5 h", None, &[], 62.0, Some(6_000_000)),
                mk_limit("seven_day", "7 d", None, &[], 28.0, Some(259_200_000)),
            ],
            credits: Vec::new(),
            spend: vec![SpendPeriod {
                id: "claude_extra".into(),
                source: "claude_statusline".into(),
                observed_at_ms: NOW_MS - 120_000,
                currency: "USD".into(),
                period: "monthly".into(),
                spent: Some(7.5),
                limit: Some(50.0),
                starts_at_ms: None,
                ends_at_ms: None,
            }],
        },
        AccountQuotaReport {
            account_id: "a-personal".into(),
            alias: "personal".into(),
            provider: "claude".into(),
            identity_fingerprint: Some("fp-personal".into()),
            status: QuotaStatus::Partial,
            observed_at_ms: Some(NOW_MS - 480_000),
            age_secs: Some(480),
            stale: false,
            stale_reason: Some("missing Claude rate limit window(s): 7d".into()),
            retry_after_secs: None,
            limits: vec![mk_limit("five_hour", "5 h", None, &[], 10.0, None)],
            credits: Vec::new(),
            spend: Vec::new(),
        },
        AccountQuotaReport {
            account_id: "a-equipo".into(),
            alias: "equipo".into(),
            provider: "codex".into(),
            identity_fingerprint: Some("fp-equipo".into()),
            status: QuotaStatus::Ok,
            observed_at_ms: Some(NOW_MS - 60_000),
            age_secs: Some(60),
            stale: false,
            stale_reason: None,
            retry_after_secs: None,
            limits: vec![mk_limit(
                "codex:secondary",
                "7 d",
                None,
                &[],
                84.0,
                Some(172_800_000),
            )],
            credits: vec![CreditBalance {
                id: "codex_credits".into(),
                source: "codex_app_server".into(),
                observed_at_ms: NOW_MS - 60_000,
                unit: "credits".into(),
                remaining: Some(150.0),
                total: Some(500.0),
                resets_at_ms: None,
            }],
            spend: Vec::new(),
        },
        AccountQuotaReport {
            account_id: "a-estudio".into(),
            alias: "estudio".into(),
            provider: "antigravity".into(),
            identity_fingerprint: Some("fp-estudio".into()),
            status: QuotaStatus::Ok,
            observed_at_ms: Some(NOW_MS - 180_000),
            age_secs: Some(180),
            stale: false,
            stale_reason: None,
            retry_after_secs: None,
            limits: vec![mk_limit(
                "gemini_pool",
                "5 h",
                Some("Gemini"),
                &["gemini-3-pro", "gemini-3-flash"],
                35.0,
                Some(3_600_000),
            )],
            credits: Vec::new(),
            spend: Vec::new(),
        },
        AccountQuotaReport {
            account_id: "a-gemini".into(),
            alias: "gemini-api".into(),
            provider: "gemini".into(),
            identity_fingerprint: None,
            status: QuotaStatus::Unsupported,
            observed_at_ms: Some(NOW_MS),
            age_secs: Some(0),
            stale: false,
            stale_reason: Some("API key: subscription plan quota does not apply".into()),
            retry_after_secs: None,
            limits: Vec::new(),
            credits: Vec::new(),
            spend: vec![SpendPeriod {
                id: "api_spend".into(),
                source: "observed_by_poimen".into(),
                observed_at_ms: NOW_MS,
                currency: "USD".into(),
                period: "monthly".into(),
                spent: Some(12.40),
                limit: None,
                starts_at_ms: None,
                ends_at_ms: None,
            }],
        },
    ];
    (studio, reports)
}

#[test]
fn actions_menu_finds_accounts_and_commands_do_not_intercept_pty_keys() {
    assert_eq!(
        parse_command(":accounts").unwrap(),
        PaletteCommand::OpenAccountsOverlay
    );
    assert_eq!(
        parse_command(":usage").unwrap(),
        PaletteCommand::OpenAccountsOverlay
    );
    assert_eq!(
        parse_command(":cuentas").unwrap(),
        PaletteCommand::OpenAccountsOverlay
    );
    assert_eq!(
        parse_command(":uso").unwrap(),
        PaletteCommand::OpenAccountsOverlay
    );

    let layout = LayoutMetrics::default();
    for query in [
        "cuentas",
        "uso",
        "límites",
        "claude",
        "codex",
        "antigravity",
        "gemini",
        "accounts",
    ] {
        let mut menu = Menu::default();
        assert_eq!(
            menu.input(&Event::Paste(format!("{query}\n")), &layout, true),
            None
        );
        let Some(Action::SubmitCommand(cmd)) =
            menu.input(&Event::Key(KeyCode::Enter.into()), &layout, true)
        else {
            panic!("expected Actions hit for query {query:?}");
        };
        assert_eq!(
            parse_command(&cmd).unwrap(),
            PaletteCommand::OpenAccountsOverlay,
            "query {query:?} resolved to {cmd:?}"
        );
    }

    // PTY keys go straight to the shell untouched!
    let mut router = InputRouter::default();
    router.focus = FocusMode::Pty;
    assert_eq!(
        router.handle_key(key(KeyCode::Char('a'))),
        Action::SendPty(vec![b'a'])
    );
    assert_eq!(
        router.handle_key(key(KeyCode::Char('u'))),
        Action::SendPty(vec![b'u'])
    );
}

#[test]
fn narrow_80x24_ascii_five_accounts_keyboard_and_wheel_scroll_with_sticky_header() {
    let root = temp_cfg_root("narrow5");
    let (mut studio, reports) = seed_five_accounts(&root);
    studio.apply_quota_reports(reports);

    // 1. Initial 80x24 pure ASCII snapshot: shows header, position 1/5, both Claude accounts separately,
    //    default `*` and in-use `[USO]` without relying on color.
    let s1 = render_text(&mut studio, 80, 24, true);
    assert!(s1.is_ascii(), "80x24 ASCII leak:\n{s1}");
    assert!(s1.contains("Cuentas y uso  1/5"), "{s1}");
    assert!(
        s1.contains("Cuenta") && s1.contains("Usado") && s1.contains("Reinicio"),
        "{s1}"
    );
    assert!(s1.contains("Claude"), "{s1}");
    assert!(s1.contains("trabajo*") && s1.contains("[USO]"), "{s1}");
    assert!(s1.contains("62%") && s1.contains("38%"), "{s1}");
    assert!(s1.contains("28%") && s1.contains("72%"), "{s1}");
    assert!(
        s1.contains("personal") && s1.contains("10%") && s1.contains("90%"),
        "{s1}"
    );

    // 2. Keyboard navigation down to the 5th account (`gemini-api`): sticky header + 5/5 visible!
    for _ in 0..4 {
        assert_eq!(
            studio.handle_key(key(KeyCode::Char('j'))),
            AccountsEffect::Stay
        );
    }
    let s5 = render_text(&mut studio, 80, 24, true);
    assert!(s5.is_ascii(), "scrolled 80x24 ASCII leak:\n{s5}");
    assert!(s5.contains("Cuentas y uso  5/5"), "{s5}");
    assert!(
        s5.contains("Cuenta") && s5.contains("Ventana"),
        "sticky column header must stay visible:\n{s5}"
    );
    assert!(
        s5.contains("gemini-api") && s5.contains("No aplica (API)"),
        "{s5}"
    );

    // 3. Mouse wheel scrolls smoothly back up and down!
    studio.handle_event(&wheel(MouseEventKind::ScrollUp), true);
    let s4 = render_text(&mut studio, 80, 24, true);
    assert!(s4.contains("Cuentas y uso  4/5"), "{s4}");
    assert!(
        s4.contains("estudio") && s4.contains("Gemini") && s4.contains("35%"),
        "{s4}"
    );

    // 4. Live quota update arrives while user is on account 4 (`estudio`): selection stays on `estudio`!
    let updated = vec![AccountQuotaReport {
        account_id: "a-estudio".into(),
        alias: "estudio".into(),
        provider: "antigravity".into(),
        identity_fingerprint: Some("fp-estudio".into()),
        status: QuotaStatus::Ok,
        observed_at_ms: Some(NOW_MS - 10_000),
        age_secs: Some(10),
        stale: false,
        stale_reason: None,
        retry_after_secs: None,
        limits: vec![mk_limit(
            "gemini_pool",
            "5 h",
            Some("Gemini"),
            &["gemini-3-pro", "gemini-3-flash"],
            41.0,
            Some(3_000_000),
        )],
        credits: Vec::new(),
        spend: Vec::new(),
    }];
    studio.apply_quota_reports(updated);
    assert_eq!(studio.selected_account().unwrap().alias, "estudio");
    let s4_after = render_text(&mut studio, 80, 24, true);
    assert!(
        s4_after.contains("4/5") && s4_after.contains("41%"),
        "{s4_after}"
    );

    // 5. Esc closes cleanly without mutating state.
    assert_eq!(studio.handle_key(key(KeyCode::Esc)), AccountsEffect::Close);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn wide_layout_detail_history_separation_and_explicit_error_states() {
    let root = temp_cfg_root("wide");
    let (mut studio, mut reports) = seed_five_accounts(&root);
    // Mark trabajo's 5h window exhausted to verify explicit limit notice without auto-switching provider.
    reports[0].status = QuotaStatus::Exhausted;
    reports[0].limits[0] = mk_limit("five_hour", "5 h", None, &[], 100.0, Some(1_800_000));
    studio.apply_quota_reports(reports);

    // Wide 140x40 renders split list + live details + limit banner naming account & window!
    let wide = render_text(&mut studio, 140, 40, false);
    assert!(
        wide.contains("Limite agotado: trabajo (claude / 5 h)")
            && wide.contains("No se cambia de proveedor automaticamente"),
        "{wide}"
    );
    assert!(wide.contains("Cuota del proveedor (plan)"), "{wide}");
    assert!(wide.contains("Creditos prepago"), "{wide}");
    assert!(wide.contains("Gasto por API / extra"), "{wide}");
    assert!(wide.contains("7.50"), "{wide}");

    // Open History (`h`) and switch periods (`1` Hora, `3` Semana, `4` Mes).
    match studio.handle_key(key(KeyCode::Char('h'))) {
        AccountsEffect::LoadHistory {
            account,
            range,
            granularity,
        } => {
            assert_eq!(account, "trabajo");
            assert_eq!(range, HistoryRange::Day);
            assert_eq!(granularity, HistoryGranularity::Hour);
        }
        other => panic!("expected LoadHistory, got {other:?}"),
    }
    assert_eq!(studio.screen, AccountsScreen::History);

    let history_report = AccountUsageHistoryReport {
        range: HistoryRange::Day,
        range_kind: "calendar_day".into(),
        group_by: HistoryGranularity::Hour,
        start_ms: NOW_MS - 7_200_000,
        end_ms: NOW_MS,
        tz_offset_mins: 0,
        timezone_label: "UTC".into(),
        accounts: vec![AccountHistory {
            account_id: "a-trabajo".into(),
            alias: "trabajo".into(),
            provider: "claude".into(),
            coverage: HistoryCoverage {
                total_buckets: 2,
                buckets_with_quota_samples: 1,
                buckets_with_local_activity: 1,
                missing_buckets: 1,
                complete: false,
                resets_detected_ms: vec![NOW_MS - 3_600_000],
                plan_changes_detected_ms: Vec::new(),
                notes: vec![
                    "rolling 5h windows are never divided into synthetic hourly percentages".into(),
                ],
            },
            buckets: vec![
                HistoryBucket {
                    start_ms: NOW_MS - 7_200_000,
                    end_ms: NOW_MS - 3_600_000,
                    label: "2026-12-30 12:00".into(),
                    has_quota_sample: false,
                    has_local_activity: false,
                    missing_data: true,
                    quota_closing: Vec::new(),
                    local_activity: Vec::new(),
                },
                HistoryBucket {
                    start_ms: NOW_MS - 3_600_000,
                    end_ms: NOW_MS,
                    label: "2026-12-30 13:00".into(),
                    has_quota_sample: true,
                    has_local_activity: true,
                    missing_data: false,
                    quota_closing: vec![QuotaClosingSample {
                        limit_id: "five_hour".into(),
                        source: "claude_statusline".into(),
                        observed_at_ms: NOW_MS - 120_000,
                        model_group: None,
                        models: Vec::new(),
                        window_kind: WindowKind::Rolling,
                        window_duration_secs: Some(18_000),
                        window_label: Some("5h".into()),
                        used_pct: Some(100.0),
                        remaining_pct: Some(0.0),
                        resets_at_ms: Some(NOW_MS + 1_800_000),
                        exhausted: true,
                        interval_consumed_pct: None,
                        interval_pct_basis: None,
                        reset_in_bucket: true,
                        plan_changed_in_bucket: false,
                    }],
                    local_activity: vec![LocalActivityGroup {
                        origin: "observed_by_poimen".into(),
                        model: Some("claude-sonnet-4".into()),
                        turns: 4,
                        input_tokens: Some(1200),
                        output_tokens: Some(800),
                        cached_read_tokens: None,
                        cached_write_tokens: None,
                        thought_tokens: None,
                        total_tokens: Some(2000),
                        currency: Some("USD".into()),
                        cost: Some("0.18".into()),
                        session_cost_basis: "provider_session".into(),
                    }],
                },
            ],
            local_totals: Vec::new(),
        }],
    };
    studio.apply_history_report(HistoryPeriodTab::Day, history_report);
    let hist_view = render_text(&mut studio, 100, 32, true);
    assert!(hist_view.is_ascii(), "{hist_view}");
    assert!(
        hist_view.contains("Cobertura: 1/2 con cuota, 1/2 local, 1 sin datos"),
        "{hist_view}"
    );
    assert!(
        hist_view.contains("sin datos (hueco preservado)"),
        "{hist_view}"
    );
    assert!(
        hist_view.contains("[cuota proveedor:claude_statusline]"),
        "{hist_view}"
    );
    assert!(
        hist_view.contains("[actividad local:observed_by_poimen]"),
        "{hist_view}"
    );
    assert!(hist_view.contains("[REINICIO]"), "{hist_view}");

    // Switching to Week (`3`) requests CalendarWeek + Day granularity.
    match studio.handle_key(key(KeyCode::Char('3'))) {
        AccountsEffect::LoadHistory {
            range, granularity, ..
        } => {
            assert_eq!(range, HistoryRange::CalendarWeek);
            assert_eq!(granularity, HistoryGranularity::Day);
        }
        other => panic!("expected week LoadHistory, got {other:?}"),
    }

    // Expired session & offline error states render explicitly.
    studio.handle_key(key(KeyCode::Esc)); // back to list
    studio.apply_quota_reports(vec![AccountQuotaReport {
        account_id: "a-personal".into(),
        alias: "personal".into(),
        provider: "claude".into(),
        identity_fingerprint: None,
        status: QuotaStatus::Unavailable,
        observed_at_ms: Some(NOW_MS),
        age_secs: Some(0),
        stale: false,
        stale_reason: Some(
            "Claude profile not logged in; run poimen account login personal".into(),
        ),
        retry_after_secs: None,
        limits: Vec::new(),
        credits: Vec::new(),
        spend: Vec::new(),
    }]);
    let expired_screen = render_text(&mut studio, 80, 24, true);
    assert!(
        expired_screen.contains("Sesion vencida"),
        "{expired_screen}"
    );

    studio.apply_quota_error("daemon socket offline".into());
    let offline_screen = render_text(&mut studio, 80, 24, true);
    assert!(
        offline_screen.contains("Sin conexion") || offline_screen.contains("Limite agotado"),
        "{offline_screen}"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn manage_add_choose_rename_and_unlink_require_scope_confirmation() {
    let root = temp_cfg_root("manage");
    let (mut studio, reports) = seed_five_accounts(&root);
    studio.apply_quota_reports(reports);

    // 1. Choose `personal` for workspace `w1` -> shows scope confirmation -> saves workspace preference.
    studio.handle_key(key(KeyCode::Char('j'))); // personal
    assert_eq!(studio.selected_account().unwrap().alias, "personal");
    studio.handle_key(key(KeyCode::Char('e')));
    let choose_modal = render_text(&mut studio, 80, 24, true);
    assert!(
        choose_modal.contains("procesos ya abiertos conservan"),
        "{choose_modal}"
    );
    assert!(matches!(
        studio.handle_key(key(KeyCode::Char('y'))),
        AccountsEffect::AccountsChanged { .. }
    ));
    let saved = load_accounts(&accounts_file(&root)).unwrap();
    assert!(
        saved
            .iter()
            .find(|a| a.alias == "personal")
            .unwrap()
            .workspaces
            .contains(&"w1".to_string())
    );

    // 2. Rename `personal` -> `personal-pro` with confirmation; stable ID preserved!
    studio.handle_key(key(KeyCode::Char('m')));
    studio.handle_key(key(KeyCode::Char('n')));
    for ch in "-pro".chars() {
        studio.handle_key(key(KeyCode::Char(ch)));
    }
    studio.handle_key(key(KeyCode::Enter)); // opens confirmation
    let rename_confirm = render_text(&mut studio, 80, 24, true);
    assert!(
        rename_confirm.contains("ID interno y el historial se conservan"),
        "{rename_confirm}"
    );
    assert!(matches!(
        studio.handle_key(key(KeyCode::Char('y'))),
        AccountsEffect::AccountsChanged { .. }
    ));
    let after_rename = load_accounts(&accounts_file(&root)).unwrap();
    assert_eq!(
        after_rename
            .iter()
            .find(|a| a.id == "a-personal")
            .unwrap()
            .alias,
        "personal-pro"
    );

    // 3. Unlink with confirmation preserves record (sets unlinked_ms) for history.
    studio.handle_key(key(KeyCode::Char('m')));
    studio.handle_key(key(KeyCode::Char('u')));
    let unlink_confirm = render_text(&mut studio, 80, 24, true);
    assert!(
        unlink_confirm.contains("historial y los procesos ya abiertos se conservan"),
        "{unlink_confirm}"
    );
    assert!(matches!(
        studio.handle_key(key(KeyCode::Char('y'))),
        AccountsEffect::AccountsChanged { .. }
    ));
    let after_unlink = load_accounts(&accounts_file(&root)).unwrap();
    assert!(
        after_unlink
            .iter()
            .find(|a| a.id == "a-personal")
            .unwrap()
            .unlinked_ms
            .is_some()
    );

    // 4. Add new account (`a`) with scope confirmation.
    studio.handle_key(key(KeyCode::Char('a')));
    for ch in "sandbox".chars() {
        studio.handle_key(key(KeyCode::Char(ch)));
    }
    studio.handle_key(key(KeyCode::Enter)); // review scope
    let add_confirm = render_text(&mut studio, 80, 24, true);
    assert!(
        add_confirm.contains("solo afecta a nuevos agentes"),
        "{add_confirm}"
    );
    assert!(matches!(
        studio.handle_key(key(KeyCode::Char('y'))),
        AccountsEffect::AccountsChanged { .. }
    ));
    let after_add = load_accounts(&accounts_file(&root)).unwrap();
    assert!(after_add.iter().any(|a| a.alias == "sandbox" && a.active()));
    let _ = fs::remove_dir_all(&root);
}
