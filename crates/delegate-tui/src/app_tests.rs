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
